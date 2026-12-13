//! Typed facade over `device::Device` + `rt::IoImage` (spec §6): start the device from
//! a [`DeviceConfig`] in one call, read the controller's outputs and write our inputs
//! by (slot, index) with the config's field table. The RT path is untouched.

// Types of the protocol layers that appear in this facade's signatures. The layers
// themselves are `#[doc(hidden)]` (see the crate docs); these re-exports are the supported
// way to name them.
pub use crate::alarm::AlarmStats;
pub use crate::cm::{AbortReason, ArState, ModuleDiff, ModuleState, SubmoduleDiff, SubmoduleState};
pub use crate::dcp::NetParams;
pub use crate::device::{DeviceError, RtOptions};
pub use crate::eth::{MacAddr, TransportError};
pub use crate::lldp::Peer;
pub use crate::pdev::Mismatch;
pub use crate::rpc::RpcError;
pub use crate::rt::{
    Freshness, HistSnapshot, Histogram, ImageError, RtStats, StatsSnapshot, Validity, WatchdogState,
};

use crate::cm::ArParams;
use crate::config::{DeviceConfig, Direction, FieldRef, Slot};
use crate::data::{CodecError, FieldType, Value};
use crate::dcp::{IpCommand, NoopIp};
use crate::device::{Device, DeviceHooks, DeviceShared, DiagCommand, DiagShared};
use crate::diag::{ChannelError, Diagnosis, Severity};
use crate::eth::{bpf::acyclic_filter, AfPacketTransport, EthProto, EthTransport};
use crate::pdev::SysfsLink;
use crate::rpc::{RpcTransport, UdpRpcTransport, PNIO_UDP_PORT};
use crate::rt::{IoImage, RtConfig, RtError, RtHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;
use thiserror::Error;

/// Options for [`IoDevice::start`]: the real interface to open and how the RT thread
/// (if any) should be scheduled.
///
/// No `Default`: `iface` has none, so every field is spelled out at construction.
#[derive(Clone)]
pub struct StartOptions {
    /// Network interface to open (e.g. `"eth0"`); its MAC is read from
    /// `/sys/class/net/<iface>/address`.
    pub iface: String,
    /// Our IPv4 address (octets in network order), advertised in the DCP identity.
    pub ip: [u8; 4],
    /// RT thread scheduling; `None` means no RT thread is started, so no cyclic I/O is
    /// exchanged even once the AR reaches [`ArState::Data`].
    pub rt: Option<RtOptions>,
    /// CPUs for the acyclic thread (and anything the application spawns from it).
    pub app_cpus: Option<Vec<usize>>,
    /// Backing file for the writable I&M1-3 records; `None` keeps them in memory
    /// only (blank at startup, lost on restart) — see [`crate::device::DeviceSetup::im_store`].
    pub im_store: Option<PathBuf>,
    /// Backing file for the DCP-assigned identity (NameOfStation + IP suite). When it
    /// holds one at start, it wins over [`StartOptions::ip`] and the config's station
    /// name. `None` = RAM only (a DCP Set is lost on restart); a warning is logged at
    /// start — see [`crate::device::DeviceSetup::net_store`].
    pub net_store: Option<PathBuf>,
    /// Push a DCP-assigned IP suite to the interface (`ip -4 addr`/`ip route`; a
    /// stored identity is also pushed once at start); `false` only records it in the
    /// identity. Requires the process to run as root or the `ip` binary to carry
    /// `cap_net_admin+ep` (a child process does not inherit the binary's setcap
    /// capabilities). Default off in the examples.
    pub apply_ip: bool,
    /// Open an `AF_PACKET` socket on EtherType `0x88CC` and run LLDP (periodic LLDPDUs,
    /// neighbour learning, PDEV records). Recommended `true` (the `typed_bringup`
    /// example's default); `false` also disables the PDEV record service (PDEV
    /// records answer "invalid index"). With `true`, failing to open the socket fails
    /// [`IoDevice::start`].
    pub lldp: bool,
    /// Called on every accepted DCP Signal ("flash the LED"), from the acyclic thread:
    /// keep it short and non-blocking.
    pub on_signal: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Hand-implemented: the `on_signal` hook has no `Debug` and prints as `<fn>`.
impl std::fmt::Debug for StartOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartOptions")
            .field("iface", &self.iface)
            .field("ip", &self.ip)
            .field("rt", &self.rt)
            .field("app_cpus", &self.app_cpus)
            .field("im_store", &self.im_store)
            .field("net_store", &self.net_store)
            .field("apply_ip", &self.apply_ip)
            .field("lldp", &self.lldp)
            .field("on_signal", &self.on_signal.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

/// Errors from the [`IoDevice`] facade: config-table lookups (slot/index/type/direction),
/// the image not being laid out yet, and the lower layers' own errors wrapped through.
#[derive(Debug, Error)]
pub enum ApiError {
    /// No submodule is declared at this slot in the [`DeviceConfig`]'s field table.
    #[error("slot {0:?} is not declared")]
    UnknownSlot(Slot),
    /// `index` is not a declared field of the slot's field table.
    #[error("slot {slot} index {index} out of range (len {len})")]
    IndexOutOfRange {
        /// Slot number looked up.
        slot: u16,
        /// Field index requested.
        index: usize,
        /// Number of fields actually declared for this slot/direction.
        len: usize,
    },
    /// The field at `slot`/`index` is declared with a different [`FieldType`] than
    /// the one requested.
    #[error("slot {slot} index {index} is {declared:?}, not {requested:?}")]
    TypeMismatch {
        /// Slot number looked up.
        slot: u16,
        /// Field index looked up.
        index: usize,
        /// The field's type as declared in the config.
        declared: FieldType,
        /// The type the caller asked for.
        requested: FieldType,
    },
    /// The slot is declared, but not in the direction the accessor needs (e.g.
    /// reading an input slot, or writing an output slot).
    #[error("slot {slot} has no {expected:?} data")]
    WrongDirection {
        /// Slot number looked up.
        slot: u16,
        /// The slot's actual declared direction.
        expected: Direction,
    },
    /// Can still occur for a few microseconds after [`IoDevice::ar_state`] first
    /// reports [`ArState::Data`] — see that method's doc. Poll [`IoDevice::ready`]
    /// instead of `ar_state() == Data` to avoid it.
    #[error("no I/O layout yet: the AR has not reached Data")]
    NoLayoutYet,
    /// Error from the underlying [`IoImage`] (slot/subslot bounds, cell lookup).
    #[error(transparent)]
    Image(ImageError),
    /// Value/wire codec error ([`Value::decode`]/[`Value::encode`]).
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// Error from the underlying [`Device`] (e.g. a failed transport call).
    #[error("device error: {0}")]
    Device(#[from] DeviceError),
    /// I/O error while starting: reading the interface MAC, opening the raw socket, binding
    /// the RPC socket, or spawning the acyclic thread.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Hand-implemented rather than derived: `Device` and `Io` wrap error types with no
/// `PartialEq` of their own (`std::io::Error` has none, and `DeviceError` wraps it
/// transitively through `TransportError`), so they — and, for consistency,
/// `Image`/`Codec`, which do have one — are compared by their `Debug` rendering
/// instead. Every other variant carries only `Copy` data and is compared structurally.
impl PartialEq for ApiError {
    fn eq(&self, other: &Self) -> bool {
        use ApiError::*;
        match (self, other) {
            (UnknownSlot(a), UnknownSlot(b)) => a == b,
            (
                IndexOutOfRange {
                    slot: s1,
                    index: i1,
                    len: l1,
                },
                IndexOutOfRange {
                    slot: s2,
                    index: i2,
                    len: l2,
                },
            ) => (s1, i1, l1) == (s2, i2, l2),
            (
                TypeMismatch {
                    slot: s1,
                    index: i1,
                    declared: d1,
                    requested: r1,
                },
                TypeMismatch {
                    slot: s2,
                    index: i2,
                    declared: d2,
                    requested: r2,
                },
            ) => (s1, i1, d1, r1) == (s2, i2, d2, r2),
            (
                WrongDirection {
                    slot: s1,
                    expected: e1,
                },
                WrongDirection {
                    slot: s2,
                    expected: e2,
                },
            ) => s1 == s2 && e1 == e2,
            (NoLayoutYet, NoLayoutYet) => true,
            (Image(_), Image(_))
            | (Codec(_), Codec(_))
            | (Device(_), Device(_))
            | (Io(_), Io(_)) => format!("{self:?}") == format!("{other:?}"),
            _ => false,
        }
    }
}

impl From<ImageError> for ApiError {
    /// An `UnknownSubmodule` from the image means the AR has never reached `Data`
    /// (the empty image) or has since dropped back to `Idle` (a stale one) — either
    /// way there is no layout right now, which is a distinct, more actionable error
    /// than "this slot doesn't exist" (already caught earlier by the config lookup).
    fn from(e: ImageError) -> Self {
        match e {
            ImageError::UnknownSubmodule { .. } => ApiError::NoLayoutYet,
            e => ApiError::Image(e),
        }
    }
}

/// Everything a running [`Device`]'s state-change callback reports, shared with the
/// application thread behind a `Mutex`.
struct Shared {
    state: Mutex<(ArState, Option<AbortReason>)>,
}

/// A running PROFINET IO-Device: owns the acyclic loop (on its own thread) and the RT
/// thread `Device` starts/stops around it, and exposes typed (slot, index) reads of the
/// controller's outputs and writes of our inputs over the config's field table.
pub struct IoDevice {
    cfg: Arc<DeviceConfig>,
    image: Arc<IoImage>,
    stats: Arc<RtStats>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    /// Working copy of each input submodule's bytes, index = position in `cfg.submodules()`.
    inputs: Vec<Mutex<Vec<u8>>>,
    thread: Mutex<Option<JoinHandle<Result<(), DeviceError>>>>,
    params: Arc<Mutex<Option<ArParams>>>,
    /// Mirror of the records written to indices `pnio` does not interpret; unlike
    /// `params` it is kept when an AR ends.
    #[cfg(feature = "fsim")]
    written: Arc<Mutex<crate::cm::WrittenRecords>>,
    /// The device's diagnosis interface (command queue, active set, alarm counters) —
    /// see [`Device::diag_shared`]. Taken before the acyclic thread takes ownership of
    /// `Device`, so it stays readable/writable from the application thread for the
    /// `IoDevice`'s whole lifetime.
    diag: Arc<DiagShared>,
    /// The identity and port view the acyclic loop publishes — see
    /// [`Device::device_shared`]. Taken before the thread takes ownership of `Device`.
    device: Arc<DeviceShared>,
}

impl IoDevice {
    /// Opens a real `AF_PACKET`/UDP device on `opts.iface`, reading its MAC from
    /// `/sys/class/net/<iface>/address`, plus (with `opts.lldp`) the LLDP socket on the
    /// same interface. The startup identity is the `opts.net_store` file's when it
    /// holds one, else `opts.ip` and the config's station name.
    pub fn start(cfg: DeviceConfig, opts: StartOptions) -> Result<IoDevice, ApiError> {
        let mac = read_mac(&opts.iface)?;
        let eth = AfPacketTransport::open(&opts.iface).map_err(io_err)?;
        eth.attach_filter(&acyclic_filter()).map_err(io_err)?;
        let lldp = if opts.lldp {
            Some(Box::new(
                AfPacketTransport::open_with(&opts.iface, EthProto::LLDP).map_err(io_err)?,
            ) as Box<dyn EthTransport>)
        } else {
            None
        };
        let rpc = UdpRpcTransport::bind(std::net::SocketAddr::from(([0, 0, 0, 0], PNIO_UDP_PORT)))
            .map_err(|e| ApiError::Io(std::io::Error::other(e.to_string())))?;
        if opts.net_store.is_none() {
            log::warn!(
                "no net store: a DCP-assigned name/IP is kept in RAM only and lost on restart"
            );
        }
        let hooks = DeviceHooks {
            ip: if opts.apply_ip {
                Box::new(IpCommand)
            } else {
                Box::new(NoopIp)
            },
            link: Box::new(SysfsLink {
                iface: opts.iface.clone(),
            }),
            lldp,
            on_signal: opts.on_signal.clone(),
        };
        Self::start_inner(
            cfg,
            mac,
            opts.ip,
            opts.rt,
            eth,
            rpc,
            crate::rt::RtRunner::spawn,
            opts.app_cpus.clone(),
            opts.im_store.clone(),
            hooks,
            opts.net_store.clone(),
            &opts.iface,
        )
    }

    /// Test/embedding hook: any transports, any runner factory, any side-effect hooks
    /// (IP configurator, link probe, LLDP transport, Signal callback). No interface
    /// name, no affinity, no I&M or net store.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_with<E, R>(
        cfg: DeviceConfig,
        mac: MacAddr,
        ip: [u8; 4],
        rt: Option<RtOptions>,
        eth: E,
        rpc: R,
        runner: impl Fn(RtConfig) -> Result<RtHandle, RtError> + Send + 'static,
        hooks: DeviceHooks,
    ) -> Result<IoDevice, ApiError>
    where
        E: EthTransport + 'static,
        R: RpcTransport + 'static,
    {
        Self::start_inner(
            cfg, mac, ip, rt, eth, rpc, runner, None, None, hooks, None, "",
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner<E, R>(
        cfg: DeviceConfig,
        mac: MacAddr,
        ip: [u8; 4],
        rt: Option<RtOptions>,
        eth: E,
        rpc: R,
        runner: impl Fn(RtConfig) -> Result<RtHandle, RtError> + Send + 'static,
        app_cpus: Option<Vec<usize>>,
        im_store: Option<PathBuf>,
        hooks: DeviceHooks,
        net_store: Option<PathBuf>,
        iface: &str,
    ) -> Result<IoDevice, ApiError>
    where
        E: EthTransport + 'static,
        R: RpcTransport + 'static,
    {
        let cfg = Arc::new(cfg);
        let mut setup = cfg.setup(mac, ip, rt);
        setup.im_store = im_store;
        // `Device::new_with` loads this store itself and lets it win over `ip`.
        setup.net_store = net_store;
        setup.iface = iface.to_string();
        let mut dev = Device::new_with(setup, eth, rpc, hooks, Instant::now());
        dev.with_runner_factory(runner);
        let shared = Arc::new(Shared {
            state: Mutex::new((ArState::Idle, None)),
        });
        let params: Arc<Mutex<Option<ArParams>>> = Arc::new(Mutex::new(None));
        #[cfg(feature = "fsim")]
        let written: Arc<Mutex<crate::cm::WrittenRecords>> = Arc::default();
        {
            let shared = shared.clone();
            dev.on_state_change(move |st, why| {
                *shared.state.lock().unwrap_or_else(|e| e.into_inner()) = (st, why);
            });
        }
        let image = dev.image();
        let stats = dev.rt_stats();
        let diag = dev.diag_shared();
        let device = dev.device_shared();
        let stop = Arc::new(AtomicBool::new(false));
        let inputs = cfg
            .submodules()
            .iter()
            .map(|s| Mutex::new(vec![0u8; cfg.input_len(s.slot).unwrap_or(0) as usize]))
            .collect();
        let thread = {
            let stop = stop.clone();
            let params = params.clone();
            #[cfg(feature = "fsim")]
            let written = written.clone();
            std::thread::Builder::new()
                .name("pnio-acyclic".into())
                .spawn(move || {
                    if let Some(cpus) = app_cpus {
                        if let Err(e) = crate::rt::sched::set_affinity(&cpus) {
                            log::warn!("acyclic affinity {cpus:?}: {e}");
                        }
                    }
                    // Mirror ar_params() into the shared slot on every change. `run_with`
                    // ends with `Device::shutdown`, which tells the controller we're going
                    // away (ERR-RTA "AR removed") instead of leaving it to time out its own
                    // watchdog — this is the only place that runs: `IoDevice::stop`/`Drop`
                    // set `stop` and join this thread, but never call `shutdown` themselves.
                    let mut last = None;
                    #[cfg(feature = "fsim")]
                    let mut last_written = 0;
                    let r = dev.run_with(&stop, |d| {
                        #[cfg(feature = "fsim")]
                        if d.written_records().last_seq() != last_written {
                            last_written = d.written_records().last_seq();
                            *written.lock().unwrap_or_else(|e| e.into_inner()) =
                                d.written_records().clone();
                        }
                        let p = d.ar_params();
                        if p != last {
                            *params.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
                            last = p;
                        }
                    });
                    // No AR outlives the loop: `ar_params()` and `module_diff()` read
                    // empty once the thread ends.
                    *params.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    drop(dev); // stops and joins the RT runner before the thread ends
                    r
                })
                .map_err(ApiError::from)?
        };
        Ok(IoDevice {
            cfg,
            image,
            stats,
            shared,
            stop,
            inputs,
            thread: Mutex::new(Some(thread)),
            params,
            #[cfg(feature = "fsim")]
            written,
            diag,
            device,
        })
    }

    /// The current identity (NameOfStation + IP suite): the startup one (net store,
    /// else the config's name and the `ip` given to start), then whatever a DCP Set
    /// assigned.
    pub fn net_params(&self) -> NetParams {
        self.device
            .net
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// DCP Signal requests accepted since start.
    pub fn signal_count(&self) -> u32 {
        self.device.signal_count.load(Ordering::Relaxed)
    }
    /// The current LLDP neighbour on the port; always `None` without LLDP
    /// ([`StartOptions::lldp`] `false`).
    pub fn peer(&self) -> Option<Peer> {
        self.device
            .peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// The current remote mismatch (actual neighbour vs the controller's `CheckPeers`),
    /// if any.
    pub fn port_mismatch(&self) -> Option<Mismatch> {
        *self
            .device
            .port_mismatch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The [`DeviceConfig`] this device was started with.
    pub fn config(&self) -> &DeviceConfig {
        &self.cfg
    }
    /// Escape hatch onto the untyped `rt::IoImage` this `IoDevice` is built over, for
    /// callers that need something the typed accessors don't offer (e.g. a raw slot
    /// snapshot without going through the config's field table, or `validity()`
    /// beyond what [`IoDevice::validity`] exposes). Safe to read from concurrently
    /// with every typed accessor above — they are all built on the same
    /// `IoImage` — but writing through it bypasses the config's field table
    /// entirely: no slot/index/type/direction checks, and any error is `rt`'s
    /// [`ImageError`], not [`ApiError`].
    #[doc(hidden)]
    pub fn image(&self) -> Arc<IoImage> {
        self.image.clone()
    }
    /// The AR's current state. Note: `ar_state() == ArState::Data` does *not* imply
    /// the I/O image is laid out yet — `Device::dispatch` reports the `Data`
    /// notification (what this reads) *before* calling `start_runner` (which rebuilds
    /// the image) — so a reader/writer can still see [`ApiError::NoLayoutYet`] for a
    /// few microseconds after this first reports `Data`. Use [`IoDevice::ready`] to
    /// wait for both.
    pub fn ar_state(&self) -> ArState {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
    }
    /// `ar_state() == Data`, the I/O image has actually been rebuilt from the negotiated
    /// layout, *and* [`IoDevice::ar_params`] is available — everything a first read/write
    /// needs, and the condition to poll for before the first read/write: `ar_state()` alone
    /// can transiently lead it (see its doc).
    ///
    /// This is a lifecycle invariant, not just a start-up detail: the image's cell
    /// index only ever exists while the *current* AR is in `Data`.
    /// `device::Device::stop_runner` clears it (`IoImage::clear`) the moment the RT
    /// runner stops (any `Data` -> `Idle` transition, including an AR
    /// renegotiation), so a stale layout from a previous AR can never be mistaken
    /// for the current one's — `ready()` reads `false` again until the next `Data`
    /// rebuilds it.
    pub fn ready(&self) -> bool {
        // `ar_params()` is mirrored by the acyclic thread right *after* the `step` that
        // rebuilt the image, so a caller racing that thread could otherwise see
        // `ready() == true` and `ar_params() == None` for a few microseconds.
        self.ar_state() == ArState::Data
            && !self.image.cells().is_empty()
            && self
                .params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }
    /// The reason for the most recent AR state change, or `None` if the AR has never
    /// aborted (or the last change was a fresh connect to [`ArState::Data`], which
    /// carries no reason).
    pub fn last_abort(&self) -> Option<AbortReason> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
    }
    /// The current AR's negotiated parameters, if the acyclic thread has reported one.
    /// Test/embedding hook, needed to build layout-derived offsets against the live AR.
    #[doc(hidden)]
    pub fn ar_params(&self) -> Option<ArParams> {
        self.params
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// The modules of the current AR that differ from the controller's expectation,
    /// as reported to it in the Connect response and the ApplicationReady; empty when
    /// every module matches or no AR is established.
    ///
    /// A differing submodule is not exchanged: the controller receives it with a BAD
    /// status, and the typed accessors of its slot fail with [`ImageError::NoInput`]
    /// (inputs) or [`ImageError::NoOutput`] (outputs), wrapped in [`ApiError::Image`].
    pub fn module_diff(&self) -> Vec<ModuleDiff> {
        self.params
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.module_diff.clone())
            .unwrap_or_default()
    }
    /// The last record the controller wrote to `index` of the first submodule of `slot`
    /// (subslot 1), when `pnio` does not interpret that index. Kept across ARs.
    #[cfg(feature = "fsim")]
    pub(crate) fn written_record(
        &self,
        slot: Slot,
        index: u16,
    ) -> Option<crate::cm::WrittenRecord> {
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(slot.0, 1, index)
            .cloned()
    }
    /// The image's current [`Validity`] (data status / freshness of the last cycle).
    pub fn validity(&self) -> Validity {
        self.image.validity()
    }
    /// The freshness class of the controller's outputs (`NoData` / `Fresh` / `Stopped` /
    /// `Stale`) — see [`Validity::freshness`].
    pub fn freshness(&self) -> Freshness {
        self.image.validity().freshness()
    }
    /// A snapshot of the RT thread's running counters (frames sent/received,
    /// watchdog trips, jitter).
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }
    /// The shared [`RtStats`] handle backing [`IoDevice::stats`], for callers that
    /// want to hold onto it directly instead of polling snapshots.
    pub fn rt_stats(&self) -> Arc<RtStats> {
        self.stats.clone()
    }

    // ----- lookups -----
    fn index_of(&self, slot: Slot) -> Result<usize, ApiError> {
        self.cfg
            .submodules()
            .iter()
            .position(|s| s.slot == slot)
            .ok_or(ApiError::UnknownSlot(slot))
    }

    /// Resolve one field, checking existence, direction and (if `want` is given) type
    /// in that order. `dir` is the direction *this accessor* looks the field up in
    /// (`Output` for reads, `Input` for writes); on a direction mismatch the error
    /// reports the slot's *declared* direction, not `dir` — `dev.write_real(Slot(3),
    /// ..)` on a slot declared `output` reports `expected: Output`, not `Input`.
    fn field(
        &self,
        slot: Slot,
        dir: Direction,
        index: usize,
        want: Option<FieldType>,
    ) -> Result<FieldRef, ApiError> {
        let sm = self
            .cfg
            .submodule(slot)
            .ok_or(ApiError::UnknownSlot(slot))?;
        let fields = self.cfg.fields(slot, dir).ok_or(ApiError::WrongDirection {
            slot: slot.0,
            expected: sm.direction(),
        })?;
        let f = *fields.get(index).ok_or(ApiError::IndexOutOfRange {
            slot: slot.0,
            index,
            len: fields.len(),
        })?;
        if let Some(w) = want {
            if w != f.ty {
                return Err(ApiError::TypeMismatch {
                    slot: slot.0,
                    index,
                    declared: f.ty,
                    requested: w,
                });
            }
        }
        Ok(f)
    }

    // ----- controller -> device -----
    /// Reads one output field (controller -> device) by (slot, index), decoded to its
    /// declared [`Value`] variant. Errors: [`ApiError::UnknownSlot`],
    /// [`ApiError::WrongDirection`], [`ApiError::IndexOutOfRange`],
    /// [`ApiError::NoLayoutYet`].
    pub fn read(&self, slot: Slot, index: usize) -> Result<Value, ApiError> {
        let f = self.field(slot, Direction::Output, index, None)?;
        let r = self.image.read_outputs(slot.0, 1, |b, _| {
            Value::decode(f.ty, &b[f.byte as usize..], f.bit as usize)
        })?;
        Ok(r?)
    }
    /// Like [`IoDevice::read`], requiring the field to be declared [`FieldType::Bool`]
    /// (else [`ApiError::TypeMismatch`]).
    pub fn read_bool(&self, s: Slot, i: usize) -> Result<bool, ApiError> {
        self.typed(s, i, FieldType::Bool).map(|v| match v {
            Value::Bool(b) => b,
            _ => unreachable!(),
        })
    }
    /// Like [`IoDevice::read`], requiring the field to be declared [`FieldType::Int`]
    /// (else [`ApiError::TypeMismatch`]).
    pub fn read_int(&self, s: Slot, i: usize) -> Result<i16, ApiError> {
        self.typed(s, i, FieldType::Int).map(|v| match v {
            Value::Int(x) => x,
            _ => unreachable!(),
        })
    }
    /// Like [`IoDevice::read`], requiring the field to be declared [`FieldType::Word`]
    /// (else [`ApiError::TypeMismatch`]).
    pub fn read_word(&self, s: Slot, i: usize) -> Result<u16, ApiError> {
        self.typed(s, i, FieldType::Word).map(|v| match v {
            Value::Word(x) => x,
            _ => unreachable!(),
        })
    }
    /// Like [`IoDevice::read`], requiring the field to be declared [`FieldType::Dint`]
    /// (else [`ApiError::TypeMismatch`]).
    pub fn read_dint(&self, s: Slot, i: usize) -> Result<i32, ApiError> {
        self.typed(s, i, FieldType::Dint).map(|v| match v {
            Value::Dint(x) => x,
            _ => unreachable!(),
        })
    }
    /// Like [`IoDevice::read`], requiring the field to be declared [`FieldType::Real`]
    /// (else [`ApiError::TypeMismatch`]).
    pub fn read_real(&self, s: Slot, i: usize) -> Result<f32, ApiError> {
        self.typed(s, i, FieldType::Real).map(|v| match v {
            Value::Real(x) => x,
            _ => unreachable!(),
        })
    }
    fn typed(&self, slot: Slot, index: usize, want: FieldType) -> Result<Value, ApiError> {
        let f = self.field(slot, Direction::Output, index, Some(want))?;
        let r = self.image.read_outputs(slot.0, 1, |b, _| {
            Value::decode(f.ty, &b[f.byte as usize..], f.bit as usize)
        })?;
        Ok(r?)
    }
    /// A consistent copy of one slot's output bytes plus the validity of that cycle.
    pub fn outputs(&self, slot: Slot) -> Result<SlotSnapshot, ApiError> {
        let sm = self
            .cfg
            .submodule(slot)
            .ok_or(ApiError::UnknownSlot(slot))?;
        let fields: Arc<[FieldRef]> = self
            .cfg
            .fields(slot, Direction::Output)
            .ok_or(ApiError::WrongDirection {
                slot: slot.0,
                expected: sm.direction(),
            })?
            .into();
        let (bytes, validity) = self
            .image
            .read_outputs(slot.0, 1, |b, v| (b.to_vec(), *v))?;
        Ok(SlotSnapshot {
            slot,
            bytes,
            validity,
            fields,
        })
    }

    // ----- device -> controller -----
    /// Writes one input field (device -> controller) by (slot, index) and publishes
    /// it immediately (single-field [`IoDevice::with_inputs`]). Errors:
    /// [`ApiError::UnknownSlot`], [`ApiError::WrongDirection`],
    /// [`ApiError::IndexOutOfRange`], [`ApiError::TypeMismatch`] if `v`'s type doesn't
    /// match the declared field, [`ApiError::NoLayoutYet`].
    pub fn write(&self, slot: Slot, index: usize, v: Value) -> Result<(), ApiError> {
        self.with_inputs(slot, |w| w.set(index, v))
    }
    /// [`IoDevice::write`] with a [`Value::Bool`].
    pub fn write_bool(&self, s: Slot, i: usize, v: bool) -> Result<(), ApiError> {
        self.write(s, i, Value::Bool(v))
    }
    /// [`IoDevice::write`] with a [`Value::Int`].
    pub fn write_int(&self, s: Slot, i: usize, v: i16) -> Result<(), ApiError> {
        self.write(s, i, Value::Int(v))
    }
    /// [`IoDevice::write`] with a [`Value::Word`].
    pub fn write_word(&self, s: Slot, i: usize, v: u16) -> Result<(), ApiError> {
        self.write(s, i, Value::Word(v))
    }
    /// [`IoDevice::write`] with a [`Value::Dint`].
    pub fn write_dint(&self, s: Slot, i: usize, v: i32) -> Result<(), ApiError> {
        self.write(s, i, Value::Dint(v))
    }
    /// [`IoDevice::write`] with a [`Value::Real`].
    pub fn write_real(&self, s: Slot, i: usize, v: f32) -> Result<(), ApiError> {
        self.write(s, i, Value::Real(v))
    }
    /// Modify several fields of one input slot and publish them in one go (same frame).
    ///
    /// `f` runs on a scratch copy of the slot's working buffer, not the buffer in
    /// place: on `Err` (or a panicking unwind out of `f`) the working copy — and so
    /// the image — is left exactly as it was before the call, never partially
    /// overwritten by whichever fields `f` got to before failing. The per-slot lock
    /// is held for the whole call, unlike [`IoImage::read_outputs`]'s callback (which
    /// releases its locks first specifically so it can be reentered): `f` must not
    /// call back into this `IoDevice` for `slot` (another `with_inputs`/`write_*` on
    /// it), since `std::sync::Mutex` is not reentrant.
    ///
    /// The working copy is updated before the publish to the image is attempted, so
    /// a call while the AR is down (`f` succeeds but the trailing `write_inputs`
    /// returns [`ApiError::NoLayoutYet`]) is not lost: it is kept in the working copy
    /// and published whole by the first call — to `with_inputs` or a `write_*` — that
    /// succeeds after the AR reconnects.
    pub fn with_inputs<T>(
        &self,
        slot: Slot,
        f: impl FnOnce(&mut SlotWriter<'_>) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let i = self.index_of(slot)?;
        let sm = &self.cfg.submodules()[i];
        let fields = self
            .cfg
            .fields(slot, Direction::Input)
            .ok_or(ApiError::WrongDirection {
                slot: slot.0,
                expected: sm.direction(),
            })?;
        let mut buf = self.inputs[i].lock().unwrap_or_else(|e| e.into_inner());
        let mut scratch = buf.clone();
        let mut w = SlotWriter {
            slot,
            fields,
            bytes: &mut scratch,
        };
        let out = f(&mut w)?;
        *buf = scratch;
        self.image.write_inputs(slot.0, 1, &buf)?;
        Ok(out)
    }

    // ----- diagnosis -----
    /// Queues a channel diagnosis to be raised by the acyclic loop (spec §5.2/§8):
    /// turned into a Low-priority alarm (or held back until the next AR, if none is
    /// up right now) the next time `Device::step` drains the command queue. Rejected
    /// up front, before the queue, if `slot` isn't in the config's submodule table —
    /// the acyclic loop only logs-and-drops an unknown slot (see `DiagStore`), which
    /// would otherwise silently swallow a caller typo.
    ///
    /// The pushed [`Diagnosis`]'s `direction` is not meaningful here: `DiagStore`
    /// overwrites it from the submodule's own declared direction when the command is
    /// applied, so any value works — this passes [`Direction::Input`].
    pub fn raise_diagnosis(
        &self,
        slot: Slot,
        channel: u16,
        error: ChannelError,
        severity: Severity,
    ) -> Result<(), ApiError> {
        self.cfg
            .submodule(slot)
            .ok_or(ApiError::UnknownSlot(slot))?;
        self.diag
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(DiagCommand::Raise(Diagnosis {
                slot,
                channel,
                error,
                severity,
                direction: Direction::Input,
            }));
        Ok(())
    }

    /// Queues the matching channel diagnosis to be cleared. See [`IoDevice::raise_diagnosis`]
    /// for the slot-validation and queueing semantics.
    pub fn clear_diagnosis(
        &self,
        slot: Slot,
        channel: u16,
        error: ChannelError,
    ) -> Result<(), ApiError> {
        self.cfg
            .submodule(slot)
            .ok_or(ApiError::UnknownSlot(slot))?;
        self.diag
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(DiagCommand::Clear {
                slot,
                channel,
                error,
            });
        Ok(())
    }

    /// The currently active set of channel diagnoses, as last published by the
    /// acyclic loop.
    pub fn diagnoses(&self) -> Vec<Diagnosis> {
        self.diag
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The live alarm channel's counters, mirrored from [`crate::alarm::AlarmChannel::stats`]
    /// after every batch of actions.
    ///
    /// These counters are per AR: the device mirrors the *current* channel's
    /// counters, so every field here restarts at 0 on each reconnect (a fresh AR
    /// opens a fresh channel). [`IoDevice::alarm_rx_no_channel`] is the one exception
    /// — it is cumulative across the whole `IoDevice`'s lifetime.
    pub fn alarm_stats(&self) -> AlarmStats {
        AlarmStats {
            sent: self.diag.sent.load(Ordering::Relaxed),
            acked: self.diag.acked.load(Ordering::Relaxed),
            retries: self.diag.retries.load(Ordering::Relaxed),
            unexpected_rx: self.diag.unexpected_rx.load(Ordering::Relaxed),
            send_failures: self.diag.send_failures.load(Ordering::Relaxed),
            ack_timeouts: self.diag.ack_timeouts.load(Ordering::Relaxed),
            rx_err_rta: self.diag.rx_err_rta.load(Ordering::Relaxed),
        }
    }

    /// The alarm counters summed over every AR since the device started: those of
    /// earlier ARs plus [`IoDevice::alarm_stats`] of the current one.
    pub fn alarm_totals(&self) -> AlarmStats {
        let now = self.alarm_stats();
        let e = *self.diag.earlier.lock().unwrap_or_else(|p| p.into_inner());
        AlarmStats {
            sent: e.sent + now.sent,
            acked: e.acked + now.acked,
            retries: e.retries + now.retries,
            unexpected_rx: e.unexpected_rx + now.unexpected_rx,
            send_failures: e.send_failures + now.send_failures,
            ack_timeouts: e.ack_timeouts + now.ack_timeouts,
            rx_err_rta: e.rx_err_rta + now.rx_err_rta,
        }
    }

    /// Cumulative count of alarm frames that arrived with no alarm channel open at
    /// all (unlike [`IoDevice::alarm_stats`], not reset on reconnect).
    pub fn alarm_rx_no_channel(&self) -> u64 {
        self.diag.rx_no_channel.load(Ordering::Relaxed)
    }

    /// Signals the acyclic thread to stop and joins it. Before exiting, the thread
    /// calls [`crate::device::Device::shutdown`] (ERR-RTA "AR removed" plus an AR
    /// abort, which stops the RT runner) if an AR is up. A panic in the acyclic thread
    /// is logged rather than propagated, and treated as a clean stop (`Ok(())`).
    pub fn stop(self) -> Result<(), DeviceError> {
        self.stop.store(true, Ordering::Relaxed);
        let h = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        match h {
            Some(h) => h.join().unwrap_or_else(|e| {
                log::error!("pnio-acyclic thread panicked: {e:?}");
                Ok(())
            }),
            None => Ok(()),
        }
    }
}

/// Compile-time check: `IoDevice` must stay `Send + Sync` (spec §6) — it is shared
/// across the application and acyclic threads via `&IoDevice`/`Arc<IoDevice>`.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<IoDevice>();
};

impl Drop for IoDevice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

/// A consistent copy of one output slot's bytes, decoded on demand.
pub struct SlotSnapshot {
    /// Slot this snapshot was taken from.
    pub slot: Slot,
    bytes: Vec<u8>,
    /// The image's [`Validity`] as of the cycle this snapshot was read in.
    pub validity: Validity,
    fields: Arc<[FieldRef]>,
}
impl SlotSnapshot {
    /// Decodes the field at `index` from the snapshot's bytes.
    /// Errors: [`ApiError::IndexOutOfRange`], [`ApiError::Codec`].
    pub fn get(&self, index: usize) -> Result<Value, ApiError> {
        let f = *self.fields.get(index).ok_or(ApiError::IndexOutOfRange {
            slot: self.slot.0,
            index,
            len: self.fields.len(),
        })?;
        Ok(Value::decode(
            f.ty,
            &self.bytes[f.byte as usize..],
            f.bit as usize,
        )?)
    }
    /// [`SlotSnapshot::get`] requiring [`FieldType::Real`] (else [`ApiError::TypeMismatch`]).
    pub fn real(&self, i: usize) -> Result<f32, ApiError> {
        match self.get(i)? {
            Value::Real(v) => Ok(v),
            v => Err(self.mismatch(i, FieldType::Real, v)),
        }
    }
    /// [`SlotSnapshot::get`] requiring [`FieldType::Bool`] (else [`ApiError::TypeMismatch`]).
    pub fn bool(&self, i: usize) -> Result<bool, ApiError> {
        match self.get(i)? {
            Value::Bool(v) => Ok(v),
            v => Err(self.mismatch(i, FieldType::Bool, v)),
        }
    }
    /// [`SlotSnapshot::get`] requiring [`FieldType::Int`] (else [`ApiError::TypeMismatch`]).
    pub fn int(&self, i: usize) -> Result<i16, ApiError> {
        match self.get(i)? {
            Value::Int(v) => Ok(v),
            v => Err(self.mismatch(i, FieldType::Int, v)),
        }
    }
    /// [`SlotSnapshot::get`] requiring [`FieldType::Word`] (else [`ApiError::TypeMismatch`]).
    pub fn word(&self, i: usize) -> Result<u16, ApiError> {
        match self.get(i)? {
            Value::Word(v) => Ok(v),
            v => Err(self.mismatch(i, FieldType::Word, v)),
        }
    }
    /// [`SlotSnapshot::get`] requiring [`FieldType::Dint`] (else [`ApiError::TypeMismatch`]).
    pub fn dint(&self, i: usize) -> Result<i32, ApiError> {
        match self.get(i)? {
            Value::Dint(v) => Ok(v),
            v => Err(self.mismatch(i, FieldType::Dint, v)),
        }
    }
    /// The slot's raw output bytes, undecoded.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn mismatch(&self, index: usize, requested: FieldType, v: Value) -> ApiError {
        ApiError::TypeMismatch {
            slot: self.slot.0,
            index,
            declared: v.field_type(),
            requested,
        }
    }
}

/// A borrowed handle onto one input slot's working buffer, used from
/// [`IoDevice::with_inputs`] to set several fields before one publish.
pub struct SlotWriter<'a> {
    slot: Slot,
    fields: &'a [FieldRef],
    bytes: &'a mut Vec<u8>,
}
impl SlotWriter<'_> {
    /// Encodes `v` into the working buffer at `index`, without publishing it — see
    /// [`IoDevice::with_inputs`]. Errors: [`ApiError::IndexOutOfRange`],
    /// [`ApiError::TypeMismatch`] if `v`'s type doesn't match the declared field.
    pub fn set(&mut self, index: usize, v: Value) -> Result<(), ApiError> {
        let f = *self.fields.get(index).ok_or(ApiError::IndexOutOfRange {
            slot: self.slot.0,
            index,
            len: self.fields.len(),
        })?;
        if f.ty != v.field_type() {
            return Err(ApiError::TypeMismatch {
                slot: self.slot.0,
                index,
                declared: f.ty,
                requested: v.field_type(),
            });
        }
        v.encode(&mut self.bytes[f.byte as usize..], f.bit as usize)?;
        Ok(())
    }
    /// [`SlotWriter::set`] with a [`Value::Bool`].
    pub fn bool(&mut self, i: usize, v: bool) -> Result<(), ApiError> {
        self.set(i, Value::Bool(v))
    }
    /// [`SlotWriter::set`] with a [`Value::Int`].
    pub fn int(&mut self, i: usize, v: i16) -> Result<(), ApiError> {
        self.set(i, Value::Int(v))
    }
    /// [`SlotWriter::set`] with a [`Value::Word`].
    pub fn word(&mut self, i: usize, v: u16) -> Result<(), ApiError> {
        self.set(i, Value::Word(v))
    }
    /// [`SlotWriter::set`] with a [`Value::Dint`].
    pub fn dint(&mut self, i: usize, v: i32) -> Result<(), ApiError> {
        self.set(i, Value::Dint(v))
    }
    /// [`SlotWriter::set`] with a [`Value::Real`].
    pub fn real(&mut self, i: usize, v: f32) -> Result<(), ApiError> {
        self.set(i, Value::Real(v))
    }
}

fn read_mac(iface: &str) -> Result<MacAddr, ApiError> {
    let path = format!("/sys/class/net/{iface}/address");
    let s = std::fs::read_to_string(&path)
        .map_err(|e| ApiError::Io(std::io::Error::new(e.kind(), format!("{path}: {e}"))))?;
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return Err(ApiError::Io(std::io::Error::other(format!(
            "{iface}: not a MAC address (expected 6 colon-separated hex octets, got {}): {s:?}",
            parts.len()
        ))));
    }
    let mut m = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        m[i] = u8::from_str_radix(p, 16)
            .map_err(|_| ApiError::Io(std::io::Error::other(format!("{iface}: bad mac {s:?}"))))?;
    }
    Ok(MacAddr(m))
}
fn io_err(e: crate::eth::TransportError) -> ApiError {
    ApiError::Io(std::io::Error::other(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cm::ArState;
    use crate::config::{DeviceConfig, Slot};
    use crate::data::FieldType::*;
    use crate::dcp::MockIp;
    use crate::device::DeviceHooks;
    use crate::eth::{MacAddr, MockTransport};
    use crate::pdev::MockLink;
    use crate::rpc::MockRpcTransport;
    use crate::rt::{DataStatus, Layout, RtFrame, RtRunner};
    use crate::testutil::{golden, synthetic_connect_req, RPC_OFF};
    use std::time::Duration;

    const DEV: MacAddr = MacAddr([0x8c, 0xf3, 0x19, 0xcd, 0x19, 0xf8]);

    fn sample() -> DeviceConfig {
        DeviceConfig::builder("pnio-dev")
            .input(Slot(1), &[Real; 16])
            .input(Slot(2), &[Bool; 32])
            .output(Slot(3), &[Real; 16])
            .output(Slot(4), &[Bool; 32])
            .build()
            .unwrap()
    }

    /// A test-only "wire" shared between the acyclic loop's `eth` and the RT thread's:
    /// `push_rx` enqueues onto one shared queue, but `recv_into` only ever returns a
    /// frame whose FrameID falls in this handle's own `range` — mirroring the
    /// `bpf::acyclic_filter`/`bpf::rt_filter` BPF programs that partition a real NIC's
    /// two sockets by FrameID so each wakes only for its own traffic.
    ///
    /// Without this partitioning the two consumers would race a plain FIFO: the
    /// acyclic loop has no `raw_fd` to poll on with mocks, so `Device::step` drains
    /// `eth.recv` in a tight, unthrottled loop (same as `Device::run_with`),
    /// while the RT thread only drains once per ~1ms tick.
    /// The acyclic side would win essentially every time and silently drop every
    /// RTC1 frame as unparsable DCP, so the RT thread would starve.
    #[derive(Clone)]
    struct SharedMock {
        frames: std::sync::Arc<Mutex<std::collections::VecDeque<Vec<u8>>>>,
        /// Frames given to `send`, shared across both handles of a pair (only the
        /// acyclic side ever actually sends through this trait; the RT thread's
        /// cyclic path doesn't) — mirrors `MockTransport::sent`.
        tx: std::sync::Arc<Mutex<Vec<Vec<u8>>>>,
        range: (u16, u16),
    }
    impl SharedMock {
        /// One shared queue, two role-filtered handles: `(acyclic, rt)`.
        fn new_pair() -> (SharedMock, SharedMock) {
            let frames = std::sync::Arc::new(Mutex::new(std::collections::VecDeque::new()));
            let tx = std::sync::Arc::new(Mutex::new(Vec::new()));
            (
                SharedMock {
                    frames: frames.clone(),
                    tx: tx.clone(),
                    range: (0xFC00, 0xFFFF),
                },
                SharedMock {
                    frames,
                    tx,
                    range: (0x8000, 0xBFFF),
                },
            )
        }
        fn push_rx(&self, frame: Vec<u8>) {
            self.frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(frame);
        }
        /// All frames sent via `send`, in order.
        fn sent(&self) -> Vec<Vec<u8>> {
            self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }
    /// The FrameID of a VLAN-tagged or untagged PROFINET frame, or `None` if it isn't
    /// one — same header shapes `RtFrame::parse`/the acyclic BPF filter handle.
    fn frame_id(frame: &[u8]) -> Option<u16> {
        if frame.len() >= 20 && frame[12..14] == [0x81, 0x00] {
            Some(u16::from_be_bytes([frame[18], frame[19]]))
        } else if frame.len() >= 16 && frame[12..14] == [0x88, 0x92] {
            Some(u16::from_be_bytes([frame[14], frame[15]]))
        } else {
            None
        }
    }
    impl crate::eth::EthTransport for SharedMock {
        fn send(&self, f: &[u8]) -> Result<(), crate::eth::TransportError> {
            self.tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(f.to_vec());
            Ok(())
        }
        fn recv_into(
            &self,
            buf: &mut [u8],
            _t: Option<Duration>,
        ) -> Result<Option<usize>, crate::eth::TransportError> {
            let mut q = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            let (lo, hi) = self.range;
            let pos = q
                .iter()
                .position(|f| matches!(frame_id(f), Some(id) if id >= lo && id <= hi));
            match pos.and_then(|i| q.remove(i)) {
                Some(frame) => {
                    buf[..frame.len()].copy_from_slice(&frame);
                    Ok(Some(frame.len()))
                }
                None => Ok(None),
            }
        }
    }

    /// Start on mocks with the AR driven to Data by a synthetic Connect + the golden
    /// Write/PrmEnd/AppReady exchange (their bodies do not depend on the model).
    fn started() -> (IoDevice, SharedMock) {
        let (dev, eth, _rpc) = started_with(sample());
        (dev, eth)
    }

    /// A `MockRpcTransport` the test keeps a handle on after `start_with` takes the
    /// transport, to push requests once the device runs.
    #[derive(Clone)]
    struct SharedRpc(std::sync::Arc<MockRpcTransport>);
    impl RpcTransport for SharedRpc {
        fn send(&self, buf: &[u8], to: std::net::SocketAddr) -> Result<(), RpcError> {
            self.0.send(buf, to)
        }
        fn recv(
            &self,
            timeout: Option<Duration>,
        ) -> Result<Option<(Vec<u8>, std::net::SocketAddr)>, RpcError> {
            self.0.recv(timeout)
        }
    }

    /// Like [`started`], the device running `cfg` while the controller's Connect
    /// still expects the [`sample`] configuration.
    fn started_with(cfg: DeviceConfig) -> (IoDevice, SharedMock, SharedRpc) {
        let model = sample().model(DEV);
        let rpc = SharedRpc(std::sync::Arc::new(MockRpcTransport::new()));
        let cpu = "172.16.2.100:54766".parse().unwrap();
        let cpu_cm = "172.16.2.100:34964".parse().unwrap();
        rpc.0.push_rx(synthetic_connect_req(&model), cpu);
        rpc.0.push_rx(golden("write_req")[RPC_OFF..].to_vec(), cpu);
        rpc.0.push_rx(golden("prmend_req")[RPC_OFF..].to_vec(), cpu);
        rpc.0
            .push_rx(golden("appready_res")[RPC_OFF..].to_vec(), cpu_cm);
        let (eth_acyclic, eth_rt) = SharedMock::new_pair();
        // `rt` must be `Some` — `Device::start_runner` no-ops (never rebuilds the
        // image, never calls the runner factory) when it is `None`, per
        // `device/mod.rs`; `iface` is ignored by `spawn_with_transport` below.
        let rt = Some(RtOptions {
            iface: "mock".into(),
            cpu_pin: None,
            rt_priority: None,
            lock_memory: false,
            busy_wait: None,
        });
        let dev = IoDevice::start_with(
            cfg,
            DEV,
            [172, 16, 2, 10],
            rt,
            eth_acyclic.clone(),
            rpc.clone(),
            move |rt_cfg| RtRunner::spawn_with_transport(rt_cfg, eth_rt.clone()),
            DeviceHooks::default(),
        )
        .unwrap();
        (dev, eth_acyclic, rpc)
    }

    /// Waits for `dev.ready()` — AR at `Data` *and* the image actually laid out.
    /// `ar_state() == Data` alone is not enough: see its doc.
    fn wait_until_ready(dev: &IoDevice) {
        let t0 = std::time::Instant::now();
        while !dev.ready() {
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "AR stuck in {:?}",
                dev.ar_state()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// `rt_snapshot_inputs` is non-blocking (`try_lock`) and can lose a race with the
    /// RT thread's own snapshot of the same buffer; retry rather than assert on the
    /// first attempt.
    fn snapshot_inputs_retry(image: &IoImage, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        for _ in 0..50 {
            if image.rt_snapshot_inputs(&mut buf) {
                return buf;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("rt_snapshot_inputs never got the lock");
    }

    #[test]
    fn reads_before_data_are_no_layout_yet() {
        let cfg = sample();
        let dev = IoDevice::start_with(
            cfg,
            DEV,
            [172, 16, 2, 10],
            None,
            MockTransport::new(),
            MockRpcTransport::new(),
            |c| RtRunner::spawn_with_transport(c, MockTransport::new()),
            DeviceHooks::default(),
        )
        .unwrap();
        assert_eq!(dev.ar_state(), ArState::Idle);
        assert_eq!(
            dev.read_real(Slot(3), 0).unwrap_err(),
            ApiError::NoLayoutYet
        );
        assert_eq!(
            dev.write_real(Slot(1), 0, 1.0).unwrap_err(),
            ApiError::NoLayoutYet
        );
        dev.stop().unwrap();
    }

    #[test]
    fn typed_errors_come_from_the_config_table() {
        let (dev, _eth) = started();
        wait_until_ready(&dev);
        assert_eq!(
            dev.read_real(Slot(9), 0).unwrap_err(),
            ApiError::UnknownSlot(Slot(9))
        );
        assert_eq!(
            dev.read_real(Slot(3), 16).unwrap_err(),
            ApiError::IndexOutOfRange {
                slot: 3,
                index: 16,
                len: 16
            }
        );
        assert_eq!(
            dev.read_bool(Slot(3), 0).unwrap_err(),
            ApiError::TypeMismatch {
                slot: 3,
                index: 0,
                declared: Real,
                requested: Bool
            }
        );
        assert_eq!(
            dev.write_real(Slot(3), 0, 1.0).unwrap_err(),
            ApiError::WrongDirection {
                slot: 3,
                expected: Direction::Output
            }
        );
        assert_eq!(
            dev.read_real(Slot(1), 0).unwrap_err(),
            ApiError::WrongDirection {
                slot: 1,
                expected: Direction::Input
            }
        );
        dev.stop().unwrap();
    }

    /// Builds a valid `0x8001` RTC1 frame for the AR `dev` currently holds: IOPS/IOCS
    /// bytes at `0x80` for every object in the negotiated output layout, `sets` written
    /// at their layout-derived offsets, dst = our device MAC, src = the CPU's MAC
    /// (`params.initiator_mac`). Every offset comes from `Layout::from_ar` against the
    /// live AR params — nothing here is hard-coded to a particular model.
    fn cpu_frame_for(dev: &IoDevice, cfg: &DeviceConfig, sets: &[(Slot, usize, Value)]) -> Vec<u8> {
        let params = dev.ar_params().expect("AR established");
        let model = cfg.model(DEV);
        let layout = Layout::from_ar(&params, &model).unwrap();
        let mut csdu = vec![0u8; layout.output_cr.data_length];
        for obj in &layout.output_cr.objects {
            csdu[obj.iops_off] = 0x80;
        }
        for cs in &layout.output_cr.iocs {
            csdu[cs.iocs_off] = 0x80;
        }
        for &(slot, index, value) in sets {
            let obj = layout
                .output_cr
                .objects
                .iter()
                .find(|o| o.slot == slot.0)
                .unwrap_or_else(|| panic!("slot {} has no output object", slot.0));
            let field = cfg
                .field(slot, Direction::Output, index)
                .unwrap_or_else(|| panic!("slot {} index {index} not declared", slot.0));
            value
                .encode(
                    &mut csdu[obj.data_off + field.byte as usize..],
                    field.bit as usize,
                )
                .unwrap();
        }
        let mut buf = vec![0u8; crate::rt::frame_len(csdu.len())];
        let n = RtFrame {
            frame_id: 0x8001,
            csdu: &csdu,
            cycle_counter: 1024,
            data_status: DataStatus(0x35),
            transfer_status: 0,
        }
        .write(&mut buf, DEV, params.initiator_mac)
        .unwrap();
        buf.truncate(n);
        buf
    }

    #[test]
    fn writes_publish_the_whole_submodule_and_reads_decode_cpu_frames() {
        let (dev, eth) = started();
        wait_until_ready(&dev);
        let cfg = sample();

        // Group write: two fields of slot 1, one publish.
        dev.with_inputs(Slot(1), |w| {
            w.real(0, 1.0)?;
            w.real(15, -2.5)
        })
        .unwrap();
        dev.write_bool(Slot(2), 31, true).unwrap();
        let image = dev.image();
        let params = dev.ar_params().unwrap();
        let layout = Layout::from_ar(&params, &cfg.model(DEV)).unwrap();
        let buf = snapshot_inputs_retry(&image, layout.input_cr.data_length);
        let s1_off = layout
            .input_cr
            .objects
            .iter()
            .find(|o| o.slot == 1)
            .unwrap()
            .data_off;
        let s1 = &buf[s1_off..s1_off + 64];
        assert_eq!(&s1[..4], &[0x3F, 0x80, 0, 0]);
        assert_eq!(&s1[60..64], &[0xC0, 0x20, 0, 0]);

        // Inject a CPU frame carrying REAL 1.0 at slot 3 index 0 and bit 7 (index 31)
        // of slot 4. A real controller resends every cycle, so a background feeder
        // keeps pushing it (~1ms, the CR's own period) instead of a single push +
        // fixed sleep: the RT thread's consumer watchdog (a few ms here) would
        // otherwise expire between one push and the later `Fresh` assertions.
        let frame = cpu_frame_for(
            &dev,
            &cfg,
            &[
                (Slot(3), 0, Value::Real(1.0)),
                (Slot(4), 31, Value::Bool(true)),
            ],
        );
        let stop_feed = std::sync::Arc::new(AtomicBool::new(false));
        let feeder = {
            let stop_feed = stop_feed.clone();
            let eth = eth.clone();
            std::thread::spawn(move || {
                while !stop_feed.load(Ordering::Relaxed) {
                    eth.push_rx(frame.clone());
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        let t0 = std::time::Instant::now();
        loop {
            if dev.read_real(Slot(3), 0) == Ok(1.0) && dev.freshness() == Freshness::Fresh {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "CPU frame never landed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let snap = dev.outputs(Slot(3)).unwrap();
        assert_eq!(snap.real(0).unwrap(), 1.0);
        assert_eq!(dev.read_real(Slot(3), 0).unwrap(), 1.0);
        assert_eq!(dev.freshness(), Freshness::Fresh);
        // Bit 7 of slot 4 byte 3 (field index 31) was set; its neighbor (index 30,
        // bit 6) must still read false — proves the bit write didn't spill over.
        assert!(dev.read_bool(Slot(4), 31).unwrap());
        assert!(!dev.read_bool(Slot(4), 30).unwrap());
        stop_feed.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        dev.stop().unwrap();
    }

    #[test]
    fn with_inputs_rolls_back_the_working_copy_on_error() {
        let (dev, _eth) = started();
        wait_until_ready(&dev);
        let cfg = sample();
        let params = dev.ar_params().unwrap();
        let layout = Layout::from_ar(&params, &cfg.model(DEV)).unwrap();
        let s1_off = layout
            .input_cr
            .objects
            .iter()
            .find(|o| o.slot == 1)
            .unwrap()
            .data_off;

        // Field 0 succeeds, field 99 (out of slot 1's 16 REALs) fails: the whole
        // closure must be rejected without publishing field 0's write.
        let err = dev
            .with_inputs(Slot(1), |w| {
                w.real(0, 1.0)?;
                w.real(99, 0.0)
            })
            .unwrap_err();
        assert_eq!(
            err,
            ApiError::IndexOutOfRange {
                slot: 1,
                index: 99,
                len: 16
            }
        );

        // A later, independent write to a different field of the same slot must see
        // the working copy exactly as it was before the failed attempt: field 0
        // still 0.0 (not the 1.0 the failed closure set on its scratch copy), field 1
        // now 2.0.
        dev.write_real(Slot(1), 1, 2.0).unwrap();
        let image = dev.image();
        let buf = snapshot_inputs_retry(&image, layout.input_cr.data_length);
        let s1 = &buf[s1_off..s1_off + 64];
        assert_eq!(&s1[0..4], &[0, 0, 0, 0]);
        assert_eq!(&s1[4..8], &[0x40, 0x00, 0x00, 0x00]);
        dev.stop().unwrap();
    }

    #[test]
    fn drop_without_stop_does_not_panic() {
        let (dev, _eth) = started();
        wait_until_ready(&dev);
        drop(dev);
    }

    #[test]
    fn raise_diagnosis_reaches_the_wire_and_is_listed() {
        let (dev, eth) = started();
        wait_until_ready(&dev);

        dev.raise_diagnosis(Slot(1), 0, ChannelError::LineBreak, Severity::Fault)
            .unwrap();

        let t0 = std::time::Instant::now();
        loop {
            if eth.sent().iter().any(|f| crate::alarm::is_alarm_frame(f)) {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_millis(500),
                "diagnosis alarm never reached the wire"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(dev.diagnoses().len(), 1);

        assert_eq!(
            dev.raise_diagnosis(Slot(9), 0, ChannelError::LineBreak, Severity::Fault),
            Err(ApiError::UnknownSlot(Slot(9)))
        );

        dev.stop().unwrap();
    }

    #[test]
    fn stop_sends_err_rta() {
        use crate::alarm::{is_alarm_frame, parse_frame, RtaBody};
        use crate::cm::PnioStatus;

        let (dev, eth) = started();
        wait_until_ready(&dev);

        dev.stop().unwrap();

        // The RT thread shares this mock's `tx` buffer with the acyclic loop, so a
        // cyclic frame can land on the wire after the ERR-RTA (Device::shutdown
        // sends it before `dispatch` stops the runner) — the last *alarm* frame is
        // the ERR-RTA, not necessarily the last frame overall. Same filtering as
        // `device::tests::shutdown_sends_err_rta_ar_removed`.
        let sent = eth.sent();
        let last = sent
            .iter()
            .rev()
            .find(|f| is_alarm_frame(f))
            .expect("stop must send an ERR-RTA on the wire");
        let pdu = parse_frame(last).expect("ERR-RTA must parse as an RTA PDU");
        assert_eq!(
            pdu.body,
            RtaBody::Err(PnioStatus::rta_abort(PnioStatus::RTA_ABORT_AR_REMOVED))
        );
    }

    #[test]
    fn facade_exposes_identity_signal_and_peer() {
        let (eth, _) = SharedMock::new_pair();
        let hooks = DeviceHooks {
            ip: Box::new(MockIp::default()),
            link: Box::new(MockLink(true.into())),
            lldp: Some(Box::new(MockTransport::new())),
            on_signal: None,
        };
        let dev = IoDevice::start_with(
            sample(),
            DEV,
            [172, 16, 2, 10],
            None,
            eth,
            MockRpcTransport::new(),
            |c| RtRunner::spawn_with_transport(c, MockTransport::new()),
            hooks,
        )
        .unwrap();
        assert_eq!(dev.net_params().name, sample().station_name());
        assert_eq!(dev.signal_count(), 0);
        assert_eq!(dev.peer(), None);
        assert_eq!(dev.port_mismatch(), None);
        dev.stop().unwrap();
    }

    #[test]
    fn a_differing_slot_fails_with_the_out_of_frame_errors_and_the_others_work() {
        // Slot 2 (input) carries another module than the Connect expects.
        let cfg = DeviceConfig::builder("pnio-dev")
            .input(Slot(1), &[Real; 16])
            .input(Slot(2), &[Bool; 32])
            .output(Slot(3), &[Real; 16])
            .output(Slot(4), &[Bool; 32])
            .module_ident(Slot(2), 0x777)
            .build()
            .unwrap();
        let (dev, eth, rpc) = started_with(cfg.clone());
        wait_until_ready(&dev);

        let diff = dev.module_diff();
        assert_eq!(diff.len(), 1);
        assert_eq!(
            (diff[0].slot, diff[0].state, diff[0].real_module_ident),
            (2, ModuleState::Substitute, 0x777)
        );
        assert_eq!(
            dev.write_bool(Slot(2), 0, true).unwrap_err(),
            ApiError::Image(ImageError::NoInput {
                slot: 2,
                subslot: 1
            })
        );

        // The matching slots exchange as usual: slot 1's write is published ...
        dev.write_real(Slot(1), 0, 1.0).unwrap();
        let params = dev.ar_params().unwrap();
        let layout = Layout::from_ar(&params, &cfg.model(DEV)).unwrap();
        let buf = snapshot_inputs_retry(&dev.image(), layout.input_cr.data_length);
        let s1_off = layout
            .input_cr
            .objects
            .iter()
            .find(|o| o.slot == 1)
            .unwrap()
            .data_off;
        assert_eq!(&buf[s1_off..s1_off + 4], &[0x3F, 0x80, 0, 0]);
        // ... and slot 3's output is read from the CPU frame.
        let frame = cpu_frame_for(&dev, &cfg, &[(Slot(3), 0, Value::Real(1.0))]);
        let stop_feed = std::sync::Arc::new(AtomicBool::new(false));
        let feeder = {
            let stop_feed = stop_feed.clone();
            let eth = eth.clone();
            std::thread::spawn(move || {
                while !stop_feed.load(Ordering::Relaxed) {
                    eth.push_rx(frame.clone());
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        let t0 = std::time::Instant::now();
        while dev.read_real(Slot(3), 0) != Ok(1.0) {
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "CPU frame never landed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // The controller releases the AR (still feeding, so the consumer watchdog
        // cannot abort it first): the mirrored difference goes with it. The Release
        // is the PrmEnd golden with its opnum, block type and command patched (same
        // as `device::tests::release_req`).
        let mut rel = golden("prmend_req")[RPC_OFF..].to_vec();
        rel[64..68].copy_from_slice(&0x200u32.to_le_bytes()); // fresh seq_num
        rel[68] = 1; // opnum Release
        rel[100..102].copy_from_slice(&[0x01, 0x14]); // ReleaseBlockReq
        rel[128..130].copy_from_slice(&[0x00, 0x04]); // command Release
        rpc.0.push_rx(rel, "172.16.2.100:54766".parse().unwrap());
        let t0 = std::time::Instant::now();
        while !dev.module_diff().is_empty() {
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "module_diff() still {:?} after the Release",
                dev.module_diff()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(dev.ar_state(), ArState::Idle);
        assert_eq!(dev.last_abort(), Some(AbortReason::ControllerRelease));
        stop_feed.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        dev.stop().unwrap();
    }

    #[test]
    fn the_params_mirror_is_cleared_when_the_acyclic_thread_ends() {
        let cfg = DeviceConfig::builder("pnio-dev")
            .input(Slot(1), &[Real; 16])
            .input(Slot(2), &[Bool; 32])
            .output(Slot(3), &[Real; 16])
            .output(Slot(4), &[Bool; 32])
            .module_ident(Slot(2), 0x777)
            .build()
            .unwrap();
        let (dev, _eth, _rpc) = started_with(cfg);
        wait_until_ready(&dev);
        assert_eq!(dev.module_diff().len(), 1);
        // The mirror outlives `stop(self)`: keep a handle on it to look after the join.
        let mirror = dev.params.clone();
        dev.stop().unwrap();
        assert!(mirror.lock().unwrap().is_none());
    }
}
