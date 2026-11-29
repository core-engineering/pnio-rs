# Changelog

All notable changes to `pnio` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the crate is pre-1.0 and
follows SemVer's 0.y.z rules (breaking changes bump the minor version).

## [Unreleased]

### Added

- `rpc` / `cm`: DCE-RPC connectionless fragmentation. Fragmented requests (any opnum) are
  reassembled per `(activity, seq_num)` before the usual handling: in-order fragments only,
  duplicates acknowledged again and not appended, a gap acknowledged with the highest
  in-order fragment so the sender resends; at most 4 calls in reassembly, 72 KiB per call,
  dropped after 8 s without a fragment, on a newer sequence number of the same activity, or
  on a `cancel`. Every fragment that requests it (no `NO_FACK`), except the last, is answered
  with a `fack` PDU (body version 0). A response body longer than one 1464-byte datagram is
  sent fragmented, and a `fack` from the controller resends the fragments it reports
  missing. Triggered in practice by a controller that fragments its Connect request, e.g.
  for a device with about 30 submodules. Unit-tested; not yet exercised against a
  controller.
- `RpcHeader::is_fragment`, `is_last_fragment`, `wants_fack`, `serial`, `fragment_body`.

### Changed

- `RpcHeader::parse` accepts fragments (`FLAG1_FRAG`); `RpcError::Fragmented` is now only
  returned for inconsistent fragment fields (a Request/Response with a non-zero `frag_num`
  and no `FLAG1_FRAG`).
- `Cm::handle_datagram` no longer warns about `fack`, `ping` and `ack` PDUs (logged at
  `debug`; `ping` and `ack` are ignored) and logs a controller `cancel` at `info`.
- MSRV raised from 1.74 to 1.77: `thiserror` 2.0.21 requires rustc 1.77.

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

[Unreleased]: https://github.com/core-engineering/pnio-rs/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/core-engineering/pnio-rs/releases/tag/v0.1.0
