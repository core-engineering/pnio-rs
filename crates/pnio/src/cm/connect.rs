//! Connect request/response: groups the parsed Connect-request blocks (Task 4),
//! validates them against a `DeviceModel`, extracts the AR parameters, and builds
//! the Connect response's PNIO blocks (byte-exact against the p-net golden capture).

use super::diff::{
    write_module_diff_block, ModuleDiff, ModuleState, SubmoduleDiff, SubmoduleState,
};
use super::model::DeviceModel;
use super::status::{
    alarm_cr_field, ar_field, block_field, expected_submodule_field, iocr_field, CmrpcReason,
};
use super::{
    ty, AlarmCrBlockReq, ArBlockReq, BlockError, BlockHeader, ConnectBlock, IocrBlockReq,
    IocrObject, PnioStatus,
};
use crate::eth::MacAddr;
use crate::rpc::{Drep, Uuid};

// ---------------------------------------------------------------------------------
// ConnectReq: the grouped Connect-request blocks.
// ---------------------------------------------------------------------------------

/// The Connect request's blocks, grouped by type; see [`ConnectReq::parse`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectReq {
    /// The (single, required) ARBlockReq.
    pub ar: ArBlockReq,
    /// The IOCRBlockReq blocks, in request order (normally one Input, one Output).
    pub iocrs: Vec<IocrBlockReq>,
    /// The ExpectedSubmoduleBlockReq blocks, in request order.
    pub expected: Vec<super::ExpectedSubmoduleBlockReq>,
    /// The (single, required) AlarmCRBlockReq.
    pub alarm_cr: AlarmCrBlockReq,
}

/// The [`ConnectBlock`] a Connect-request `BlockType` is reported under, if it is one
/// this crate knows.
fn connect_block(block_type: u16) -> Option<ConnectBlock> {
    match block_type {
        ty::AR_BLOCK_REQ => Some(ConnectBlock::ArBlock),
        ty::IOCR_BLOCK_REQ => Some(ConnectBlock::IocrBlock),
        ty::EXPECTED_SUBMODULE_BLOCK_REQ => Some(ConnectBlock::ExpectedSubmodule),
        ty::ALARM_CR_BLOCK_REQ => Some(ConnectBlock::AlarmCr),
        _ => None,
    }
}

fn cmrpc(reason: CmrpcReason) -> PnioStatus {
    PnioStatus::connect_reject_cmrpc(reason)
}

/// The status for a block header that failed to parse at `rest` (the unparsed tail of
/// the Connect request's blocks). On a block this crate knows, a bad version is
/// reported against `BlockVersionHigh`/`BlockVersionLow` and a `BlockLength` too small
/// to hold the version against `BlockLength`; on any other block both are
/// `UnknownBlocks`. A header or body that does not fit the remaining args is
/// `ArgsLengthInvalid`.
fn header_reject(rest: &[u8], e: BlockError) -> PnioStatus {
    log::warn!("Connect block header does not parse: {e}");
    let field = match e {
        BlockError::BadVersion(high, _) if high != 1 => block_field::BLOCK_VERSION_HIGH,
        BlockError::BadVersion(..) => block_field::BLOCK_VERSION_LOW,
        BlockError::BadLength { declared, .. } if declared < 2 => block_field::BLOCK_LENGTH,
        _ => return cmrpc(CmrpcReason::ArgsLengthInvalid),
    };
    match connect_block(u16::from_be_bytes([rest[0], rest[1]])) {
        Some(block) => PnioStatus::connect_reject(block, field),
        None => cmrpc(CmrpcReason::UnknownBlocks),
    }
}

/// The status for a block body that failed to parse. A field whose value is wrong in a
/// block of the right length is named: the station name of an ARBlockReq, the
/// DataDescription of an ExpectedSubmoduleBlockReq. Anything else is reported against
/// `block`'s `BlockLength`: the body is too short or too long for its fields, or a
/// count disagrees with the bytes that follow.
fn body_reject(block: ConnectBlock, e: BlockError) -> PnioStatus {
    log::warn!("Connect {block:?} body does not parse: {e}");
    let field = match (block, &e) {
        (ConnectBlock::ArBlock, BlockError::Malformed(super::MALFORMED_STATION_NAME)) => {
            ar_field::STATION_NAME
        }
        (
            ConnectBlock::ExpectedSubmodule,
            BlockError::Malformed(super::MALFORMED_DATA_DESCRIPTION),
        ) => expected_submodule_field::DATA_DESCRIPTION,
        _ => block_field::BLOCK_LENGTH,
    };
    PnioStatus::connect_reject(block, field)
}

impl ConnectReq {
    /// Parse the concatenated PNIO blocks of a Connect request (no RPC header/NDR).
    /// Requires exactly one ARBlockReq and one AlarmCRBlockReq; any other known block
    /// type is grouped, and any unknown block type is rejected. Every failure is the
    /// status to answer with: no ARBlockReq is `(ARBlockReq, BlockType)`, a duplicated
    /// ARBlockReq or a missing or duplicated AlarmCRBlockReq `WrongBlockCount`, an
    /// unknown block type `UnknownBlocks`, a header that does not fit the args
    /// `ArgsLengthInvalid`, a bad block version `(block, BlockVersion…)` and a body that
    /// does not parse `(block, field)` (see [`body_reject`]).
    pub fn parse(blocks: &[u8]) -> Result<ConnectReq, PnioStatus> {
        let mut ar = None;
        let mut iocrs = Vec::new();
        let mut expected = Vec::new();
        let mut alarm_cr = None;
        let mut pos = 0usize;
        while pos < blocks.len() {
            let rest = &blocks[pos..];
            let (header, body) = BlockHeader::parse(rest).map_err(|e| header_reject(rest, e))?;
            pos += BlockHeader::LEN + body.len();
            let Some(block) = connect_block(header.block_type) else {
                log::warn!(
                    "Connect holds a block of unknown type {:#06x}",
                    header.block_type
                );
                return Err(cmrpc(CmrpcReason::UnknownBlocks));
            };
            match block {
                ConnectBlock::ArBlock => {
                    if ar.is_some() {
                        log::warn!("Connect holds more than one ARBlockReq");
                        return Err(cmrpc(CmrpcReason::WrongBlockCount));
                    }
                    ar = Some(ArBlockReq::parse(body).map_err(|e| body_reject(block, e))?);
                }
                ConnectBlock::IocrBlock => {
                    iocrs.push(IocrBlockReq::parse(body).map_err(|e| body_reject(block, e))?)
                }
                ConnectBlock::ExpectedSubmodule => expected.push(
                    super::ExpectedSubmoduleBlockReq::parse(body)
                        .map_err(|e| body_reject(block, e))?,
                ),
                ConnectBlock::AlarmCr => {
                    if alarm_cr.is_some() {
                        log::warn!("Connect holds more than one AlarmCRBlockReq");
                        return Err(cmrpc(CmrpcReason::WrongBlockCount));
                    }
                    alarm_cr =
                        Some(AlarmCrBlockReq::parse(body).map_err(|e| body_reject(block, e))?);
                }
            }
        }
        // The ARBlockReq heads the request: without one, the block found in its place
        // (or nothing at all) has the wrong `BlockType`.
        let ar = ar.ok_or_else(|| {
            log::warn!("Connect holds no ARBlockReq");
            PnioStatus::connect_reject(ConnectBlock::ArBlock, block_field::BLOCK_TYPE)
        })?;
        let alarm_cr = alarm_cr.ok_or_else(|| {
            log::warn!("Connect holds no AlarmCRBlockReq");
            cmrpc(CmrpcReason::WrongBlockCount)
        })?;
        Ok(ConnectReq {
            ar,
            iocrs,
            expected,
            alarm_cr,
        })
    }
}

// ---------------------------------------------------------------------------------
// ArParams / IocrParams: the AR parameters extracted from a validated Connect request.
// ---------------------------------------------------------------------------------

/// `ARProperties` bit 30: `1` = Advanced Startup, `0` = Legacy Startup.
pub const AR_PROPERTIES_ADVANCED_STARTUP: u32 = 1 << 30;

/// The AR parameters extracted from a validated Connect request, ready to build the
/// device's layout, alarm channel and Connect response from.
#[derive(Debug, Clone, PartialEq)]
pub struct ArParams {
    /// The AR's identifying UUID (`ARBlockReq.ARUUID`).
    pub ar_uuid: Uuid,
    /// `ARBlockReq.ARProperties` bit 30: `true` = Advanced Startup, `false` = Legacy
    /// Startup. Decides whether [`build_connect_res`] appends an ARServerBlockRes.
    pub advanced_startup: bool,
    /// Session key, echoed on every subsequent control exchange for this AR.
    pub session_key: u16,
    /// The controller's MAC address (`ARBlockReq.CMInitiatorMacAdd`).
    pub initiator_mac: MacAddr,
    /// The controller's PNIO object UUID (`ARBlockReq.CMInitiatorObjectUUID`).
    pub initiator_object_uuid: Uuid,
    /// `ARBlockReq.ARProperties`-adjacent `CMInitiatorActivityTimeoutFactor`, in units
    /// of [`super::ar::ACTIVITY_TIMEOUT_UNIT`].
    pub activity_timeout_factor: u16,
    /// The negotiated Input CR (device-to-controller) parameters.
    pub input_cr: IocrParams,
    /// The negotiated Output CR (controller-to-device) parameters.
    pub output_cr: IocrParams,
    /// The controller's `LocalAlarmReference` (`AlarmCRBlockReq.LocalAlarmReference`),
    /// used as `AlarmDstEndpoint` on outgoing alarm frames.
    pub alarm_ref_remote: u16,
    /// The value this device answers with in `AlarmCRBlockRes.MaxAlarmDataLength`
    /// (from [`DeviceModel::max_alarm_data_length`]).
    pub max_alarm_data_length: u16,
    /// `AlarmCRBlockReq.MaxAlarmDataLength` as the CPU asked for it (256 on the
    /// bench) — `max_alarm_data_length` above is our own value (from the model),
    /// which is what we actually answer in `AlarmCRBlockRes`.
    pub max_alarm_data_length_remote: u16,
    /// `AlarmCRBlockReq.RTATimeoutFactor`: how long to wait for a transport ACK or
    /// content AlarmAck before resending, in units defined by the standard.
    pub rta_timeout_factor: u16,
    /// `AlarmCRBlockReq.RTARetries`: resends of an unacknowledged alarm before the
    /// channel gives up and aborts the AR.
    pub rta_retries: u16,
    /// Our own local alarm reference, always 0 — what `AlarmCRBlockRes` answers.
    pub alarm_ref_local: u16,
    /// `AlarmCRBlockReq.AlarmCRTagHeaderHigh`: the VLAN TCI negotiated for the High
    /// priority alarm channel.
    pub alarm_tag_high: u16,
    /// `AlarmCRBlockReq.AlarmCRTagHeaderLow`: the VLAN TCI negotiated for the Low
    /// priority alarm channel.
    pub alarm_tag_low: u16,
    /// The request's expected submodules, in request order; the first occurrence of a
    /// `(slot, subslot)` wins.
    pub expected: Vec<ExpectedIo>,
    /// The expected modules that differ from the model, as the ModuleDiffBlock of the
    /// Connect response reports them; empty when everything matches.
    pub module_diff: Vec<ModuleDiff>,
}

/// One expected submodule of the request: the lengths the controller laid the frame
/// out with, and whether it matches the device (exchanged) or differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedIo {
    /// Slot number.
    pub slot: u16,
    /// Subslot number.
    pub subslot: u16,
    /// Input data length the controller expects, in bytes (`0` if none).
    pub input_len: u16,
    /// Output data length the controller expects, in bytes (`0` if none).
    pub output_len: u16,
    /// `true` if the model's submodule matches the expectation (idents and lengths),
    /// `false` if it differs or is absent.
    pub exchanged: bool,
}

/// One Communication Relationship's negotiated parameters, extracted from its
/// `IOCRBlockReq` (and, for the Output CR, resolved of a device-selected FrameID).
#[derive(Debug, Clone, PartialEq)]
pub struct IocrParams {
    /// `IOCRReference`, identifying this CR within the AR.
    pub reference: u16,
    /// The CR's `FrameID`; this crate requires `0x8000..=0xBBFF` on input (or
    /// `0xFFFF`/[`FRAME_ID_DEVICE_SELECTS`] on the Output CR, resolved here to a real
    /// value).
    pub frame_id: u16,
    /// Total C-SDU length in bytes, as negotiated.
    pub data_length: u16,
    /// `SendClockFactor`: base send-clock multiplier (send clock = `send_clock_factor * 31.25 us`).
    pub send_clock_factor: u16,
    /// `ReductionRatio`: how many send-clock periods make up one cycle for this CR.
    pub reduction_ratio: u16,
    /// `WatchdogFactor`: the controller's consumer watchdog, in cycles. Parsed and stored only:
    /// this device's own consumer watchdog is derived from [`IocrParams::data_hold_factor`]
    /// (see `rt::layout`).
    pub watchdog_factor: u16,
    /// `DataHoldFactor`: cycles the consumer holds the last valid data before declaring the watchdog expired.
    pub data_hold_factor: u16,
    /// The CR's IO data objects (one per submodule carrying data in this direction).
    pub io_data: Vec<IocrObject>,
    /// The CR's IOCS-only objects.
    pub iocs: Vec<IocrObject>,
}

impl IocrParams {
    fn from_req(cr: &IocrBlockReq) -> IocrParams {
        let (io_data, iocs) = match cr.apis.first() {
            Some(api) => (api.io_data.clone(), api.iocs.clone()),
            None => (Vec::new(), Vec::new()),
        };
        IocrParams {
            reference: cr.reference,
            frame_id: cr.frame_id,
            data_length: cr.data_length,
            send_clock_factor: cr.send_clock_factor,
            reduction_ratio: cr.reduction_ratio,
            watchdog_factor: cr.watchdog_factor,
            data_hold_factor: cr.data_hold_factor,
            io_data,
            iocs,
        }
    }
}

/// Valid PROFINET RT frame ID range for IO cyclic data (IEC 61158-6-10 §4.10.3.1.2.1).
const FRAME_ID_RANGE: std::ops::RangeInclusive<u16> = 0x8000..=0xBBFF;

/// FrameID value `0xFFFF` in an Output CR's IOCRBlockReq: the IO controller leaves the
/// choice to the IO device, which picks one and returns it in the IOCRBlockRes.
pub const FRAME_ID_DEVICE_SELECTS: u16 = 0xFFFF;

/// Pick a FrameID for a device-selected Output CR: the first value in `0x8001..=0xBBFF`
/// that differs from the Input CR's FrameID.
fn select_output_frame_id(input_frame_id: u16) -> u16 {
    (0x8001..=0xBBFFu16)
        .find(|&id| id != input_frame_id)
        .unwrap_or(0x8001)
}

/// Validate one IOCR's structure and DataLength against the expected submodules:
/// exactly one API (else reject `(IocrBlock, NumberOfAPIs)`); every IODataObject must
/// fit `frame_offset + expected_len + 1` (payload plus its trailing IOPS byte), and
/// every IOCS object must fit `frame_offset + 1` (else reject `(IocrBlock,
/// DataLength)`). `expected_len` is the controller's expected `input_len` for the
/// Input CR or `output_len` for the Output CR (`is_output_cr`): the frame is laid out
/// with the controller's lengths, whether the submodule matches the model or not. An
/// IODataObject or IOCS object referring to a (slot, subslot) absent from `expected`
/// is also rejected with `(IocrBlock, DataLength)`.
fn check_iocr_data_length(
    cr: &IocrBlockReq,
    expected: &[ExpectedIo],
    is_output_cr: bool,
) -> Result<(), PnioStatus> {
    if cr.apis.len() != 1 {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::IocrBlock,
            iocr_field::NUMBER_OF_APIS,
        ));
    }
    let too_small = PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::DATA_LENGTH);
    let find = |obj: &IocrObject| {
        expected
            .iter()
            .find(|e| e.slot == obj.slot && e.subslot == obj.subslot)
            .ok_or(too_small)
    };
    let api = &cr.apis[0];
    for obj in &api.io_data {
        let e = find(obj)?;
        let expected_len = if is_output_cr {
            e.output_len
        } else {
            e.input_len
        };
        let end = obj.frame_offset as u32 + expected_len as u32 + 1;
        if end > cr.data_length as u32 {
            return Err(too_small);
        }
    }
    for obj in &api.iocs {
        find(obj)?;
        let end = obj.frame_offset as u32 + 1;
        if end > cr.data_length as u32 {
            return Err(too_small);
        }
    }
    Ok(())
}

/// Classify the request's expected submodules against `model`: the expected list (in
/// request order, the first occurrence of a `(slot, subslot)` wins and is classified
/// once) and the differing modules, one [`ModuleDiff`] per `(api, slot)`.
///
/// No such slot is [`ModuleState::NoModule`] with no submodule entries; a different
/// `ModuleIdentNumber` is [`ModuleState::Substitute`], every requested submodule then
/// [`SubmoduleState::Wrong`] if the subslot exists, else
/// [`SubmoduleState::NoSubmodule`]; with the module matching, a missing subslot is
/// `NoSubmodule` and a different `SubmoduleIdentNumber` or input or output length is
/// `Wrong` (in a [`ModuleState::Proper`] module). Real idents are the model's, `0` when
/// absent. Only a submodule matching in every respect is exchanged.
///
/// A malformed request naming the same `(api, slot)` twice with different
/// `ModuleIdentNumber`s gets one module entry whose state is that of the first entry
/// found to differ; each entry's submodules are classified against its own ident.
fn classify_expected(req: &ConnectReq, model: &DeviceModel) -> (Vec<ExpectedIo>, Vec<ModuleDiff>) {
    let mut expected: Vec<ExpectedIo> = Vec::new();
    let mut module_diff: Vec<ModuleDiff> = Vec::new();
    for block in &req.expected {
        for api in &block.apis {
            let slot_model = model.slots.iter().find(|s| s.slot == api.slot);
            let (state, real_module_ident) = match slot_model {
                None => (ModuleState::NoModule, 0),
                Some(s) if s.module_ident != api.module_ident => {
                    (ModuleState::Substitute, s.module_ident)
                }
                Some(s) => (ModuleState::Proper, s.module_ident),
            };
            let mut submodules = Vec::new();
            for sm in &api.submodules {
                if expected
                    .iter()
                    .any(|e| e.slot == api.slot && e.subslot == sm.subslot)
                {
                    continue;
                }
                let input_len = sm.input.map(|d| d.data_length).unwrap_or(0);
                let output_len = sm.output.map(|d| d.data_length).unwrap_or(0);
                let real = model.find(api.slot, sm.subslot);
                let differs = match (state, real) {
                    (ModuleState::NoModule, _) => None,
                    (_, None) => Some((SubmoduleState::NoSubmodule, 0)),
                    (ModuleState::Substitute, Some(m)) => {
                        Some((SubmoduleState::Wrong, m.submodule_ident))
                    }
                    (ModuleState::Proper, Some(m))
                        if m.submodule_ident != sm.submodule_ident
                            || m.input_len != input_len
                            || m.output_len != output_len =>
                    {
                        Some((SubmoduleState::Wrong, m.submodule_ident))
                    }
                    (ModuleState::Proper, Some(_)) => None,
                };
                if let Some((sub_state, real_submodule_ident)) = differs {
                    submodules.push(SubmoduleDiff {
                        subslot: sm.subslot,
                        state: sub_state,
                        real_submodule_ident,
                    });
                }
                expected.push(ExpectedIo {
                    slot: api.slot,
                    subslot: sm.subslot,
                    input_len,
                    output_len,
                    exchanged: state == ModuleState::Proper && differs.is_none(),
                });
            }
            if state == ModuleState::Proper && submodules.is_empty() {
                continue;
            }
            match module_diff
                .iter_mut()
                .find(|d| d.api == api.api && d.slot == api.slot)
            {
                Some(d) => d.submodules.extend(submodules),
                None => {
                    module_diff.push(ModuleDiff {
                        api: api.api,
                        slot: api.slot,
                        state,
                        real_module_ident,
                        submodules,
                    });
                }
            }
        }
    }
    (expected, module_diff)
}

/// Validate a Connect request against `model`, extracting the AR parameters on
/// success. Only structural faults are refused: a rejection names the offending block
/// and field (see [`PnioStatus::connect_reject`]) or, for a missing or surplus IOCR,
/// the CMRPC reason (see [`PnioStatus::connect_reject_cmrpc`]). Expected modules that
/// differ from the model are accepted and classified into [`ArParams::module_diff`],
/// their submodules marked not exchanged in [`ArParams::expected`].
pub fn validate(req: &ConnectReq, model: &DeviceModel) -> Result<ArParams, PnioStatus> {
    if req.ar.ar_type != 1 {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::ArBlock,
            ar_field::AR_TYPE,
        ));
    }
    if req.ar.ar_uuid == Uuid::NIL {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::ArBlock,
            ar_field::AR_UUID,
        ));
    }

    // Only Input (1) and Output (2) CRs are supported: any other type is reported
    // against that CR's IOCRType, before the count checks that would misname it.
    if req.iocrs.iter().any(|c| !matches!(c.iocr_type, 1 | 2)) {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::IocrBlock,
            iocr_field::IOCR_TYPE,
        ));
    }
    // Exactly one Input and one Output CR: none of a kind is `IOCRMissing`, more than
    // one of a kind exceeds what this device (like a legacy AR) provides.
    let input = req.iocrs.iter().find(|c| c.iocr_type == 1);
    let output = req.iocrs.iter().find(|c| c.iocr_type == 2);
    let (input, output) = match (input, output) {
        (Some(i), Some(o)) => (i, o),
        _ => return Err(PnioStatus::connect_reject_cmrpc(CmrpcReason::IocrMissing)),
    };
    if req.iocrs.len() != 2 {
        return Err(PnioStatus::connect_reject_cmrpc(
            CmrpcReason::OutOfProviderConsumerOrAlarmResources,
        ));
    }
    if !FRAME_ID_RANGE.contains(&input.frame_id) {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::IocrBlock,
            iocr_field::FRAME_ID,
        ));
    }
    if !FRAME_ID_RANGE.contains(&output.frame_id) && output.frame_id != FRAME_ID_DEVICE_SELECTS {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::IocrBlock,
            iocr_field::FRAME_ID,
        ));
    }
    // A difference against the model is not refused: it is classified (see
    // `classify_expected`), the differing submodules are not exchanged, and the frame
    // stays laid out with the controller's lengths, which the IOCRs are checked against.
    let (expected, module_diff) = classify_expected(req, model);
    check_iocr_data_length(input, &expected, false)?;
    check_iocr_data_length(output, &expected, true)?;

    if req.alarm_cr.alarm_cr_type != 1 {
        return Err(PnioStatus::connect_reject(
            ConnectBlock::AlarmCr,
            alarm_cr_field::ALARM_CR_TYPE,
        ));
    }

    let mut output_cr = IocrParams::from_req(output);
    if output.frame_id == FRAME_ID_DEVICE_SELECTS {
        output_cr.frame_id = select_output_frame_id(input.frame_id);
        log::info!(
            "Output CR requested a device-selected FrameID; selected {:#06x}",
            output_cr.frame_id
        );
    }

    // Logged only once the Connect is accepted: a refused one reports no difference.
    for d in &module_diff {
        let expected_module_ident = req
            .expected
            .iter()
            .flat_map(|b| &b.apis)
            .find(|a| a.api == d.api && a.slot == d.slot)
            .map_or(0, |a| a.module_ident);
        log::warn!(
            "Connect: slot {} (API {:#x}) differs: {:?}, expected module {:#x}, real {:#x}",
            d.slot,
            d.api,
            d.state,
            expected_module_ident,
            d.real_module_ident
        );
    }

    Ok(ArParams {
        ar_uuid: req.ar.ar_uuid,
        advanced_startup: req.ar.ar_properties & AR_PROPERTIES_ADVANCED_STARTUP != 0,
        session_key: req.ar.session_key,
        initiator_mac: req.ar.initiator_mac,
        initiator_object_uuid: req.ar.initiator_object_uuid,
        activity_timeout_factor: req.ar.activity_timeout_factor,
        input_cr: IocrParams::from_req(input),
        output_cr,
        alarm_ref_remote: req.alarm_cr.local_alarm_reference,
        max_alarm_data_length: model.max_alarm_data_length,
        max_alarm_data_length_remote: req.alarm_cr.max_alarm_data_length,
        rta_timeout_factor: req.alarm_cr.rta_timeout_factor,
        rta_retries: req.alarm_cr.rta_retries,
        alarm_ref_local: 0,
        alarm_tag_high: req.alarm_cr.tag_header_high,
        alarm_tag_low: req.alarm_cr.tag_header_low,
        expected,
        module_diff,
    })
}

// ---------------------------------------------------------------------------------
// build_connect_res: the Connect response's PNIO blocks (no RPC header/NDR).
// ---------------------------------------------------------------------------------

/// Build the Connect response's PNIO blocks: ARBlockRes, IOCRBlockRes x2 (input then
/// output — that order is assumed, not read back from the request: every PROFINET
/// engineering tool sends it that way, but nothing here re-derives it from
/// `ArParams`), AlarmCRBlockRes, a ModuleDiffBlock when some expected module differs
/// ([`ArParams::module_diff`] not empty), and ARServerBlockRes for Advanced Startup
/// only.
pub fn build_connect_res(params: &ArParams, model: &DeviceModel) -> Vec<u8> {
    let mut out = Vec::new();
    write_ar_block_res(&mut out, params, model);
    write_iocr_block_res(&mut out, 1, &params.input_cr);
    write_iocr_block_res(&mut out, 2, &params.output_cr);
    write_alarm_cr_block_res(&mut out, model.max_alarm_data_length);
    write_module_diff_block(&mut out, &params.module_diff);
    if params.advanced_startup {
        write_ar_server_block_res(&mut out, &model.station_name);
    }
    out
}

fn write_ar_block_res(out: &mut Vec<u8>, params: &ArParams, model: &DeviceModel) {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(&1u16.to_be_bytes()); // ar_type
    params.ar_uuid.write(&mut body, Drep::BIG);
    body.extend_from_slice(&params.session_key.to_be_bytes());
    body.extend_from_slice(&model.mac.0);
    body.extend_from_slice(&0x8892u16.to_be_bytes());
    BlockHeader::write(out, ty::AR_BLOCK_RES, body.len() as u16);
    out.extend_from_slice(&body);
}

fn write_iocr_block_res(out: &mut Vec<u8>, iocr_type: u16, cr: &IocrParams) {
    let mut body = Vec::with_capacity(6);
    body.extend_from_slice(&iocr_type.to_be_bytes());
    body.extend_from_slice(&cr.reference.to_be_bytes());
    body.extend_from_slice(&cr.frame_id.to_be_bytes());
    BlockHeader::write(out, ty::IOCR_BLOCK_RES, body.len() as u16);
    out.extend_from_slice(&body);
}

fn write_alarm_cr_block_res(out: &mut Vec<u8>, max_alarm_data_length: u16) {
    let mut body = Vec::with_capacity(6);
    body.extend_from_slice(&1u16.to_be_bytes()); // alarm_cr_type
    body.extend_from_slice(&0u16.to_be_bytes()); // local_alarm_reference
    body.extend_from_slice(&max_alarm_data_length.to_be_bytes());
    BlockHeader::write(out, ty::ALARM_CR_BLOCK_RES, body.len() as u16);
    out.extend_from_slice(&body);
}

fn write_ar_server_block_res(out: &mut Vec<u8>, station_name: &str) {
    let name = station_name.as_bytes();
    let mut body = Vec::with_capacity(2 + name.len());
    body.extend_from_slice(&(name.len() as u16).to_be_bytes());
    body.extend_from_slice(name);
    // Pad so `BlockHeader::LEN + body.len()` (the whole block) is a multiple of 4.
    let total = BlockHeader::LEN + body.len();
    let pad = (4 - total % 4) % 4;
    body.extend(std::iter::repeat(0u8).take(pad));
    BlockHeader::write(out, ty::AR_SERVER_BLOCK_RES, body.len() as u16);
    out.extend_from_slice(&body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cm::model::DeviceModel;
    use crate::eth::MacAddr;
    use crate::testutil::golden;

    const REQ_BLOCKS: usize = 142;
    const RES_BLOCKS: usize = 142;
    const DEVICE_MAC: MacAddr = MacAddr([0x8c, 0xf3, 0x19, 0xcd, 0x19, 0xf8]);

    fn req() -> ConnectReq {
        ConnectReq::parse(&golden("connect_req")[REQ_BLOCKS..]).unwrap()
    }

    #[test]
    fn parse_groups_blocks() {
        let r = req();
        assert_eq!(r.iocrs.len(), 2);
        assert_eq!(r.expected.len(), 5);
        assert_eq!(r.alarm_cr.max_alarm_data_length, 256);
    }

    /// The Connect of the redundant pair (2026-12-05 bench run), accepted then: it must
    /// still parse and validate against the sample model.
    #[test]
    fn the_redundant_pair_connect_golden_is_accepted() {
        let frame = golden("connect_req_rh");
        assert_eq!(frame.len(), 681);
        let req = ConnectReq::parse(&frame[142..]).unwrap();
        // The bench device of that run: 16 REAL and 32 BOOL in, the same out.
        use crate::config::{DeviceConfig, Slot};
        use crate::data::FieldType::{Bool, Real};
        let model = DeviceConfig::builder("pnio-rh")
            .identity(0xFFFF, 0x0001)
            .min_device_interval(32)
            .input(Slot(1), &[Real; 16])
            .input(Slot(2), &[Bool; 32])
            .output(Slot(3), &[Real; 16])
            .output(Slot(4), &[Bool; 32])
            .build()
            .unwrap()
            .model(DEVICE_MAC);
        let p = validate(&req, &model).unwrap();
        assert_eq!(req.ar.ar_type, 1);
        assert_eq!((p.input_cr.frame_id, p.output_cr.data_length), (0x8000, 75));
    }

    #[test]
    fn validate_against_pnet_model() {
        let p = validate(&req(), &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap();
        assert_eq!(p.session_key, 2);
        assert_eq!(
            (p.input_cr.frame_id, p.output_cr.frame_id),
            (0x8000, 0x8001)
        );
        assert_eq!(p.input_cr.reduction_ratio, 32);
        assert_eq!(p.activity_timeout_factor, 200);
        assert_eq!(p.max_alarm_data_length, 200);
    }

    #[test]
    fn connect_response_is_byte_exact() {
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let p = validate(&req(), &model).unwrap();
        let out = build_connect_res(&p, &model);
        assert_eq!(out, &golden("connect_res")[RES_BLOCKS..]);
        assert_eq!(out.len(), 90);
    }

    #[test]
    fn legacy_startup_omits_ar_server_block_res() {
        let mut r = req();
        r.ar.ar_properties = 0x0000_0011;
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let p = validate(&r, &model).unwrap();
        assert!(!p.advanced_startup);
        let out = build_connect_res(&p, &model);
        let types: Vec<u16> = BlockHeader::read_all(&out)
            .unwrap()
            .into_iter()
            .map(|(h, _)| h.block_type)
            .collect();
        assert_eq!(
            types,
            vec![
                ty::AR_BLOCK_RES,
                ty::IOCR_BLOCK_RES,
                ty::IOCR_BLOCK_RES,
                ty::ALARM_CR_BLOCK_RES
            ]
        );
        assert_eq!(out.len(), 70);
    }

    #[test]
    fn advanced_startup_flag_matches_bit_30_only() {
        let mut r = req();
        r.ar.ar_properties = 0x4000_0011;
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        assert!(validate(&r, &model).unwrap().advanced_startup);
        let mut r = req();
        r.ar.ar_properties = 0x0000_0011;
        assert!(!validate(&r, &model).unwrap().advanced_startup);
        let mut r = req();
        r.ar.ar_properties = AR_PROPERTIES_ADVANCED_STARTUP;
        assert!(validate(&r, &model).unwrap().advanced_startup);
    }

    fn diff_of(mutate: impl FnOnce(&mut DeviceModel)) -> ArParams {
        let mut model = DeviceModel::pnet_sample(DEVICE_MAC);
        mutate(&mut model);
        validate(&req(), &model).unwrap()
    }
    fn sub(state: SubmoduleState, ident: u32) -> Vec<SubmoduleDiff> {
        vec![SubmoduleDiff {
            subslot: 1,
            state,
            real_submodule_ident: ident,
        }]
    }
    fn module(state: ModuleState, ident: u32, submodules: Vec<SubmoduleDiff>) -> Vec<ModuleDiff> {
        vec![ModuleDiff {
            api: 0,
            slot: 4,
            state,
            real_module_ident: ident,
            submodules,
        }]
    }

    #[test]
    fn a_matching_request_has_no_diff_and_every_submodule_exchanged() {
        let p = diff_of(|_| {});
        assert!(p.module_diff.is_empty());
        assert_eq!(p.expected.len(), 7);
        assert!(p.expected.iter().all(|e| e.exchanged));
        let echo = p.expected.iter().find(|e| e.slot == 4).unwrap();
        assert_eq!((echo.subslot, echo.input_len, echo.output_len), (1, 8, 8));
    }

    #[test]
    fn each_difference_is_classified_per_the_design_table() {
        use ModuleState::*;
        use SubmoduleState::*;
        assert_eq!(
            diff_of(|m| {
                m.slots.pop();
            })
            .module_diff,
            module(NoModule, 0, vec![])
        );
        assert_eq!(
            diff_of(|m| m.slots[4].module_ident = 0x41).module_diff,
            module(Substitute, 0x41, sub(Wrong, 0x140))
        );
        assert_eq!(
            diff_of(|m| {
                m.slots[4].module_ident = 0x41;
                m.slots[4].submodules.clear();
            })
            .module_diff,
            module(Substitute, 0x41, sub(NoSubmodule, 0))
        );
        assert_eq!(
            diff_of(|m| m.slots[4].submodules.clear()).module_diff,
            module(Proper, 0x40, sub(NoSubmodule, 0))
        );
        assert_eq!(
            diff_of(|m| m.slots[4].submodules[0].submodule_ident = 0x141).module_diff,
            module(Proper, 0x40, sub(Wrong, 0x141))
        );
        assert_eq!(
            diff_of(|m| m.slots[4].submodules[0].input_len = 4).module_diff,
            module(Proper, 0x40, sub(Wrong, 0x140))
        );
        assert_eq!(
            diff_of(|m| m.slots[4].submodules[0].output_len = 4).module_diff,
            module(Proper, 0x40, sub(Wrong, 0x140))
        );
    }

    #[test]
    fn a_differing_submodule_keeps_the_controllers_lengths_and_is_not_exchanged() {
        let p = diff_of(|m| m.slots[4].submodules[0].input_len = 4);
        let e = p.expected.iter().find(|e| e.slot == 4).unwrap();
        assert_eq!((e.input_len, e.output_len, e.exchanged), (8, 8, false));
        assert_eq!(p.expected.iter().filter(|e| !e.exchanged).count(), 1);
    }

    #[test]
    fn a_slot_expected_twice_gives_one_module_entry() {
        // A (slot, subslot) expected twice is classified once, in one module entry.
        let mut r = req();
        let dup = r
            .expected
            .iter()
            .find(|b| b.apis[0].slot == 4)
            .unwrap()
            .clone();
        r.expected.push(dup);
        let mut model = DeviceModel::pnet_sample(DEVICE_MAC);
        model.slots[4].submodules[0].submodule_ident = 0x141;
        let p = validate(&r, &model).unwrap();
        assert_eq!(p.module_diff.len(), 1);
        assert_eq!(p.module_diff[0].submodules.len(), 1);
        assert_eq!(p.expected.iter().filter(|e| e.slot == 4).count(), 1);
    }

    #[test]
    fn a_non_zero_api_is_echoed() {
        // The module entry carries the request's API, not a hard-coded 0.
        let mut r = req();
        r.expected
            .iter_mut()
            .find(|b| b.apis[0].slot == 4)
            .unwrap()
            .apis[0]
            .api = 0x100;
        let mut model = DeviceModel::pnet_sample(DEVICE_MAC);
        model.slots.pop();
        assert_eq!(validate(&r, &model).unwrap().module_diff[0].api, 0x100);
    }

    #[test]
    fn an_iocr_object_outside_the_expected_list_is_refused() {
        let too_small =
            PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::DATA_LENGTH);
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let mut r = req();
        r.expected.retain(|b| b.apis[0].slot != 4); // IOCRs still point at slot 4
        assert_eq!(validate(&r, &model).unwrap_err(), too_small);
        let mut r = req();
        r.iocrs[0].apis[0].iocs[0].slot = 9; // IOCS object, unknown slot
        assert_eq!(validate(&r, &model).unwrap_err(), too_small);
    }

    #[test]
    fn the_connect_response_carries_the_block_before_the_ar_server_block() {
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let nominal = build_connect_res(&validate(&req(), &model).unwrap(), &model);
        let mut differing = model.clone();
        differing.slots[4].submodules[0].submodule_ident = 0x141;
        let params = validate(&req(), &differing).unwrap();
        let res = build_connect_res(&params, &differing);
        let mut block = Vec::new();
        write_module_diff_block(&mut block, &params.module_diff);
        let cut = nominal.len() - 20; // ARServerBlockRes of "rt-labs-dev": 20 bytes
        assert_eq!(block.len(), 32);
        assert_eq!(res.len(), nominal.len() + 32);
        assert_eq!(&res[..cut], &nominal[..cut]);
        assert_eq!(&res[cut..cut + 32], &block[..]);
        assert_eq!(&res[cut + 32..], &nominal[cut..]);
    }

    #[test]
    fn an_iocr_type_other_than_input_or_output_names_the_iocr_type() {
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let expected = PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::IOCR_TYPE);
        assert_eq!(expected.to_u32(), 0xdb81_0204);
        // In place of the Output CR: not "IOCR missing".
        let mut r = req();
        r.iocrs
            .iter_mut()
            .find(|c| c.iocr_type == 2)
            .unwrap()
            .iocr_type = 3;
        assert_eq!(validate(&r, &model).unwrap_err(), expected);
        // As a third CR: not "out of resources".
        let mut r = req();
        let mut extra = r.iocrs[0].clone();
        extra.iocr_type = 4;
        r.iocrs.push(extra);
        assert_eq!(validate(&r, &model).unwrap_err(), expected);
    }

    #[test]
    fn output_cr_frame_id_0xffff_is_replaced_by_a_device_selected_id() {
        let mut r = req();
        let output = r
            .iocrs
            .iter_mut()
            .find(|c| c.iocr_type == 2)
            .expect("golden request has an Output CR");
        output.frame_id = FRAME_ID_DEVICE_SELECTS;
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let params = validate(&r, &model).unwrap();
        assert_eq!(params.output_cr.frame_id, 0x8001);
        assert_eq!(params.input_cr.frame_id, 0x8000);
        let out = build_connect_res(&params, &model);
        assert_eq!(out, &golden("connect_res")[RES_BLOCKS..]);
    }

    #[test]
    fn input_cr_frame_id_0xffff_is_still_rejected() {
        let mut r = req();
        let input = r
            .iocrs
            .iter_mut()
            .find(|c| c.iocr_type == 1)
            .expect("golden request has an Input CR");
        input.frame_id = FRAME_ID_DEVICE_SELECTS;
        assert_eq!(
            validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err(),
            PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::FRAME_ID)
        );
    }

    #[test]
    fn device_selected_id_avoids_the_input_cr_id() {
        let mut r = req();
        for cr in r.iocrs.iter_mut() {
            match cr.iocr_type {
                1 => cr.frame_id = 0x8001,
                2 => cr.frame_id = FRAME_ID_DEVICE_SELECTS,
                _ => unreachable!(),
            }
        }
        let params = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap();
        assert_eq!(params.input_cr.frame_id, 0x8001);
        assert_eq!(params.output_cr.frame_id, 0x8002);
    }

    #[test]
    fn bad_frame_id_and_ar_type_are_rejected() {
        let mut r = req();
        r.iocrs[0].frame_id = 0xc000;
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::FRAME_ID)
        );
        assert_eq!(err.to_u32(), 0xdb81_0209);
        let mut r = req();
        r.ar.ar_type = 6;
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::ArBlock, ar_field::AR_TYPE)
        );
        assert_eq!(err.to_u32(), 0xdb81_0104);
    }

    #[test]
    fn nil_ar_uuid_is_rejected() {
        let mut r = req();
        r.ar.ar_uuid = Uuid::NIL;
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::ArBlock, ar_field::AR_UUID)
        );
        assert_eq!(err.to_u32(), 0xdb81_0105);
    }

    #[test]
    fn wrong_alarm_cr_type_is_rejected() {
        let mut r = req();
        r.alarm_cr.alarm_cr_type = 2;
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::AlarmCr, alarm_cr_field::ALARM_CR_TYPE)
        );
        assert_eq!(err.to_u32(), 0xdb81_0404);
    }

    #[test]
    fn data_length_too_small_is_rejected() {
        let mut r = req();
        r.iocrs[0].data_length = 10;
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::DATA_LENGTH)
        );
        assert_eq!(err.to_u32(), 0xdb81_0208);
    }

    #[test]
    fn iocr_without_api_is_rejected() {
        let mut r = req();
        r.iocrs[0].apis.clear();
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::NUMBER_OF_APIS)
        );
        assert_eq!(err.to_u32(), 0xdb81_0213);
    }

    #[test]
    fn iocr_with_two_apis_is_rejected() {
        let mut r = req();
        let api = r.iocrs[0].apis[0].clone();
        r.iocrs[0].apis.push(api);
        assert_eq!(
            validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err(),
            PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::NUMBER_OF_APIS)
        );
    }

    #[test]
    fn missing_input_or_output_cr_is_iocr_missing() {
        let model = DeviceModel::pnet_sample(DEVICE_MAC);
        let mut r = req();
        r.iocrs.retain(|c| c.iocr_type == 1);
        let err = validate(&r, &model).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject_cmrpc(CmrpcReason::IocrMissing)
        );
        assert_eq!(err.to_u32(), 0xdb81_4002);
        // Two Input CRs and no Output CR is still "missing", not "too many".
        let mut r = req();
        let input = r.iocrs.iter().find(|c| c.iocr_type == 1).unwrap().clone();
        r.iocrs = vec![input.clone(), input];
        assert_eq!(
            validate(&r, &model).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::IocrMissing)
        );
    }

    #[test]
    fn a_third_cr_exceeds_the_devices_cr_resources() {
        let mut r = req();
        let extra = r.iocrs[0].clone();
        r.iocrs.push(extra);
        let err = validate(&r, &DeviceModel::pnet_sample(DEVICE_MAC)).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject_cmrpc(CmrpcReason::OutOfProviderConsumerOrAlarmResources)
        );
        assert_eq!(err.to_u32(), 0xdb81_4007);
    }

    // AlarmCRBlockReq = 6 + 20 bytes, the last block of the golden request.
    const ALARM_CR_BLOCK_LEN: usize = 26;

    fn blocks() -> Vec<u8> {
        golden("connect_req")[REQ_BLOCKS..].to_vec()
    }

    /// On-wire length of the golden request's first block, the ARBlockReq (its body
    /// length varies with the station name).
    fn ar_block_len(b: &[u8]) -> usize {
        let (header, body) = BlockHeader::parse(b).unwrap();
        assert_eq!(header.block_type, ty::AR_BLOCK_REQ);
        BlockHeader::LEN + body.len()
    }

    #[test]
    fn missing_alarm_cr_block_is_a_wrong_block_count() {
        let b = blocks();
        let without_alarm = &b[..b.len() - ALARM_CR_BLOCK_LEN];
        assert_eq!(
            ConnectReq::parse(without_alarm).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::WrongBlockCount)
        );
    }

    #[test]
    fn duplicated_alarm_cr_or_ar_block_is_a_wrong_block_count_and_no_ar_block_a_block_type() {
        let b = blocks();
        let mut twice_alarm = b.clone();
        twice_alarm.extend_from_slice(&b[b.len() - ALARM_CR_BLOCK_LEN..]);
        assert_eq!(
            ConnectReq::parse(&twice_alarm).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::WrongBlockCount)
        );
        let ar_len = ar_block_len(&b);
        let mut twice_ar = b[..ar_len].to_vec();
        twice_ar.extend_from_slice(&b);
        assert_eq!(
            ConnectReq::parse(&twice_ar).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::WrongBlockCount)
        );
        // No ARBlockReq: the block heading the request is not the one expected there.
        let without_ar = &b[ar_len..];
        let err = ConnectReq::parse(without_ar).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::ArBlock, block_field::BLOCK_TYPE)
        );
        assert_eq!(err.to_u32(), 0xdb81_0100);
        assert_eq!(ConnectReq::parse(&[]).unwrap_err(), err);
    }

    #[test]
    fn unknown_block_type_is_rejected_as_unknown_blocks() {
        let mut b = blocks();
        // Retype the AlarmCRBlockReq (last block) to a type this crate does not know.
        let at = b.len() - ALARM_CR_BLOCK_LEN;
        b[at..at + 2].copy_from_slice(&0x0109u16.to_be_bytes());
        assert_eq!(
            ConnectReq::parse(&b).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::UnknownBlocks)
        );
    }

    #[test]
    fn truncated_args_are_args_length_invalid() {
        let b = blocks();
        // Cut inside the last block's body: its header promises more than remains.
        assert_eq!(
            ConnectReq::parse(&b[..b.len() - 4]).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::ArgsLengthInvalid)
        );
        // Cut inside a block header.
        assert_eq!(
            ConnectReq::parse(&b[..b.len() - ALARM_CR_BLOCK_LEN + 3]).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::ArgsLengthInvalid)
        );
    }

    #[test]
    fn bad_block_version_names_the_block_and_version_field() {
        let b = blocks();
        let at = b.len() - ALARM_CR_BLOCK_LEN;
        let mut high = b.clone();
        high[at + 4] = 2;
        assert_eq!(
            ConnectReq::parse(&high).unwrap_err(),
            PnioStatus::connect_reject(ConnectBlock::AlarmCr, block_field::BLOCK_VERSION_HIGH)
        );
        let mut low = b.clone();
        low[at + 5] = 1;
        assert_eq!(
            ConnectReq::parse(&low).unwrap_err(),
            PnioStatus::connect_reject(ConnectBlock::AlarmCr, block_field::BLOCK_VERSION_LOW)
        );
        // Same on a block this crate does not know: the type decides first.
        let mut unknown = low;
        unknown[at..at + 2].copy_from_slice(&0x0109u16.to_be_bytes());
        assert_eq!(
            ConnectReq::parse(&unknown).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::UnknownBlocks)
        );
    }

    #[test]
    fn unparsable_block_body_names_the_field_or_the_blocks_length() {
        // Shorten the AlarmCRBlockReq to 10 body bytes (BlockLength 12): the header
        // is consistent with the args, but the body lacks the block's fields.
        let b = blocks();
        let at = b.len() - ALARM_CR_BLOCK_LEN;
        let mut short = b[..at + 6 + 10].to_vec();
        short[at + 2..at + 4].copy_from_slice(&12u16.to_be_bytes());
        assert_eq!(
            ConnectReq::parse(&short).unwrap_err(),
            PnioStatus::connect_reject(ConnectBlock::AlarmCr, block_field::BLOCK_LENGTH)
        );
        // An ExpectedSubmoduleBlockReq whose DataDescription tag is wrong.
        let mut bad_tag = b.clone();
        let (exp_at, exp_body) = BlockHeader::read_all(&b)
            .unwrap()
            .into_iter()
            .scan(0usize, |pos, (h, body)| {
                let at = *pos;
                *pos += BlockHeader::LEN + body.len();
                Some((at, h, body))
            })
            .find(|(_, h, _)| h.block_type == ty::EXPECTED_SUBMODULE_BLOCK_REQ)
            .map(|(at, _, body)| (at, body.to_vec()))
            .unwrap();
        // Body: NumberOfAPIs(2) API(4) Slot(2) ModuleIdent(4) ModuleProperties(2)
        // NumberOfSubmodules(2) Subslot(2) SubmoduleIdent(4) SubmoduleProperties(2),
        // then the DataDescription tag at body offset 24.
        assert_eq!(exp_body[24..26], [0, 1], "first DataDescription is Input");
        bad_tag[exp_at + BlockHeader::LEN + 25] = 9;
        let err = ConnectReq::parse(&bad_tag).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(
                ConnectBlock::ExpectedSubmodule,
                expected_submodule_field::DATA_DESCRIPTION
            )
        );
        assert_eq!(err.to_u32(), 0xdb81_030d);
        // An ARBlockReq whose station name is not UTF-8: the name is the block's last
        // field, so its last byte is the block's.
        let mut bad_name = b.clone();
        bad_name[ar_block_len(&b) - 1] = 0xff;
        let err = ConnectReq::parse(&bad_name).unwrap_err();
        assert_eq!(
            err,
            PnioStatus::connect_reject(ConnectBlock::ArBlock, ar_field::STATION_NAME)
        );
        assert_eq!(err.to_u32(), 0xdb81_010d);
    }

    #[test]
    fn a_block_length_below_two_names_the_blocks_length_field() {
        let b = blocks();
        let at = b.len() - ALARM_CR_BLOCK_LEN;
        let mut bad = b.clone();
        bad[at + 2..at + 4].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(
            ConnectReq::parse(&bad).unwrap_err(),
            PnioStatus::connect_reject(ConnectBlock::AlarmCr, block_field::BLOCK_LENGTH)
        );
        // On a block this crate does not know, the type decides first.
        bad[at..at + 2].copy_from_slice(&0x0109u16.to_be_bytes());
        assert_eq!(
            ConnectReq::parse(&bad).unwrap_err(),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::UnknownBlocks)
        );
    }
}
