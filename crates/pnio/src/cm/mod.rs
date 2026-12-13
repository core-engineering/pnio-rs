//! PROFINET Context Manager (CM): PNIO status, PNIO block header, and the
//! Connect-request block parsers (ARBlockReq, IOCRBlockReq, ExpectedSubmoduleBlockReq,
//! AlarmCRBlockReq) needed to establish an Application Relationship (AR).

pub mod ar;
pub mod block;
pub mod connect;
pub mod control;
pub mod diff;
pub mod model;
pub mod records;
pub mod status;
pub mod write;

pub use ar::{
    AbortReason, Action, Ar, ArContext, ArState, Event, ACTIVITY_TIMEOUT_UNIT,
    APP_READY_MAX_ATTEMPTS, APP_READY_TIMEOUT,
};
pub use block::{
    ty, AlarmCrBlockReq, ArBlockReq, BlockHeader, Cursor, DataDescription, ExpectedApi,
    ExpectedSubmodule, ExpectedSubmoduleBlockReq, IocrApi, IocrBlockReq, IocrObject,
};
pub use connect::{build_connect_res, validate, ArParams, ConnectReq, ExpectedIo, IocrParams};
pub use control::{app_ready_req, cmd, prm_end_done, release_done, ControlBlock};
pub use diff::{write_module_diff_block, ModuleDiff, ModuleState, SubmoduleDiff, SubmoduleState};
pub use model::{DeviceModel, SlotModel, SubmoduleModel};
pub use records::{
    build_read_res, read_record, write_im_record, write_pdev_record, ReadReq, RecordCtx,
    MAX_PDEV_RECORD_LEN,
};
#[cfg(feature = "fsim")]
pub use records::{
    WrittenRecord, WrittenRecords, WRITTEN_RECORD_MAX_COUNT, WRITTEN_RECORD_MAX_LEN,
};
pub use status::{
    alarm_cr_field, ar_field, block_field, expected_submodule_field, iocr_field, CmrpcReason,
    ConnectBlock, PnioStatus,
};
pub use write::{build_write_res, Record, WriteReq, INDEX_MULTIPLE_WRITE};

use crate::im::{Im0, ImStore, INDEX_IM1, INDEX_IM3};
use crate::pdev::{Pdev, PdevAction};
use crate::rpc::frag::{
    fack_pdu, fragment_pdus, set_serial, FackBody, FragOutcome, Reassembler, FACK_NONE,
    MAX_FRAG_BODY,
};
use crate::rpc::{
    Drep, NdrRequest, NdrResponse, Opnum, PacketType, RpcError, RpcHeader, Uuid, FLAG1_IDEMPOTENT,
    FLAG1_NO_FACK, PNIO_CONTROLLER_INTERFACE, PNIO_DEVICE_INTERFACE, PNIO_UDP_PORT,
};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Instant;
use thiserror::Error;

/// [`BlockError::Malformed`] text of an ARBlockReq station name that is not UTF-8.
pub(crate) const MALFORMED_STATION_NAME: &str = "station name not valid utf-8";
/// [`BlockError::Malformed`] text of a DataDescription that is neither Input nor Output.
pub(crate) const MALFORMED_DATA_DESCRIPTION: &str = "data description tag";

/// Errors from parsing/serializing PNIO blocks (the 6-byte header and the per-type bodies).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BlockError {
    /// Fewer bytes available than the block shape being parsed needs.
    #[error("block buffer too short: need {need}, have {have}")]
    TooShort {
        /// Bytes the parse needs.
        need: usize,
        /// Bytes actually available.
        have: usize,
    },
    /// The block header's `BlockType` is not the one the caller asked to parse.
    #[error("unexpected block type: expected {expected:#06x}, got {got:#06x}")]
    UnexpectedType {
        /// `BlockType` the caller expected.
        expected: u16,
        /// `BlockType` actually found.
        got: u16,
    },
    /// The block header's version is not `1.0`.
    #[error("bad block version {0}.{1} (expected 1.0)")]
    BadVersion(u8, u8),
    /// The block header's `BlockLength` declares more bytes than are available.
    #[error("bad block length: declared {declared}, available {available}")]
    BadLength {
        /// `BlockLength` as declared in the block header.
        declared: u16,
        /// Bytes actually available after the header.
        available: usize,
    },
    /// The block parsed to the right length and type but its content violates a
    /// structural rule (e.g. a count field disagreeing with the actual data).
    #[error("malformed block: {0}")]
    Malformed(&'static str),
}

/// Errors from the Context Manager's AR establishment / lifecycle handling.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CmError {
    /// A PNIO block failed to parse; see [`BlockError`].
    #[error("block error: {0}")]
    Block(#[from] BlockError),
}

// ---------------------------------------------------------------------------------
// Cm: RPC datagram <-> AR glue.
// ---------------------------------------------------------------------------------

/// Our advertised max NDR args length (`args_max`/`max_count`) for outgoing calls —
/// p-net's value, required byte-for-byte by the golden ApplicationReady request.
pub const RPC_ARGS_MAX: u32 = 1340;

/// Maximum number of cached responses (each one PDU, or the fragments of a fragmented
/// response) kept for retransmission, FIFO eviction.
const CACHE_CAPACITY: usize = 4;

/// A cached response: the call's `(activity, seq_num)`, the PDUs sent for it (one, or
/// every fragment) and the address of the requester they were sent to.
///
/// The cached PDUs are resent (on a retransmitted request, or on a `fack` reporting
/// missing fragments) only to a datagram from the requester's IP address: otherwise a
/// small spoofed datagram naming a cached call would make this device send the whole
/// response (up to many 1464-byte fragments) to any host, every time.
#[derive(Debug)]
struct CachedResponse {
    key: (Uuid, u32),
    requester: SocketAddr,
    /// `frag_num` of the request's last fragment (0 for an unfragmented request): the
    /// highest fragment held in order, acknowledged to a late copy of any fragment.
    req_last_frag: u16,
    pdus: Vec<Vec<u8>>,
    /// Serial number for the next transmission of a fragment of a fragmented response:
    /// the first transmission numbers the fragments 0..n, every resend continues.
    next_serial: u16,
}

/// One outgoing RPC datagram: the raw bytes to send and the address to send them to.
#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    /// The complete UDP payload (RPC header + NDR body) to send.
    pub bytes: Vec<u8>,
    /// Destination address.
    pub to: SocketAddr,
}

/// The effects of one `Cm::handle_datagram`/`Cm::tick` call: datagrams to send, AR
/// state-change notifications to report (state plus the abort reason, when any), and
/// PDEV actions to apply.
#[derive(Debug, Default, PartialEq)]
pub struct CmOutput {
    /// Datagrams the caller must send on the wire, in order.
    pub send: Vec<Outgoing>,
    /// AR state transitions to report to the application, each with the reason when
    /// the transition is a fall back to [`ArState::Idle`] due to an abort.
    pub notify: Vec<(ArState, Option<AbortReason>)>,
    /// Actions the device loop must apply on the [`Pdev`]'s behalf (e.g. the diagnosis
    /// change a `PDPortDataCheck` Write caused), in order.
    pub pdev: Vec<PdevAction>,
}

/// The request-specific fields needed to build and cache a Response PDU, gathered
/// from the incoming request's RPC header plus its NDR `args_max`.
struct RespondCtx {
    object: Uuid,
    interface: Uuid,
    activity: Uuid,
    seq_num: u32,
    opnum: u16,
    args_max: u32,
    from: SocketAddr,
    /// `frag_num` of the request's last fragment (0 when unfragmented).
    req_last_frag: u16,
}

/// Maps a block-parsing failure to the PNIO status to answer with: logs it and falls
/// back to `default` (the caller's per-opnum convention). A Connect request does not
/// come through here: [`ConnectReq::parse`] returns its own status.
fn error_status(e: &CmError, default: PnioStatus) -> PnioStatus {
    let CmError::Block(be) = e;
    log::warn!("PNIO block parse error: {be}");
    default
}

fn respond(status: PnioStatus) -> Vec<Action> {
    vec![Action::Respond {
        status,
        blocks: Vec::new(),
    }]
}

fn respond_ok(blocks: Vec<u8>) -> Vec<Action> {
    vec![Action::Respond {
        status: PnioStatus::OK,
        blocks,
    }]
}

/// RPC datagram <-> AR glue: parses the DCE-RPC/NDR/PNIO envelope of an incoming UDP
/// datagram, feeds the pure [`Ar`] state machine the resulting [`Event`], and wraps its
/// [`Action`]s back into complete RPC PDUs — byte-exact against the golden p-net <-> CPU
/// capture. Also owns the small response cache (a retransmitted request is answered with
/// the identical cached bytes instead of re-running the AR machine) and the call sequence
/// number / controller address used for our outgoing ApplicationReady calls.
pub struct Cm {
    ar: Ar,
    /// Own copy of the device model (`Ar` holds one too, for Connect validation):
    /// needed here to serve I&M reads/writes without a model accessor on `Ar`.
    model: DeviceModel,
    /// Device identity answered by I&M0 reads; `Im0::default()` until [`Cm::set_im`]
    /// is called.
    im0: Im0,
    /// The writable I&M1-3 records; blank, unpersisted, until [`Cm::set_im`] is
    /// called.
    im: ImStore,
    /// Activity UUID used for calls we place to the controller (ApplicationReady).
    activity_seed: Uuid,
    /// Seq num to assign to the *next new* outgoing call to the controller.
    call_seq: u32,
    /// Seq num of the current outstanding call, reused unchanged by `tick`'s retries.
    current_call_seq: Option<u32>,
    /// Controller address for outgoing calls, learned from the Connect request's
    /// source address (its IP, PNIO's well-known UDP port).
    controller_addr: Option<SocketAddr>,
    /// The port/interface (PDEV) state, when the device runs LLDP: owned here because
    /// Read/Write serve its records synchronously inside [`Cm::handle_datagram`]; the
    /// device loop reaches it through [`Cm::pdev_mut`].
    pdev: Option<Pdev>,
    /// The records written to indices we do not interpret; kept across ARs.
    #[cfg(feature = "fsim")]
    written: WrittenRecords,
    /// Cached responses, keyed by `(activity, seq_num)`, FIFO eviction at
    /// [`CACHE_CAPACITY`] entries: the PDUs sent for the call (one, or every fragment).
    cache: VecDeque<CachedResponse>,
    /// Fragmented requests being reassembled (bounded; see `rpc::frag`).
    reasm: Reassembler,
    /// The body of the last `fack` received, as parsed (for tests).
    #[cfg(test)]
    last_fack_body: Option<FackBody>,
}

impl Cm {
    /// A fresh Context Manager for `model`, idle (no AR). `activity_seed` is the
    /// activity UUID used for calls this device places to the controller
    /// (ApplicationReady); it should be stable across the device's lifetime.
    pub fn new(model: DeviceModel, activity_seed: Uuid) -> Cm {
        Cm {
            model: model.clone(),
            ar: Ar::new(model),
            im0: Im0::default(),
            im: ImStore::new(),
            activity_seed,
            call_seq: 0,
            current_call_seq: None,
            controller_addr: None,
            pdev: None,
            #[cfg(feature = "fsim")]
            written: WrittenRecords::default(),
            cache: VecDeque::new(),
            reasm: Reassembler::new(),
            #[cfg(test)]
            last_fack_body: None,
        }
    }

    /// The AR's current lifecycle state.
    pub fn state(&self) -> ArState {
        self.ar.state()
    }

    /// The current AR's negotiated context (parameters, layout, ...), if one is established.
    pub fn context(&self) -> Option<&ArContext> {
        self.ar.context()
    }

    /// The next time the caller must call [`Cm::tick`] (a pending timeout), or `None`
    /// if nothing is outstanding.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.ar.next_deadline()
    }

    /// Replace the device identity answered by I&M0 reads and the writable I&M1-3
    /// store (e.g. once loaded from config/a backing file at startup). Until called,
    /// `Cm` answers with `Im0::default()` and blank I&M1-3 records.
    pub fn set_im(&mut self, im0: Im0, store: ImStore) {
        self.im0 = im0;
        self.im = store;
    }

    /// The current I&M1-3 store (e.g. so the application can read back tag
    /// function/location after a controller Write).
    pub fn im_store(&self) -> &ImStore {
        &self.im
    }

    /// The records the controller wrote to indices `pnio` does not interpret.
    #[cfg(feature = "fsim")]
    pub(crate) fn written_records(&self) -> &WrittenRecords {
        &self.written
    }

    /// The I&M1-3 store, for ResetToFactory.
    pub fn im_store_mut(&mut self) -> &mut ImStore {
        &mut self.im
    }

    /// Rename the device for the PNIO side: the record model's station name and the
    /// ARServerBlock of the next Connect (an established AR keeps its cached Connect
    /// response).
    pub fn set_station_name(&mut self, name: &str) {
        self.model.station_name = name.to_string();
        self.ar.set_station_name(name);
    }

    /// Install (or remove) the port/interface (PDEV) state whose records Read and
    /// Write serve. Without one, PDEV reads answer "invalid index" and PDEV writes are
    /// accepted without being stored (the lenient rule for indices we do not
    /// interpret).
    pub fn set_pdev(&mut self, pdev: Option<Pdev>) {
        self.pdev = pdev;
    }

    /// The port/interface (PDEV) state, if installed.
    pub fn pdev(&self) -> Option<&Pdev> {
        self.pdev.as_ref()
    }

    /// The port/interface (PDEV) state, if installed, for the device loop's LLDP
    /// receive and timer handling.
    pub fn pdev_mut(&mut self) -> Option<&mut Pdev> {
        self.pdev.as_mut()
    }

    /// Parse one incoming UDP datagram and drive the AR machine, returning the PDUs to
    /// send and the AR notifications to report. RPC envelope errors ([`RpcHeader::parse`],
    /// [`NdrRequest::parse`]/[`NdrResponse::parse`], a foreign interface UUID) propagate to
    /// the caller to log and drop; PNIO-block-level parse failures are answered in-band
    /// with the appropriate PNIO status instead.
    ///
    /// Fragmented requests ([`FLAG1_FRAG`](crate::rpc::FLAG1_FRAG)) are reassembled per
    /// `(source IP address, activity, seq_num)` and handled once their last fragment arrives in order; every
    /// fragment that asks for one (no [`FLAG1_NO_FACK`]) and is not the last is answered
    /// with a `fack` PDU, and the response acknowledges the last. A response body longer
    /// than one datagram (1464-byte PDU) is sent as several fragments. A `fack` from the
    /// requester's IP address resends the fragments of a cached response it reports
    /// missing; `ping`
    /// and `ack` are ignored, and a `cancel` drops the call's partial request.
    pub fn handle_datagram(
        &mut self,
        buf: &[u8],
        from: SocketAddr,
        now: Instant,
    ) -> Result<CmOutput, RpcError> {
        let h = RpcHeader::parse(buf)?;
        let mut output = CmOutput::default();

        match h.ptype {
            PacketType::Request | PacketType::Response => {}
            PacketType::Fack => {
                let body = buf.get(RpcHeader::LEN..).unwrap_or_default();
                self.on_fack(&h, body, from, &mut output);
                return Ok(output);
            }
            PacketType::ClCancel => {
                let dropped = self.reasm.cancel(h.activity, h.seq_num);
                log::info!(
                    "controller cancelled RPC call activity {} seq_num {}{}; no cancel_ack sent",
                    h.activity,
                    h.seq_num,
                    if dropped {
                        ", partial request dropped"
                    } else {
                        ""
                    }
                );
                return Ok(output);
            }
            PacketType::Ping | PacketType::Ack => {
                log::debug!(
                    "ignoring DCE-RPC {:?} for activity {} seq_num {}",
                    h.ptype,
                    h.activity,
                    h.seq_num
                );
                return Ok(output);
            }
            _ => {
                log::warn!(
                    "dropping DCE-RPC packet type {:?}, only Request/Response handled",
                    h.ptype
                );
                return Ok(output);
            }
        }

        if h.ptype == PacketType::Response {
            // Only an answer to our ApplicationReady call reaches the AR machine: a call
            // of ours is outstanding, the Response carries our activity, and it comes
            // from the controller's IP address (it answers from a port of its own, not
            // the one we called). The Response's seq_num is not compared with the
            // call's: replay tests built on the captured exchange answer a later call
            // with the captured Response (seq_num 0); see FOLLOWUPS.md.
            let ignored = match (self.current_call_seq, self.controller_addr) {
                (None, _) | (_, None) => Some("no call of ours outstanding"),
                _ if h.activity != self.activity_seed => Some("activity is not ours"),
                (_, Some(c)) if c.ip() != from.ip() => Some("source is not the controller"),
                _ => None,
            };
            if let Some(reason) = ignored {
                log::debug!(
                    "DCE-RPC Response from {from} ignored, {reason}: activity {} seq_num {} \
                     (ours: activity {} seq_num {:?}, controller {:?})",
                    h.activity,
                    h.seq_num,
                    self.activity_seed,
                    self.current_call_seq,
                    self.controller_addr
                );
                return Ok(output);
            }
            log::debug!(
                "DCE-RPC Response from {from} accepted: activity {} seq_num {} (our call \
                 seq_num {:?}, controller {:?})",
                h.activity,
                h.seq_num,
                self.current_call_seq,
                self.controller_addr
            );
            // FRAG | LAST_FRAG with frag_num 0 is a complete single-fragment PDU.
            if h.is_fragment() && !(h.frag_num == 0 && h.is_last_fragment()) {
                log::warn!(
                    "dropping fragmented DCE-RPC Response (frag_num {}): the controller's \
                     answers to our own calls are expected in one datagram",
                    h.frag_num
                );
                return Ok(output);
            }
            // The controller answering our ApplicationReady call: the body is the
            // `frag_len` bytes after the header (`RpcHeader::parse` guarantees the header).
            let body = h.fragment_body(buf)?;
            let (n, _blocks) = NdrResponse::parse(body, h.drep)?;
            let actions = self.ar.on(
                Event::AppReadyRsp {
                    status: PnioStatus(n.status),
                },
                now,
            );
            self.apply(actions, None, false, now, &mut output);
            return Ok(output);
        }

        if h.interface != PNIO_DEVICE_INTERFACE {
            return Err(RpcError::BadInterface(h.interface));
        }

        let cache_key = (h.activity, h.seq_num);
        if let Some((requester, req_last_frag)) = self.cache_lookup(&cache_key) {
            if requester.ip() != from.ip() {
                log::debug!(
                    "request from {from} names call activity {} seq_num {} answered to \
                     {requester}: ignored",
                    h.activity,
                    h.seq_num
                );
                return Ok(output);
            }
            if h.is_fragment() && !h.is_last_fragment() {
                // A late copy of a fragment of a call already answered: acknowledge it
                // again (if asked) with the highest fragment received in order, i.e. the
                // last fragment of the completed request (the same rule as a fack during
                // reassembly), so the sender has nothing left to resend; only the last
                // fragment re-triggers the response.
                log::debug!(
                    "fragment {} from {from} of answered call activity {} seq_num {} \
                     (requester {requester}) received again",
                    h.frag_num,
                    h.activity,
                    h.seq_num
                );
                if h.wants_fack() {
                    self.push_fack(&h, req_last_frag, from, &mut output);
                }
                return Ok(output);
            }
            log::debug!(
                "cache hit from {from} for activity {} seq_num {} (requester {requester}): \
                 resending cached response",
                h.activity,
                h.seq_num
            );
            let pdus = self.cache_resend(&cache_key, 0);
            output
                .send
                .extend(pdus.into_iter().map(|bytes| Outgoing { bytes, to: from }));
            return Ok(output);
        }

        let reassembled;
        // `frag_num` of the request's last fragment (0 when it came unfragmented).
        let mut req_last_frag = 0;
        let body = if h.is_fragment() {
            let frag = h.fragment_body(buf)?;
            log::debug!(
                "RPC request fragment from {from}: activity {} seq_num {} opnum {} frag_num {} \
                 last {} len {} fack requested {}",
                h.activity,
                h.seq_num,
                h.opnum,
                h.frag_num,
                h.is_last_fragment(),
                frag.len(),
                h.wants_fack()
            );
            match self.reasm.accept_from(&h, frag, from.ip(), now) {
                FragOutcome::Pending { fack } => {
                    if let Some(n) = fack {
                        self.push_fack(&h, n, from, &mut output);
                    }
                    return Ok(output);
                }
                FragOutcome::Dropped { reason } => {
                    log::warn!(
                        "dropping fragment {} of RPC call activity {} seq_num {}: {reason}",
                        h.frag_num,
                        h.activity,
                        h.seq_num
                    );
                    return Ok(output);
                }
                FragOutcome::Complete { body, fragments } => {
                    log::debug!(
                        "RPC request reassembled: activity {} seq_num {} opnum {}, \
                         {fragments} fragments, {} bytes",
                        h.activity,
                        h.seq_num,
                        h.opnum,
                        body.len()
                    );
                    req_last_frag = fragments.saturating_sub(1);
                    reassembled = body;
                    &reassembled[..]
                }
            }
        } else {
            self.reasm.note_request(h.activity, h.seq_num);
            &buf[RpcHeader::LEN..]
        };

        let (req, blocks) = NdrRequest::parse(body, h.drep)?;

        let actions = match Opnum::from_u16(h.opnum) {
            Some(Opnum::Connect) => {
                let actions = match ConnectReq::parse(blocks) {
                    Ok(req) => self.ar.on(Event::ConnectReq(req), now),
                    Err(status) => respond(status),
                };
                // Remember the controller's address (PrmEnd, later on the same AR, needs
                // it to place the ApplicationReady call, and `tick`'s retries need it with
                // no request in hand at all), and drop any stale outstanding-call seq_num,
                // whenever this Connect actually (re-)established the AR: the nominal
                // Idle -> Connected path, or a controller-reconnect takeover (`Ar` aborts
                // the stale AR and re-establishes a new one within the same `on()` call, so
                // both `Notify`s appear in `actions`). A stray Connect from another host
                // while an AR already exists (refused with `connect_ar_already_exists`) or
                // a rejected/malformed one produces no `Notify { state: Connected, .. }`
                // and must not redirect the real AR's outgoing calls.
                if actions.iter().any(|a| {
                    matches!(
                        a,
                        Action::Notify {
                            state: ArState::Connected,
                            ..
                        }
                    )
                }) {
                    self.controller_addr = Some(SocketAddr::new(from.ip(), PNIO_UDP_PORT));
                    log::debug!(
                        "controller address set to {} by the Connect request from {from} \
                         (activity {} seq_num {})",
                        SocketAddr::new(from.ip(), PNIO_UDP_PORT),
                        h.activity,
                        h.seq_num
                    );
                    // `call_seq` is NOT reset here: it's scoped to `activity_seed`, which
                    // is fixed for the device's lifetime, not per-AR. DCE-RPC CL duplicate
                    // detection is per `(activity, seq_num)` with a monotonically
                    // increasing seq_num — the same rule our own response cache relies on
                    // — so restarting it at 0 on a reconnect would re-send `(activity_seed,
                    // 0)`, a pair the controller already completed for the previous AR, and
                    // risk being discarded as a duplicate.
                    self.current_call_seq = None;
                }
                actions
            }
            // The AR machine decides whether the Write is accepted at all (foreign
            // ar_uuid, wrong state, record cap); an accepted one comes back as
            // `Action::WriteAccepted` and `apply` answers it per record.
            Some(Opnum::Write) => match WriteReq::parse(blocks) {
                Ok(req) => self.ar.on(Event::WriteReq(req), now),
                Err(e) => respond(error_status(&e, PnioStatus::write_index_unsupported())),
            },
            Some(Opnum::Control) => match ControlBlock::parse(blocks) {
                Ok(cb) if cb.command == cmd::PRM_END => self.ar.on(Event::PrmEndReq(cb), now),
                Ok(_) => respond(PnioStatus::control_wrong_state()),
                Err(e) => respond(error_status(&e, PnioStatus::control_wrong_state())),
            },
            Some(Opnum::Release) => match ControlBlock::parse(blocks) {
                Ok(cb) => self.ar.on(Event::ReleaseReq(cb), now),
                Err(e) => respond(error_status(&e, PnioStatus::control_wrong_state())),
            },
            // `Read` requires the request's `ar_uuid` to match the established AR
            // (or an established AR to exist at all); `ReadImplicit` skips that
            // check — it's meant to be usable before/without an AR (e.g. the CPU's
            // periodic I&M probes). Both fall back to the PNIORW "invalid index"
            // status for an index/(slot, subslot) we don't serve, rather than
            // `service_unsupported`, so an unrecognized probe decodes sensibly in a
            // trace instead of looking like a Connect-block error.
            Some(Opnum::Read) => match ReadReq::parse(blocks) {
                Ok(req) => self.handle_read(&req, true),
                Err(e) => respond(error_status(&e, PnioStatus::read_index_unsupported())),
            },
            Some(Opnum::ReadImplicit) => match ReadReq::parse(blocks) {
                Ok(req) => self.handle_read(&req, false),
                Err(e) => respond(error_status(&e, PnioStatus::read_index_unsupported())),
            },
            None => respond(PnioStatus::service_unsupported()),
        };

        let ctx = RespondCtx {
            object: h.object,
            interface: h.interface,
            activity: h.activity,
            seq_num: h.seq_num,
            opnum: h.opnum,
            args_max: req.args_max,
            from,
            req_last_frag,
        };
        self.apply(actions, Some((ctx, cache_key)), true, now, &mut output);
        Ok(output)
    }

    /// Drive the AR machine's timers (activity / ApplicationReady retry) and wrap any
    /// resulting retry call or notification.
    pub fn tick(&mut self, now: Instant) -> CmOutput {
        let mut output = CmOutput::default();
        self.reasm.expire(now);
        let actions = self.ar.on(Event::Tick, now);
        self.apply(actions, None, false, now, &mut output);
        output
    }

    /// Force the AR to `Idle` for an externally-observed `reason` (e.g. the RT
    /// runner's consumer watchdog expiring), mapping the resulting actions exactly
    /// like [`Cm::tick`] does. A no-op (no `Notify`) if the AR is already `Idle`.
    pub fn abort(&mut self, reason: AbortReason, now: Instant) -> CmOutput {
        let mut output = CmOutput::default();
        let actions = self.ar.on(Event::Abort(reason), now);
        self.apply(actions, None, false, now, &mut output);
        output
    }

    /// Turn a batch of `Ar` actions into `CmOutput`: build+cache a Response PDU for each
    /// `Respond` (and for each `WriteAccepted`, once its records are applied and their
    /// statuses known), build a Request PDU to the controller for each `CallController`
    /// (`call_is_new` selects a fresh call sequence number vs. reusing the outstanding
    /// one, for `tick`'s retries), and forward `Notify`s unchanged.
    fn apply(
        &mut self,
        actions: Vec<Action>,
        resp_ctx: Option<(RespondCtx, (Uuid, u32))>,
        call_is_new: bool,
        now: Instant,
        output: &mut CmOutput,
    ) {
        for action in actions {
            match action {
                Action::Respond { status, blocks } => {
                    self.respond_pdu(&resp_ctx, status, blocks, output)
                }
                Action::WriteAccepted { req } => {
                    let (statuses, pdev_actions) = self.write_statuses(&req.records, now);
                    output.pdev.extend(pdev_actions);
                    let blocks = build_write_res(&req, &statuses);
                    self.respond_pdu(&resp_ctx, PnioStatus::OK, blocks, output);
                }
                Action::CallController { blocks } => {
                    let to = self
                        .controller_addr
                        .expect("controller_addr set at Connect before any AR can reach PrmEnd");
                    let pdu = self.build_call_pdu(blocks, call_is_new);
                    output.send.push(Outgoing { bytes: pdu, to });
                }
                Action::Notify { state, reason } => output.notify.push((state, reason)),
            }
        }
    }

    /// Build, cache and queue the Response PDUs (one, or every fragment) answering the
    /// request in `resp_ctx`.
    fn respond_pdu(
        &mut self,
        resp_ctx: &Option<(RespondCtx, (Uuid, u32))>,
        status: PnioStatus,
        blocks: Vec<u8>,
        output: &mut CmOutput,
    ) {
        match resp_ctx {
            Some((ctx, cache_key)) => {
                let pdus = build_response_pdus(ctx, status, blocks);
                if pdus.len() > 1 {
                    log::debug!(
                        "RPC response for activity {} seq_num {} sent in {} fragments, \
                         {} bytes",
                        ctx.activity,
                        ctx.seq_num,
                        pdus.len(),
                        pdus.iter().map(|p| p.len() - RpcHeader::LEN).sum::<usize>()
                    );
                }
                self.cache_insert(CachedResponse {
                    key: *cache_key,
                    requester: ctx.from,
                    req_last_frag: ctx.req_last_frag,
                    next_serial: u16::try_from(pdus.len()).unwrap_or(u16::MAX),
                    pdus: pdus.clone(),
                });
                output.send.extend(pdus.into_iter().map(|bytes| Outgoing {
                    bytes,
                    to: ctx.from,
                }));
            }
            None => {
                log::warn!("Respond action with no request context; dropping");
            }
        }
    }

    /// Statuses for a Write's records, computed by `Cm` after the AR accepted the
    /// Write (one per record, in order), and the PDEV actions storing them caused.
    /// The `MultipleWrite` container is OK; I&M1-3 and PDEV records answer their own
    /// store's verdict; any other index — PDEV ones too when no [`Pdev`] is installed —
    /// is accepted as is (lenient on indices we do not interpret: a device without
    /// LLDP keeps answering the CPU's Connect-phase `0x8071` OK, as before PDEV
    /// existed).
    fn write_statuses(
        &mut self,
        records: &[Record],
        now: Instant,
    ) -> (Vec<PnioStatus>, Vec<PdevAction>) {
        use crate::pdev::records::index;
        let mut actions = Vec::new();
        let statuses = records
            .iter()
            .map(|r| match r.index {
                INDEX_MULTIPLE_WRITE => PnioStatus::OK,
                INDEX_IM1..=INDEX_IM3 => write_im_record(r, &self.model, &mut self.im),
                index::PD_PORT_DATA_CHECK
                | index::PD_PORT_DATA_ADJUST
                | index::PD_INTERFACE_ADJUST => match self.pdev.as_mut() {
                    None => PnioStatus::OK,
                    Some(p) => write_pdev_record(p, r, now, &mut actions),
                },
                _ => {
                    // Answered OK whether kept or not.
                    #[cfg(feature = "fsim")]
                    if self.model.find(r.slot, r.subslot).is_some()
                        && !self.written.store(r.slot, r.subslot, r.index, &r.data)
                    {
                        log::warn!(
                            "record written to slot {} subslot {:#x} index {:#x} ({} octets) \
                             not kept: over {WRITTEN_RECORD_MAX_LEN} octets, or \
                             {WRITTEN_RECORD_MAX_COUNT} other indices already kept",
                            r.slot,
                            r.subslot,
                            r.index,
                            r.data.len()
                        );
                    }
                    PnioStatus::OK
                }
            })
            .collect();
        (statuses, actions)
    }

    /// Build the ApplicationReady request PDU: fresh call (`is_new`) advances
    /// `call_seq` and remembers it as the outstanding call; a retry reuses it unchanged.
    ///
    /// The request is always sent as one PDU: a body longer than one fragment carries
    /// (a large `ModuleDiffBlock`) is logged, not fragmented.
    fn build_call_pdu(&mut self, blocks: Vec<u8>, is_new: bool) -> Vec<u8> {
        let body_len = NdrRequest::LEN + blocks.len();
        if body_len > MAX_FRAG_BODY {
            log::warn!(
                "ApplicationReady request body is {body_len} bytes, more than one fragment \
                 carries ({MAX_FRAG_BODY}); it is sent unfragmented and may not be received"
            );
        }
        let object = self
            .ar
            .context()
            .expect("ctx present for CallController action")
            .params
            .initiator_object_uuid;
        let seq_num = if is_new {
            let seq_num = self.call_seq;
            self.call_seq += 1;
            self.current_call_seq = Some(seq_num);
            seq_num
        } else {
            self.current_call_seq
                .expect("retry call with no prior new call")
        };
        let header = RpcHeader {
            ptype: PacketType::Request,
            flags1: FLAG1_IDEMPOTENT,
            flags2: 0,
            drep: Drep::BIG,
            serial_hi: 0,
            object,
            interface: PNIO_CONTROLLER_INTERFACE,
            activity: self.activity_seed,
            server_boot: 0,
            if_version: 1,
            seq_num,
            opnum: Opnum::Control.to_u16(),
            ihint: 0xffff,
            ahint: 0xffff,
            frag_len: body_len as u16,
            frag_num: 0,
            auth_proto: 0,
            serial_lo: 0,
        };
        let ndr = NdrRequest::for_blocks(RPC_ARGS_MAX, blocks.len() as u32);
        let mut pdu = Vec::with_capacity(RpcHeader::LEN + NdrRequest::LEN + blocks.len());
        header.write(&mut pdu);
        ndr.write(&mut pdu, Drep::BIG);
        pdu.extend_from_slice(&blocks);
        pdu
    }

    /// Serve a Read or ReadImplicit request: `check_ar` gates the AR-uuid check
    /// (`Read` requires it to match the established AR; `ReadImplicit` skips it).
    fn handle_read(&self, req: &ReadReq, check_ar: bool) -> Vec<Action> {
        if check_ar {
            let matches_ar = match self.ar.context() {
                Some(ctx) => ctx.params.ar_uuid == req.ar_uuid,
                None => false,
            };
            if !matches_ar {
                return respond(PnioStatus::read_wrong_ar());
            }
        }
        let ctx = RecordCtx {
            model: &self.model,
            im0: &self.im0,
            im: &self.im,
            pdev: self.pdev.as_ref(),
            #[cfg(feature = "fsim")]
            written: &self.written,
        };
        match read_record(req, &ctx) {
            Some(data) => respond_ok(build_read_res(req, &data)),
            None => respond(PnioStatus::read_index_unsupported()),
        }
    }

    /// The requester's address and the request's last `frag_num` of the cached call `key`.
    fn cache_lookup(&self, key: &(Uuid, u32)) -> Option<(SocketAddr, u16)> {
        self.cache
            .iter()
            .find(|c| c.key == *key)
            .map(|c| (c.requester, c.req_last_frag))
    }

    /// Copies of the PDUs cached for `key`, from index `from` on, for a resend. Every
    /// transmission of a fragment of a fragmented response gets a new serial number (the
    /// call's next one); a single PDU is resent unchanged, byte for byte.
    fn cache_resend(&mut self, key: &(Uuid, u32), from: usize) -> Vec<Vec<u8>> {
        let Some(c) = self.cache.iter_mut().find(|c| c.key == *key) else {
            return Vec::new();
        };
        let fragmented = c.pdus.len() > 1;
        let mut out = Vec::new();
        for pdu in c.pdus.iter().skip(from) {
            let mut pdu = pdu.clone();
            if fragmented {
                set_serial(&mut pdu, c.next_serial);
                c.next_serial = c.next_serial.wrapping_add(1);
            }
            out.push(pdu);
        }
        out
    }

    fn cache_insert(&mut self, entry: CachedResponse) {
        if self.cache.len() >= CACHE_CAPACITY {
            self.cache.pop_front();
        }
        self.cache.push_back(entry);
    }

    /// Queue a `fack` for the request fragment `h`, acknowledging `frag_num`.
    fn push_fack(&self, h: &RpcHeader, frag_num: u16, to: SocketAddr, output: &mut CmOutput) {
        log::debug!(
            "RPC fack sent to {to}: activity {} seq_num {} frag_num {:#06x} serial {}",
            h.activity,
            h.seq_num,
            frag_num,
            h.serial()
        );
        output.send.push(Outgoing {
            bytes: fack_pdu(h, frag_num),
            to,
        });
    }

    /// A `fack` from the controller for one of our fragmented responses: resend the
    /// fragments after the highest one it reports holding in order (all of them for
    /// `0xFFFF`). A fack for an unknown call, an unfragmented response, or one that
    /// reports everything received changes nothing; so does a fack from any IP address
    /// other than the requester's (see [`CachedResponse`]).
    fn on_fack(&mut self, h: &RpcHeader, body: &[u8], from: SocketAddr, output: &mut CmOutput) {
        let parsed = FackBody::parse(body, h.drep);
        #[cfg(test)]
        {
            self.last_fack_body = parsed;
        }
        match parsed {
            Some(b) => log::debug!(
                "fack from {from}: activity {} seq_num {} frag_num {:#06x}, body vers {} \
                 window {} max_tsdu {} max_frag_size {} serial {} selack_len {}",
                h.activity,
                h.seq_num,
                h.frag_num,
                b.vers,
                b.window_size,
                b.max_tsdu,
                b.max_frag_size,
                b.serial_num,
                b.selack_len
            ),
            None => log::debug!(
                "fack from {from}: activity {} seq_num {} frag_num {:#06x}, no body",
                h.activity,
                h.seq_num,
                h.frag_num
            ),
        }
        let key = (h.activity, h.seq_num);
        let Some((requester, _)) = self.cache_lookup(&key) else {
            log::debug!(
                "fack from {from} for unknown call activity {} seq_num {} ignored",
                h.activity,
                h.seq_num
            );
            return;
        };
        if requester.ip() != from.ip() {
            log::debug!(
                "fack from {from} for call activity {} seq_num {} answered to {requester}: \
                 ignored",
                h.activity,
                h.seq_num
            );
            return;
        }
        let n = self
            .cache
            .iter()
            .find(|c| c.key == key)
            .map_or(0, |c| c.pdus.len());
        let resend_from = if h.frag_num == FACK_NONE {
            0
        } else {
            usize::from(h.frag_num) + 1
        };
        if n <= 1 || resend_from >= n {
            log::debug!(
                "fack from {from} for activity {} seq_num {} frag_num {:#06x} (requester \
                 {requester}): nothing to resend",
                h.activity,
                h.seq_num,
                h.frag_num
            );
            return;
        }
        log::debug!(
            "fack from {from} for activity {} seq_num {} frag_num {:#06x} (requester \
             {requester}): resending response fragments {resend_from}..{n}",
            h.activity,
            h.seq_num,
            h.frag_num,
        );
        let pdus = self.cache_resend(&key, resend_from);
        output
            .send
            .extend(pdus.into_iter().map(|bytes| Outgoing { bytes, to: from }));
    }
}

/// Build the Response PDU(s) for a request's [`Action::Respond`]: an OK status echoes the
/// blocks, any other status answers with no blocks (the NDR header still carries the
/// request's `args_max` in `max_count`, matching p-net's convention). One PDU when the
/// body fits a 1464-byte datagram, otherwise its fragments (see `rpc::frag`).
fn build_response_pdus(ctx: &RespondCtx, status: PnioStatus, blocks: Vec<u8>) -> Vec<Vec<u8>> {
    let out_blocks = if status.is_ok() { blocks } else { Vec::new() };
    let header = RpcHeader {
        ptype: PacketType::Response,
        flags1: FLAG1_IDEMPOTENT | FLAG1_NO_FACK,
        flags2: 0,
        drep: Drep::BIG,
        serial_hi: 0,
        object: ctx.object,
        interface: ctx.interface,
        activity: ctx.activity,
        server_boot: 0,
        if_version: 1,
        seq_num: ctx.seq_num,
        opnum: ctx.opnum,
        ihint: 0xffff,
        ahint: 0xffff,
        frag_len: 0, // set per PDU by `fragment_pdus`
        frag_num: 0,
        auth_proto: 0,
        serial_lo: 0,
    };
    let ndr = if status.is_ok() {
        NdrResponse::ok(ctx.args_max, out_blocks.len() as u32)
    } else {
        NdrResponse::error(status.to_u32(), ctx.args_max)
    };
    let mut body = Vec::with_capacity(NdrResponse::LEN + out_blocks.len());
    ndr.write(&mut body, Drep::BIG);
    body.extend_from_slice(&out_blocks);
    fragment_pdus(&header, &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cm::model::DeviceModel;
    use crate::eth::MacAddr;
    use crate::im::SwRevision;
    use crate::rpc::Uuid;
    use crate::testutil::{golden, golden_alarm, RPC_OFF};
    use crate::testutil::{synthetic_check_record, synthetic_read_req, synthetic_write_record};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::Instant;

    /// Replace every 16-byte window of `bytes` matching `old`'s wire encoding
    /// (PNIO blocks are always big-endian, regardless of the surrounding RPC
    /// `drep`) with `new`'s.
    fn retag_ar_uuid(mut bytes: Vec<u8>, old: Uuid, new: Uuid) -> Vec<u8> {
        let mut old_b = Vec::new();
        old.write(&mut old_b, Drep::BIG);
        let mut new_b = Vec::new();
        new.write(&mut new_b, Drep::BIG);
        let mut i = 0;
        while i + 16 <= bytes.len() {
            if bytes[i..i + 16] == old_b[..] {
                bytes[i..i + 16].copy_from_slice(&new_b);
            }
            i += 1;
        }
        bytes
    }

    const MAC: MacAddr = MacAddr([0x8c, 0xf3, 0x19, 0xcd, 0x19, 0xf8]);
    fn cpu() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 16, 2, 100)), 54766)
    }
    fn cpu_cm() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 16, 2, 100)), 34964)
    }
    fn cm() -> Cm {
        Cm::new(
            DeviceModel::pnet_sample(MAC),
            Uuid::parse_str("14af198a-1234-1056-8079-8cf319cd19f8").unwrap(),
        )
    }
    fn pdu(name: &str) -> Vec<u8> {
        golden(name)[RPC_OFF..].to_vec()
    }

    #[test]
    fn full_exchange_is_byte_exact_including_rpc_headers() {
        let mut cm = cm();
        let now = Instant::now();
        let o = cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].bytes, pdu("connect_res"));
        assert_eq!(o.send[0].to, cpu());
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
        let o = cm.handle_datagram(&pdu("write_req"), cpu(), now).unwrap();
        assert_eq!(o.send[0].bytes, pdu("write_res"));
        let o = cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        assert_eq!(o.send[0].bytes, pdu("prmend_res"));
        assert_eq!(o.send[1].bytes, pdu("appready_req"));
        assert_eq!(o.send[1].to, cpu_cm());
        assert_eq!(cm.state(), ArState::AppReadySent);
        let o = cm
            .handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert!(o.send.is_empty());
        assert_eq!(o.notify, vec![(ArState::Data, None)]);
        assert_eq!(cm.state(), ArState::Data);
    }

    #[test]
    fn legacy_startup_response_recalculates_rpc_and_ndr_lengths() {
        let mut cm = cm();
        let now = Instant::now();
        let mut req = pdu("connect_req");
        // ARBlockReq.ARProperties at PDU offset 148..152.
        req[148..152].copy_from_slice(&0x0000_0011u32.to_be_bytes());
        let o = cm.handle_datagram(&req, cpu(), now).unwrap();
        assert_eq!(o.send.len(), 1);
        let h = RpcHeader::parse(&o.send[0].bytes).unwrap();
        assert_eq!(h.frag_len as usize, NdrResponse::LEN + 70);
        let (n, blocks) =
            NdrResponse::parse(&o.send[0].bytes[RpcHeader::LEN..], Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());
        assert_eq!((n.args_len, n.actual_count), (70, 70));
        assert_eq!(n.max_count, 557);
        assert_eq!(blocks.len(), 70);
        let types: Vec<u16> = BlockHeader::read_all(blocks)
            .unwrap()
            .into_iter()
            .map(|(bh, _)| bh.block_type)
            .collect();
        assert!(!types.contains(&ty::AR_SERVER_BLOCK_RES));
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
    }

    #[test]
    fn retransmitted_request_gets_cached_response() {
        let mut cm = cm();
        let now = Instant::now();
        let first = cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        let again = cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        assert_eq!(again.send[0].bytes, first.send[0].bytes);
        assert!(again.notify.is_empty());
    }

    #[test]
    fn stray_connect_does_not_redirect_app_ready() {
        let mut cm = cm();
        let now = Instant::now();
        let o = cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);

        // Same Connect request bytes, but from a different host, with a different AR
        // UUID, initiator object UUID, and seq_num (so it's a distinct RPC call, not
        // a cached-response retransmit, and not a same-initiator reconnect either):
        // the AR is already `Connected`, so this must be refused without touching
        // `controller_addr`.
        let mut stray = pdu("connect_req");
        stray[64] = 1; // seq_num (LE low byte): 0 -> 1
        stray[108..124].copy_from_slice(&[0x11; 16]); // ARBlockReq.ARUUID
        stray[132..148].copy_from_slice(&[0x22; 16]); // ARBlockReq.InitiatorObjectUUID
        let stray_from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 16, 2, 77)), 40000);
        let o = cm.handle_datagram(&stray, stray_from, now).unwrap();
        let (n, _) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert_eq!(
            PnioStatus(n.status),
            PnioStatus::connect_ar_already_exists()
        );
        assert_eq!(cm.state(), ArState::Connected);

        // The real AR's ApplicationReady call (via PrmEnd) must still go to the real
        // controller, not to the stray host.
        let o = cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        assert_eq!(o.send[1].bytes, pdu("appready_req"));
        assert_eq!(o.send[1].to, cpu_cm());
    }

    #[test]
    fn unsupported_opnum_gets_error_status_response() {
        let mut cm = cm();
        let mut read = pdu("prmend_req");
        read[68] = 2; // opnum Read (LE low byte)
        let o = cm.handle_datagram(&read, cpu(), Instant::now()).unwrap();
        let h = crate::rpc::RpcHeader::parse(&o.send[0].bytes).unwrap();
        assert_eq!(h.ptype, crate::rpc::PacketType::Response);
        assert_eq!(h.opnum, 2);
        let (n, blocks) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert_eq!(PnioStatus(n.status), PnioStatus::read_index_unsupported());
        assert!(blocks.is_empty());
    }

    #[test]
    fn unknown_opnum_gets_service_unsupported_status() {
        let mut cm = cm();
        let mut bad = pdu("prmend_req");
        bad[68] = 99; // opnum unmapped by Opnum::from_u16 (LE low byte)
        let o = cm.handle_datagram(&bad, cpu(), Instant::now()).unwrap();
        let (n, blocks) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert_eq!(PnioStatus(n.status), PnioStatus::service_unsupported());
        assert!(blocks.is_empty());
    }

    #[test]
    fn rejected_connect_has_error_status_and_no_blocks() {
        let mut cm = Cm::new(DeviceModel::pnet_sample(MAC), Uuid::NIL);
        let mut req = pdu("connect_req");
        // ARBlockReq.ARType at PDU offset 106..108: 6 is not an IOCARSingle.
        req[106..108].copy_from_slice(&6u16.to_be_bytes());
        let o = cm.handle_datagram(&req, cpu(), Instant::now()).unwrap();
        let (n, blocks) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert_eq!(
            PnioStatus(n.status),
            PnioStatus::connect_reject(ConnectBlock::ArBlock, ar_field::AR_TYPE)
        );
        assert_eq!(
            n.status, 0xdb81_0104,
            "what the controller's diagnostics decode"
        );
        assert!(blocks.is_empty());
        assert_eq!(cm.state(), ArState::Idle);
    }

    #[test]
    fn truncated_connect_blocks_get_args_length_invalid() {
        let mut cm = cm();
        // Cut 4 bytes off the last block's body and re-wrap the blocks in consistent
        // RPC/NDR headers: only the PNIO blocks are now inconsistent.
        let good = pdu("connect_req");
        let mut hdr = RpcHeader::parse(&good).unwrap();
        let (ndr, blocks) = NdrRequest::parse(&good[RpcHeader::LEN..], hdr.drep).unwrap();
        let cut = &blocks[..blocks.len() - 4];
        hdr.frag_len = (NdrRequest::LEN + cut.len()) as u16;
        let mut bad = Vec::new();
        hdr.write(&mut bad);
        NdrRequest::for_blocks(ndr.args_max, cut.len() as u32).write(&mut bad, hdr.drep);
        bad.extend_from_slice(cut);
        let o = cm.handle_datagram(&bad, cpu(), Instant::now()).unwrap();
        let (n, blocks) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert_eq!(
            PnioStatus(n.status),
            PnioStatus::connect_reject_cmrpc(CmrpcReason::ArgsLengthInvalid)
        );
        assert!(blocks.is_empty());
        assert_eq!(cm.state(), ArState::Idle);
    }

    #[test]
    fn wrong_interface_and_garbage_are_errors_not_panics() {
        let mut cm = cm();
        let mut bad = pdu("connect_req");
        bad[24] = 0xff;
        assert!(matches!(
            cm.handle_datagram(&bad, cpu(), Instant::now()),
            Err(RpcError::BadInterface(_))
        ));
        assert!(matches!(
            cm.handle_datagram(&[1, 2, 3], cpu(), Instant::now()),
            Err(RpcError::TooShort { .. })
        ));
    }

    #[test]
    fn reconnect_updates_controller_addr() {
        let mut cm = cm();
        let now = Instant::now();
        let o = cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
        cm.handle_datagram(&pdu("write_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        let o = cm
            .handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert_eq!(o.notify, vec![(ArState::Data, None)]);
        assert_eq!(cm.state(), ArState::Data);

        // Same AR (ARUUID unchanged), new SessionKey, from a new source port and a
        // fresh RPC call (new seq_num — the bench also gets a new activity UUID;
        // seq_num alone is enough here to not collide with the cached responses of
        // the exchange above, which used 0/1/2 on this same activity) — as the CPU
        // does on the bench after it aborts and re-Identifies. ARBlockReq starts at
        // PDU offset 108 (ARUUID, 16 bytes), so SessionKey is at [124..126].
        let mut reconnect = pdu("connect_req");
        reconnect[64] = 3; // seq_num (LE low byte): 0 -> 3, a new RPC call
        reconnect[124..126].copy_from_slice(&5u16.to_be_bytes());
        let reconnect_from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 16, 2, 100)), 54800);
        let o = cm.handle_datagram(&reconnect, reconnect_from, now).unwrap();
        assert_eq!(
            o.notify,
            vec![
                (ArState::Idle, Some(AbortReason::ControllerReconnect)),
                (ArState::Connected, None),
            ]
        );
        assert_eq!(o.send.len(), 1);
        let (n, _) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());

        // A PrmEnd on the reconnected AR (again a fresh RPC call, not a retransmit of
        // the first one already cached above) must place the ApplicationReady call
        // to the controller address captured by the takeover. The reconnect's source
        // IP matches the original controller's, so the address itself is unchanged
        // here — but this exercises the takeover code path (not the stale
        // `was_idle` guard it replaces) that sets `controller_addr`.
        let mut prmend = pdu("prmend_req");
        prmend[64] = 4; // seq_num (LE low byte): 2 -> 4, a new RPC call
                        // A real controller's PrmEnd carries the SessionKey it just negotiated (5),
                        // not the golden capture's original one (2); SessionKey is at the same
                        // [124..126] offset as in ARBlockReq (see the reconnect above).
        prmend[124..126].copy_from_slice(&5u16.to_be_bytes());
        let o = cm.handle_datagram(&prmend, cpu(), now).unwrap();
        assert_eq!(o.send[1].to, cpu_cm());
        // `call_seq` is scoped to the device's fixed `activity_seed`, not to the AR,
        // so it must keep counting up across the reconnect rather than restarting at
        // 0 (which would resend the RPC-CL pair `(activity_seed, 0)` the controller
        // already completed for the first AR). The call is therefore identical to
        // the golden ApplicationReady request everywhere except `seq_num` (bytes
        // [64..68], big-endian on our own outgoing calls, which is 1, not 0) and
        // SessionKey (bytes [124..126]): the ApplicationReady call is built from the
        // AR's own context — the reconnected session (5) — not from the PrmEnd
        // request that triggered it.
        let mut expected = pdu("appready_req");
        expected[124..126].copy_from_slice(&5u16.to_be_bytes());
        assert_eq!(o.send[1].bytes[..64], expected[..64]);
        assert_eq!(o.send[1].bytes[68..124], expected[68..124]);
        assert_eq!(o.send[1].bytes[126..], expected[126..]);
        assert_eq!(
            u32::from_be_bytes(o.send[1].bytes[64..68].try_into().unwrap()),
            1
        );
    }

    // -----------------------------------------------------------------------
    // DCE-RPC fragmentation: a controller that fragments its requests (e.g. the
    // Connect of a device with about 30 submodules) and long responses.
    // -----------------------------------------------------------------------

    fn fragment(pdu: &[u8], sizes: &[usize], no_fack: bool) -> Vec<Vec<u8>> {
        crate::testutil::fragment_request(pdu, sizes, no_fack)
    }

    /// Asserts `o` is exactly one fack for `req` acknowledging `frag_num`, sent to `to`.
    fn assert_fack(o: &CmOutput, req: &[u8], frag_num: u16, to: SocketAddr) {
        assert_eq!(o.send.len(), 1, "one fack expected");
        assert_eq!(o.send[0].to, to);
        let rh = RpcHeader::parse(req).unwrap();
        let h = RpcHeader::parse(&o.send[0].bytes).unwrap();
        assert_eq!(h.ptype, PacketType::Fack);
        assert_eq!(
            (h.activity, h.seq_num, h.frag_num),
            (rh.activity, rh.seq_num, frag_num)
        );
        assert_eq!(h.serial(), rh.serial());
        assert!(o.notify.is_empty());
    }

    #[test]
    fn connect_in_two_fragments_is_facked_then_answered_byte_exact() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[300], false);
        assert_eq!(frags.len(), 2);
        let o = cm.handle_datagram(&frags[0], cpu(), now).unwrap();
        assert_fack(&o, &frags[0], 0, cpu());
        assert_eq!(cm.state(), ArState::Idle);
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        // The reassembled Connect is answered exactly like the unfragmented capture.
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].bytes, pdu("connect_res"));
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
    }

    #[test]
    fn connect_in_three_fragments_without_fack_requests_sends_no_fack() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[200, 200], true);
        assert_eq!(frags.len(), 3);
        assert!(cm
            .handle_datagram(&frags[0], cpu(), now)
            .unwrap()
            .send
            .is_empty());
        assert!(cm
            .handle_datagram(&frags[1], cpu(), now)
            .unwrap()
            .send
            .is_empty());
        let o = cm.handle_datagram(&frags[2], cpu(), now).unwrap();
        assert_eq!(o.send[0].bytes, pdu("connect_res"));
        assert_eq!(cm.state(), ArState::Connected);
    }

    #[test]
    fn out_of_order_and_duplicate_fragments_are_facked_and_still_reassemble() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[200, 200], false);
        assert_fack(
            &cm.handle_datagram(&frags[0], cpu(), now).unwrap(),
            &frags[0],
            0,
            cpu(),
        );
        // Fragment 2 (last) before 1: not used, fack 0 so fragment 1 is resent.
        assert_fack(
            &cm.handle_datagram(&frags[2], cpu(), now).unwrap(),
            &frags[2],
            0,
            cpu(),
        );
        assert_eq!(cm.state(), ArState::Idle);
        assert_fack(
            &cm.handle_datagram(&frags[1], cpu(), now).unwrap(),
            &frags[1],
            1,
            cpu(),
        );
        // Fragment 0 again: acknowledged again with the highest in-order fragment.
        assert_fack(
            &cm.handle_datagram(&frags[0], cpu(), now).unwrap(),
            &frags[0],
            1,
            cpu(),
        );
        let o = cm.handle_datagram(&frags[2], cpu(), now).unwrap();
        assert_eq!(o.send[0].bytes, pdu("connect_res"));
        assert_eq!(cm.state(), ArState::Connected);
    }

    #[test]
    fn fragments_retransmitted_after_the_answer_get_fack_or_cached_response() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[300], false);
        cm.handle_datagram(&frags[0], cpu(), now).unwrap();
        let first = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        // The whole request again: fragment 0 is acknowledged (not re-reassembled)
        // with the request's last fragment (1), the last fragment gets the cached
        // response, and the AR is not touched.
        assert_fack(
            &cm.handle_datagram(&frags[0], cpu(), now).unwrap(),
            &frags[0],
            1,
            cpu(),
        );
        let again = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(again.send, first.send);
        assert!(again.notify.is_empty());
        assert_eq!(cm.state(), ArState::Connected);
        // An unfragmented copy of the same call gets the same cached response too.
        let again = cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        assert_eq!(again.send, first.send);
    }

    #[test]
    fn cancel_drops_the_partial_request_and_fack_ping_ack_change_nothing() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[300], false);
        cm.handle_datagram(&frags[0], cpu(), now).unwrap();

        let control = |ptype: PacketType| {
            let mut h = RpcHeader::parse(&frags[0]).unwrap();
            h.ptype = ptype;
            h.flags1 = 0;
            h.frag_num = 0;
            h.frag_len = 0;
            let mut b = Vec::new();
            h.write(&mut b);
            b
        };
        for ptype in [PacketType::Fack, PacketType::Ping, PacketType::Ack] {
            let o = cm.handle_datagram(&control(ptype), cpu(), now).unwrap();
            assert_eq!(o, CmOutput::default(), "{ptype:?}");
        }
        // The reassembly survived those: the last fragment completes it...
        let mut probe = cm_clone_by_replay(&frags[..1], now);
        let o = probe.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
        // ...whereas after a cancel it no longer has fragment 0: fack 0xFFFF, no AR.
        let o = cm
            .handle_datagram(&control(PacketType::ClCancel), cpu(), now)
            .unwrap();
        assert_eq!(o, CmOutput::default());
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_fack(&o, &frags[1], 0xffff, cpu());
        assert_eq!(cm.state(), ArState::Idle);
    }

    /// A fresh `Cm` fed `pdus` (to probe state without disturbing the original).
    fn cm_clone_by_replay(pdus: &[Vec<u8>], now: Instant) -> Cm {
        let mut cm = cm();
        for p in pdus {
            cm.handle_datagram(p, cpu(), now).unwrap();
        }
        cm
    }

    #[test]
    fn a_partial_request_times_out_on_tick() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[300], false);
        cm.handle_datagram(&frags[0], cpu(), now).unwrap();
        let later = now + crate::rpc::frag::REASSEMBLY_TIMEOUT;
        cm.tick(later);
        let o = cm.handle_datagram(&frags[1], cpu(), later).unwrap();
        assert_fack(&o, &frags[1], 0xffff, cpu());
        assert_eq!(cm.state(), ArState::Idle);
    }

    /// The golden Write with its first nested record (I&M-unrelated, 76 bytes with
    /// data) repeated `n` times inside the MultipleWrite: a request and a response
    /// (one 64-byte IODWriteResHeader per record) that both exceed one datagram.
    fn big_write_req(n: usize) -> Vec<u8> {
        let g = pdu("write_req");
        let outer = 80 + 20; // RPC header + NDR
        let data = outer + 64; // outer IODWriteReqHeader
        let nested = g[data..data + 76].to_vec();
        let mut blocks = g[outer..data].to_vec();
        blocks[36..40].copy_from_slice(&((76 * n) as u32).to_be_bytes());
        for _ in 0..n {
            blocks.extend_from_slice(&nested);
        }
        let mut p = g[..outer].to_vec();
        p[84..88].copy_from_slice(&(blocks.len() as u32).to_le_bytes()); // args_len
        p[96..100].copy_from_slice(&(blocks.len() as u32).to_le_bytes()); // actual_count
        p[74..76].copy_from_slice(&((20 + blocks.len()) as u16).to_le_bytes()); // frag_len
        p.extend_from_slice(&blocks);
        p
    }

    #[test]
    fn a_long_write_is_reassembled_and_its_response_fragmented() {
        use crate::rpc::frag::MUST_RECV_FRAG_SIZE;
        let mut cm = cm();
        let now = Instant::now();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        let req = big_write_req(25);
        assert!(req.len() > MUST_RECV_FRAG_SIZE);
        let frags = fragment(&req, &[1384], false);
        assert_fack(
            &cm.handle_datagram(&frags[0], cpu(), now).unwrap(),
            &frags[0],
            0,
            cpu(),
        );
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        // 26 records x 64 bytes + NDR 20 = 1684 bytes: two fragments.
        assert_eq!(o.send.len(), 2);
        let mut body = Vec::new();
        for (i, out) in o.send.iter().enumerate() {
            assert!(out.bytes.len() <= MUST_RECV_FRAG_SIZE);
            let h = RpcHeader::parse(&out.bytes).unwrap();
            assert_eq!(
                (h.ptype, h.frag_num, h.is_fragment()),
                (PacketType::Response, i as u16, true)
            );
            assert_eq!(h.is_last_fragment(), i == 1);
            body.extend_from_slice(h.fragment_body(&out.bytes).unwrap());
        }
        let (n, blocks) = NdrResponse::parse(&body, Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());
        assert_eq!(blocks.len(), 26 * 64);

        // The controller's fack after the last fragment says which ones it holds.
        let fack = |frag_num: u16| {
            let mut h = RpcHeader::parse(&req).unwrap();
            h.ptype = PacketType::Fack;
            h.flags1 = 0;
            h.frag_num = frag_num;
            h.frag_len = 0;
            let mut b = Vec::new();
            h.write(&mut b);
            b
        };
        let o = cm.handle_datagram(&fack(1), cpu(), now).unwrap();
        assert!(o.send.is_empty(), "everything received: nothing to resend");
        let o = cm.handle_datagram(&fack(0), cpu(), now).unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(RpcHeader::parse(&o.send[0].bytes).unwrap().frag_num, 1);
        let o = cm.handle_datagram(&fack(0xffff), cpu(), now).unwrap();
        assert_eq!(o.send.len(), 2);
        assert_eq!(cm.state(), ArState::Connected);
        // A retransmitted last fragment gets every response fragment again.
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(o.send.len(), 2);
    }

    /// Another host on the same subnet (address already used by `stray_connect_...`).
    fn other_host() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 16, 2, 77)), 40000)
    }

    /// A body-less `fack` for the call of `req`, acknowledging `frag_num`.
    fn fack_for(req: &[u8], frag_num: u16) -> Vec<u8> {
        let mut h = RpcHeader::parse(req).unwrap();
        h.ptype = PacketType::Fack;
        h.flags1 = 0;
        h.frag_num = frag_num;
        h.frag_len = 0;
        let mut b = Vec::new();
        h.write(&mut b);
        b
    }

    /// A `Cm` with an AR whose last call was a long Write answered in two fragments.
    fn cm_with_a_fragmented_response(now: Instant) -> (Cm, Vec<u8>, CmOutput) {
        let mut cm = cm();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        let req = big_write_req(25);
        let frags = fragment(&req, &[1384], false);
        cm.handle_datagram(&frags[0], cpu(), now).unwrap();
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(o.send.len(), 2);
        (cm, req, o)
    }

    #[test]
    fn a_fack_from_another_host_resends_nothing() {
        let now = Instant::now();
        let (mut cm, req, first) = cm_with_a_fragmented_response(now);
        for _ in 0..3 {
            let o = cm
                .handle_datagram(&fack_for(&req, 0xffff), other_host(), now)
                .unwrap();
            assert_eq!(o, CmOutput::default());
        }
        // From the requester, the missing fragments are resent to it.
        let o = cm.handle_datagram(&fack_for(&req, 0), cpu(), now).unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].to, cpu());
        assert_eq!(
            o.send[0].bytes[RpcHeader::LEN..],
            first.send[1].bytes[RpcHeader::LEN..]
        );
        assert_eq!(RpcHeader::parse(&o.send[0].bytes).unwrap().frag_num, 1);
    }

    #[test]
    fn every_transmission_of_a_response_fragment_gets_a_new_serial_number() {
        let now = Instant::now();
        let (mut cm, req, first) = cm_with_a_fragmented_response(now);
        let serial_and_num = |o: &CmOutput| -> Vec<(u16, u16)> {
            o.send
                .iter()
                .map(|s| {
                    let h = RpcHeader::parse(&s.bytes).unwrap();
                    (h.serial(), h.frag_num)
                })
                .collect()
        };
        // First transmission: serial = fragment number (unchanged).
        assert_eq!(serial_and_num(&first), [(0, 0), (1, 1)]);
        // Each resend continues the call's serial count, whatever triggers it.
        let o = cm.handle_datagram(&fack_for(&req, 0), cpu(), now).unwrap();
        assert_eq!(serial_and_num(&o), [(2, 1)]);
        let o = cm
            .handle_datagram(&fack_for(&req, 0xffff), cpu(), now)
            .unwrap();
        assert_eq!(serial_and_num(&o), [(3, 0), (4, 1)]);
        let frags = fragment(&req, &[1384], false);
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(serial_and_num(&o), [(5, 0), (6, 1)]);
        // Only the serial differs from the first transmission.
        for (again, orig) in o.send.iter().zip(&first.send) {
            assert_eq!(again.bytes[..7], orig.bytes[..7]);
            assert_eq!(again.bytes[8..79], orig.bytes[8..79]);
            assert_eq!(again.bytes[80..], orig.bytes[80..]);
        }
    }

    #[test]
    fn a_retransmitted_request_from_another_host_gets_no_cached_response() {
        let now = Instant::now();
        let (mut cm, req, first) = cm_with_a_fragmented_response(now);
        let frags = fragment(&req, &[1384], false);
        // The last fragment, or the whole request, replayed by another host.
        for p in [&frags[1], &req] {
            let o = cm.handle_datagram(p, other_host(), now).unwrap();
            assert_eq!(o, CmOutput::default());
        }
        // An unfragmented response is not resent to another host either.
        let mut cm2 = cm_clone_by_replay(&[pdu("connect_req")], now);
        let o = cm2
            .handle_datagram(&pdu("connect_req"), other_host(), now)
            .unwrap();
        assert_eq!(o, CmOutput::default());
        // From the requester, the cached response is resent as before.
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(o.send.len(), 2);
        assert!(o.send.iter().all(|s| s.to == cpu()));
        assert_eq!(
            o.send[0].bytes[RpcHeader::LEN..],
            first.send[0].bytes[RpcHeader::LEN..]
        );
        assert_eq!(cm.state(), ArState::Connected);
    }

    #[test]
    fn a_late_intermediate_fragment_after_a_gap_during_reassembly() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[150, 150, 150], false);
        assert_eq!(frags.len(), 4);
        let fack = |cm: &mut Cm, i: usize, expect: u16| {
            assert_fack(
                &cm.handle_datagram(&frags[i], cpu(), now).unwrap(),
                &frags[i],
                expect,
                cpu(),
            );
        };
        fack(&mut cm, 0, 0);
        fack(&mut cm, 1, 1);
        // Fragment 3 (last) before 2: a gap, acknowledged with 1.
        fack(&mut cm, 3, 1);
        // Late copies of fragments already held (1, then 0) while the gap is open:
        // acknowledged with the highest in-order fragment (1), nothing appended.
        fack(&mut cm, 1, 1);
        fack(&mut cm, 0, 1);
        assert_eq!(cm.state(), ArState::Idle);
        fack(&mut cm, 2, 2);
        // A late copy of 1 once 2 is in: acknowledged with 2.
        fack(&mut cm, 1, 2);
        let o = cm.handle_datagram(&frags[3], cpu(), now).unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].bytes, pdu("connect_res"));
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
    }

    #[test]
    fn a_little_endian_fack_with_a_body_is_parsed_and_resends_from_its_frag_num() {
        let mut cm = cm();
        let now = Instant::now();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        // 44 records x 64 bytes + NDR 20 = 2836 bytes: a response in three fragments.
        let req = big_write_req(43);
        let frags = fragment(&req, &[1384, 1384], false);
        for f in &frags {
            cm.handle_datagram(f, cpu(), now).unwrap();
        }
        // The fack as a little-endian controller sends it: header and version-0 body
        // in its own drep (the request's, little-endian), frag_num 1 = [0x01, 0x00].
        let mut h = RpcHeader::parse(&req).unwrap();
        assert!(h.drep.little_endian);
        h.ptype = PacketType::Fack;
        h.flags1 = 0;
        h.frag_num = 1;
        h.frag_len = FackBody::LEN as u16;
        h.serial_hi = 0x01;
        h.serial_lo = 0x02;
        let mut b = Vec::new();
        h.write(&mut b);
        assert_eq!(b[76..78], [0x01, 0x00]);
        let body = FackBody {
            vers: 0,
            window_size: 4,
            max_tsdu: 1464,
            max_frag_size: 1464,
            serial_num: 0x0102,
            selack_len: 0,
        };
        body.write(&mut b, h.drep);
        let o = cm.handle_datagram(&b, cpu(), now).unwrap();
        assert_eq!(cm.last_fack_body, Some(body));
        // Fragments 0 and 1 held: only fragment 2 is resent (a big-endian misread of
        // frag_num, 0x0100, would resend nothing).
        assert_eq!(o.send.len(), 1);
        let r = RpcHeader::parse(&o.send[0].bytes).unwrap();
        assert_eq!((r.ptype, r.frag_num), (PacketType::Response, 2));
        assert!(r.is_last_fragment());
        assert_eq!(o.send[0].to, cpu());
    }

    #[test]
    fn a_late_fragment_of_an_answered_call_is_facked_with_its_last_fragment() {
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[200, 200], false);
        for f in &frags {
            cm.handle_datagram(f, cpu(), now).unwrap();
        }
        assert_eq!(cm.state(), ArState::Connected);
        // Every fragment held in order up to the last (2): a late copy of fragment 0
        // or 1 is acknowledged with 2, so the sender has nothing to resend.
        for late in [1, 0] {
            assert_fack(
                &cm.handle_datagram(&frags[late], cpu(), now).unwrap(),
                &frags[late],
                2,
                cpu(),
            );
        }
        // A late fragment of a call answered unfragmented: its only fragment was 0.
        let mut cm = cm_clone_by_replay(&[pdu("connect_req")], now);
        assert_fack(
            &cm.handle_datagram(&frags[1], cpu(), now).unwrap(),
            &frags[1],
            0,
            cpu(),
        );
    }

    #[test]
    fn another_host_opening_many_fragmented_calls_does_not_starve_the_controller() {
        use crate::rpc::frag::MAX_REASSEMBLIES;
        let mut cm = cm();
        let now = Instant::now();
        let frags = fragment(&pdu("connect_req"), &[300], false);
        assert_fack(
            &cm.handle_datagram(&frags[0], cpu(), now).unwrap(),
            &frags[0],
            0,
            cpu(),
        );
        // Another host sends first fragments under twice as many new activity UUIDs
        // as there are reassembly slots, after the controller's first fragment.
        for i in 0..2 * MAX_REASSEMBLIES as u8 {
            let mut f = frags[0].clone();
            let mut h = RpcHeader::parse(&f).unwrap();
            h.activity = Uuid([0x60 + i; 16]);
            let mut hb = Vec::new();
            h.write(&mut hb);
            f[..RpcHeader::LEN].copy_from_slice(&hb);
            let later = now + std::time::Duration::from_millis(u64::from(i) + 1);
            let o = cm.handle_datagram(&f, other_host(), later).unwrap();
            assert_fack(&o, &f, 0, other_host());
        }
        // The controller's call survived: its last fragment completes the Connect.
        let o = cm.handle_datagram(&frags[1], cpu(), now).unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].bytes, pdu("connect_res"));
        assert_eq!(o.notify, vec![(ArState::Connected, None)]);
    }

    #[test]
    fn inconsistent_fragment_fields_are_an_error() {
        let mut cm = cm();
        let mut bad = pdu("connect_req");
        bad[76] = 1; // frag_num 1 without the FRAG flag
        assert!(matches!(
            cm.handle_datagram(&bad, cpu(), Instant::now()),
            Err(RpcError::Fragmented { frag_num: 1, .. })
        ));
        // A fragment whose frag_len overruns the datagram.
        let mut frags = fragment(&pdu("connect_req"), &[300], false);
        frags[0].truncate(200);
        assert!(matches!(
            cm.handle_datagram(&frags[0], cpu(), Instant::now()),
            Err(RpcError::TooShort { .. })
        ));
    }

    #[test]
    fn a_single_fragment_flagged_response_is_a_complete_response() {
        let mut cm = cm();
        let now = Instant::now();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        assert_eq!(cm.state(), ArState::AppReadySent);
        let mut res = pdu("appready_res");
        res[2] |= crate::rpc::FLAG1_FRAG | crate::rpc::FLAG1_LAST_FRAG; // frag_num stays 0
        let o = cm.handle_datagram(&res, cpu_cm(), now).unwrap();
        assert_eq!(o.notify, vec![(ArState::Data, None)]);
        assert_eq!(cm.state(), ArState::Data);
    }

    /// A `Cm` that has sent its ApplicationReady call (activity seed, seq_num 0).
    fn cm_waiting_for_app_ready_rsp(now: Instant) -> Cm {
        let mut cm = cm();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        assert_eq!(cm.state(), ArState::AppReadySent);
        cm
    }

    #[test]
    fn a_response_that_is_not_for_the_outstanding_call_is_ignored() {
        let now = Instant::now();
        let mut cm = cm_waiting_for_app_ready_rsp(now);
        let mut other_activity = pdu("appready_res");
        other_activity[55] ^= 0xff; // last byte of the activity UUID
        for (res, from) in [
            (other_activity, cpu_cm()),
            (pdu("appready_res"), other_host()),
        ] {
            let o = cm.handle_datagram(&res, from, now).unwrap();
            assert_eq!(o, CmOutput::default());
            assert_eq!(cm.state(), ArState::AppReadySent);
        }
        // The controller's answer, from any of its ports, is accepted.
        let o = cm
            .handle_datagram(&pdu("appready_res"), cpu(), now)
            .unwrap();
        assert_eq!(o.notify, vec![(ArState::Data, None)]);
    }

    #[test]
    fn a_response_with_no_call_outstanding_is_ignored() {
        let now = Instant::now();
        let mut cm = cm();
        let o = cm
            .handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert_eq!(o, CmOutput::default());
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        let o = cm
            .handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert_eq!(o, CmOutput::default());
        assert_eq!(cm.state(), ArState::Connected);
    }

    #[test]
    fn a_response_body_is_the_frag_len_bytes_after_the_header() {
        let now = Instant::now();
        // frag_len (LE, bytes 74..76) declares more than the datagram holds: an error,
        // not a parse of whatever follows the header.
        let mut cm = cm_waiting_for_app_ready_rsp(now);
        let mut res = pdu("appready_res");
        res.truncate(RpcHeader::LEN + 30);
        assert!(matches!(
            cm.handle_datagram(&res, cpu_cm(), now),
            Err(RpcError::TooShort { .. })
        ));
        // frag_len shorter than the NDR header: the bytes past it are not used.
        let mut res = pdu("appready_res");
        res[74..76].copy_from_slice(&10u16.to_le_bytes());
        assert!(cm.handle_datagram(&res, cpu_cm(), now).is_err());
        assert_eq!(cm.state(), ArState::AppReadySent);
        // Shorter than a header: rejected by the header parser.
        assert!(matches!(
            cm.handle_datagram(&pdu("appready_res")[..RpcHeader::LEN - 1], cpu_cm(), now),
            Err(RpcError::TooShort { .. })
        ));
        // Bytes past frag_len are ignored.
        let mut res = pdu("appready_res");
        res.extend_from_slice(&[0xee; 8]);
        let o = cm.handle_datagram(&res, cpu_cm(), now).unwrap();
        assert_eq!(o.notify, vec![(ArState::Data, None)]);
    }

    #[test]
    fn tick_resends_app_ready_to_controller() {
        let mut cm = cm();
        let now = Instant::now();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        let o =
            cm.tick(now + crate::cm::ar::APP_READY_TIMEOUT + std::time::Duration::from_millis(1));
        assert_eq!(o.send[0].bytes, pdu("appready_req"));
        assert_eq!(o.send[0].to, cpu_cm());
    }

    /// `ar_uuid` of the AR the cm goldens establish (see `cm_in_data_with_the_alarm_capture_ar`).
    fn golden_ar() -> Uuid {
        Uuid::parse_str("e5e1aecc-b133-4b4d-b187-cc68b0211ed2").unwrap()
    }

    /// `template` (an RPC request PDU, from `RPC_OFF`) with its PNIO blocks replaced by
    /// `blocks`: same RPC header except a fresh `seq_num` (so `Cm`'s response cache does
    /// not answer it) and a recomputed `frag_len`; NDR header rebuilt for the new length.
    fn rpc_request(template: &[u8], blocks: &[u8], seq_num: u32) -> Vec<u8> {
        let mut h = RpcHeader::parse(template).unwrap();
        let (ndr, _) = NdrRequest::parse(&template[RpcHeader::LEN..], h.drep).unwrap();
        h.seq_num = seq_num;
        h.frag_len = (NdrRequest::LEN + blocks.len()) as u16;
        let mut out = Vec::with_capacity(RpcHeader::LEN + NdrRequest::LEN + blocks.len());
        h.write(&mut out);
        NdrRequest::for_blocks(ndr.args_max, blocks.len() as u32).write(&mut out, h.drep);
        out.extend_from_slice(blocks);
        out
    }

    /// `cm()` with a `Pdev` installed (as `Device::new_with` does when LLDP is on), AR
    /// brought to `Data` by the four cm goldens. `write_req` carries `0x8071` on subslot
    /// `0x8000`, which the `Pdev` now stores.
    fn cm_with_pdev_in_data(now: Instant) -> Cm {
        let mut cm = cm();
        let link = Box::new(crate::pdev::MockLink(true.into()));
        cm.set_pdev(Some(crate::pdev::Pdev::new(MAC.0, link, now)));
        for name in ["connect_req", "write_req", "prmend_req"] {
            cm.handle_datagram(&pdu(name), cpu(), now).unwrap();
        }
        cm.handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert_eq!(cm.state(), ArState::Data);
        cm
    }

    #[test]
    fn pdev_check_write_is_stored_and_read_back_and_f841_is_served() {
        let now = Instant::now();
        let mut cm = cm_with_pdev_in_data(now);
        assert!(
            cm.pdev().unwrap().iface_adjust().is_some(),
            "write_req's 0x8071 is stored"
        );
        // synthetic — replace by the Task 2 golden (`connect_write_check`).
        let check = synthetic_check_record("port-001.plcxb1d0ed", "plcxb1d0ed");
        let blocks = synthetic_write_record(golden_ar(), 0, 0x8001, 0x802B, &check);
        let out = cm
            .handle_datagram(&rpc_request(&pdu("write_req"), &blocks, 0x200), cpu(), now)
            .unwrap();
        assert_eq!(out.send.len(), 1);
        let (n, res) = NdrResponse::parse(&out.send[0].bytes[RpcHeader::LEN..], Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());
        assert_eq!(res.len(), 64, "one IODWriteResHeader");
        assert_eq!(&res[44..48], &[0, 0, 0, 0], "record status OK");
        assert_eq!(
            cm.pdev().unwrap().check().unwrap().peers[0].chassis_id,
            "plcxb1d0ed"
        );
        // synthetic — replace by the Task 2 golden (`read_f841_req`); the Read envelope is
        // the alarm capture's I&M0 Read (opnum 2) with new blocks.
        let read = rpc_request(
            &golden_alarm("im0_read_req")[RPC_OFF..],
            &synthetic_read_req(golden_ar(), 0, 1, 0xF841),
            0x201,
        );
        let out = cm.handle_datagram(&read, cpu(), now).unwrap();
        let (n, res) = NdrResponse::parse(&out.send[0].bytes[RpcHeader::LEN..], Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());
        assert_eq!(
            u16::from_be_bytes([res[0], res[1]]),
            ty::IOD_READ_RES_HEADER
        );
        let record = BlockHeader::read_all(&res[64..]).unwrap();
        assert_eq!(record.len(), 2, "two MultipleBlockHeaders");
        assert!(record
            .iter()
            .all(|(h, _)| h.block_type == crate::pdev::records::ty::MULTIPLE_BLOCK_HEADER));
    }

    /// Sends a synthetic Write of `data` to `(slot, subslot, index)` and returns the
    /// record status octets of the response.
    #[cfg(feature = "fsim")]
    fn write_record_status(
        cm: &mut Cm,
        slot: u16,
        subslot: u16,
        index: u16,
        data: &[u8],
        now: Instant,
    ) -> [u8; 4] {
        let blocks = synthetic_write_record(golden_ar(), slot, subslot, index, data);
        let out = cm
            .handle_datagram(&rpc_request(&pdu("write_req"), &blocks, 0x300), cpu(), now)
            .unwrap();
        let (n, res) = NdrResponse::parse(&out.send[0].bytes[RpcHeader::LEN..], Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());
        res[44..48].try_into().unwrap()
    }

    #[cfg(feature = "fsim")]
    #[test]
    fn unknown_index_write_is_stored_and_answered_ok() {
        let now = Instant::now();
        let mut cm = cm_with_pdev_in_data(now);
        // The Connect-phase Write may already have stored records.
        let before = cm.written_records().last_seq();
        assert_eq!(
            write_record_status(&mut cm, 0, 1, 1, &[1, 2, 3], now),
            [0, 0, 0, 0]
        );
        let w = cm.written_records().get(0, 1, 1).expect("stored");
        assert_eq!((w.seq, w.data.as_slice()), (before + 1, &[1u8, 2, 3][..]));
        // An unknown submodule is answered as before and not stored.
        assert_eq!(
            write_record_status(&mut cm, 9, 1, 1, &[4], now),
            [0, 0, 0, 0]
        );
        assert!(cm.written_records().get(9, 1, 1).is_none());
        assert_eq!(cm.written_records().last_seq(), before + 1);
    }

    #[cfg(feature = "fsim")]
    #[test]
    fn unknown_index_read_returns_the_stored_record() {
        let now = Instant::now();
        let mut cm = cm_with_pdev_in_data(now);
        write_record_status(&mut cm, 0, 1, 1, &[7, 8, 9], now);
        let mut read = |index: u16, seq: u32| {
            let read = rpc_request(
                &golden_alarm("im0_read_req")[RPC_OFF..],
                &synthetic_read_req(golden_ar(), 0, 1, index),
                seq,
            );
            let out = cm.handle_datagram(&read, cpu(), now).unwrap();
            NdrResponse::parse(&out.send[0].bytes[RpcHeader::LEN..], Drep::BIG)
                .map(|(n, res)| (n.status, res.to_vec()))
                .unwrap()
        };
        let (status, res) = read(1, 0x310);
        assert!(PnioStatus(status).is_ok());
        assert_eq!(&res[64..], &[7, 8, 9]);
        let (status, _) = read(2, 0x311);
        assert!(!PnioStatus(status).is_ok(), "another index is refused");
    }

    /// Golden guard: with a `Pdev` installed the 1515's Connect-phase MultipleWrite
    /// stores its `0x8071` and is still answered byte-exact (every record OK).
    #[test]
    fn write_req_with_a_pdev_stores_0x8071_and_still_matches_the_write_res_golden() {
        let now = Instant::now();
        let mut cm = cm();
        let link = Box::new(crate::pdev::MockLink(true.into()));
        cm.set_pdev(Some(crate::pdev::Pdev::new(MAC.0, link, now)));
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        let o = cm.handle_datagram(&pdu("write_req"), cpu(), now).unwrap();
        assert_eq!(o.send[0].bytes, pdu("write_res"));
        assert!(o.pdev.is_empty());
        let w = WriteReq::parse(&golden("write_req")[142..]).unwrap();
        assert_eq!(
            cm.pdev().unwrap().iface_adjust(),
            Some(&w.records[1].data[..])
        );
    }

    #[test]
    fn set_station_name_reaches_the_ar_server_block_of_the_next_connect() {
        let mut cm = cm();
        cm.set_station_name("renamed");
        let o = cm
            .handle_datagram(&pdu("connect_req"), cpu(), Instant::now())
            .unwrap();
        let res = &o.send[0].bytes;
        assert!(
            res.windows(7).any(|w| w == b"renamed"),
            "ARServerBlock carries the new name"
        );
        assert!(
            !res.windows(11).any(|w| w == b"rt-labs-dev"),
            "the old name is gone"
        );
    }

    // -----------------------------------------------------------------------
    // Read/ReadImplicit (I&M), against the separate p-net alarm/I&M capture
    // (`docs/alarm-golden-frames.md`, captured 2026-08-30 — a different session
    // than the cm-golden capture above, hence its own `ar_uuid`).
    // -----------------------------------------------------------------------

    fn pnet_im0() -> Im0 {
        Im0 {
            order_id: "12345 Abcdefghijk".into(),
            serial_number: "007".into(),
            hardware_revision: 3,
            software_revision: SwRevision {
                prefix: 'V',
                functional: 0,
                bug_fix: 2,
                internal: 0,
            },
            revision_counter: 0,
            profile_id: 0x1234,
            profile_specific_type: 0x5678,
        }
    }

    /// Brings an AR up to `Data` and re-tags it with the alarm capture's `ar_uuid`.
    ///
    /// The AR established from the cm-golden capture carries `ar_uuid` e5e1aecc-...;
    /// the alarm capture's Read requests carry ef796d60-... (a different p-net
    /// session). Re-tagging the request PDUs aligns the two so the Read is answered
    /// rather than refused as foreign. Only the PNIO blocks' own `ar_uuid` fields
    /// (ARBlockReq, each Write record, PrmEnd's ControlBlock) carry this value — the
    /// RPC header's object/interface/activity UUIDs are unrelated and untouched, and
    /// `appready_res` carries no `ar_uuid` at all.
    fn cm_in_data_with_the_alarm_capture_ar(now: Instant) -> Cm {
        let mut cm = cm();
        let old = Uuid::parse_str("e5e1aecc-b133-4b4d-b187-cc68b0211ed2").unwrap();
        let new = Uuid::parse_str("ef796d60-ef2b-9946-b39e-8531f5b7f966").unwrap();
        let retag = |name: &str| retag_ar_uuid(pdu(name), old, new);

        cm.handle_datagram(&retag("connect_req"), cpu(), now)
            .unwrap();
        cm.handle_datagram(&retag("write_req"), cpu(), now).unwrap();
        let o = cm
            .handle_datagram(&retag("prmend_req"), cpu(), now)
            .unwrap();
        assert_eq!(o.send[1].to, cpu_cm());
        let o = cm
            .handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert_eq!(o.notify, vec![(ArState::Data, None)]);
        assert_eq!(cm.state(), ArState::Data);
        cm.set_im(pnet_im0(), crate::im::ImStore::new());
        cm
    }

    #[test]
    fn read_response_matches_the_pnet_im0_golden_byte_exact() {
        let now = Instant::now();
        let mut cm = cm_in_data_with_the_alarm_capture_ar(now);
        let o = cm
            .handle_datagram(&golden_alarm("im0_read_req")[RPC_OFF..], cpu(), now)
            .unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].bytes, golden_alarm("im0_read_res")[RPC_OFF..]);
        assert_eq!(o.send[0].to, cpu());
    }

    /// The capture reads I&M0 on the interface submodule (slot 0, subslot 0x8000)
    /// too, and p-net answers it with the very same record — `IM_Supported = 0x000E`
    /// included, not a zeroed mask.
    #[test]
    fn read_response_on_the_interface_submodule_matches_the_golden_byte_exact() {
        let now = Instant::now();
        let mut cm = cm_in_data_with_the_alarm_capture_ar(now);
        let o = cm
            .handle_datagram(&golden_alarm("im0_read_req_if")[RPC_OFF..], cpu(), now)
            .unwrap();
        assert_eq!(o.send.len(), 1);
        assert_eq!(o.send[0].bytes, golden_alarm("im0_read_res_if")[RPC_OFF..]);
        assert_eq!(o.send[0].to, cpu());
    }

    #[test]
    fn read_with_a_foreign_ar_uuid_is_refused() {
        let mut cm = cm();
        let now = Instant::now();
        cm.handle_datagram(&pdu("connect_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("write_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("prmend_req"), cpu(), now).unwrap();
        cm.handle_datagram(&pdu("appready_res"), cpu_cm(), now)
            .unwrap();
        assert_eq!(cm.state(), ArState::Data);

        // Unpatched: the alarm capture's `ar_uuid` (ef796d60-...) is genuinely
        // foreign to the AR just established (e5e1aecc-...).
        let o = cm
            .handle_datagram(&golden_alarm("im0_read_req")[RPC_OFF..], cpu(), now)
            .unwrap();
        let (n, blocks) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert_eq!(PnioStatus(n.status), PnioStatus::read_wrong_ar());
        assert!(blocks.is_empty());
    }

    #[test]
    fn read_implicit_answers_ok_from_idle_without_an_ar() {
        let mut cm = cm();
        assert_eq!(cm.state(), ArState::Idle);
        let mut req = golden_alarm("im0_read_req")[RPC_OFF..].to_vec();
        req[68] = 5; // opnum: Read (2) -> ReadImplicit (5), LE low byte
        let o = cm.handle_datagram(&req, cpu(), Instant::now()).unwrap();
        assert_eq!(o.send.len(), 1);
        let h = crate::rpc::RpcHeader::parse(&o.send[0].bytes).unwrap();
        assert_eq!(h.opnum, 5);
        let (n, blocks) =
            crate::rpc::NdrResponse::parse(&o.send[0].bytes[80..], crate::rpc::Drep::BIG).unwrap();
        assert!(PnioStatus(n.status).is_ok());
        assert!(!blocks.is_empty());
        assert_eq!(cm.state(), ArState::Idle);
    }
}
