//! F-device driver of the simulated F-device (SIMULATOR - NOT A SAFETY DEVICE).
//!
//! State machine of 7.2.3 (Figure 27, Table 12, Table 13) for the chosen
//! subset: F_CRC_Seed = 0 (7.1.5, 7.1.7), 3-octet CRC2, F_Passivation = 0.
//! Not built: the secondary watchdog (`Use_TO2`, T36), `INI_SPDU` (only
//! used with F_CRC_Seed = 1), iParameters (`iPar_OK` stays 0).
//!
//! Safety PDU layout (7.1.1): F-I/O data, then the status octet (device)
//! or control octet (host), then CRC2, most significant octet first.

use std::time::Duration;

use super::crc::crc24;
use super::params::{FParams, ParamError};

/// Status octet bits, device to host (7.1.3, Figure 17). Bit 7 is 0.
pub mod status {
    /// Bit 0, `iPar_OK`.
    pub const IPAR_OK: u8 = 0x01;
    /// Bit 1, `Device_Fault` (F_Passivation = 0).
    pub const DEVICE_FAULT: u8 = 0x02;
    /// Bit 2, `CE_CRC`.
    pub const CE_CRC: u8 = 0x04;
    /// Bit 3, `WD_timeout`.
    pub const WD_TIMEOUT: u8 = 0x08;
    /// Bit 4, `FV_activated`.
    pub const FV_ACTIVATED: u8 = 0x10;
    /// Bit 5, `Toggle_d`.
    pub const TOGGLE_D: u8 = 0x20;
    /// Bit 6, `cons_nr_R`.
    pub const CONS_NR_R: u8 = 0x40;
    /// Bit names, for logs.
    pub const NAMES: [(u8, &str); 7] = [
        (IPAR_OK, "iPar_OK"),
        (DEVICE_FAULT, "Device_Fault"),
        (CE_CRC, "CE_CRC"),
        (WD_TIMEOUT, "WD_timeout"),
        (FV_ACTIVATED, "FV_activated"),
        (TOGGLE_D, "Toggle_d"),
        (CONS_NR_R, "cons_nr_R"),
    ];
}

/// Control octet bits, host to device (7.1.3, Figure 18).
pub mod control {
    /// Bit 0, `iPar_EN`.
    pub const IPAR_EN: u8 = 0x01;
    /// Bit 1, `OA_Req`.
    pub const OA_REQ: u8 = 0x02;
    /// Bit 2, `R_cons_nr`.
    pub const R_CONS_NR: u8 = 0x04;
    /// Bit 3, `Use_TO2` (ignored by this simulator).
    pub const USE_TO2: u8 = 0x08;
    /// Bit 4, `activate_FV`.
    pub const ACTIVATE_FV: u8 = 0x10;
    /// Bit 5, `Toggle_h`.
    pub const TOGGLE_H: u8 = 0x20;
    /// Bit 6, `ChF_Ack`.
    pub const CHF_ACK: u8 = 0x40;
    /// Bit 7, loop-back check.
    pub const LOOPCHECK: u8 = 0x80;
    /// Bit names, for logs.
    pub const NAMES: [(u8, &str); 8] = [
        (IPAR_EN, "iPar_EN"),
        (OA_REQ, "OA_Req"),
        (R_CONS_NR, "R_cons_nr"),
        (USE_TO2, "Use_TO2"),
        (ACTIVATE_FV, "activate_FV"),
        (TOGGLE_H, "Toggle_h"),
        (CHF_ACK, "ChF_Ack"),
        (LOOPCHECK, "Loopcheck"),
    ];
}

/// Octets after the F-I/O data: status or control octet, then 3-octet CRC2.
pub const TRAILER_LEN: usize = 4;

/// `INITIALxD` value of the monitoring number (7.1.5, Table 7).
const MNR_INITIAL: u32 = 0xFF_FFF0;
/// Last value of the monitoring number before it wraps to 1 (Table 7).
const MNR_MAX: u32 = 0xFF_FFFF;
/// Watchdog time used when the parameters are unusable but their CRC is valid.
const FALLBACK_WD_TIME: Duration = Duration::from_secs(1);

/// CRC2 for F_CRC_Seed = 0 (7.1.7, Figure 22). Never returns 0.
///
/// The 24-bit register is seeded with `crc_fp` (padding octet 0, then
/// `crc_fp` most significant octet first), then fed in the reverse octet
/// order of Figure 22: the status or control octet, the F-I/O data from
/// last octet to first, the monitoring number least significant octet
/// first, and the padding octet 0. A result of 0 becomes 1.
pub fn crc2(crc_fp: u16, mnr: u32, status_or_control: u8, data: &[u8]) -> u32 {
    let mut r = crc24(u32::from(crc_fp), &[status_or_control]);
    for octet in data.iter().rev() {
        r = crc24(r, std::slice::from_ref(octet));
    }
    let m = mnr.to_le_bytes();
    r = crc24(r, &[m[0], m[1], m[2], 0]);
    if r == 0 {
        1
    } else {
        r
    }
}

/// Group of states of Figure 27 the driver is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// States 20 to 22: waiting for the first host PDU, device PDU all zeros.
    AwaitFirst,
    /// States 23 to 25: regular acknowledgments.
    Running,
    /// States 26 to 28: acknowledgments with fault bits, fail-safe values.
    Fault,
    /// No usable parameters and no valid `F_Par_CRC`: device PDU all zeros.
    Silent,
}

/// Event counters of the simulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// Host PDUs with a new `Toggle_h` answered with a new acknowledgment
    /// (T22, T25 with a toggle change, T29), whatever the CRC2 outcome.
    pub acks: u64,
    /// CRC2 faults detected (T33, T34, T31 with a CRC fault).
    pub crc_errors: u64,
    /// Watchdog expiries (T32, T35).
    pub wd_timeouts: u64,
}

/// The last host PDU whose CRC2 did not match (see [`Driver::last_crc_error`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrcMismatch {
    /// Control octet received.
    pub control: u8,
    /// CRC2 received.
    pub received: u32,
    /// CRC2 the device expected.
    pub expected: u32,
    /// Monitoring number the device used.
    pub mnr: u32,
}

/// Outcome of one [`Driver::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepInfo {
    /// State after the step.
    pub state: State,
    /// Status octet of the device PDU written (0 while the PDU is all zeros).
    pub status: u8,
    /// True when the host output values may be used; false means fail-safe
    /// output values.
    pub process_outputs: bool,
}

/// Simulated F-device driver (Figure 27). Pure: time comes in as `now`,
/// no allocation in [`Driver::step`].
pub struct Driver {
    /// CRC2 seed; `None` when the device is silent.
    crc_fp: Option<u16>,
    wd_time: Duration,
    forced_device_fault: bool,
    in_len: usize,
    out_len: usize,
    state: State,
    mnr: u32,
    cons_nr_r: bool,
    toggle_d: bool,
    ok_nr_cycles: u8,
    ce_crc: bool,
    ce_crc_count: u8,
    wd_timeout: bool,
    wd_timeout_count: u8,
    /// `FV_activated` as decided by the last transition.
    fv_activated: bool,
    /// FVo (fail-safe output values) as decided by the last transition:
    /// `FV_activated`, or `activate_FV` from the host in T26/T27.
    use_fvo: bool,
    /// Start of the device timer.
    timer_start: Duration,
    /// Device PDU last prepared (`in_len + TRAILER_LEN` octets).
    ack: Vec<u8>,
    counters: Counters,
    last_crc_error: Option<CrcMismatch>,
}

/// Fields of a received host PDU used by the transitions.
struct Message {
    toggle_h: bool,
    r_cons_nr: bool,
    activate_fv: bool,
}

impl Driver {
    /// Driver in state 20, after the parameter check.
    ///
    /// `in_len`/`out_len`: F-I/O data octets, trailer excluded. With
    /// `Ok(params)` the CRC2 seed is `params.par_crc`. With `Err`, the seed is
    /// `par_crc_if_valid`: if it is `None` the device stays silent (PDU all
    /// zeros); otherwise the state machine runs with a 1 s watchdog and
    /// `Device_Fault` forced, so the host never gets process values.
    pub fn new(
        params: Result<FParams, ParamError>,
        par_crc_if_valid: Option<u16>,
        in_len: usize,
        out_len: usize,
    ) -> Driver {
        let (crc_fp, wd_time, forced_device_fault) = match params {
            Ok(p) => (
                Some(p.par_crc),
                Duration::from_millis(u64::from(p.wd_time_ms)),
                false,
            ),
            Err(_) => (par_crc_if_valid, FALLBACK_WD_TIME, true),
        };
        Driver {
            crc_fp,
            wd_time,
            forced_device_fault,
            in_len,
            out_len,
            state: if crc_fp.is_some() {
                State::AwaitFirst
            } else {
                State::Silent
            },
            // Initial values of state 20 (Figure 27).
            mnr: MNR_INITIAL,
            cons_nr_r: false,
            toggle_d: false,
            ok_nr_cycles: 0,
            ce_crc: false,
            ce_crc_count: 0,
            wd_timeout: true,
            wd_timeout_count: 0,
            fv_activated: true,
            use_fvo: true,
            timer_start: Duration::ZERO,
            ack: vec![0; in_len + TRAILER_LEN],
            counters: Counters::default(),
            last_crc_error: None,
        }
    }

    /// Runs one cycle and rewrites `pdu`.
    ///
    /// `host`: latest host octets (`out_len + 4`), or `None` when there is no
    /// valid host data. `now`: monotonic time. `inputs`: process inputs
    /// (`in_len`). `pdu`: device octets (`in_len + 4`), rewritten.
    /// `device_fault`: the simulated F-module cannot guarantee its inputs.
    ///
    /// # Panics
    ///
    /// When `inputs` or `pdu` do not have the lengths given to [`Driver::new`].
    ///
    /// # Acknowledgment updates
    ///
    /// The device PDU is rebuilt only by a transition. In the Running state
    /// every received message rebuilds it (T26, T27, T34). In the Fault
    /// state only a changed `Toggle_h` (T29) or a watchdog expiry (T32)
    /// rebuilds it, so a change of `device_fault` or of `inputs` reaches the
    /// PDU at the next transition. `process_outputs` reacts to
    /// `device_fault` at once.
    ///
    /// Status bit `Device_Fault` follows `device_fault` acknowledgment by
    /// acknowledgment: holding `device_fault` for at least two changes of the
    /// monitoring number (7.1.3, status bit 1) is the caller's duty.
    pub fn step(
        &mut self,
        host: Option<&[u8]>,
        now: Duration,
        inputs: &[u8],
        device_fault: bool,
        pdu: &mut [u8],
    ) -> StepInfo {
        assert_eq!(inputs.len(), self.in_len, "process inputs length");
        assert_eq!(pdu.len(), self.in_len + TRAILER_LEN, "device PDU length");
        let Some(crc_fp) = self.crc_fp else {
            pdu.fill(0);
            return StepInfo {
                state: State::Silent,
                status: 0,
                process_outputs: false,
            };
        };
        let device_fault = device_fault || self.forced_device_fault;

        // The timer expired before any message of this step arrived.
        if matches!(self.state, State::Running | State::Fault)
            && now.saturating_sub(self.timer_start) >= self.wd_time
        {
            // T35 (from 24) or T32 (from 27): same actions.
            self.watchdog_expired(now);
            self.prepare_ack(crc_fp, inputs, device_fault);
        }

        // After a watchdog expiry, a changed toggle in the same step is
        // processed at once: the T28 send merges with the next transition.
        if let Some(host) = host.filter(|h| self.is_message(h)) {
            let ctrl = host[self.out_len];
            let msg = Message {
                toggle_h: ctrl & control::TOGGLE_H != 0,
                r_cons_nr: ctrl & control::R_CONS_NR != 0,
                activate_fv: ctrl & control::ACTIVATE_FV != 0,
            };
            let prepared = match self.state {
                State::AwaitFirst => self.on_first_message(crc_fp, host, &msg, now),
                State::Running => self.on_running_message(crc_fp, host, &msg, now),
                State::Fault => self.on_fault_message(crc_fp, host, &msg, now),
                State::Silent => false,
            };
            if prepared {
                self.prepare_ack(crc_fp, inputs, device_fault);
            }
        }

        pdu.copy_from_slice(&self.ack);
        StepInfo {
            state: self.state,
            status: self.ack[self.in_len],
            process_outputs: self.state == State::Running && !self.use_fvo && !device_fault,
        }
    }

    /// Event counters.
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// The last CRC2 fault detected (one per [`Counters::crc_errors`]), `None`
    /// before the first.
    pub fn last_crc_error(&self) -> Option<CrcMismatch> {
        self.last_crc_error
    }

    /// Watchdog time in use (`F_WD_Time`, or 1 s with unusable parameters),
    /// `None` when the device is silent.
    pub fn wd_time(&self) -> Option<Duration> {
        self.crc_fp.map(|_| self.wd_time)
    }

    /// "Message received" (Table 12): right length and not all zeros.
    fn is_message(&self, host: &[u8]) -> bool {
        host.len() == self.out_len + TRAILER_LEN && host.iter().any(|&b| b != 0)
    }

    /// CRC2 of the host PDU against the current monitoring number; a
    /// mismatch is kept for [`Driver::last_crc_error`].
    fn host_crc_ok(&mut self, crc_fp: u16, host: &[u8]) -> bool {
        let n = self.out_len;
        let received = u32::from_be_bytes([0, host[n + 1], host[n + 2], host[n + 3]]);
        let expected = crc2(crc_fp, self.mnr, host[n], &host[..n]);
        if received != expected {
            self.last_crc_error = Some(CrcMismatch {
                control: host[n],
                received,
                expected,
                mnr: self.mnr,
            });
        }
        received == expected
    }

    /// `RESETxD` (Table 7).
    fn reset_mnr(&mut self) {
        self.cons_nr_r = true;
        self.mnr = 0;
    }

    /// `RUNxD` (Table 7).
    fn run_mnr(&mut self) {
        self.cons_nr_r = false;
        self.mnr = if self.mnr == MNR_MAX { 1 } else { self.mnr + 1 };
    }

    /// States 21-22. Returns true when an acknowledgment is to be prepared.
    fn on_first_message(&mut self, crc_fp: u16, host: &[u8], msg: &Message, now: Duration) -> bool {
        // T22 guard: [Toggle_h = 1]; otherwise stay in 21.
        if !msg.toggle_h {
            return false;
        }
        // T22.
        if msg.r_cons_nr {
            self.reset_mnr();
        } else {
            self.mnr = MNR_INITIAL; // INITIALxD
        }
        self.counters.acks += 1;
        // State 22: CRC2 check (F_CRC_Seed = 0).
        if self.host_crc_ok(crc_fp, host) {
            self.t23(msg, now);
        } else {
            self.t33(msg, now);
        }
        true
    }

    /// States 24-25 on a message (T25, then T26, T27 or T34).
    fn on_running_message(
        &mut self,
        crc_fp: u16,
        host: &[u8],
        msg: &Message,
        now: Duration,
    ) -> bool {
        // T25.
        let toggled = msg.toggle_h != self.toggle_d;
        if toggled {
            if msg.r_cons_nr {
                self.reset_mnr();
            } else {
                self.run_mnr();
            }
            self.counters.acks += 1;
        }
        // State 25: CRC2 check (F_CRC_Seed = 0).
        if !self.host_crc_ok(crc_fp, host) {
            self.t34(msg, now);
        } else if toggled {
            self.t26(msg, now);
        } else {
            self.t27(msg);
        }
        true
    }

    /// States 27-28 on a message (T29, then T30 or T31).
    fn on_fault_message(&mut self, crc_fp: u16, host: &[u8], msg: &Message, now: Duration) -> bool {
        // T29 guard: [Toggle_h >< Toggle_d]; otherwise stay in 27.
        if msg.toggle_h == self.toggle_d {
            return false;
        }
        // T29.
        if msg.r_cons_nr {
            self.reset_mnr();
        } else {
            self.run_mnr();
        }
        self.counters.acks += 1;
        // State 28: CRC2 checked only when R_cons_nr = 0.
        let crc_fault = !msg.r_cons_nr && !self.host_crc_ok(crc_fp, host);
        if !crc_fault && self.ok_nr_cycles >= 2 {
            self.t30(msg, now);
        } else {
            self.t31(msg, crc_fault, now);
        }
        true
    }

    /// T23 (22 -> 23).
    fn t23(&mut self, msg: &Message, now: Duration) {
        self.state = State::Running;
        self.fv_activated = true;
        self.use_fvo = true;
        self.ce_crc = false;
        self.wd_timeout = false;
        self.toggle_d = msg.toggle_h;
        self.timer_start = now;
        self.ok_nr_cycles = self.ok_nr_cycles.saturating_add(1);
    }

    /// T26 (25 -> 23): good CRC2, toggle changed.
    fn t26(&mut self, msg: &Message, now: Duration) {
        self.state = State::Running;
        self.timer_start = now;
        self.toggle_d = msg.toggle_h;
        if self.ok_nr_cycles < 4 {
            self.ok_nr_cycles += 1;
        }
        // FVo, FV_activated = 1 while ok_nr_cycles < 4; activate_FV forces
        // FVo only (Table 13).
        self.fv_activated = self.ok_nr_cycles < 4;
        self.use_fvo = self.fv_activated || msg.activate_fv;
    }

    /// T27 (25 -> 23): good CRC2, toggle unchanged; no timer restart.
    fn t27(&mut self, msg: &Message) {
        self.state = State::Running;
        self.toggle_d = msg.toggle_h;
        // FVo, FV_activated = 1 while ok_nr_cycles < 4; activate_FV forces
        // FVo only (Table 13).
        self.fv_activated = self.ok_nr_cycles < 4;
        self.use_fvo = self.fv_activated || msg.activate_fv;
    }

    /// T30 (28 -> 23).
    fn t30(&mut self, msg: &Message, now: Duration) {
        self.state = State::Running;
        self.fv_activated = true;
        self.use_fvo = true;
        self.toggle_d = msg.toggle_h;
        self.timer_start = now;
        self.ok_nr_cycles = self.ok_nr_cycles.saturating_add(1);
    }

    /// T31 (28 -> 26).
    fn t31(&mut self, msg: &Message, crc_fault: bool, now: Duration) {
        self.state = State::Fault;
        self.fv_activated = true;
        self.use_fvo = true;
        self.toggle_d = msg.toggle_h;
        self.timer_start = now;
        if crc_fault {
            self.ce_crc = true;
            self.ce_crc_count = 1;
            self.ok_nr_cycles = 0;
            self.counters.crc_errors += 1;
        } else {
            self.ok_nr_cycles = self.ok_nr_cycles.saturating_add(1);
            if self.ce_crc_count > 0 {
                self.ce_crc = true;
                self.ce_crc_count -= 1;
            } else {
                self.ce_crc = false;
            }
        }
        if self.wd_timeout_count > 0 {
            self.wd_timeout = true;
            self.wd_timeout_count -= 1;
        } else {
            self.wd_timeout = false;
        }
    }

    /// T32 (27 -> 26) and T35 (24 -> 26): identical actions. `Toggle_d` is
    /// already the last `Toggle_h` received.
    fn watchdog_expired(&mut self, now: Duration) {
        self.state = State::Fault;
        self.fv_activated = true;
        self.use_fvo = true;
        self.wd_timeout = true;
        self.wd_timeout_count = 1;
        self.ok_nr_cycles = 0;
        self.timer_start = now;
        self.counters.wd_timeouts += 1;
    }

    /// T33 (22 -> 26).
    fn t33(&mut self, msg: &Message, now: Duration) {
        self.t34(msg, now);
        self.wd_timeout = false;
    }

    /// T34 (25 -> 26).
    fn t34(&mut self, msg: &Message, now: Duration) {
        self.state = State::Fault;
        self.fv_activated = true;
        self.use_fvo = true;
        self.ce_crc = true;
        self.ce_crc_count = 1;
        self.ok_nr_cycles = 0;
        self.timer_start = now;
        self.toggle_d = msg.toggle_h;
        self.counters.crc_errors += 1;
    }

    /// States 23 and 26: builds the acknowledgment (sent by T24 / T28).
    /// Inputs are the process values ("use PVi"), zeros under a device fault.
    fn prepare_ack(&mut self, crc_fp: u16, inputs: &[u8], device_fault: bool) {
        let mut st = 0;
        if device_fault {
            st |= status::DEVICE_FAULT;
        }
        if self.ce_crc {
            st |= status::CE_CRC;
        }
        if self.wd_timeout {
            st |= status::WD_TIMEOUT;
        }
        if self.fv_activated || device_fault {
            st |= status::FV_ACTIVATED;
        }
        if self.toggle_d {
            st |= status::TOGGLE_D;
        }
        if self.cons_nr_r {
            st |= status::CONS_NR_R;
        }
        let n = self.in_len;
        if device_fault {
            self.ack[..n].fill(0);
        } else {
            self.ack[..n].copy_from_slice(inputs);
        }
        self.ack[n] = st;
        let crc = crc2(crc_fp, self.mnr, st, &self.ack[..n]);
        self.ack[n + 1..].copy_from_slice(&crc.to_be_bytes()[1..]);
    }

    /// Test-only: the next host toggle change steps the monitoring number
    /// to `next` (which must be 1..=0xFFFFFF).
    #[cfg(test)]
    pub(crate) fn preset_next_mnr(&mut self, next: u32) {
        self.mnr = if next == 1 { MNR_MAX } else { next - 1 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsim::params::{check, encode, FParams, ParamError, Sil};
    use crate::fsim::testhost::TestHost;
    use std::time::Duration;

    const IN: u8 = 0xA5;

    #[test]
    fn crc2_reference_values() {
        // self-consistent only, see "Evidence levels"
        assert_eq!(crc2(48021, 0, 0x24, &[]), 0x052570);
        assert_eq!(crc2(48021, 0, 0x70, &[0x00]), 0xBD79FC);
        assert_eq!(crc2(48021, 1, 0x00, &[0xA5]), 0x4A6110);
    }

    #[test]
    fn crc2_feeds_data_last_octet_first() {
        assert_ne!(crc2(1, 1, 0, &[1, 2]), crc2(1, 1, 0, &[2, 1]));
        let manual = crate::fsim::crc::crc24(1, &[0x00, 2, 1, 0x56, 0x34, 0x12, 0x00]);
        assert_eq!(crc2(1, 0x123456, 0, &[1, 2]), manual);
    }

    fn params() -> FParams {
        check(&encode(Sil::Sil3, 1, 1, 150), 1).unwrap()
    }

    fn setup() -> (TestHost, Driver) {
        let p = params();
        (
            TestHost::new(p, 0),
            Driver::new(Ok(p), Some(p.par_crc), 1, 0),
        )
    }

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// One host PDU, one step, acknowledgment checked by the host.
    fn exchange_full(
        host: &mut TestHost,
        drv: &mut Driver,
        now: Duration,
        inputs: &[u8],
        control_extra: u8,
        device_fault: bool,
    ) -> (StepInfo, [u8; 5]) {
        let h = host.pdu(control_extra);
        let mut pdu = [0xEE; 5];
        let info = drv.step(Some(&h), now, inputs, device_fault, &mut pdu);
        let st = host
            .accept(&pdu, 1)
            .expect("acknowledgment rejected by the host");
        assert_eq!(st, info.status);
        (info, pdu)
    }

    fn exchange(host: &mut TestHost, drv: &mut Driver, now: Duration, inputs: &[u8]) -> u8 {
        exchange_full(host, drv, now, inputs, 0, false).0.status
    }

    /// Reset start-up and four good cycles, 10 ms apart; returns the time
    /// of the last one.
    fn start(host: &mut TestHost, drv: &mut Driver) -> Duration {
        host.reset();
        for i in 0..4 {
            exchange(host, drv, ms(10 * i), &[IN]);
        }
        ms(30)
    }

    #[test]
    fn first_reset_pdu_is_acknowledged_with_fail_safe_values() {
        let (mut host, mut drv) = setup();
        host.reset();
        let (info, pdu) = exchange_full(&mut host, &mut drv, ms(0), &[IN], 0, false);
        let want = status::FV_ACTIVATED | status::CONS_NR_R | status::TOGGLE_D;
        assert_eq!(info.status & want, want);
        assert_eq!(info.status & (status::CE_CRC | status::WD_TIMEOUT), 0);
        assert_eq!(info.state, State::Running);
        assert!(!info.process_outputs);
        assert_eq!(pdu[0], IN);
    }

    #[test]
    fn process_values_from_the_fourth_good_cycle() {
        let (mut host, mut drv) = setup();
        host.reset();
        for i in 1..=6u64 {
            let (info, pdu) = exchange_full(&mut host, &mut drv, ms(10 * i), &[IN], 0, false);
            assert_eq!(info.status & status::FV_ACTIVATED != 0, i <= 3, "ack {i}");
            assert_eq!(info.process_outputs, i > 3, "ack {i}");
            assert_eq!(pdu[0], IN, "ack {i}");
        }
    }

    #[test]
    fn all_zero_host_pdu_is_ignored() {
        let (_, mut drv) = setup();
        let zeros = [0u8; 4];
        for i in 0..1000u64 {
            let host = if i % 2 == 0 { Some(&zeros[..]) } else { None };
            let mut pdu = [0xEE; 5];
            let info = drv.step(host, ms(i), &[IN], false, &mut pdu);
            assert_eq!(info.state, State::AwaitFirst);
            assert_eq!(pdu, [0; 5]);
            assert!(!info.process_outputs);
        }
        assert_eq!(drv.counters(), Counters::default());
    }

    #[test]
    fn unchanged_toggle_does_not_step_the_monitoring_number() {
        let (mut host, mut drv) = setup();
        host.reset();
        exchange(&mut host, &mut drv, ms(0), &[IN]);
        assert_eq!(drv.counters().acks, 1);
        let h = host.pdu(0);
        let mut first = [0u8; 5];
        for i in 0..5u64 {
            let mut pdu = [0xEE; 5];
            let info = drv.step(Some(&h), ms(10 + i), &[IN], false, &mut pdu);
            assert_eq!(info.state, State::Running);
            if i == 0 {
                first = pdu;
            }
            assert_eq!(pdu, first);
        }
        assert_eq!(drv.counters().acks, 2);
        assert!(host.accept(&first, 1).is_ok());
        // Still in step with the host after the repeats.
        exchange(&mut host, &mut drv, ms(20), &[IN]);
        assert_eq!(drv.counters().acks, 3);
    }

    #[test]
    fn corrupted_host_crc_sets_ce_crc_then_recovers() {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv);
        let mut h = host.pdu(0);
        h[3] ^= 0x01;
        let mut pdu = [0u8; 5];
        let info = drv.step(Some(&h), t + ms(10), &[IN], false, &mut pdu);
        let want = status::CE_CRC | status::FV_ACTIVATED;
        assert_eq!(info.status & want, want);
        assert_eq!(info.state, State::Fault);
        assert!(!info.process_outputs);
        assert_eq!(drv.counters().crc_errors, 1);
        assert!(host.accept(&pdu, 1).is_ok());

        host.reset();
        let (mut ce_clear, mut fv_clear) = (None, None);
        for i in 1..=8u64 {
            let st = exchange(&mut host, &mut drv, t + ms(10 + 10 * i), &[IN]);
            if ce_clear.is_none() && st & status::CE_CRC == 0 {
                ce_clear = Some(i);
            }
            if fv_clear.is_none() && st & status::FV_ACTIVATED == 0 {
                fv_clear = Some(i);
            }
        }
        assert!(
            ce_clear.is_some_and(|i| i <= 3),
            "CE_CRC cleared at {ce_clear:?}"
        );
        assert!(
            fv_clear.is_some_and(|i| i <= 8),
            "FV cleared at {fv_clear:?}"
        );
        assert_eq!(drv.counters().crc_errors, 1);
        let mut pdu = [0u8; 5];
        let info = drv.step(None, t + ms(100), &[IN], false, &mut pdu);
        assert_eq!(info.state, State::Running);
    }

    #[test]
    fn crc_mismatch_keeps_what_was_received_and_expected() {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv);
        assert_eq!(drv.last_crc_error(), None);
        let good = host.pdu(0);
        let mut h = good.clone();
        h[3] ^= 0x01;
        let mut pdu = [0u8; 5];
        drv.step(Some(&h), t + ms(10), &[IN], false, &mut pdu);
        let m = drv.last_crc_error().expect("mismatch kept");
        let crc = |p: &[u8]| u32::from_be_bytes([0, p[1], p[2], p[3]]);
        assert_eq!(m.control, h[0]);
        assert_eq!(m.received, crc(&h));
        assert_eq!(m.expected, crc(&good));
        assert_eq!(m.expected, crc2(params().par_crc, m.mnr, h[0], &[]));
    }

    /// Running driver and the last host PDU it acknowledged at `t`.
    fn running_with_last_pdu() -> (Driver, Vec<u8>, Duration) {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv) + ms(10);
        let h = host.pdu(0);
        let mut pdu = [0u8; 5];
        drv.step(Some(&h), t, &[IN], false, &mut pdu);
        assert!(host.accept(&pdu, 1).is_ok());
        (drv, h, t)
    }

    #[test]
    fn host_silence_past_wd_time_sets_wd_timeout() {
        let (mut drv, h, t) = running_with_last_pdu();
        let mut pdu = [0u8; 5];
        let info = drv.step(Some(&h), t + ms(151), &[IN], false, &mut pdu);
        let want = status::WD_TIMEOUT | status::FV_ACTIVATED;
        assert_eq!(info.status & want, want);
        assert_eq!(info.state, State::Fault);
        assert!(!info.process_outputs);
        assert_eq!(drv.counters().wd_timeouts, 1);

        let (mut drv, h, t) = running_with_last_pdu();
        let info = drv.step(Some(&h), t + ms(149), &[IN], false, &mut pdu);
        assert_eq!(info.status & (status::WD_TIMEOUT | status::FV_ACTIVATED), 0);
        assert_eq!(info.state, State::Running);
        assert!(info.process_outputs);
        assert_eq!(drv.counters().wd_timeouts, 0);
    }

    #[test]
    fn initial_start_without_reset() {
        // Host without RESETxH: Toggle_h = 1, R_cons_nr = 0, both sides at
        // the INITIALxD / INITIALxH value 0xFFFFF0 (T22).
        let (mut host, mut drv) = setup();
        for i in 1..=5u64 {
            let (info, _) = exchange_full(&mut host, &mut drv, ms(10 * i), &[IN], 0, false);
            if i == 1 {
                assert_eq!(drv.mnr, 0xFF_FFF0);
                assert_ne!(info.status & status::TOGGLE_D, 0);
            }
            assert_eq!(info.status & status::CONS_NR_R, 0, "ack {i}");
            assert_eq!(info.status & status::FV_ACTIVATED != 0, i <= 3, "ack {i}");
            assert_eq!(info.state, State::Running);
        }
        assert_eq!(drv.mnr, 0xFF_FFF4);
    }

    #[test]
    fn watchdog_in_fault_then_recovery() {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv);
        let mut pdu = [0u8; 5];
        // T35, then T32 one F_WD_Time later, both without any message.
        let info = drv.step(None, t + ms(150), &[IN], false, &mut pdu);
        assert_eq!(info.state, State::Fault);
        assert_ne!(info.status & status::WD_TIMEOUT, 0);
        let info = drv.step(None, t + ms(300), &[IN], false, &mut pdu);
        assert_eq!(info.state, State::Fault);
        assert_ne!(info.status & status::WD_TIMEOUT, 0);
        assert_eq!(drv.counters().wd_timeouts, 2);
        // Host reset: T29 / T31 (WD_timeout held once), T31, T30, T26.
        host.reset();
        let mut sts = Vec::new();
        for i in 1..=4u64 {
            sts.push(exchange(&mut host, &mut drv, t + ms(300 + 10 * i), &[IN]));
        }
        let fault_bits = status::WD_TIMEOUT | status::CE_CRC;
        assert_ne!(sts[0] & status::WD_TIMEOUT, 0);
        assert_ne!(sts[0] & status::CONS_NR_R, 0);
        assert_eq!(sts[1] & fault_bits, 0);
        assert_ne!(sts[2] & status::FV_ACTIVATED, 0);
        assert_eq!(sts[3] & (fault_bits | status::FV_ACTIVATED), 0);
        assert_eq!(drv.counters().wd_timeouts, 2);
        assert_eq!(drv.counters().crc_errors, 0);
        let info = drv.step(None, t + ms(345), &[IN], false, &mut pdu);
        assert_eq!(info.state, State::Running);
        assert!(info.process_outputs);
    }

    #[test]
    fn bad_crc_on_the_first_message_is_t33() {
        let (mut host, mut drv) = setup();
        host.reset();
        let mut h = host.pdu(0);
        h[3] ^= 0x80;
        let mut pdu = [0u8; 5];
        let info = drv.step(Some(&h), ms(0), &[IN], false, &mut pdu);
        assert_eq!(info.state, State::Fault);
        assert_ne!(info.status & status::CE_CRC, 0);
        assert_ne!(info.status & status::FV_ACTIVATED, 0);
        assert_eq!(info.status & status::WD_TIMEOUT, 0);
        assert!(!info.process_outputs);
        assert_eq!(drv.counters().crc_errors, 1);
        assert_eq!(drv.counters().wd_timeouts, 0);
        // The acknowledgment is signed with the reset monitoring number.
        assert_eq!(
            host.accept(&pdu, 1).map(|st| st & status::CE_CRC),
            Ok(status::CE_CRC)
        );
    }

    #[test]
    fn activate_fv_forces_fail_safe_values() {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv);
        // Out of start-up: activate_FV forces FVo but not FV_activated
        // (Table 13 T26, then T27 on the repeated PDU).
        let h = host.pdu(control::ACTIVATE_FV);
        let mut pdu = [0u8; 5];
        for dt in [10, 11] {
            let info = drv.step(Some(&h), t + ms(dt), &[IN], false, &mut pdu);
            assert_eq!(info.state, State::Running);
            assert!(!info.process_outputs);
            assert_eq!(info.status & status::FV_ACTIVATED, 0);
        }
        assert!(host.accept(&pdu, 1).is_ok());
        let (info, _) = exchange_full(&mut host, &mut drv, t + ms(20), &[IN], 0, false);
        assert!(info.process_outputs);
        assert_eq!(info.status & status::FV_ACTIVATED, 0);
    }

    #[test]
    fn device_fault_sets_the_bit_and_zeroes_inputs() {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv);
        let (info, pdu) = exchange_full(&mut host, &mut drv, t + ms(10), &[IN], 0, true);
        let want = status::DEVICE_FAULT | status::FV_ACTIVATED;
        assert_eq!(info.status & want, want);
        assert_eq!(pdu[0], 0);
        assert!(!info.process_outputs);
        let (info, pdu) = exchange_full(&mut host, &mut drv, t + ms(20), &[IN], 0, false);
        assert_eq!(info.status & want, 0);
        assert_eq!(pdu[0], IN);
        assert!(info.process_outputs);
    }

    #[test]
    fn monitoring_number_wraps_to_one() {
        let (mut host, mut drv) = setup();
        let t = start(&mut host, &mut drv);
        host.preset_mnr(0xFF_FFFF);
        drv.preset_next_mnr(0xFF_FFFF);
        exchange(&mut host, &mut drv, t + ms(10), &[IN]);
        assert_eq!(drv.mnr, 0xFF_FFFF);
        exchange(&mut host, &mut drv, t + ms(20), &[IN]);
        assert_eq!(drv.mnr, 1);
        let st = exchange(&mut host, &mut drv, t + ms(30), &[IN]);
        assert_eq!(st & (status::CE_CRC | status::FV_ACTIVATED), 0);
    }

    #[test]
    fn no_usable_parameters_is_silent() {
        let mut drv = Driver::new(Err(ParamError::Length(3)), None, 1, 0);
        let mut host = TestHost::new(params(), 0);
        host.reset();
        assert_eq!(drv.wd_time(), None);
        for i in 0..10u64 {
            let h = host.pdu(0);
            let mut pdu = [0xEE; 5];
            let info = drv.step(Some(&h), ms(10 * i), &[IN], false, &mut pdu);
            assert_eq!(pdu, [0; 5]);
            assert_eq!(info.state, State::Silent);
            assert_eq!(info.status, 0);
            assert!(!info.process_outputs);
        }
    }

    #[test]
    fn parameter_error_with_valid_crc_holds_device_fault() {
        let p = params();
        let mut drv = Driver::new(
            Err(ParamError::DestAdd { got: 1, want: 7 }),
            Some(p.par_crc),
            1,
            0,
        );
        assert_eq!(drv.wd_time(), Some(Duration::from_secs(1)));
        let mut host = TestHost::new(p, 0);
        host.reset();
        let want = status::DEVICE_FAULT | status::FV_ACTIVATED;
        for i in 0..20u64 {
            let (info, pdu) = exchange_full(&mut host, &mut drv, ms(10 * i), &[IN], 0, false);
            assert_eq!(info.status & want, want, "ack {i}");
            assert_eq!(pdu[0], 0);
            assert!(!info.process_outputs);
        }
    }
}
