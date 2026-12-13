//! Runtime of the simulated F-device (SIMULATOR - NOT A SAFETY DEVICE).
//!
//! [`FSim`] ties the F-parameter record, the host data and the device data of
//! one F slot to a [`Driver`], rebuilds the driver when the parameters or the
//! host change, and injects the faults of a [`Schedule`]. [`FPort`] is the
//! I/O seam: [`DevicePort`] on a running [`IoDevice`], a fake one in tests.

use std::time::Duration;

#[cfg(target_os = "linux")]
use crate::api::IoDevice;
#[cfg(target_os = "linux")]
use crate::config::Slot;
#[cfg(target_os = "linux")]
use crate::rt::image::Freshness;

use super::desc::{F_INPUT_LEN, F_OUTPUT_LEN};
use super::driver::{Counters, Driver, State, TRAILER_LEN};
use super::fault::{Fault, FaultKind, Schedule};
#[cfg(target_os = "linux")]
use super::params::F_RECORD_INDEX;
use super::params::{check, FParams, ParamError};

/// F input data octets of the slot (the 8 channels).
const IN_LEN: usize = F_INPUT_LEN as usize - TRAILER_LEN;
/// F output data octets of the slot (none).
const OUT_LEN: usize = F_OUTPUT_LEN as usize - TRAILER_LEN;
/// Default length of a `device-fault`.
const DEFAULT_DEVICE_FAULT: Duration = Duration::from_secs(5);

/// Where the simulator reads the controller's data and writes its own.
pub trait FPort {
    /// The host PDU (F output data, control octet, CRC2), or `None` when
    /// there is no valid host data.
    fn host(&mut self) -> Option<Vec<u8>>;
    /// The last F-parameter record written, with the write counter of that
    /// write (`seq`), or `None` when none was written.
    fn record(&mut self) -> Option<(u64, Vec<u8>)>;
    /// Publishes the device PDU (F input data, status octet, CRC2).
    fn send(&mut self, pdu: &[u8]);
}

/// What changed during one [`FSim::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A new F-parameter record was checked; the driver restarted.
    Parameters(Result<FParams, ParamError>),
    /// The driver entered another state.
    State(State),
    /// A scheduled fault began.
    FaultStart(FaultKind),
    /// A scheduled fault ended.
    FaultEnd(FaultKind),
}

/// Progress of one scheduled fault.
#[derive(Debug, Clone, Copy)]
enum Phase {
    Pending,
    /// Active; `until` is the end time of a timed fault, `corrupted` whether
    /// a corrupted acknowledgment has been sent (CorruptCrc).
    Active {
        until: Option<Duration>,
        corrupted: bool,
    },
    Done,
}

/// Simulated F-device on one F slot (SIMULATOR - NOT A SAFETY DEVICE).
pub struct FSim<P: FPort> {
    port: P,
    dest_add: u16,
    faults: Vec<(Fault, Phase)>,
    driver: Option<Driver>,
    /// Counters of the drivers replaced so far.
    past: Counters,
    /// `seq` of the record in use.
    record_seq: Option<u64>,
    /// The record in use.
    record: Vec<u8>,
    /// The driver in use has received host data.
    host_seen: bool,
    /// No host data since the driver last received some.
    host_gap: bool,
    /// Device PDU written by the driver.
    pdu: Vec<u8>,
    /// Device PDU last sent (`pdu`, corrupted or frozen by a fault).
    sent: Vec<u8>,
    state: State,
    status: u8,
    process_outputs: bool,
    run_start: Option<Duration>,
    last_poll: Option<Duration>,
    fail_safe: Duration,
}

impl<P: FPort> FSim<P> {
    /// A simulator with F-destination address `dest_add`; it sends all zeros
    /// until an F-parameter record is written.
    pub fn new(port: P, dest_add: u16, schedule: Schedule) -> FSim<P> {
        FSim {
            port,
            dest_add,
            faults: schedule
                .into_faults()
                .into_iter()
                .map(|f| (f, Phase::Pending))
                .collect(),
            driver: None,
            past: Counters::default(),
            record_seq: None,
            record: Vec::new(),
            host_seen: false,
            host_gap: false,
            pdu: vec![0; IN_LEN + TRAILER_LEN],
            sent: vec![0; IN_LEN + TRAILER_LEN],
            state: State::Silent,
            status: 0,
            process_outputs: false,
            run_start: None,
            last_poll: None,
            fail_safe: Duration::ZERO,
        }
    }

    /// One cycle. `channels`: the 8 simulated inputs. Returns what changed since the last call.
    pub fn poll(&mut self, now: Duration, channels: u8) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(last) = self.last_poll {
            if self.run_start.is_some() && !self.process_outputs {
                self.fail_safe += now.saturating_sub(last);
            }
        }
        self.last_poll = Some(now);

        let host = self.port.host();
        self.update_parameters(host.is_some(), &mut events);
        self.update_timed_faults(now, &mut events);

        if !self.active(FaultKind::Silent) {
            self.step(host.as_deref(), now, channels, &mut events);
        }
        self.port.send(&self.sent);

        if self.run_start.is_none() && self.process_outputs {
            self.run_start = Some(now);
        }
        events
    }

    /// Driver state after the last poll ([`State::Silent`] before any record).
    pub fn state(&self) -> State {
        self.state
    }

    /// Status octet of the last acknowledgment built (0 while the device
    /// PDU is all zeros).
    pub fn status(&self) -> u8 {
        self.status
    }

    /// Event counters, summed over every driver restart.
    pub fn counters(&self) -> Counters {
        let c = self
            .driver
            .as_ref()
            .map(Driver::counters)
            .unwrap_or_default();
        Counters {
            acks: self.past.acks + c.acks,
            crc_errors: self.past.crc_errors + c.crc_errors,
            wd_timeouts: self.past.wd_timeouts + c.wd_timeouts,
        }
    }

    /// Time spent with fail-safe values since the run start.
    pub fn fail_safe_time(&self) -> Duration {
        self.fail_safe
    }

    /// Run start: time of the first poll at which the driver delivered
    /// process values; the fault times count from it.
    pub fn run_start(&self) -> Option<Duration> {
        self.run_start
    }

    /// Restarts the driver on a new record, or when the host comes back
    /// after an absence.
    fn update_parameters(&mut self, host_present: bool, events: &mut Vec<Event>) {
        let mut new_record = false;
        if let Some((seq, data)) = self.port.record() {
            if self.record_seq != Some(seq) {
                self.record_seq = Some(seq);
                self.record = data;
                new_record = true;
            }
        }
        let host_back = host_present && self.host_gap;
        if host_present {
            self.host_seen = true;
            self.host_gap = false;
        } else if self.host_seen {
            self.host_gap = true;
        }
        if !new_record && !(host_back && self.record_seq.is_some()) {
            return;
        }
        let record = &self.record;
        let params = check(record, self.dest_add);
        let seed = match &params {
            Ok(p) => Some(p.par_crc),
            Err(e) if e.has_valid_crc() => Some(u16::from_be_bytes([record[8], record[9]])),
            Err(_) => None,
        };
        if let Some(old) = self
            .driver
            .replace(Driver::new(params, seed, IN_LEN, OUT_LEN))
        {
            let c = old.counters();
            self.past.acks += c.acks;
            self.past.crc_errors += c.crc_errors;
            self.past.wd_timeouts += c.wd_timeouts;
        }
        self.host_seen = host_present;
        self.host_gap = false;
        events.push(Event::Parameters(params));
    }

    /// Starts the due faults (from the run start on) and ends the timed ones.
    fn update_timed_faults(&mut self, now: Duration, events: &mut Vec<Event>) {
        let Some(start) = self.run_start else {
            return;
        };
        let wd_time = self
            .driver
            .as_ref()
            .and_then(Driver::wd_time)
            .unwrap_or(Duration::from_secs(1));
        for (fault, phase) in &mut self.faults {
            if matches!(phase, Phase::Pending) && now >= start + fault.at {
                let until = match fault.kind {
                    FaultKind::CorruptCrc => None,
                    FaultKind::Silent => Some(now + fault.duration.unwrap_or(2 * wd_time)),
                    FaultKind::DeviceFault => {
                        Some(now + fault.duration.unwrap_or(DEFAULT_DEVICE_FAULT))
                    }
                };
                *phase = Phase::Active {
                    until,
                    corrupted: false,
                };
                events.push(Event::FaultStart(fault.kind));
            }
            if let Phase::Active {
                until: Some(until), ..
            } = *phase
            {
                if now >= until {
                    *phase = Phase::Done;
                    events.push(Event::FaultEnd(fault.kind));
                }
            }
        }
    }

    fn active(&self, kind: FaultKind) -> bool {
        self.faults
            .iter()
            .any(|(f, p)| f.kind == kind && matches!(p, Phase::Active { .. }))
    }

    /// Steps the driver and prepares `sent`, corrupted while a CorruptCrc
    /// fault is active.
    fn step(&mut self, host: Option<&[u8]>, now: Duration, channels: u8, events: &mut Vec<Event>) {
        let device_fault = self.active(FaultKind::DeviceFault);
        let (state, status, process_outputs, new_message) = match self.driver.as_mut() {
            None => {
                self.pdu.fill(0);
                (State::Silent, 0, false, false)
            }
            Some(d) => {
                let acks = d.counters().acks;
                let info = d.step(host, now, &[channels], device_fault, &mut self.pdu);
                (
                    info.state,
                    info.status,
                    info.process_outputs,
                    d.counters().acks > acks,
                )
            }
        };
        if state != self.state {
            events.push(Event::State(state));
        }
        self.state = state;
        self.status = status;
        self.process_outputs = process_outputs;

        self.sent.copy_from_slice(&self.pdu);
        let mut corrupt = false;
        for (fault, phase) in &mut self.faults {
            if let Phase::Active { corrupted, .. } = phase {
                if fault.kind != FaultKind::CorruptCrc {
                    continue;
                }
                if *corrupted && new_message {
                    *phase = Phase::Done;
                    events.push(Event::FaultEnd(FaultKind::CorruptCrc));
                } else if self.sent.iter().any(|&o| o != 0) {
                    *corrupted = true;
                    corrupt = true;
                }
            }
        }
        if corrupt {
            if let Some(last) = self.sent.last_mut() {
                *last ^= 0xFF;
            }
        }
    }
}

/// [`FPort`] on the F slot of a running [`IoDevice`].
#[cfg(target_os = "linux")]
pub struct DevicePort<'a> {
    dev: &'a IoDevice,
    slot: Slot,
    /// Error of the last [`FPort::send`], logged when it changes.
    send_error: Option<String>,
}

#[cfg(target_os = "linux")]
impl<'a> DevicePort<'a> {
    /// The port of the F slot `slot` of `dev` (declared with
    /// [`crate::config::DeviceConfigBuilder::f_input_simulator`]).
    pub fn new(dev: &'a IoDevice, slot: Slot) -> Self {
        DevicePort {
            dev,
            slot,
            send_error: None,
        }
    }
}

#[cfg(target_os = "linux")]
impl FPort for DevicePort<'_> {
    /// The slot's output octets, when the AR is ready and the controller's
    /// data is fresh (provider running, data hold not expired).
    fn host(&mut self) -> Option<Vec<u8>> {
        if !self.dev.ready() {
            return None;
        }
        let snap = self.dev.outputs(self.slot).ok()?;
        (snap.validity.freshness() == Freshness::Fresh).then(|| snap.bytes().to_vec())
    }

    fn record(&mut self) -> Option<(u64, Vec<u8>)> {
        self.dev
            .written_record(self.slot, F_RECORD_INDEX)
            .map(|r| (r.seq, r.data))
    }

    /// Writes the 8 channels and the trailer (one `Dint`, its 4 octets in
    /// wire order) in one publish.
    fn send(&mut self, pdu: &[u8]) {
        let &[channels, s, c0, c1, c2] = pdu else {
            return;
        };
        let result = self.dev.with_inputs(self.slot, |w| {
            for i in 0..8 {
                w.bool(i, channels >> i & 1 != 0)?;
            }
            w.dint(8, i32::from_be_bytes([s, c0, c1, c2]))
        });
        let error = result.err().map(|e| e.to_string());
        if error != self.send_error {
            match &error {
                Some(e) => log::warn!("F simulator: inputs not published: {e}"),
                None => log::info!("F simulator: inputs published"),
            }
            self.send_error = error;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsim::driver::{control, status};
    use crate::fsim::params::{encode, Sil};
    use crate::fsim::testhost::TestHost;
    use std::cell::RefCell;
    use std::rc::Rc;

    const CHANNELS: u8 = 0xA5;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    fn record() -> Vec<u8> {
        encode(Sil::Sil3, 1, 1, 150).to_vec()
    }

    fn params() -> FParams {
        check(&record(), 1).unwrap()
    }

    /// Host side of the fake port: a [`TestHost`] stepped whenever the device
    /// sends an acknowledgment with the toggle it waits for.
    struct Bench {
        host: TestHost,
        control_extra: u8,
        record: Option<(u64, Vec<u8>)>,
        online: bool,
        /// Host PDU currently offered to the device.
        next: Vec<u8>,
        /// Every PDU the device sent, one per poll.
        sent: Vec<Vec<u8>>,
        /// Status octets of the acknowledgments the host accepted.
        accepted: Vec<u8>,
        /// Acknowledgments the host rejected (CRC2 mismatch).
        rejected: Vec<Vec<u8>>,
    }

    impl Bench {
        /// A new host after `RESETxH`, as after an F-host restart.
        fn restart_host(&mut self) {
            self.host = TestHost::new(params(), 0);
            self.host.reset();
            self.next = self.host.pdu(self.control_extra);
        }

        /// Table 11 T14 after a rejected acknowledgment.
        fn restart_after_fault(&mut self) {
            self.host.restart_after_fault();
            self.next = self.host.pdu(self.control_extra);
        }
    }

    #[derive(Clone)]
    struct FakePort(Rc<RefCell<Bench>>);

    impl FakePort {
        fn new(control_extra: u8) -> FakePort {
            let mut bench = Bench {
                host: TestHost::new(params(), 0),
                control_extra,
                record: Some((1, record())),
                online: true,
                next: Vec::new(),
                sent: Vec::new(),
                accepted: Vec::new(),
                rejected: Vec::new(),
            };
            bench.restart_host();
            FakePort(Rc::new(RefCell::new(bench)))
        }
    }

    impl FPort for FakePort {
        fn host(&mut self) -> Option<Vec<u8>> {
            let b = self.0.borrow();
            b.online.then(|| b.next.clone())
        }

        fn record(&mut self) -> Option<(u64, Vec<u8>)> {
            self.0.borrow().record.clone()
        }

        fn send(&mut self, pdu: &[u8]) {
            let mut b = self.0.borrow_mut();
            b.sent.push(pdu.to_vec());
            if !b.online || pdu.iter().all(|&o| o == 0) {
                return;
            }
            if (pdu[1] & status::TOGGLE_D != 0) != b.host.toggle_h() {
                return;
            }
            match b.host.accept(pdu, 1) {
                Ok(st) => {
                    b.accepted.push(st);
                    let extra = b.control_extra;
                    b.next = b.host.pdu(extra);
                }
                Err(()) => b.rejected.push(pdu.to_vec()),
            }
        }
    }

    fn sim(dest_add: u16, faults: &[&str], control_extra: u8) -> (FSim<FakePort>, FakePort) {
        let port = FakePort::new(control_extra);
        let faults = faults.iter().map(|f| f.parse().unwrap()).collect();
        (
            FSim::new(port.clone(), dest_add, Schedule::new(faults)),
            port,
        )
    }

    /// Polls every millisecond over `[from, to)`; returns the events with
    /// the time of the poll that emitted them.
    fn run(sim: &mut FSim<FakePort>, from: u64, to: u64) -> Vec<(u64, Event)> {
        let mut out = Vec::new();
        for t in from..to {
            out.extend(sim.poll(ms(t), CHANNELS).into_iter().map(|e| (t, e)));
        }
        out
    }

    fn times_of(events: &[(u64, Event)], e: &Event) -> Vec<u64> {
        events
            .iter()
            .filter(|(_, x)| x == e)
            .map(|(t, _)| *t)
            .collect()
    }

    fn parameter_events(events: &[(u64, Event)]) -> usize {
        events
            .iter()
            .filter(|(_, e)| matches!(e, Event::Parameters(_)))
            .count()
    }

    #[test]
    fn reaches_process_values_and_reports_events() {
        let (mut sim, port) = sim(1, &[], 0);
        let events = run(&mut sim, 0, 50);
        assert!(events
            .iter()
            .any(|(_, e)| matches!(e, Event::Parameters(Ok(_)))));
        assert!(events
            .iter()
            .any(|(_, e)| *e == Event::State(State::Running)));
        assert_eq!(sim.state(), State::Running);
        assert_eq!(sim.status() & status::FV_ACTIVATED, 0);
        assert_eq!(sim.fail_safe_time(), Duration::ZERO);
        let b = port.0.borrow();
        assert!(b.rejected.is_empty());
        assert_eq!(b.sent.last().unwrap()[0], CHANNELS);
    }

    #[test]
    fn new_record_restarts_the_driver() {
        let (mut sim, port) = sim(1, &[], 0);
        run(&mut sim, 0, 50);
        let before = {
            let mut b = port.0.borrow_mut();
            b.record = Some((2, record()));
            b.restart_host();
            b.accepted.len()
        };
        let events = run(&mut sim, 50, 100);
        assert_eq!(parameter_events(&events), 1);
        assert_eq!(times_of(&events, &Event::Parameters(Ok(params()))), [50]);
        let b = port.0.borrow();
        let fv: Vec<bool> = b.accepted[before..before + 5]
            .iter()
            .map(|st| st & status::FV_ACTIVATED != 0)
            .collect();
        assert_eq!(fv, [true, true, true, false, false]);
        assert!(b.rejected.is_empty());
        assert_eq!(sim.state(), State::Running);
    }

    #[test]
    fn host_loss_and_return_restarts_the_driver() {
        let (mut sim, port) = sim(1, &[], 0);
        run(&mut sim, 0, 50);
        port.0.borrow_mut().online = false;
        let lost = run(&mut sim, 50, 250);
        assert_eq!(parameter_events(&lost), 0);
        assert_eq!(times_of(&lost, &Event::State(State::Fault)), [199]);
        port.0.borrow_mut().online = true;
        port.0.borrow_mut().restart_host();
        let back = run(&mut sim, 250, 300);
        assert_eq!(times_of(&back, &Event::Parameters(Ok(params()))), [250]);
        assert_eq!(parameter_events(&back), 1);
        // Counters run on across the restart.
        assert_eq!(sim.counters().wd_timeouts, 1);
        assert_eq!(sim.state(), State::Running);
        assert_eq!(sim.status() & status::FV_ACTIVATED, 0);
        assert!(port.0.borrow().rejected.is_empty());
    }

    #[test]
    fn wrong_dest_add_never_leaves_fail_safe() {
        let (mut sim, port) = sim(7, &[], 0);
        let mut events = Vec::new();
        let want = status::DEVICE_FAULT | status::FV_ACTIVATED;
        for t in 0..5000 {
            events.extend(sim.poll(ms(t), CHANNELS));
            assert_eq!(sim.status() & want, want, "poll {t}");
        }
        assert_eq!(
            events.first(),
            Some(&Event::Parameters(Err(ParamError::DestAdd {
                got: 1,
                want: 7
            })))
        );
        assert_eq!(sim.fail_safe_time(), Duration::ZERO);
        let b = port.0.borrow();
        assert!(b.accepted.len() > 1000);
        assert!(b.sent.iter().all(|pdu| pdu[0] == 0));
    }

    #[test]
    fn corrupt_crc_fault_is_seen_by_the_host() {
        let (mut sim, port) = sim(1, &["crc@1"], 0);
        let mut events = Vec::new();
        let mut t = 0;
        while !events.contains(&(t, Event::FaultStart(FaultKind::CorruptCrc))) {
            t += 1;
            assert!(t < 2000, "no CorruptCrc start");
            events.extend(sim.poll(ms(t), CHANNELS).into_iter().map(|e| (t, e)));
        }
        // The host keeps rejecting the same acknowledgment for 10 ms, then
        // restarts (Table 11 T14).
        events.extend(run(&mut sim, t + 1, t + 11));
        let rejected = port.0.borrow().rejected.clone();
        assert_eq!(rejected.len(), 11);
        assert!(rejected.iter().all(|pdu| *pdu == rejected[0]));
        port.0.borrow_mut().restart_after_fault();
        events.extend(run(&mut sim, t + 11, t + 100));
        assert_eq!(
            times_of(&events, &Event::FaultEnd(FaultKind::CorruptCrc)),
            [t + 11]
        );
        let b = port.0.borrow();
        assert_eq!(b.rejected.len(), rejected.len());
        assert!(b.sent[t as usize + 11..]
            .iter()
            .all(|pdu| !b.rejected.contains(pdu)));
        assert_eq!(sim.state(), State::Running);
        assert_eq!(sim.status() & status::FV_ACTIVATED, 0);
        assert_eq!(sim.counters().crc_errors, 0);
    }

    #[test]
    fn silent_fault_freezes_the_acknowledgment() {
        let (mut sim, port) = sim(1, &["silent@1"], 0);
        let mut events = Vec::new();
        let mut statuses = Vec::new();
        for t in 0..2000 {
            events.extend(sim.poll(ms(t), CHANNELS).into_iter().map(|e| (t, e)));
            statuses.push(sim.status());
        }
        let start = times_of(&events, &Event::FaultStart(FaultKind::Silent));
        assert_eq!(start.len(), 1);
        let s = start[0] as usize;
        let wd_status = statuses[s + 300];
        let end = times_of(&events, &Event::FaultEnd(FaultKind::Silent));
        assert_eq!(end, [(s + 300) as u64]);
        let b = port.0.borrow();
        let frozen = &b.sent[s - 1];
        assert!(b.sent[s..s + 300].iter().all(|pdu| pdu == frozen));
        assert_ne!(b.sent[s + 300], *frozen);
        assert_ne!(wd_status & status::WD_TIMEOUT, 0);
        assert_eq!(sim.counters().wd_timeouts, 1);
    }

    #[test]
    fn short_silence_does_not_fault() {
        let (mut sim, _port) = sim(1, &["silent@1:0.05"], 0);
        let mut events = Vec::new();
        for t in 0..2000 {
            events.extend(sim.poll(ms(t), CHANNELS));
            assert_eq!(sim.status() & status::WD_TIMEOUT, 0, "poll {t}");
        }
        assert!(events.contains(&Event::FaultStart(FaultKind::Silent)));
        assert!(events.contains(&Event::FaultEnd(FaultKind::Silent)));
        assert!(!events.contains(&Event::State(State::Fault)));
        assert_eq!(sim.counters().wd_timeouts, 0);
        assert_eq!(sim.state(), State::Running);
    }

    #[test]
    fn device_fault_lasts_its_duration() {
        let (mut sim, _port) = sim(1, &["device-fault@1"], 0);
        let mut events = Vec::new();
        let mut faulted = Vec::new();
        for t in 0..7000 {
            events.extend(sim.poll(ms(t), CHANNELS).into_iter().map(|e| (t, e)));
            if sim.status() & status::DEVICE_FAULT != 0 {
                faulted.push(t);
            }
        }
        let start = times_of(&events, &Event::FaultStart(FaultKind::DeviceFault));
        let end = times_of(&events, &Event::FaultEnd(FaultKind::DeviceFault));
        assert_eq!(start.len(), 1);
        assert_eq!(end, [start[0] + 5000]);
        assert_eq!(faulted, (start[0]..start[0] + 5000).collect::<Vec<_>>());
        assert_eq!(sim.fail_safe_time(), Duration::from_secs(5));
        assert_eq!(sim.state(), State::Running);
        assert_eq!(sim.status() & status::FV_ACTIVATED, 0);
    }

    #[test]
    fn faults_wait_for_the_run_start() {
        // A host that keeps activate_FV set: the driver never reports process
        // output values, so the run never starts.
        let (mut sim, port) = sim(1, &["crc@0"], control::ACTIVATE_FV);
        let events = run(&mut sim, 0, 2000);
        assert_eq!(sim.state(), State::Running);
        assert!(!events
            .iter()
            .any(|(_, e)| matches!(e, Event::FaultStart(_) | Event::FaultEnd(_))));
        let b = port.0.borrow();
        assert!(b.rejected.is_empty());
        assert!(b.accepted.len() > 1000);
        assert_eq!(sim.fail_safe_time(), Duration::ZERO);
    }
}
