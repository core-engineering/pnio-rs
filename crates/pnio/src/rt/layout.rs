//! C-SDU layout: turns the AR parameters negotiated at Connect (`ArParams`) plus the
//! `DeviceModel` into flat serialization tables for the cyclic engine and the I/O
//! image — one table per Communication Relationship (input, output), plus a
//! per-submodule `Cell` index the I/O image walks in model order.

use std::time::Duration;

use thiserror::Error;

use super::engine::{IOXS_BAD_BY_DEVICE, IOXS_GOOD};
use super::CYCLE_UNIT;
use crate::cm::{ArParams, DeviceModel, ExpectedIo, IocrParams};

/// One IO data object inside a CR's C-SDU: payload bytes plus its trailing IOPS byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoObject {
    /// Slot of the submodule this object carries data for.
    pub slot: u16,
    /// Subslot of the submodule this object carries data for.
    pub subslot: u16,
    /// Byte offset of the payload in the CR's C-SDU.
    pub data_off: usize,
    /// Payload length in bytes: the controller's expected input or output length, per
    /// [`CrLayout`]'s direction.
    pub data_len: usize,
    /// Byte offset of the trailing IOPS (IO Provider Status) byte, always `data_off + data_len`.
    pub iops_off: usize,
    /// The IOPS byte this device sends at `iops_off`: [`IOXS_GOOD`] when the submodule
    /// matches the controller's expectation, else [`IOXS_BAD_BY_DEVICE`].
    pub iops: u8,
}

/// One IOCS object inside a CR's C-SDU (a submodule with no data in this direction,
/// or an extra consumer-status point such as the DAP's slot/subslot entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsObject {
    /// Slot this consumer-status byte applies to.
    pub slot: u16,
    /// Subslot this consumer-status byte applies to.
    pub subslot: u16,
    /// Byte offset of the IOCS (IO Consumer Status) byte in the CR's C-SDU.
    pub iocs_off: usize,
    /// The IOCS byte this device sends at `iocs_off`: [`IOXS_GOOD`] when the submodule
    /// matches the controller's expectation, else [`IOXS_BAD_BY_DEVICE`].
    pub iocs: u8,
}

/// The flat serialization table for one Communication Relationship (input or output).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrLayout {
    /// The CR's `FrameID`, as negotiated at Connect (e.g. `0x8000` input, `0x8001` output on the bench).
    pub frame_id: u16,
    /// Total C-SDU length in bytes, as negotiated at Connect.
    pub data_length: usize,
    /// Send interval, in units of [`CYCLE_UNIT`]: `send_clock_factor * reduction_ratio`.
    pub cycle_step: u16,
    /// Watchdog timeout: `data_hold_factor` missed cycles' worth of [`period`](CrLayout::period).
    pub watchdog: Duration,
    /// The CR's IO data objects, in the order they were negotiated.
    pub objects: Vec<IoObject>,
    /// The CR's IOCS-only objects, in the order they were negotiated.
    pub iocs: Vec<CsObject>,
}

impl CrLayout {
    /// The send cycle period: `cycle_step * CYCLE_UNIT` (CYCLE_UNIT = 31.25 us).
    pub fn period(&self) -> Duration {
        CYCLE_UNIT * self.cycle_step as u32
    }
}

/// One model submodule's offsets in each direction's CR, if it carries data there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    /// Slot of the submodule.
    pub slot: u16,
    /// Subslot of the submodule.
    pub subslot: u16,
    /// The submodule's input length in bytes, from the device model.
    pub input_len: usize,
    /// The submodule's output length in bytes, from the device model.
    pub output_len: usize,
    /// `data_off` in the input CR, if this submodule has an IO data object there and
    /// matches the controller's expectation.
    pub input_off: Option<usize>,
    /// `data_off` in the output CR, if this submodule has an IO data object there and
    /// matches the controller's expectation.
    pub output_off: Option<usize>,
}

/// The C-SDU plan for both CRs of an AR, plus the per-submodule `Cell` index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The input CR's (controller-consumed) serialization table.
    pub input_cr: CrLayout,
    /// The output CR's (device-consumed) serialization table.
    pub output_cr: CrLayout,
    /// One entry per model submodule, in model order, indexing both CRs.
    pub cells: Vec<Cell>,
}

/// Errors building a `Layout` from an AR's parameters against a `DeviceModel`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutError {
    /// An IO data or IOCS object referenced a slot/subslot absent from the AR's expected submodules.
    #[error("unknown submodule at slot {slot}, subslot {subslot:#06x}")]
    UnknownSubmodule {
        /// Slot named by the object.
        slot: u16,
        /// Subslot named by the object.
        subslot: u16,
    },
    /// An object's offset plus its length runs past the CR's negotiated `data_length`.
    #[error(
        "object at slot {slot}, subslot {subslot:#06x} does not fit: end {end} > data_length {data_length}"
    )]
    OutOfBounds {
        /// Slot of the offending object.
        slot: u16,
        /// Subslot of the offending object.
        subslot: u16,
        /// The object's last byte offset, exclusive (`data_off + data_len [+ 1 for IOPS/IOCS]`).
        end: usize,
        /// The CR's negotiated total length in bytes.
        data_length: usize,
    },
    /// Two objects' byte ranges in the same CR overlap.
    #[error("overlapping object at slot {slot}, subslot {subslot:#06x}")]
    Overlap {
        /// Slot of the object found to overlap another.
        slot: u16,
        /// Subslot of the object found to overlap another.
        subslot: u16,
    },
}

/// Which side of the AR a CR carries data for: which expected length (`input_len` vs
/// `output_len`) its IO data objects use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Input,
    Output,
}

impl Layout {
    /// Build the C-SDU plan for both CRs of `params` against `model`.
    ///
    /// Objects take their lengths and status bytes from `params.expected` (the frame is
    /// laid out as the controller expects it); `cells` follow `model`, with an offset
    /// only for a submodule that matches the controller's expectation.
    pub fn from_ar(params: &ArParams, model: &DeviceModel) -> Result<Layout, LayoutError> {
        let input_cr = build_cr(&params.input_cr, &params.expected, Dir::Input)?;
        let output_cr = build_cr(&params.output_cr, &params.expected, Dir::Output)?;

        let mut cells = Vec::new();
        for slot in &model.slots {
            for sm in &slot.submodules {
                let exchanged = find_expected(&params.expected, slot.slot, sm.subslot)
                    .is_some_and(|e| e.exchanged);
                let find_off = |cr: &CrLayout| {
                    cr.objects
                        .iter()
                        .find(|o| o.slot == slot.slot && o.subslot == sm.subslot)
                        .filter(|_| exchanged)
                        .map(|o| o.data_off)
                };
                cells.push(Cell {
                    slot: slot.slot,
                    subslot: sm.subslot,
                    input_len: sm.input_len as usize,
                    output_len: sm.output_len as usize,
                    input_off: find_off(&input_cr),
                    output_off: find_off(&output_cr),
                });
            }
        }

        Ok(Layout {
            input_cr,
            output_cr,
            cells,
        })
    }
}

/// The expected submodule at `(slot, subslot)`, if any.
fn find_expected(expected: &[ExpectedIo], slot: u16, subslot: u16) -> Option<&ExpectedIo> {
    expected
        .iter()
        .find(|e| e.slot == slot && e.subslot == subslot)
}

/// The IOxS byte this device sends for `e`: GOOD if exchanged, else BAD by device.
fn ioxs(e: &ExpectedIo) -> u8 {
    if e.exchanged {
        IOXS_GOOD
    } else {
        IOXS_BAD_BY_DEVICE
    }
}

/// Mark `[off, off + len)` as occupied in `occupied`, or fail if any of those bytes
/// are already taken by another object.
fn mark(
    occupied: &mut [bool],
    off: usize,
    len: usize,
    slot: u16,
    subslot: u16,
) -> Result<(), LayoutError> {
    for b in &mut occupied[off..off + len] {
        if *b {
            return Err(LayoutError::Overlap { slot, subslot });
        }
        *b = true;
    }
    Ok(())
}

/// Build one CR's `CrLayout`: cycle timing plus its IO data and IOCS objects, with the
/// lengths and status bytes of their `expected` submodule, each checked to fit inside
/// `data_length` and not overlap another object.
fn build_cr(cr: &IocrParams, expected: &[ExpectedIo], dir: Dir) -> Result<CrLayout, LayoutError> {
    let data_length = cr.data_length as usize;
    let cycle_step =
        cr.send_clock_factor
            .checked_mul(cr.reduction_ratio)
            .ok_or(LayoutError::OutOfBounds {
                slot: 0,
                subslot: 0,
                end: u16::MAX as usize,
                data_length,
            })?;
    let watchdog = Duration::from_nanos(
        cr.data_hold_factor as u64 * cycle_step as u64 * CYCLE_UNIT.as_nanos() as u64,
    );

    let mut occupied = vec![false; data_length];
    let mut objects = Vec::with_capacity(cr.io_data.len());
    for obj in &cr.io_data {
        let e = find_expected(expected, obj.slot, obj.subslot).ok_or(
            LayoutError::UnknownSubmodule {
                slot: obj.slot,
                subslot: obj.subslot,
            },
        )?;
        let len = match dir {
            Dir::Input => e.input_len,
            Dir::Output => e.output_len,
        } as usize;
        let data_off = obj.frame_offset as usize;
        let iops_off = data_off + len;
        let end = iops_off + 1;
        if end > data_length {
            return Err(LayoutError::OutOfBounds {
                slot: obj.slot,
                subslot: obj.subslot,
                end,
                data_length,
            });
        }
        mark(&mut occupied, data_off, len, obj.slot, obj.subslot)?;
        mark(&mut occupied, iops_off, 1, obj.slot, obj.subslot)?;
        objects.push(IoObject {
            slot: obj.slot,
            subslot: obj.subslot,
            data_off,
            data_len: len,
            iops_off,
            iops: ioxs(e),
        });
    }

    let mut iocs = Vec::with_capacity(cr.iocs.len());
    for obj in &cr.iocs {
        let e = find_expected(expected, obj.slot, obj.subslot).ok_or(
            LayoutError::UnknownSubmodule {
                slot: obj.slot,
                subslot: obj.subslot,
            },
        )?;
        let iocs_off = obj.frame_offset as usize;
        let end = iocs_off + 1;
        if end > data_length {
            return Err(LayoutError::OutOfBounds {
                slot: obj.slot,
                subslot: obj.subslot,
                end,
                data_length,
            });
        }
        mark(&mut occupied, iocs_off, 1, obj.slot, obj.subslot)?;
        iocs.push(CsObject {
            slot: obj.slot,
            subslot: obj.subslot,
            iocs_off,
            iocs: ioxs(e),
        });
    }

    Ok(CrLayout {
        frame_id: cr.frame_id,
        data_length,
        cycle_step,
        watchdog,
        objects,
        iocs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cm::{validate, ConnectReq, DeviceModel};
    use crate::eth::MacAddr;
    use crate::testutil::golden;
    use std::time::Duration;

    const MAC: MacAddr = MacAddr([0x8c, 0xf3, 0x19, 0xcd, 0x19, 0xf8]);

    fn layout() -> Layout {
        let model = DeviceModel::pnet_sample(MAC);
        let req = ConnectReq::parse(&golden("connect_req")[142..]).unwrap();
        let params = validate(&req, &model).unwrap();
        Layout::from_ar(&params, &model).unwrap()
    }

    #[test]
    fn input_cr_matches_bench_table() {
        let l = layout();
        let cr = &l.input_cr;
        assert_eq!(
            (cr.frame_id, cr.data_length, cr.cycle_step),
            (0x8000, 40, 1024)
        );
        assert_eq!(cr.watchdog, Duration::from_millis(96));
        assert_eq!(cr.period(), Duration::from_millis(32));
        let o = |slot, subslot| {
            cr.objects
                .iter()
                .find(|o| o.slot == slot && o.subslot == subslot)
                .unwrap()
        };
        assert_eq!(
            (o(0, 1).data_off, o(0, 1).data_len, o(0, 1).iops_off),
            (0, 0, 0)
        );
        assert_eq!((o(0, 0x8000).iops_off, o(0, 0x8001).iops_off), (1, 2));
        assert_eq!(
            (o(1, 1).data_off, o(1, 1).data_len, o(1, 1).iops_off),
            (3, 1, 4)
        );
        assert_eq!((o(3, 1).data_off, o(3, 1).iops_off), (6, 7));
        assert_eq!(
            (o(4, 1).data_off, o(4, 1).data_len, o(4, 1).iops_off),
            (9, 8, 17)
        );
        let c = |slot| cr.iocs.iter().find(|c| c.slot == slot).unwrap().iocs_off;
        assert_eq!((c(2), c(3), c(4)), (5, 8, 18));
    }

    #[test]
    fn output_cr_matches_bench_table() {
        let l = layout();
        let cr = &l.output_cr;
        assert_eq!(cr.frame_id, 0x8001);
        let o = |slot| cr.objects.iter().find(|o| o.slot == slot).unwrap();
        assert_eq!((o(2).data_off, o(2).data_len, o(2).iops_off), (4, 1, 5));
        assert_eq!((o(3).data_off, o(3).iops_off), (7, 8));
        assert_eq!((o(4).data_off, o(4).data_len, o(4).iops_off), (10, 8, 18));
        let c = |slot, subslot| {
            cr.iocs
                .iter()
                .find(|c| c.slot == slot && c.subslot == subslot)
                .unwrap()
                .iocs_off
        };
        assert_eq!(
            (
                c(0, 1),
                c(0, 0x8000),
                c(0, 0x8001),
                c(1, 1),
                c(3, 1),
                c(4, 1)
            ),
            (0, 1, 2, 3, 6, 9)
        );
    }

    #[test]
    fn cells_follow_the_model() {
        let l = layout();
        assert_eq!(l.cells.len(), 7);
        let echo = l.cells.iter().find(|c| c.slot == 4).unwrap();
        assert_eq!(
            (
                echo.input_len,
                echo.output_len,
                echo.input_off,
                echo.output_off
            ),
            (8, 8, Some(9), Some(10))
        );
        let di = l.cells.iter().find(|c| c.slot == 1).unwrap();
        assert_eq!((di.input_off, di.output_off), (Some(3), None));
    }

    #[test]
    fn out_of_bounds_and_unknown_are_errors() {
        let model = DeviceModel::pnet_sample(MAC);
        let req = ConnectReq::parse(&golden("connect_req")[142..]).unwrap();
        let mut params = validate(&req, &model).unwrap();
        params.input_cr.data_length = 10;
        assert!(matches!(
            Layout::from_ar(&params, &model),
            Err(LayoutError::OutOfBounds { .. })
        ));
        let mut params = validate(&req, &model).unwrap();
        params.expected.retain(|e| e.slot != 4);
        assert!(matches!(
            Layout::from_ar(&params, &model),
            Err(LayoutError::UnknownSubmodule { slot: 4, .. })
        ));
    }

    fn layout_with(mutate: impl FnOnce(&mut DeviceModel)) -> Layout {
        let mut model = DeviceModel::pnet_sample(MAC);
        mutate(&mut model);
        let req = ConnectReq::parse(&golden("connect_req")[142..]).unwrap();
        Layout::from_ar(&validate(&req, &model).unwrap(), &model).unwrap()
    }

    #[test]
    fn a_matching_layout_is_good_everywhere() {
        let l = layout();
        assert!(l.input_cr.objects.iter().all(|o| o.iops == 0x80));
        assert!(l.input_cr.iocs.iter().all(|c| c.iocs == 0x80));
    }

    #[test]
    fn a_differing_submodule_keeps_the_controllers_length_and_is_bad() {
        let l = layout_with(|m| m.slots[4].submodules[0].input_len = 4);
        assert_eq!(l.input_cr.data_length, 40);
        let o = l.input_cr.objects.iter().find(|o| o.slot == 4).unwrap();
        assert_eq!(
            (o.data_off, o.data_len, o.iops_off, o.iops),
            (9, 8, 17, 0x40)
        );
        let c = l.input_cr.iocs.iter().find(|c| c.slot == 4).unwrap();
        assert_eq!((c.iocs_off, c.iocs), (18, 0x40));
        assert_eq!(
            l.input_cr.objects.iter().filter(|o| o.iops != 0x80).count(),
            1
        );
        assert_eq!(l.input_cr.iocs.iter().filter(|c| c.iocs != 0x80).count(), 1);
        let cell = l.cells.iter().find(|c| c.slot == 4).unwrap();
        assert_eq!(
            (cell.input_len, cell.input_off, cell.output_off),
            (4, None, None)
        );
        let other = l.cells.iter().find(|c| c.slot == 3).unwrap();
        assert_eq!((other.input_off, other.output_off), (Some(6), Some(7)));
    }

    #[test]
    fn a_differing_output_length_keeps_the_controllers_output_object() {
        let nominal = layout();
        for real_len in [4, 12] {
            let l = layout_with(|m| m.slots[4].submodules[0].output_len = real_len);
            assert_eq!(l.output_cr.data_length, nominal.output_cr.data_length);
            let o = l.output_cr.objects.iter().find(|o| o.slot == 4).unwrap();
            assert_eq!(
                (o.data_off, o.data_len, o.iops_off, o.iops),
                (10, 8, 18, 0x40)
            );
            let cell = l.cells.iter().find(|c| c.slot == 4).unwrap();
            assert_eq!(
                (cell.output_len, cell.output_off, cell.input_off),
                (real_len as usize, None, None)
            );
            let others = |l: &Layout| -> Vec<Cell> {
                l.cells.iter().filter(|c| c.slot != 4).cloned().collect()
            };
            assert_eq!(others(&l), others(&nominal));
        }
    }

    #[test]
    fn a_missing_module_leaves_no_cell_and_bad_status() {
        let l = layout_with(|m| {
            m.slots.pop();
        });
        assert_eq!(l.cells.len(), 6);
        assert_eq!(
            l.input_cr
                .objects
                .iter()
                .find(|o| o.slot == 4)
                .unwrap()
                .iops,
            0x40
        );
    }

    #[test]
    fn a_wholly_different_device_is_bad_everywhere_and_has_no_offsets() {
        let l = layout_with(|m| {
            for s in &mut m.slots {
                s.module_ident ^= 0x1000;
            }
        });
        assert!(l.input_cr.objects.iter().all(|o| o.iops == 0x40));
        assert!(l.input_cr.iocs.iter().all(|c| c.iocs == 0x40));
        assert!(l
            .cells
            .iter()
            .all(|c| c.input_off.is_none() && c.output_off.is_none()));
    }
}
