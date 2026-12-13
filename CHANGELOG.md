# Changelog

All notable changes to `pnio` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the crate is pre-1.0 and
follows SemVer's 0.y.z rules (breaking changes bump the minor version).

## [Unreleased]

### Changed

- **Breaking:** `RtOptions` and `RtConfig` have a new field, `busy_wait`. Code that builds
  them field by field must add `busy_wait: None` to keep the behaviour it had.
- **Behaviour change:** a Connect whose expected modules differ from the device's, by
  identity or by data length, is accepted instead of refused. The Connect response and the
  ApplicationReady carry a `ModuleDiffBlock` (`0x8104`) naming every difference: a slot the
  device does not have is "no module", a different ModuleIdentNumber "substitute" with every
  requested submodule "wrong", or "no submodule" where the device lacks the subslot, a
  different or missing submodule within a matching module "wrong" (`0x9000`) or "no
  submodule" (`0x9800`). The matching submodules exchange data as
  before; the differing ones are sent with the BAD status "detected by IO device" (`0x40`),
  their outputs are ignored and the typed API on them fails with `ImageError::NoInput` /
  `NoOutput`. The frame lengths come from the controller's expected submodules. The rejection
  codes `0xDB810306`, `0xDB810307`, `0xDB81030A`, `0xDB81030B` and `0xDB81030E` are no
  longer produced; structural refusals keep their status. One refusal is new: an IOCR object
  (IO data or IOCS) naming a (slot, subslot) absent from the request's own expected
  submodules is refused with `(IocrBlock, DataLength)`. A matching configuration gives the
  same frames as before, with no `ModuleDiffBlock`. The device logs one `warn` line per
  differing module.
- **Breaking:** `cm::ArParams` has two new fields, `expected` and `module_diff`;
  `rt::IoObject` has a new field `iops` and `rt::CsObject` a new field `iocs` (the status byte
  sent for that submodule). Code that builds them field by field must set them.

### Added

- 250 µs: `DeviceConfigBuilder::min_device_interval(8)` is accepted, and the GSDML then
  declares the send clocks 8, 16 and 32. Run for an hour on an S7-1515, no missed tick
  (`docs/bench-pnet-device.md` §6m).
- `RtOptions::busy_wait`: the RT thread wakes up that long before each cycle deadline and
  spins on the clock until the deadline. At 250 µs with an 80 µs lead, the median tick
  lateness went from 42 µs to 0 and its p99.99 from 74 to 16 µs. Off by default.
- `typed_bringup`: `--busy-wait-us` and `--app-period-us`; `gen_gsdml --interval 8`.
- `IoDevice::alarm_totals()`: the alarm counters summed over every AR since the device
  started (`alarm_stats()` restarts at each reconnect). The `typed_bringup` exit summary
  prints these.
- `IoDevice::module_diff()` (and `Device::module_diff()`): the module differences of the
  current AR, empty when everything matches or no AR is up (`ModuleDiff`, `ModuleState`,
  `SubmoduleDiff`, `SubmoduleState` in `pnio::api`). `rt::IOXS_BAD_BY_DEVICE`.
  `ModuleState` and `SubmoduleState` are `#[non_exhaustive]`: a `match` on them needs a
  wildcard arm.
- **Experimental**, behind the off-by-default feature `fsim`: a simulated F-device
  (SIMULATOR - NOT A SAFETY DEVICE), a bench test tool only. One F input module with 8
  channels (`DeviceConfigBuilder::f_input_simulator`, its GSDML description), the F-parameter
  check, the F-device state machine for the subset `F_CRC_Seed` = 0 with a 3-octet CRC2, a
  fault schedule (corrupted CRC2, silence, device fault), `pnio::fsim::runtime::FSim` on an
  `IoDevice`, and the `fsim_bringup` example. Outside the compatibility promise. A build
  without the feature is unchanged.
- `typed_bringup`: `--without-slot <n>` (repeatable) leaves a slot out of the sample device,
  so that the controller's module there is reported as "no module". The application cycle
  skips the slots left out and those `module_diff()` names, logs the differences when the AR
  comes up, and the exit summary prints the last ones seen.

## [0.2.1] — 2026-12-11

Connect rejections that name the right field, and one module type in several slots. Run on an
S7-1515 with TIA Portal V21 (`docs/bench-pnet-device.md` §6l).

### Fixed

- Connect rejections name the offending field the way IEC 61158-6-10 counts it,
  from the block header (`BlockType` = 0, `BlockLength` = 1, the two version bytes,
  then the block's own fields). `ErrorCode2` was counted without the header, so a
  controller's diagnostic buffer pointed at the wrong field: ARType is now 4 (was 1),
  a NIL ARUUID 5 (was 2), an IOCR's DataLength 8 (was 5), FrameID 9 (was 6) and
  NumberOfAPIs 19 (was 15), an ExpectedSubmodule's ModuleIdentNumber 7 (was 4), a
  missing subslot 10 (was 7), SubmoduleIdentNumber 11 (was 6) and SubmoduleDataLength
  14 (was 7), AlarmCRType 4 (was 1). A slot the device does not have is reported against
  SlotNumber (6) instead of the subslot, and an IOCRType other than Input or Output against
  IOCRType (4). Numbering checked against the checking rules of IEC 61158-6-10:2023.
- Problems with the Connect request as a whole are reported under `ErrorCode1 = 64`
  (CMRPC) instead of being attributed to a block: a duplicated ARBlockReq and a missing or
  duplicated AlarmCRBlockReq are `WrongBlockCount` (3), an unknown block type
  `UnknownBlocks` (1), no Input or no Output CR `IOCRMissing` (2), a third CR
  `OutOfProviderConsumerOrAlarmResources` (7), and blocks that do not fit the NDR args
  `ArgsLengthInvalid` (0) — previously `(ARBlock, 0)`, `(ARBlock, 0xff)`,
  `(IOCRBlock, 1)` and `(ARBlock, 0xfe)`. A request with no ARBlockReq keeps
  `(ARBlock, BlockType)`. A bad block version is reported against `BlockVersionHigh`/`Low`,
  a `BlockLength` below 2 or a body too short or too long for its fields against
  `BlockLength`, a station name that is not UTF-8 against `CMInitiatorStationName` (13) and
  a DataDescription that is neither Input nor Output against `DataDescription` (13).
- Every Connect rejection is logged (`warn`), whether decided while parsing the request or
  while validating it against the device, with the PNIOStatus answered.
- Checked on an S7-1515: the CPU records the status of a rejected Connect in its diagnostic
  buffer entry (`DB 81 03 07` for a wrong ModuleIdentNumber).

### Added

- `config`: `DeviceConfigBuilder::module_ident(slot, ident)` sets the ModuleIdentNumber of a
  slot (default `0x100 + slot`, unchanged), so that one module type can sit in several slots,
  as a controller configures it from a GSDML where the module is `AllowedInSlots` of more than
  one (reported and first implemented in #14, run by the contributor on an S7-1211C with the
  same module in slots 1 and 2: the Connect was rejected with `0xdb818304` before).
  `DeviceConfig::module_ident(slot)` and `module_types()` read it back. Slots sharing a
  number must have the same input and output fields; `build()` otherwise fails with
  `ConfigError::ModuleIdentLayoutMismatch`, and with `BadModuleIdent` for `0` (reserved) or
  `ModuleIdentForUnknownSlot` for a slot that is not declared.
- `gsdml`: a ModuleIdentNumber shared by several slots is rendered as one `ModuleItem`, named
  after the lowest of them, with one `ModuleItemRef` listing them in `AllowedInSlots`. A
  device without shared numbers renders as before. Imported into TIA V21 and run on an
  S7-1515 with the module in slots 1 and 2 (AR, cyclic data and a channel diagnosis per slot).
- `cm::status`: the `ErrorCode2` field positions of every Connect-request block as
  named constants (`block_field`, `ar_field`, `iocr_field`, `expected_submodule_field`,
  `alarm_cr_field`), `CmrpcReason` and `PnioStatus::connect_reject_cmrpc` for the
  `ErrorCode1 = 64` rejections. All re-exported from `cm`.

### Changed

- `ConfigError` is `#[non_exhaustive]`: it gains three variants in this release and may gain
  more. A `match` on it needs a wildcard arm.
- `cm::ConnectReq::parse` returns the `PnioStatus` to answer with as its error;
  `CmError::Reject` is gone.

## [0.2.0] — 2026-12-05

Plan 8 (PDEV / LLDP / DCP Set). Run against real controllers: DCP with TIA on an S7-1518HF R/H
pair (2026-10-30), the port check, the PDEV reads and the wrong-partner alarm on an S7-1515
(2026-12-05, `docs/bench-pnet-device.md` §6j), a conforming topology and 2 ms cyclic data on the
R/H pair (same day, §6k). What TIA never sent stays unit-tested only: I&M1-3
writes, PDPortDataAdjust, CheckMAUType, ResetToFactory `5/6` (`docs/pdev-golden-frames.md` §4.1).

### Added
- GSDML V2.31 profile: `PNIO_Version="V2.31"`, `LLDP_NoD_Supported`, `ResetToFactoryModes="2 4"`,
  `CertificationInfo`, interface `SupportedProtocols="LLDP"`.
- `dcp`: Set-NameOfStation, Signal and Reset-to-factory (modes 2 and 4); `dcp::name` validation;
  `NetParams`, `NetStore` (text file), `IpConfigurator` (`IpCommand` / `NoopIp` / `MockIp`).
- `eth`: `EthProto` and `AfPacketTransport::open_with`.
- `lldp`: LLDPDU codec (PROFINET and IEEE 802.3 TLVs), `LldpError`.
- `pdev`: single-port state and peer tracking with TTL; `pdev::records` for PDPortDataReal
  (`0x802A`), PDInterfaceDataReal (`0x8080`), PDPortDataCheck (`0x802B`), PDPortDataAdjust
  (`0x802F`), PDInterfaceAdjust (`0x8071`), PDRealData (`0xF841`), PDExpectedData (`0xF842`).
- `diag`: remote-mismatch ExtChannelDiagnosis (ChannelErrorType `0x8001`, USI `0x8002`).
- `cm`: per-record Write statuses, `Cm::set_station_name`, `AbortReason::{DcpSet, ResetToFactory}`.
- `device`: DCP effects, LLDP socket, PDEV tick, hooks, TTL-0 LLDPDU at shutdown.
- `device`: `Device::run_with(stop, after_step)`, the loop of `Device::run` with a per-step callback.
- `api`: `StartOptions { net_store, apply_ip, lldp, on_signal }`, `start_with(.., hooks)`,
  `IoDevice::{net_params, signal_count, peer, port_mismatch}`.
- End-to-end test over a veth pair (`tests/veth_e2e.rs`, `scripts/veth-e2e.sh`, CI job): the
  device on real `AF_PACKET`/UDP sockets against a scripted controller in its own network
  namespace (DCP Identify/Set/Signal, AR establishment, cyclic data both ways, LLDP, shutdown).
- `typed_bringup`: `--net-store`, `--apply-ip` (opt-in: applying needs root or
  `setcap cap_net_admin+ep` on the `ip` binary), `--no-lldp`.

### Changed
- API surface: the protocol layers `alarm`, `cm`, `dcp`, `device`, `eth`, `lldp`, `pdev`, `rpc`
  and `rt` are `#[doc(hidden)]` (still `pub`, no 0.x stability promise), as are the plumbing items
  `DeviceConfig::{model, setup, dcp_properties, activity_seed}`, `diag::DiagStore`,
  `IoDevice::image` and `Peer::from_pdu`. The types the facade exposes are re-exported from
  `pnio::api` (`RtOptions`, `ArState`, `AbortReason`, `AlarmStats`, `MacAddr`, `NetParams`, `Peer`,
  `Mismatch`, `Validity`, `Freshness`, `WatchdogState`, `RtStats`, `StatsSnapshot`, `Histogram`,
  `HistSnapshot`, `DeviceError`, `ImageError`, `TransportError`, `RpcError`); the old paths keep
  compiling.
- `StartOptions` has four new fields (breaking for struct literals); `DeviceSetup` gained
  `net_store` and `iface`; `Device::new_with(.., hooks, now)`.
- `dcp::decide_set(req, &DeviceProperties) -> Vec<(u8, u8, SetBlockError)>` →
  `decide_set(&SetRequest) -> Vec<SetDecision>` (per-block `Effect`, no current-properties
  guard); `cm::build_write_res(req, statuses)` signature; `start_with` signature (takes
  `DeviceHooks`); new `Action::WriteAccepted`.
- Non-OK I&M writes now reach the wire (per-record Write status).
- `IpCommand` flushes IPv4 only (`ip -4 addr flush`): the IPv6 link-local address survives.
- The stored IP suite is re-applied to the interface at startup when a `NetStore` supplied
  the identity (a failure is logged, never fatal).

### Fixed
- TIA's `0xF841` / `0xF842` probes no longer answer "invalid index".
- `rpc`: on a host with several IPv4 addresses, RPC responses and the device's own
  ApplicationReady call leave from the address the controller wrote to, no longer from the
  one the kernel picks for the route (issue #10, reported with an S7-1211C: the controller
  dropped the Connect response). Linux only, through `IP_PKTINFO` on the wildcard socket: no
  address has to be on the interface when the device starts, and one given later by a DCP
  Set is followed. Unit-tested on loopback; the one-address bench cannot show the fault.
- DCP Set-IP no longer requires the suite to equal the configured one.
- `cm`: the Connect response no longer carries an ARServerBlockRes when the controller asks
  for Legacy startup (`ARProperties` bit 30 clear); the block is kept for Advanced startup.
  With the block present an S7-1211C repeated its Connect request and never completed the
  AR; without it the AR reaches data exchange (reported and fixed in #12 / #13, tested by
  the contributor on that controller). `cm::ArParams` gains the field `advanced_startup`.
  The generated GSDML still declares `StartupMode="Advanced"` only.
- `cm`: `DataDescription` of an ExpectedSubmoduleBlockReq is read in wire order,
  SubmoduleDataLength, LengthIOPS, LengthIOCS: `length_iops` and `length_iocs` held each
  other's octet. No effect with a controller that sends 1 for both, which is every one seen
  so far, and neither field is checked.
- `cm`: a block whose `BlockLength` is below 2 is rejected, and so is an ARBlockReq, IOCRBlockReq,
  ExpectedSubmoduleBlockReq or AlarmCRBlockReq whose `BlockLength` is larger than its fields need.
  Both were accepted before.
- `rt`: `tick_lateness` is measured from the instant the cycle timer is armed, not from the first
  wake-up. The lateness of the first wake was subtracted from every later sample, so earlier
  figures understate the real lateness by that amount.

### Removed
- `pnio::version()`, a smoke test left over from the scaffold (the crate version is in Cargo metadata).

## [0.1.1] — 2026-11-29

### Added

- `rpc` / `cm`: DCE-RPC connectionless fragmentation. Fragmented requests (any opnum) are
  reassembled per source address, activity and sequence number before the usual handling:
  in-order fragments only, duplicates acknowledged again and not appended, a gap
  acknowledged with the highest in-order fragment so the sender resends; at most 4 calls in
  reassembly, 72 KiB and 1152 fragments per call, dropped after 8 s without a fragment, on a
  newer sequence number of the same activity, or on a `cancel`. Every fragment that
  requests it (no `NO_FACK`), except the last, is answered with a `fack` PDU (body version
  0); a late fragment of a call already answered is acknowledged with the request's last
  fragment. A response body longer than one 1464-byte datagram is sent fragmented, and a
  `fack` from the requester resends the fragments it reports missing, each resent fragment
  with a new serial number.
  Hardware status: this release was run against an S7-1500 R/H redundant controller pair,
  with a device of 29 submodules at a 2 ms update time. The Connect request arrived as two
  fragments (1384 + 447 bytes, 1831 bytes reassembled, the first one requesting a `fack`);
  one `fack` (body version 0) was sent and accepted; the ApplicationReady Response came from
  the same IP address as the Connect (one CPU's own address, not the pair's system address),
  from another UDP port, and was accepted; the AR reached data exchange within the same
  second. A 900 s run sent 447,431 cyclic frames and accepted 447,427, with no missed tick,
  no watchdog expiration, no link error, and no Response or `fack` ignored. On another run,
  after the leading CPU had changed, the Connect came from the other CPU's address: each AR
  used one CPU address throughout. An earlier revision of this branch also re-established
  the AR by itself after device restarts.
  Not triggered on hardware: a switchover of the pair during an AR, a `fack`-driven resend
  and a retransmitted request, so the requester check on resends, the per-source eviction,
  the `fack` number of a late fragment and the serial numbers of resent fragments are
  unit-tested only; a fragmented *response* sent by this device has never been seen by a
  real controller.
- `RpcHeader::is_fragment`, `is_last_fragment`, `wants_fack`, `serial`, `fragment_body`.

### Changed

- `RpcHeader::parse` accepts fragments (`FLAG1_FRAG`); `RpcError::Fragmented` is now only
  returned for inconsistent fragment fields (a Request/Response with a non-zero `frag_num`
  and no `FLAG1_FRAG`).
- `Cm::handle_datagram` no longer warns about `fack`, `ping` and `ack` PDUs (logged at
  `debug`; `ping` and `ack` are ignored) and logs a controller `cancel` at `info`.
- MSRV raised from 1.74 to 1.77: `thiserror` 2.0.21 requires rustc 1.77.

### Fixed

- `Cm`: the body of a Response PDU (the controller's answer to the ApplicationReady call)
  is its `frag_len` bytes after the header, no longer everything that follows it; a
  `frag_len` past the end of the datagram is an error.

### Security

- `Cm`: a cached response is resent (on a retransmitted request or a `fack`) only to a
  datagram from the requester's IP address; any other is ignored. Otherwise a small spoofed
  `fack` or request copy naming a cached call would make the device send the whole
  response, up to many 1464-byte fragments, to any host, every time (in 0.1.0, a request
  copy from any host got the cached one-datagram response).
- `rpc` reassembly: when all slots are taken, a new call evicts the oldest call of its own
  source address, and the oldest of all only if its source holds none, so a host opening
  many calls cannot push out the controller's call in progress. A host that spoofs the
  controller's address can still interfere: the protocol has no authentication.
- `Cm`: a Response PDU reaches the AR state machine only if a call of the device is
  outstanding, the Response carries the device's activity UUID and it comes from the
  relation's controller IP address (in 0.1.0, any Response datagram was taken as the
  answer to the ApplicationReady call). Its sequence number is not checked yet.

## [0.1.0] — 2026-08-31

First published version (crates.io `pnio 0.1.0`, tag `v0.1.0`). A PROFINET RT IO-Device (Conformance Class A, RT class 1) in pure
Rust, validated byte-exact against captures from an S7-1500 (1515-2 PN, TIA V21) and in
hardware-in-the-loop at 1 ms and 500 µs on Linux `PREEMPT_RT`.

### Added
- `eth`: L2 framing (VLAN-tagged `0x8892`), `AF_PACKET` transport with classic BPF filters, mock transport.
- `dcp`: Identify (name filter, all) and Set-IP on the device side.
- `rpc` / `cm`: DCE-RPC CL codec over UDP 34964, AR establishment state machine (Connect, Write,
  PrmEnd, ApplicationReady, Release, controller reconnect), record dispatch.
- `rt`: cyclic PPM/CPM exchange with IOPS/IOCS, cycle counter, consumer watchdog, data status
  (incl. the station problem indicator), `SCHED_FIFO` runner with CPU pinning and memory
  locking; 1 ms and 500 µs held on a real controller with zero missed ticks.
- `alarm`: RTA-PDU codec and a one-alarm-in-flight sender/receiver (retries, dedup, ERR-RTA
  both ways), byte-exact against a p-net capture.
- `diag`: application channel diagnosis (`raise_diagnosis` / `clear_diagnosis`) → Diagnosis /
  DiagnosisDisappears alarms, problem indicator, replay after an AR loss.
- `im` + `cm::records`: I&M0 from the device configuration, I&M1-3 readable/writable with an
  optional raw-bytes file store; `Read` / `ReadImplicit` of `0xAFF0..=0xAFF3`.
- `config` / `gsdml`: typed device declaration (builder) and a GSDML V2.4 rendered from the same
  object (`Writeable_IM_Records`, `MinDeviceInterval` 500 µs / 1 ms), accepted by TIA V21.
- `api`: `IoDevice` facade — typed reads/writes, per-slot consistent snapshots, diagnosis API,
  alarm statistics, `im_store`.
- Examples: `typed_bringup` (HIL bring-up with verdict), `latency_probe`, `gen_gsdml`,
  `ar_bringup`, `rt_bringup`; bench scripts and HIL reports under `docs/` and `bench/`.

### Known limitations
- DCP Set-NameOfStation / Signal (flash) / Reset-to-factory not implemented: the station name
  comes from the configuration.
- Process alarms, manufacturer-specific diagnosis, plug/pull alarms, diagnosis record reads
  (`0x800x`, `0xF8xx`) are not implemented (answered with PNIORW "invalid index").
- TIA V21 issued no I&M1-3 write to this device with `PNIO_Version="V2.3"`; the I&M1-3 write
  path is unit-tested but not yet exercised by a controller.
- Development identity `0xFFFF`/`0x0001`; not certified by PI. Linux only (`AF_PACKET`).

[Unreleased]: https://github.com/core-engineering/pnio-rs/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/core-engineering/pnio-rs/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/core-engineering/pnio-rs/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/core-engineering/pnio-rs/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/core-engineering/pnio-rs/releases/tag/v0.1.0
