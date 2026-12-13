# pnio

[![CI](https://github.com/core-engineering/pnio-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/core-engineering/pnio-rs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/pnio.svg)](https://crates.io/crates/pnio)
[![docs.rs](https://img.shields.io/docsrs/pnio)](https://docs.rs/pnio)
![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)
![MSRV](https://img.shields.io/badge/MSRV-1.77-informational)

A **PROFINET RT IO-Device** (Conformance Class A, RT class 1) in **pure Rust**, for Linux
`PREEMPT_RT`. It lets an edge computer sit on a PLC's PROFINET IO system like any other
field device — the controller (an S7‑1500 in our bench) exchanges cyclic process data with it
every **500 µs or 1 ms**, sees its **diagnosis alarms**, reads its **I&M identification**, and
you program the device side in Rust with typed reads and writes.

Validated **byte‑exact** against captures of a real S7‑1515‑2 PN (TIA Portal V21) and in
hardware‑in‑the‑loop: a 12 h 51 soak at 500 µs with 0 missed cycles, tick lateness p99.99 ≈ 20 µs on a
4‑core Atom.

> **Disclaimer.** Community project, **not affiliated with, endorsed or certified by**
> PROFIBUS & PROFINET International (PI). "PROFINET" is a registered trademark of PNO. This is a
> **clean‑room** implementation from the public IEC 61158/61784 standards and from Wireshark
> captures; no normative text is reproduced.

## What you get

- **Cyclic real‑time exchange** (`rt`): PPM/CPM with IOPS/IOCS, cycle counter, consumer watchdog,
  data status (incl. the station problem indicator), on a `SCHED_FIFO` thread pinned to an
  isolated core, memory locked. 500 µs and 1 ms send clocks held against a real controller.
- **AR establishment** (`cm`, `rpc`): DCE‑RPC Connect / Write / PrmEnd / ApplicationReady /
  Release, controller reconnect, record reads and writes.
- **Module differences** (`cm`): a controller whose project expects other modules than the
  device has still connects. The differences go back in a `ModuleDiffBlock`, the differing
  submodules are sent with a BAD status, the others exchange data, and
  `IoDevice::module_diff()` tells the application which slots are left out.
- **Discovery** (`dcp`): Identify and Set‑IP on the device side.
- **Alarm channel** (`alarm`): RTA codec and a sender/receiver with retries, deduplication and
  ERR‑RTA in both directions — the controller learns about a device stop within a millisecond
  instead of waiting for its watchdog.
- **Channel diagnosis** (`diag`): `raise_diagnosis` / `clear_diagnosis` from your code → the
  CPU's diagnostic buffer, OB82 and the device fault state; re‑announced after an AR loss.
- **I&M records** (`im`): I&M0 from the device configuration, I&M1‑3 readable/writable with an
  optional file store.
- **Typed configuration → GSDML** (`config`, `gsdml`): declare slots and fields in Rust, render the
  GSDML V2.4 TIA imports from the same object — no drift between what the controller expects and
  what the device does.
- **A small facade** (`api::IoDevice`): typed `BOOL`/`INT`/`WORD`/`DINT`/`REAL` reads and writes,
  per‑cycle‑consistent slot snapshots, freshness/validity of the controller's data.

A bench test tool, the [simulated F-device](#simulated-f-device-experimental), sits behind the off-by-default feature `fsim`.

## Quick Start

```bash
cargo add pnio            # https://crates.io/crates/pnio — API docs: https://docs.rs/pnio
# or, to hack on it:
git clone https://github.com/core-engineering/pnio-rs.git
cd pnio-rs
cargo test                                   # unit suite + byte-exact capture replays
cargo run --example gen_gsdml -- --out .     # the GSDML matching the sample declaration
```

Linux only: the `AF_PACKET` backend needs `CAP_NET_RAW`/`CAP_NET_ADMIN` at runtime (plus
`CAP_SYS_NICE`/`CAP_IPC_LOCK` for the real‑time thread); tests that need a real socket are
`#[ignore]`d. `scripts/veth-e2e.sh` runs the stack end to end against a scripted controller over
a veth pair, without root (see [CONTRIBUTING](CONTRIBUTING.md#development)).

Declare the device's process data, start it, exchange typed values:

```rust
use pnio::api::{IoDevice, RtOptions, StartOptions};
use pnio::config::{DeviceConfig, Slot};
use pnio::data::FieldType;

let cfg = DeviceConfig::builder("pnio-dev")
    .input(Slot(1), &[FieldType::Real; 16])   // device -> controller (%I)
    .output(Slot(3), &[FieldType::Real; 16])  // controller -> device (%Q)
    .build()
    .expect("valid declaration");

let dev = IoDevice::start(cfg, StartOptions {
    iface: "eno2".into(),
    ip: [172, 16, 2, 10],
    rt: Some(RtOptions { iface: "eno2".into(), cpu_pin: Some(3), rt_priority: Some(80), lock_memory: true }),
    app_cpus: Some(vec![0, 1, 2]),
    im_store: Some("/var/lib/pnio/im.bin".into()),   // persists the I&M1-3 written by TIA
    net_store: Some("/var/lib/pnio/net.txt".into()), // persists the name/IP assigned by DCP Set
    apply_ip: false,                                 // true: push a DCP-assigned IP to the interface, needs root
                                                     // or `setcap cap_net_admin+ep /usr/sbin/ip` (not inherited)
    lldp: true,                                      // LLDP neighbourhood + PDEV records (EtherType 0x88CC)
    on_signal: None,                                 // optional "flash the LED" callback for DCP Signal
}).expect("start (needs cap_net_raw/cap_net_admin/cap_sys_nice/cap_ipc_lock)");

while !dev.ready() {
    std::thread::sleep(std::time::Duration::from_millis(5));
}
// Echo the controller's first REAL back into our first input, consistently per cycle.
if let Ok(out) = dev.outputs(Slot(3)) {
    dev.with_inputs(Slot(1), |w| w.real(0, out.real(0)?)).ok();
}
```

Tell the controller something is wrong, then that it is fixed:

```rust
use pnio::diag::{ChannelError, Severity};

dev.raise_diagnosis(Slot(1), 0, ChannelError::LineBreak, Severity::Fault)?;
// -> "Wire break on input channel 0" in the CPU's diagnostic buffer, device shown in fault,
//    ProblemIndicator cleared in every cyclic frame until:
dev.clear_diagnosis(Slot(1), 0, ChannelError::LineBreak)?;
```

`IoDevice::alarm_stats()` mirrors the live alarm channel (counters restart with each AR);
`alarm_rx_no_channel()` is the one process‑wide counter. The GSDML for your declaration comes from
`pnio::gsdml::render` (see the `gen_gsdml` example and [`docs/gsdml.md`](docs/gsdml.md) for the
TIA import and XSD validation steps).

> ⚠️ **Identity.** The builder's default identity (`vendor_id = 0xFFFF`, `device_id = 0x0001`)
> is a **development value, not a PI‑assigned ID**. Set `.identity(vendor_id, device_id)` before
> any deployment outside the lab.

## Status

| Area | Module | Status |
|---|---|---|
| L2 framing, `AF_PACKET` transport, BPF filters, mock | `eth` | ✅ |
| DCP Identify (name / all), Set‑IP | `dcp` | ✅ HIL (Identify, Set‑IP) |
| DCP Set‑NameOfStation, Signal, Reset‑to‑factory (modes 2 and 4), `NetParams` + text‑file `NetStore`, IP applied via `IpConfigurator` | `dcp` | ✅ HIL with TIA on an S7‑1518HF R/H pair (name, IP, flash, reset as TIA sends it); `5/6` modes unit‑tested only |
| LLDP codec + neighbourhood, PDEV records (`0x802A/B/F`, `0x8071`, `0x8080`, `0xF841/2`), remote‑mismatch diagnosis | `lldp`, `pdev`, `diag` | ✅ HIL on an S7‑1515 (check written at start‑up, `0xF841/2` read by the CPU and shown by TIA, wrong‑partner alarm acknowledged); `0x802F` and CheckMAUType never sent by TIA ([`docs/pdev-golden-frames.md`](docs/pdev-golden-frames.md)) |
| GSDML V2.31 profile (`LLDP_NoD_Supported`, `CertificationInfo`, `ResetToFactoryModes`) | `gsdml` | ✅ accepted by TIA V21 (S7‑1515 and R/H pair); I&M1‑3 still never written by TIA |
| DCE‑RPC CL codec, UDP transport, fragmentation (reassembly, fack) | `rpc` | ✅ — fragmented requests HIL (R/H pair, 2 ms); fragmented responses and resends unit‑tested only |
| AR state machine, records, reconnect | `cm` | ✅ HIL |
| Cyclic exchange, watchdog, RT thread | `rt` | ✅ HIL — 500 µs / 1 ms, 0 missed ticks |
| Alarm channel (RTA, retries, ERR‑RTA) | `alarm` | ✅ HIL — byte‑exact vs a p‑net capture |
| Channel diagnosis, problem indicator, replay | `diag` | ✅ HIL |
| I&M0 read; I&M1‑3 read/write + file store | `im`, `cm::records` | ✅ I&M0 HIL; I&M1‑3 unit‑tested (see Limitations) |
| Typed configuration, generated GSDML | `config`, `gsdml` | ✅ HIL — imported by TIA V21 |
| Device facade, typed I/O | `api` | ✅ HIL |
| pcap/pcapng replay harness (feature `capture`, default on) | `capture` | ✅ |

Measured on the bench (Atom E3940, Debian 13 `PREEMPT_RT`, S7‑1515‑2 PN, TIA V21, X1 port at
500 µs): tick lateness p99.99 13‑22 µs / max ≤ 66 µs, 12 h 51 soak with 0 anomalies over 79.7 M
application samples, controller‑side abort detected in 0.65 ms on device stop. Full reports:
[`docs/bench-pnet-device.md`](docs/bench-pnet-device.md).

## Limitations (0.2)

- **No process alarms** (OB40), manufacturer‑specific diagnosis codes, plug/pull alarms,
  or diagnosis record reads (`0xF820`, `0xF00C`, `0xF80C` — answered "invalid index"; the PDEV
  reads `0xF841`/`0xF842` are served).
- **PDEV / LLDP / DCP Set, what the bench has not shown**: TIA V21 never wrote I&M1‑3 to the
  device, under `PNIO_Version="V2.31"` either, so that write path is unit‑tested only; so are
  PDPortDataAdjust, CheckMAUType and DCP ResetToFactory `5/6`, which TIA did not send. The
  topology was only run with a wrong partner configured, not with a correct one.
- **No SNMP, no MRP, no PTP/IRT, single port** (subslot `0x8001`); DCP Reset‑to‑factory modes 1, 3
  and 8 are refused, `AdjustLinkState`/`AdjustMAUType` are stored but never applied.
- **RT class 1 only** (no IRT).
- **DCE‑RPC fragmentation, partial**: fragmented requests are reassembled and facked (run
  on a redundant controller pair, see the changelog); fragmented responses are sent but were
  never exercised by a controller, and the resend paths (a `fack` or a retransmitted request
  from the controller, a switchover of a redundant pair) were not triggered. No `ping`
  reply, no `cancel_ack`, no retransmission timer for our own fragments, no `reject` PDU for
  an oversized request, and a fragmented Response to the device's own ApplicationReady call
  is dropped.
- **Linux only**, single AR, development Vendor ID — **not PI‑certified**.

## Simulated F-device (experimental)

> ⚠️ **SIMULATOR - NOT A SAFETY DEVICE.** A test tool for a bench F-CPU, never a safety
> component: not developed, assessed or certified for any safety integrity level. Never wire
> it into a machine, never use its values for a safety function.

The feature `fsim` (off by default) adds `pnio::fsim`: one simulated F input module with
8 channels that holds the F exchange of IEC 61784-3-3 with an F-CPU, and injects three faults
on demand (corrupted CRC2, silence, device fault). It is there to see what an F-CPU and its
engineering tool do with a device built on `pnio`, and to provoke the passivations on a bench.
A build without the feature is unchanged.

Generate the GSDML, import it in TIA, place the module in slot 1 of the device (station name
`pnio-fsim` unless `--station-name` says otherwise) and give it an F-destination address, then
run the simulator with the same address:

```bash
cargo run --release -p pnio --features fsim --example fsim_bringup -- --write-gsdml .
cargo build --release -p pnio --features fsim --example fsim_bringup
sudo setcap cap_net_raw,cap_net_admin+eip target/release/examples/fsim_bringup
target/release/examples/fsim_bringup --interface eno2 --ip 172.16.2.10 --f-dest-add 100 \
    --inject crc@30 --inject silent@60 --inject device-fault@90:5
```

`--pattern fixed:<hex octet>` holds the 8 channels, `walk` (the default) moves one set bit
every second. Fault times are seconds from the run start: the first moment the simulator is
in its running state with `FV_activated` clear in its status octet, whether or not the F-CPU
holds `activate_FV` (the module has inputs only, so the run is judged from the device side).
`crc@<s>` corrupts the next acknowledgment (the first one that answers a new host message
after `<s>`) and its repeats, until the following host message or twice `F_WD_Time` after the
corruption began; `silent@<s>[:<s>]` freezes the acknowledgment (default twice `F_WD_Time`);
`device-fault@<s>[:<s>]` reports a device fault (default 5 s; at least 1 s, shorter is refused
because the status bit must span several monitoring numbers). A poll without valid host data
is no message for the simulator: its watchdog runs on, and only a new F-parameter record
(written at each connection) restarts it.

The log keeps the evidence of a failed run: each change of the device status octet and of the
F-CPU's control octet, with the names of the bits set (the toggle bits flip at every exchange
and do not count as a change), and each CRC2 fault found in a PDU of the F-CPU, with the
octets received, the CRC2 expected and the monitoring number used (the first per F-parameter
record, then at most one line per second). At exit (SIGINT) the run logs its counters, the
fail-safe time and `F exchange reached process values: yes|no` (yes when the run started).
The fail-safe time is the time after the run start during which the status octet has
`FV_activated` or `Device_Fault` set, plus the duration of the `silent` faults.

Protocol subset: `F_CRC_Seed` = 0, 3-octet CRC2, `F_Passivation` = 0, `F_Block_ID` = 0,
`F_Par_Version` = 1, no iParameters, no `F_WD_Time_2`. Any other F-parameter is a parameter
error: the simulator then answers with a device fault, or not at all when the record length
or its `F_Par_CRC` is wrong, and never delivers process values. One F slot per device.

`fsim` is **not part of the compatibility promise**: its API, its GSDML and its behaviour may
change or disappear in any release.

## Architecture

Pure Rust, four runtime dependencies (`libc`, `nix`, `log`, `thiserror`; `pcap-file` behind the
`capture` feature). Everything on the wire is big‑endian, exactly as in Siemens memory. Two
threads: an **acyclic** loop (DCP, RPC/AR, alarms, records) and a **real‑time** loop (cyclic
frames only — one atomic load, no allocation, no lock held across a syscall) that share a
per‑cycle‑consistent I/O image. `unsafe` is confined to the raw‑socket and scheduler modules
(`eth::afpacket`, `eth::poll`, `rt::sched`, `rt::runner`); the rest of the crate is
`#![deny(unsafe_code)]`.

**API surface.** The supported API is `api` (the `IoDevice` facade and the types it
re‑exports), `config`, `data`, `im`, `diag`, `gsdml` and `capture`. The protocol layers (`alarm`,
`cm`, `dcp`, `device`, `eth`, `lldp`, `pdev`, `rpc`, `rt`) stay `pub` for the tests and the
bring‑up examples but are hidden from the API docs and may change in any 0.x release.

Design documents: [`docs/design/`](docs/design/) — the overall device design and one design note
per subsystem (AR, cyclic exchange, 1 ms determinism, configuration/GSDML/API, alarms/diagnosis/I&M).

## Clean‑room approach

Derived from the **public IEC standards** (IEC 61158‑6‑10 protocol, 61158‑5‑10 services,
61784‑2‑3 RT profiles) and from **Wireshark captures** of real traffic. Every frame the device
emits that has a real counterpart is pinned byte‑exact as a "golden frame" with its provenance
([`docs/dcp-golden-frames.md`](docs/dcp-golden-frames.md),
[`docs/cm-golden-frames.md`](docs/cm-golden-frames.md),
[`docs/alarm-golden-frames.md`](docs/alarm-golden-frames.md)). No copyleft code is included.

## Documentation

- [`CHANGELOG.md`](CHANGELOG.md) — releases and known limitations
- [`ROADMAP.md`](ROADMAP.md) — what comes next, statuses, how to help test
- [`docs/design/`](docs/design/) — design documents; [`docs/plans/`](docs/plans/) — the
  task‑by‑task implementation plans they were built from
- [`docs/gsdml.md`](docs/gsdml.md) — typed configuration, generated GSDML, TIA import, XSD validation
- [`docs/bench-pnet-device.md`](docs/bench-pnet-device.md) — bench setup and every HIL report;
  [`bench/README.md`](bench/README.md) — campaign scripts
- [`FOLLOWUPS.md`](FOLLOWUPS.md) — open points, by subsystem
- [`CONTRIBUTING.md`](CONTRIBUTING.md)

## Roadmap

0.2 (this: LLDP/PDEV, DCP Set‑name/Signal/Reset, GSDML V2.31) is validated on an S7‑1515 and on
an S7‑1518HF R/H pair. Next come process alarms and diagnosis records,
then a second port, later an MRP ring client. No dates: statuses and order are in
[`ROADMAP.md`](ROADMAP.md) — and if you can test on your own controller or hardware, see its
[Help wanted](ROADMAP.md#help-wanted) section.

## License

Your choice: [MIT](LICENSE-MIT) or [Apache‑2.0](LICENSE-APACHE) (`SPDX: MIT OR Apache-2.0`).
Unless stated otherwise, any contribution submitted for inclusion is under this dual license.
