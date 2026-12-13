//! Minimal host side for the driver tests (SIMULATOR - NOT A SAFETY DEVICE).
//!
//! A test fixture, not an F-host implementation: it follows the monitoring
//! number macros of Table 6 (F_CRC_Seed = 0) and the toggle handling of
//! Table 11 only as far as the tests need.

use super::driver::{control, crc2, status, TRAILER_LEN};
use super::params::FParams;

/// Value of `INITIALxH` (Table 6).
const MNR_INITIAL: u32 = 0xFF_FFF0;
const MNR_MAX: u32 = 0xFF_FFFF;

pub(crate) struct TestHost {
    crc_fp: u16,
    out_len: usize,
    mnr: u32,
    r_cons_nr: bool,
    toggle_h: bool,
}

impl TestHost {
    /// Host after `INITIALxH`, first PDU with `Toggle_h` = 1 (Table 11 T1).
    pub(crate) fn new(params: FParams, out_len: usize) -> TestHost {
        TestHost {
            crc_fp: params.par_crc,
            out_len,
            mnr: MNR_INITIAL,
            r_cons_nr: false,
            toggle_h: true,
        }
    }

    /// `RESETxH` (Table 6): sets `R_cons_nr`, monitoring number 0.
    pub(crate) fn reset(&mut self) {
        self.r_cons_nr = true;
        self.mnr = 0;
    }

    /// Host restart after a detected fault (Table 11, T14): `Toggle_h`
    /// flipped and `RESETxH`, without accepting the pending acknowledgment.
    pub(crate) fn restart_after_fault(&mut self) {
        self.toggle_h = !self.toggle_h;
        self.reset();
    }

    /// `Toggle_h` of the next PDU: an acknowledgment answers it when its
    /// `Toggle_d` has the same value.
    pub(crate) fn toggle_h(&self) -> bool {
        self.toggle_h
    }

    /// Test-only: the next PDU is signed with `mnr`.
    pub(crate) fn preset_mnr(&mut self, mnr: u32) {
        self.mnr = mnr;
    }

    /// Next host PDU (outputs all zero), signed with the current monitoring
    /// number. `control_extra` is ORed into the control octet. Loop-back
    /// check bit set, as a host does with F_CRC_Seed = 0 (7.1.3).
    pub(crate) fn pdu(&mut self, control_extra: u8) -> Vec<u8> {
        let mut ctrl = control::LOOPCHECK | control_extra;
        if self.toggle_h {
            ctrl |= control::TOGGLE_H;
        }
        if self.r_cons_nr {
            ctrl |= control::R_CONS_NR;
        }
        let mut pdu = vec![0u8; self.out_len + TRAILER_LEN];
        pdu[self.out_len] = ctrl;
        let crc = crc2(self.crc_fp, self.mnr, ctrl, &pdu[..self.out_len]);
        pdu[self.out_len + 1..].copy_from_slice(&crc.to_be_bytes()[1..]);
        pdu
    }

    /// Checks the device CRC2 against the current monitoring number. When
    /// `Toggle_d` matches `Toggle_h`, runs `RUNxH` and flips `Toggle_h`.
    pub(crate) fn accept(&mut self, device_pdu: &[u8], in_len: usize) -> Result<u8, ()> {
        if device_pdu.len() != in_len + TRAILER_LEN {
            return Err(());
        }
        let st = device_pdu[in_len];
        let got = u32::from_be_bytes([
            0,
            device_pdu[in_len + 1],
            device_pdu[in_len + 2],
            device_pdu[in_len + 3],
        ]);
        if got != crc2(self.crc_fp, self.mnr, st, &device_pdu[..in_len]) {
            return Err(());
        }
        if (st & status::TOGGLE_D != 0) == self.toggle_h {
            // RUNxH (Table 6).
            self.r_cons_nr = false;
            self.mnr = if self.mnr == MNR_MAX { 1 } else { self.mnr + 1 };
            self.toggle_h = !self.toggle_h;
        }
        Ok(st)
    }
}
