# ModuleDiffBlock: accept a Connect whose expected modules differ — design

Date: 2026-12-12. Status: approved 2026-12-12 (typed API on a differing slot: fails with the existing errors).

## Why

A PROFINET controller connects with the list of modules and submodules its project expects.
Today `pnio` refuses the whole Connect as soon as one of them differs from what the device has
(`0xDB8103xx`, 0.2.1): no AR, nothing exchanged, and the CPU's diagnostic buffer only says
"Unsupported device configuration".

Devices on the market do something else, which the standard describes: they accept the
Connect, tell the controller which modules differ (`ModuleDiffBlock`), exchange data for
everything that matches, and mark the rest as invalid. The engineering tool then shows the
faulty module by name instead of a failed device.

It is also the first brick of a shared device (several controllers on one device): the same
block is how a device says "this submodule belongs to another controller".

## Goals

- A Connect whose expected configuration differs from the device's by identity or by data
  length is **accepted**, with a `ModuleDiffBlock` naming every difference.
- Matching submodules exchange data exactly as today.
- Differing submodules are produced with a BAD provider status and their outputs are ignored.
- The application can ask which submodules differ.
- Shown on the bench: TIA displays the differing module as faulty, the others exchange.

## Non-goals

- Substitution: running a submodule whose identity differs but whose data fits.
- Reading the block as a record (`0xE002` and its per-API/slot/subslot variants): goes with the
  diagnosis record reads already on the roadmap.
- Changes while the AR runs: plug, pull and return-of-submodule alarms, and the
  `ModuleDiffBlock` of a `PrmBegin` sequence.
- Ownership states other than "owned by this AR" (shared device, supervisor).
- An option keeping the strict refusal (decided: one behaviour only).

## Anti-goals

- A Connect that is structurally wrong must still be refused with the status naming the field
  (AR block, IOCR, AlarmCR, block headers): 0.2.1's rejection codes stay.
- A matching configuration must produce byte-for-byte the frames it produces today: no
  `ModuleDiffBlock` at all when nothing differs.
- The RT thread must not gain work per cycle.

## Approaches considered

- **A. Accept and report (chosen).** Every identity or length difference is
  reported; only structural errors are refused. What devices on the market do, one behaviour.
- B. A plus a configuration option keeping the refusal. Two behaviours to test and document
  for no known user.
- C. A plus substitution and the `0xE002` record. Substitution needs a compatibility rule
  nothing asks for today; the record belongs to another lot.

## What the standard fixes

IEC 61158-6-10:2023 (values and table numbers only):

- Block type `0x8104`, version 1.0. `BlockLength` = 4 + per API (6 + per module (10 + 8 per
  submodule)) (Table 1240). Layout: NumberOfAPIs, then per API: API, NumberOfModules, then per
  module: SlotNumber, ModuleIdentNumber, ModuleState, NumberOfSubmodules, then per submodule:
  SubslotNumber, SubmoduleIdentNumber, SubmoduleState.
- In the Connect response it comes after AlarmCRBlockRes and before ARServerBlockRes. It also
  follows the ControlBlockConnect of the device's ApplicationReady request. Omitted when empty.
- ModuleState (Table 652): 0 no module, 1 wrong module, 2 proper module, 3 substitute. The
  table advises against 1 and suggests 3 with every requested submodule "wrong".
- With "no module": ModuleIdentNumber 0, NumberOfSubmodules 0 (Table 619).
- SubmoduleState with FormatIndicator (bit 15) = 1: IdentInfo in bits 11-14 (Table 659: 0 OK,
  1 substitute, 2 wrong, 3 no submodule), ARInfo in bits 7-10 (Table 658: 0 = owned by this
  AR), diagnosis summary bits 3-6, AddInfo bits 0-2. "No submodule" goes with
  SubmoduleIdentNumber 0 (Table 620).
- Provider/consumer status byte (Tables 226, 227): bit 7 good/bad; when bad, bits 5-6 say who
  detected it (0 subslot, 1 slot, 2 IO device, 3 IO controller).

## Design

### Classification (`cm::connect::validate`)

For each expected (API 0, slot, subslot) of the request, against the device model:

| Case | ModuleState | Submodule entries |
|---|---|---|
| Slot not in the model | 0 no module, ident 0 | none |
| Slot there, ModuleIdentNumber differs | 3 substitute, real ident | every requested submodule: wrong (2), real ident if the subslot exists, else no submodule (3), ident 0 |
| Module matches, subslot not in the model | 2 proper module | that submodule: no submodule (3), ident 0 |
| Module matches, SubmoduleIdentNumber differs | 2 proper module | that submodule: wrong (2), real ident |
| Module and submodule match, a data length differs | 2 proper module | that submodule: wrong (2), real ident |
| Everything matches | not listed | — |

A module is listed only if it or one of its submodules differs; within a listed "proper
module", only the differing submodules are listed. ARInfo is always 0, the diagnosis bits and
AddInfo 0. So the two SubmoduleState values produced are `0x9000` (wrong) and `0x9800` (no
submodule).

Submodules the device has and the controller does not expect are not reported (as today).

`validate` keeps its return type: instead of refusing on these five cases, it puts the diff
(empty in the nominal case) in the `ArParams` it returns. The corresponding rejection codes
(ExpectedSubmodule fields 6, 7, 10, 11, 14) are no longer produced; the constants stay for the
parse errors that use the block. The device logs one `warn` line per differing module.

Still refused: everything else `validate` checks today, and an IOCR object (IO data or IOCS)
that points at a (slot, subslot) absent from the request's own expected list, or whose offset
plus the *expected* length does not fit the IOCR; both keep today's status, `(IocrBlock,
DataLength)`. `validate` thereby guarantees the fit; `Layout::from_ar` keeps its bounds and
overlap checks. The API number of an expected block is not checked today and still is not: the
block echoes the request's API number.

### Cyclic layout from the request

The frame layout belongs to the controller: offsets come from the IOCR blocks (already the
case) and **lengths now come from the request's expected submodules**, not from the model.
`ArParams` carries, per expected submodule, its expected input and output lengths and whether
it is exchanged (matches) or differing.

- `rt::Layout::from_ar` builds its objects from those lengths. For a matching submodule they
  equal the model's, so nothing changes.
- Each `IoObject` / `CsObject` carries the status byte to send, computed when the layout is
  built: GOOD, or BAD "detected by IO device" (`0x40`) for a differing submodule (IOPS of its
  input object, IOCS of its output object). `RtEngine::on_tick`, which stamps the GOOD
  constant on every status byte each cycle, writes that stored byte instead: same work per
  cycle. Data bytes of a differing input object stay zero.
- The image's cells for differing submodules have no offsets in either CR, like a submodule
  absent from a CR today. The raw C-SDU snapshot (`snapshot_outputs`) still holds whatever
  the controller sent there: masking it would cost work per cycle.

### ApplicationReady

`app_ready_blocks` in `cm/ar.rs` appends the same `ModuleDiffBlock` after the
ControlBlockConnect when the diff is not empty; `control::app_ready_req` is unchanged. The AR
state machine keeps the diff from Connect to ApplicationReady.

### Application view

- `Device` / `IoDevice::module_diff() -> Vec<ModuleDiff>`: the differences of the current AR,
  empty when everything matches or no AR is up. `ModuleDiff { api, slot, state,
  real_module_ident, submodules: Vec<SubmoduleDiff { subslot, state, real_submodule_ident }> }`
  with small enums for the two states.
- Typed API on a differing slot: `write_*`, `with_inputs`, `read_*` and `outputs()` fail with
  the errors that exist today for a submodule absent from a CR (`ImageError::NoInput` /
  `NoOutput` through `ApiError::Image`). The application sees that the slot is not exchanged
  and decides; `module_diff()` tells it why. `typed_bringup` skips the differing slots in its
  cycle instead of logging an error each time.
- `typed_bringup` logs the diff when the AR comes up and prints it in the exit summary. New
  option `--without-slot <n>` (repeatable) removes a slot from the sample model, to produce
  "no module" on the bench (the slot is left out of the `DeviceConfig` builder, and the
  example's cycle skips it); `--module-ident` already produces a differing module.

### Unchanged, on purpose

- Record writes and reads addressed to a differing submodule are answered as they are today
  for that (slot, subslot) of the model. The controller is not supposed to parameterize a
  differing submodule.
- `raise_diagnosis` on a differing slot is not blocked.
- The DAP (slot 0) and its port submodules follow the same rules as any slot.

## Testing

- Unit, byte-exact: the block for each row of the table above, built from the existing
  Connect golden with one field changed; `BlockLength` per Table 1240; nothing emitted for a
  matching request (existing byte-exact Connect response and ApplicationReady tests unchanged).
- `validate`: the five cases now succeed with the expected diff; the structural refusals keep
  their status.
- Layout and engine: a differing submodule with a different expected length gives a frame of
  the controller's length, BAD on its status bytes, GOOD elsewhere; the matching submodules'
  offsets and data are those of today.
- Device level (mock transports): Connect with a differing module reaches `Data`, the
  ApplicationReady carries the block, `module_diff()` returns it and empties after the AR ends.
- Bench (S7-1515, TIA V21), added to `docs/bench-pnet-device.md`: (1) `--module-ident
  2:0x1ff`: AR up, TIA shows that module faulty, the other slots exchange; (2)
  `--without-slot 2`: same with "no module"; (3) nominal project: regression, no block on the
  wire. What TIA and the diagnostic buffer say in each case is recorded as found.

## Calls made by the author, to check on the bench

- "Substitute" (3) rather than "wrong module" (1) for a differing ModuleIdentNumber, following
  the table's advice. If TIA reads it badly, switch to 1.
- BAD status coded "detected by IO device" (`0x40`).
- A data-length difference with matching identities is reported as "wrong".

## Compatibility

Behaviour change, minor version bump (0.3.0, together with `busy_wait`): a mismatching project
that was refused now connects with the module in fault. `validate` keeps its return type, the
diff is in `ArParams`, which gains fields (public but internal-facing modules).
