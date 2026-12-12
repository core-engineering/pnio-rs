# GSDML — generation, layout, import, validation

`pnio`'s GSDML is not hand-written: `gsdml::render(&cfg, &meta)` (`crates/pnio/src/gsdml.rs`)
renders it straight from the same [`DeviceConfig`](../crates/pnio/src/config.rs) that also
derives the device's `cm::DeviceModel`, so the file cannot drift from what the device answers on
the wire — same idents, same field order, same lengths, by construction. This page documents
what the generator emits, how a declared field maps to a controller address, how to import and
validate the result in TIA Portal, and what is deliberately not declared yet.

## What the generator emits

One `DeviceAccessPointItem` ("DAP1") plus one `ModuleItem` per declared slot:

- **DAP** (slot 0): `ModuleIdentNumber="0x00000001"`, `PNIO_Version="V2.31"` (see
  [Validation](#validation) for why), `MinDeviceInterval` from `cfg.min_device_interval()`,
  `DNS_CompatibleName` = the station name, plus these `DeviceAccessPointItem` attributes:
  two the v2.4 XSD actually requires — `CheckDeviceID_Allowed="true"` and
  `NameOfStationNotTransferable="false"` (TIA's XSD validation failed without them, the HIL
  bench's first rejection, `docs/bench-pnet-device.md` §6g); two that are not
  schema-mandated but are declared to match the rt-labs reference file TIA accepted,
  `MultipleWriteSupported="true"` and `DeviceAccessSupported="false"`; and two backed by
  Plan 8, `LLDP_NoD_Supported="true"` (the `lldp` agent) and `ResetToFactoryModes="2 4"` (DCP
  ResetToFactory modes 2 and 4). The DAP also carries a `CertificationInfo` element
  (`ConformanceClass="A"`, `NetloadClass="I"`), and the interface submodule declares
  `SupportedProtocols="LLDP"`. `IOConfigData` carries
  `MaxInputLength`/`MaxOutputLength`/`MaxDataLength` — see [Validation](#validation), these are
  not the plain per-direction data sums. The interface submodule (subslot `32768`) and port
  submodule (subslot `32769`) are system-defined, fixed.
- **One module per slot, pinned to that slot**: slot *n* → `ModuleItem ID="M<n>"
  ModuleIdentNumber="0x100+n"`, referenced from the DAP's `UseableModules` as
  `ModuleItemRef ModuleItemTarget="M<n>" AllowedInSlots="<n>"` — module *n* is allowed in slot
  *n* only, so TIA's hardware catalog has no ambiguous choice to make when a module is dropped
  onto a slot.
- **One module type in several slots**: `DeviceConfigBuilder::module_ident(slot, ident)` gives
  slots the same ModuleIdentNumber. They are then rendered as one `ModuleItem`, named after the
  lowest of them, with `AllowedInSlots` listing them all (`"2 4"`); their fields must be the
  same. Imported into TIA V21 and run on an S7-1515 on 2026-12-11
  (`docs/bench-pnet-device.md` §6l).
- **DataItem encoding**: each field in a slot's `inputs`/`outputs` list becomes one entry in
  declaration order. A non-`Bool` field is one scalar `DataItem` (`Float32` for `Real`,
  `Integer16` for `Int`, `Unsigned16` for `Word`, `Integer32` for `Dint`). A run of up to 8
  `Bool` fields sharing the same byte (as [the layout rule](#the-layout-rule) computes it) is
  rendered as a single `DataItem DataType="Unsigned8" UseAsBits="true"` carrying one
  `BitDataItem BitOffset="i"` child per bit, `i` = the bit's `FieldRef.bit`.
- **Texts**: every `TextId` referenced anywhere (`InfoText`, module names/info, one text per
  scalar `DataItem`, one per `Bool`-group `DataItem`, one per `BitDataItem`) is defined in
  `ExternalTextList/PrimaryLanguage`. Text fields are XML-escaped (`& < > " '`).
- **I&M identity**: every `ModuleInfo/OrderNumber`, `HardwareRelease` and
  `SoftwareRelease` — the DAP's and each `ModuleItem`'s, identical values — come from
  `cfg.im0()` (`DeviceConfigBuilder::im0`), not a separate `GsdmlMeta` field — see
  [I&M and alarms](#im-and-alarms).

Nothing else is emitted: no alarms, no `IsochroneMode`, no parameter records — see
[What is not declared yet](#what-is-not-declared-yet).

## The layout rule

`config::layout(fields: &[FieldType]) -> (Vec<FieldRef>, u16)` walks a slot's field list in
declaration order and assigns each field a byte offset (and, for `Bool`, a bit): `Bool` fields
pack 8 per byte, LSB-first; a `Bool` right after a non-`Bool` field opens a new byte; a
non-`Bool` field always closes whatever bit-byte is open, lands at the next free byte, and
advances the cursor by its size (`Int`/`Word` 2 bytes, `Dint`/`Real` 4 bytes, big-endian,
no padding).

Worked example, `[Real, Bool, Bool, Int, Bool]`:

| Field | Byte | Bit |
|---|---|---|
| `Real` | 0 | — |
| `Bool` | 4 | 0 |
| `Bool` | 4 | 1 |
| `Int` | 5 | — |
| `Bool` | 7 | 0 |

Total: **8 bytes**. The `Real` takes bytes 0-3; the two `Bool`s that follow open byte 4 (bits 0
and 1); the `Int` closes that bit-byte and takes bytes 5-6; the last `Bool` can't reuse byte 4
(a non-`Bool` came between), so it opens a fresh byte 7.

A declared field maps to its TIA address as **module base + `FieldRef.byte`**, with
**bit = `FieldRef.bit`** (0 for anything but `Bool`) — where the module base is the byte offset
TIA assigns the slot's module within `%I`/`%Q`, i.e. the sum of the input (resp. output) lengths
of every lower-numbered slot (TIA packs modules in slot order starting at 0). `DeviceConfig`
exposes each slot's own byte length via `input_len(slot)`/`output_len(slot)`, so a caller can
compute the same running offset `gen_gsdml` prints (see below) without re-deriving the layout by
hand.

## Declaration → TIA address map for the sample config

`examples/gen_gsdml.rs` declares the sample device (station `pnio-dev`, identity `0xFFFF`/
`0x0001`) — slot 1: 16 `Real` in, slot 2: 32 `Bool` in, slot 3: 16 `Real` out, slot 4: 32 `Bool`
out — and prints the resulting address map:

```
slot  dir     bytes  fields
1     Input   64     16 fields -> %IB0..63
2     Input   4      32 fields -> %IB64..67
3     Output  64     16 fields -> %QB0..63
4     Output  4      32 fields -> %QB64..67
(controller addresses assume TIA packs the modules in slot order from 0; check the device view)
```

These are exactly the addresses TIA assigned when this GSDML was imported and plugged (HIL,
2026-08-29): input slots at `%I0..63`/`%I64..67`, output slots at `%Q0..63`/`%Q64..67` — computed
and observed addresses matched. **The device view in TIA is authoritative**: it is what
`gen_gsdml`'s comment says to check, because a project that plugs the modules in a different
slot order, or leaves a slot unplugged, shifts every address after it — the printed map is a
convenience for the common case (every declared slot plugged in slot order), not a substitute
for reading the actual device view.

## Importing in TIA

1. Generate the file: `cargo run --example gen_gsdml -- --station <name> --vendor-id <id>
   --device-id <id> --interval 32|16 --out <dir>`. It writes
   `GSDML-V2.4-<Vendor>-<Product>-<YYYYMMDD>.xml` and prints the address map above.
2. **Options → Manage GSD files**, point at the directory holding the file, select it,
   **Install**.
3. Hardware catalog: *Other field devices → PROFINET IO → Core Engineering → pnio* (vendor/
   product family from `GsdmlMeta`) → drag onto the controller's PROFINET IO system.
4. Set the device's PROFINET name to the declared station name and its IP address.
5. Plug modules: because each `ModuleItem` is `AllowedInSlots="<its own slot number>"`, there is
   exactly one legal module per slot — **modules land in their declared slots**, no ordering
   choice to get wrong.
6. Set the interface's update (send-clock × reduction ratio) time to match
   `min_device_interval` — 1 ms for `32`, 500 µs for `16`, 250 µs for `8` (see
   [`min_device_interval`](#min_device_interval) below).
7. Compile and download.

**Uninstall/reinstall quirk**: if the declaration changes (fields, slots, identity, …) but the
file name stays the same — same station/vendor/product-family/date, so `file_name()` produces
the same string — TIA does not pick up the new content on a plain re-import over the old one.
Uninstall the old GSD first (**Manage GSD files** → select it → **Uninstall**), then install the
regenerated file. Observed 2026-08-29 during the Plan 6 HIL bring-up.

## Validation

**XSD recipe** (works with TIA Portal V21, which ships the PI schema locally): from WSL,
```bash
python3 -c "from lxml import etree; x=etree.XMLSchema(etree.parse('/mnt/c/Program Files/Siemens/Automation/Portal V21/Data/Hwcn/Custom/Interpreter/GSD/XSD/GSDML-DeviceProfile-v2.4.xsd')); print(x.validate(etree.parse('FILE')), x.error_log)"
```
(needs `GSDML-Primitives-v2.4.xsd` alongside it, same directory). The XSD itself is **not
vendored in this repo** — its licence has not been checked — but it ships with TIA Portal, so
the recipe above works on any machine with TIA V21 installed. XSD validation is **necessary but
not sufficient**: TIA's own GSD checker applies additional, version-dependent rules on top of
schema conformance, so a file that validates cleanly against the XSD can still be rejected by
TIA at import or compile time. Three checker/schema rules shaped this crate's rendering:

- **`PNIO_Version="V2.31"`, not `"V2.4"`**. TIA's GSD checker (beyond the XSD) applies extra
  rules from `PNIO_Version >= "V2.31"` (`CertificationInfo`, `LLDP_NoD_Supported="true"`,
  `ResetToFactoryModes`, `PTP_BoundarySupported`/`DCP_BoundarySupported="true"`; rule codes
  `0x00020020_0/5/6/10/11`). The device claims V2.31, the lowest such version, and implements the
  claims — see [V2.31 profile](#v231-profile-plan-8) below.
- **`SupportedProtocols`** (historical: was `""` before LLDP). This one answers an XSD validation failure, not a TIA popup: the
  v2.4 XSD marks the attribute `use="required"` on `InterfaceSubmoduleItem`, but its type
  (`base:TokenListT`, pattern `(([0-9a-zA-Z_]+;)*[0-9a-zA-Z_]+)?`) allows an empty token list —
  so an empty value was the honest declaration while no protocol was implemented (now
  `"LLDP"`); omitting the attribute entirely fails XSD validation before TIA is
  even involved.
- **`IOConfigData`'s `MaxInputLength`/`MaxOutputLength` count the IOPS/IOCS bytes**
  (`DeviceConfig::input_cr_len`/`output_cr_len`, `75`/`75` for the sample config above, not the
  plain data sum `64 + 4 = 68`). Declaring the plain sum answers this TIA compile-time message:
  *"The amount of input data (including user data qualifier) of 75 bytes exceeds the maximum
  permitted data amount of 68 bytes"* (same wording for output). TIA counts the Input/Output CR
  C-SDU length exactly as `rt::Layout` builds it — 3 bytes of DAP IOPS/IOCS, plus one
  `(data_len + 1)` per submodule with data in that direction, plus one IOCS byte per submodule
  with data only in the other direction — not the sum of each module's own `IOData` length.
  `MaxDataLength` (present, optional in the v2.4 XSD) is their sum.

### V2.31 profile (Plan 8)

Attributes added (2026-10-10): on the DAP `PNIO_Version="V2.31"`, `LLDP_NoD_Supported="true"`,
`ResetToFactoryModes="2 4"`, and `<CertificationInfo ConformanceClass="A" ApplicationClass=""
NetloadClass="I"/>` directly after `ModuleInfo`; on the interface submodule
`SupportedProtocols="LLDP"`, `PTP_BoundarySupported="true"`, `DCP_BoundarySupported="true"`
(`DCP_HelloSupported` and `DelayMeasurementSupported` stay `"false"`).

XSD results on `crates/pnio/testdata/gsdml/sample-16real-32bool.xml` (lxml 6, TIA V21 schemas):

- `GSDML-DeviceProfile-v2.4.xsd`: **True**, empty error log (the file's declared schema).
- `GSDML-DeviceProfile-v2.31.xsd`: **False**, 7 errors, none concerning the V2.31 additions
  (element order of `CertificationInfo` is accepted): `VirtualSubmoduleItem@MayIssueProcessAlarm`
  not allowed (x5, a V2.4 attribute); `InterfaceSubmoduleItem@SupportedMibs` required;
  `MAUTypeList` not expected (the V2.31 schema wants `RecordDataList` there). These are
  pre-existing V2.4-isms of the document, not regressions.

TIA GSD checker import: pending (manual import). Uninstall the old `pnio-dev` GSD first.

**H1 outcome** (TIA writes I&M1-3 once `PNIO_Version="V2.31"`): **not observed.** On 2026-12-05 (S7-1515 FW V2.9.9, TIA V21, this GSD) I&M1 was filled in, the load preview showed an I&M line, the project was downloaded twice: no I&M1-3 Write reached the device, neither from the CPU at AR start-up nor from the TIA PC (a host route to the device was in place). Left to try: the TIA PC on the device's own Ethernet segment (`bench-pnet-device.md` §6j).

## Identity caveat

The default identity — `vendor_id = 0xFFFF`, `device_id = 0x0001` — is a **development value,
not a PI-assigned identity**. TIA accepts it in a project, so it is convenient for bring-up, but
it must never appear in a real deployment: replace it via `.identity(vendor_id, device_id)` on
the builder, or `--vendor-id`/`--device-id` on `gen_gsdml`, with a Vendor ID actually assigned by
PI before leaving the lab.

## `min_device_interval`

`DeviceConfigBuilder::min_device_interval` is the AR's cyclic update time, in units of
31.25 µs: `8` = 250 µs, `16` = 500 µs, `32` = 1 ms (the default). No other value is accepted —
250 µs is the shortest send clock of PROFINET RT, and `64`/`128` are not send clocks this crate
tests or declares. The GSDML lists every send clock from that minimum up to 1 ms. Below 1 ms,
`RtOptions::busy_wait` keeps the timer's wake-up latency off the wire
(`docs/bench-pnet-device.md` §6m). This value only affects the **GSDML** (`MinDeviceInterval` and `TimingProperties`'
`SendClock`); the actual update time is whatever TIA's interface properties are set to (it must
be one the GSDML declares as supported — set it explicitly during import, see
[Importing in TIA](#importing-in-tia)). `gen_gsdml --interval 16` renders the 500 µs variant.

**A GSDML declaring 500 µs does not guarantee TIA will offer it.** The controller's own
interface can cap the achievable send clock below what the GSDML declares: on the HIL bench
(`docs/bench-pnet-device.md` §6g), a 1515-2 PN's **X2** port — the device-facing segment — is
RT-only with a fixed 1 ms send clock; 250/500 µs and IRT are only available on **X1**. TIA
accepted `MinDeviceInterval="16"` in the file but its update-time list stopped at 1 ms anyway,
because the ceiling is the physical port, not the GSDML. With the device cable moved to X1 (same
IP, X1 send clock 0.5 ms) the same file, binary and edge ran at 500 µs for 5 minutes with zero
missed ticks (`docs/bench-pnet-device.md` §6g).

## Using the device

```rust
let cfg = DeviceConfig::builder("pnio-dev")
    .input(Slot(1), &[FieldType::Real; 16])
    .output(Slot(3), &[FieldType::Real; 16])
    .build()?;

let dev = IoDevice::start(cfg, StartOptions {
    iface, ip, rt, app_cpus,
    im_store: None,
    net_store: None,      // Some(path) persists a DCP-assigned name/IP
    apply_ip: false,      // true pushes it to the interface: root or setcap on `ip`
    lldp: true,
    on_signal: None,
})?;
while !dev.ready() {
    std::thread::sleep(Duration::from_millis(5));
}
let out = dev.outputs(Slot(3))?;         // consistent snapshot + Validity
dev.with_inputs(Slot(1), |w| w.real(0, out.real(0)?))?;
```

`DeviceConfig::builder(..).build()` validates the declaration and derives everything else
(`model()`, the field table, DCP properties, `setup()`); `IoDevice::start` opens the real
interface, starts the acyclic thread and (if `rt` is set) the RT thread, and returns a handle a
caller can share (`IoDevice` is `Send + Sync`).

Before the AR reaches `Data` — and for a few microseconds after it first does, until the RT
runner actually rebuilds the I/O image — every read/write returns `ApiError::NoLayoutYet`
instead of a stale or zeroed value. `IoDevice::ready()` polls both conditions (`ar_state() ==
Data` *and* the image non-empty) and is the right thing to wait on, not `ar_state()` alone.

`with_inputs`'s closure runs on a scratch copy of the slot's working buffer: on success the
whole slot publishes in one image write (one consistent frame for however many fields the
closure set); on an `Err` — or a panicking unwind — nothing is published and the working copy is
left exactly as it was. The closure must **not** call back into the same `IoDevice` for the same
slot (another `with_inputs`/`write_*` on it): the per-slot lock it holds is not reentrant.

Values written while the AR is down are not lost: the working copy is updated before the publish
to the image is attempted, so a `with_inputs`/`write_*` call that succeeds on the working copy
but then sees the image reject it with `NoLayoutYet` keeps the value — it is published whole by
the first call that succeeds after the AR reconnects.

## I&M and alarms

The device implements I&M0-3, standard channel diagnosis and RTA alarm/ack/err frames (Plan 5);
the GSDML declares only what a controller engineering tool needs to know ahead of time — I&M0
identity fields and that I&M1-3 are writable. It does not declare diagnosis or alarms: standard
channel diagnosis (`ChannelDiagnosis`/`ExtChannelDiagnosis` blocks, decoded from the device model
TIA already knows) needs no GSDML declaration, and this device never issues a process alarm, so
`MayIssueProcessAlarm` stays `"false"` on every `VirtualSubmoduleItem`.

- **`Writeable_IM_Records="1 2 3"`** on `DAP1_SM` (the DAP's `VirtualSubmoduleItem`) tells TIA
  I&M1 (tag function/location), I&M2 (install date) and I&M3 (descriptor) are writable — TIA
  then offers an "I&M" tab on the module and, when values are entered there, writes I&M1-3 to the
  device as part of a normal download (`INDEX_IM1..=INDEX_IM3`, `crate::im::ImStore::write`).
  I&M0 is never in this list: it is read-only, computed on demand by
  [`im::encode_im0`](../crates/pnio/src/im.rs) from `DeviceSetup::im0`, not stored or writable.
- **`ModuleInfo`'s `OrderNumber`/`HardwareRelease`/`SoftwareRelease`** are rendered by the one
  `gsdml::module_identity_xml` helper into the DAP's `ModuleInfo` *and* every `ModuleItem`'s, with
  the very same values: `cfg.im0()`'s `order_id`, `hardware_revision` and `software_revision`
  (`{prefix}{functional}.{bug_fix}.{internal}`, e.g. `V0.1.0`) — the same [`Im0`](../crates/pnio/src/im.rs)
  `DeviceConfigBuilder::im0` passes to `setup()`. There is **no per-module `OrderNumber` suffix**:
  the device answers one identity on `0xAFF0` (the same record on every submodule, see
  [I&M0 on every submodule](alarm-golden-frames.md)), so a `…-M1`/`…-M2` order number in the
  GSDML would be an identity TIA displays and the wire never confirms. These GSDML values are what
  TIA shows in the module properties; **they must equal what the device actually answers on I&M0
  reads**, which is why both are sourced from the one `Im0` value rather than a separately-typed
  `GsdmlMeta` field — a mismatch would show up as TIA displaying one order number/revision while
  the device reports another over the wire.
- **`PNIO_Version="V2.31"`** (see [Validation](#validation)): the I&M/`Writeable_IM_Records`
  declaration above does not require it by itself; the LLDP/PTP-DCP-boundary/ResetToFactory
  claims do.
- If a GSD with the same file name is already installed, TIA will not pick up the new
  `Writeable_IM_Records`/`ModuleInfo` values on a plain re-import — see the **uninstall/reinstall
  quirk** in [Importing in TIA](#importing-in-tia).

## What is not declared yet

- **Process alarms** — this device never issues one, and no `VirtualSubmoduleItem` claims
  `MayIssueProcessAlarm="true"`; ERR-RTA/RTA-ACK on the acyclic side (Plan 5) do not need a
  process-alarm claim to work.
- **`ChannelDiagList` texts** — the diagnosis store (`diag::DiagStore`) decodes standard
  `ChannelDiagnosis`/`ExtChannelDiagnosis` error-type codes TIA already knows from the base
  profile; no device-specific `ChannelDiagList` (custom error-type text mapping) is declared.
- **I&M4/5** — only I&M0-3 are implemented ([`crate::im`](../crates/pnio/src/im.rs));
  higher-numbered records are not.
- **The V2.31+ profile** — `LLDP_NoD_Supported`, the `PTP_BoundarySupported`/
  `DCP_BoundarySupported` claims, `ResetToFactoryModes`, `CertificationInfo`: all require
  `PNIO_Version >= "V2.31"` (see [Validation](#validation)) and none are implemented by this
  device today. Revisit together, as a version bump, once LLDP/PTP-DCP-boundary/ResetToFactory
  support lands.
