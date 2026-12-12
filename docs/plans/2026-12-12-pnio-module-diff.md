# ModuleDiffBlock Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Connect whose expected modules differ from the device's by identity or data length is accepted, reported in a `ModuleDiffBlock`, and its differing submodules are produced BAD while the matching ones exchange as today.

**Architecture:** `cm::connect::validate` classifies each expected submodule instead of refusing, and stores the result in `ArParams` (`expected` lengths + `module_diff`). The Connect response and the ApplicationReady request append the block built from `module_diff`. `rt::Layout` takes object lengths from `ArParams.expected` and precomputes one status byte per object, which `RtEngine::on_tick` writes instead of the GOOD constant.

**Tech Stack:** Rust (crate `pnio`, workspace at `~/work/pnio-021`, branch `feat/module-diff`), `cargo test -p pnio --all-features`, target dir `~/.cache/pnio-target-021` (`CARGO_TARGET_DIR`).

**Spec:** `docs/design/2026-12-12-pnio-module-diff-design.md`

## Global Constraints

- No text of the IEC standards in the repo: values and table numbers only.
- A matching configuration produces byte-for-byte today's frames: the existing byte-exact tests (`connect_response_is_byte_exact`, every `pdu("connect_res")` assertion, the ApplicationReady goldens, `produced_frame_matches_pnet_except_counter_and_status`) pass unmodified.
- Structural refusals keep their 0.2.1 status codes.
- `RtEngine::on_tick` gains no loop, no lookup, no allocation.
- Block constants: BlockType `0x8104`, version 1.0. SubmoduleState `0x9000` (wrong), `0x9800` (no submodule). ModuleState 0 no module, 2 proper, 3 substitute. BAD status byte `0x40`; GOOD `0x80`.
- Typed API on a differing slot fails with the existing `ImageError::NoInput` / `NoOutput` (through `ApiError::Image`). No new error variant.
- Commits: author is the repo-local identity; messages end with `Co-Authored-By: Claude Fable 5.2 <noreply@anthropic.com>`. Nothing is pushed by this plan.
- Before each commit: `cargo fmt --all --check`, `cargo clippy -p pnio --all-features --all-targets -- -D warnings`, `cargo test -p pnio --all-features` all clean.

## Review Focus

1. The same slot named by two ExpectedSubmodule blocks, or a subslot listed twice: one module entry in the block, first occurrence wins, no panic. (Task 2)
2. Every expected submodule differs (wrong device behind the name): Connect accepted, every device-sent status byte BAD, no cell has an offset, `on_tick` does not panic. (Task 3)
3. A differing submodule whose expected length is larger than the model's: the frame has the controller's length, the object keeps the expected length. (Task 3)
4. A matching Connect after an AR that had differences: `module_diff()` is empty and every status byte is GOOD again. (Task 4)
5. Expected blocks under a non-zero API number: the block echoes that number, modules grouped per API in order of first appearance. (Tasks 1 and 2)

---

### Task 1: `ModuleDiff` types and the block writer

**Files:**
- Create: `crates/pnio/src/cm/diff.rs`
- Modify: `crates/pnio/src/cm/mod.rs` (`pub mod diff;`, re-export), `crates/pnio/src/cm/block.rs` (`ty::MODULE_DIFF_BLOCK`)

**Interfaces:**
- Produces:

```rust
// cm/block.rs, in `pub mod ty`
pub const MODULE_DIFF_BLOCK: u16 = 0x8104;

// cm/diff.rs — all pub, all #[derive(Debug, Clone, Copy/Clone, PartialEq, Eq)], documented
pub enum ModuleState { NoModule, Proper, Substitute }        // wire: 0, 2, 3
pub enum SubmoduleState { Wrong, NoSubmodule }               // wire: 0x9000, 0x9800
pub struct SubmoduleDiff { pub subslot: u16, pub state: SubmoduleState, pub real_submodule_ident: u32 }
pub struct ModuleDiff {
    pub api: u32,
    pub slot: u16,
    pub state: ModuleState,
    pub real_module_ident: u32,
    pub submodules: Vec<SubmoduleDiff>,
}
impl ModuleState { pub fn to_wire(self) -> u16 }
impl SubmoduleState { pub fn to_wire(self) -> u16 }
/// Appends one ModuleDiffBlock; appends nothing when `diff` is empty.
pub fn write_module_diff_block(out: &mut Vec<u8>, diff: &[ModuleDiff]);
```

  Re-export from `cm/mod.rs`: `pub use diff::{write_module_diff_block, ModuleDiff, ModuleState, SubmoduleDiff, SubmoduleState};`

- [ ] **Step 1: Write the failing tests** (in `cm/diff.rs`, `mod tests`)

```rust
fn wrong_sub() -> ModuleDiff {
    ModuleDiff { api: 0, slot: 4, state: ModuleState::Proper, real_module_ident: 0x40,
        submodules: vec![SubmoduleDiff { subslot: 1, state: SubmoduleState::Wrong, real_submodule_ident: 0x140 }] }
}

#[test]
fn empty_diff_writes_nothing() {
    let mut out = vec![0xAA];
    write_module_diff_block(&mut out, &[]);
    assert_eq!(out, [0xAA]);
}

#[test]
fn proper_module_with_a_wrong_submodule_is_byte_exact() {
    let mut out = Vec::new();
    write_module_diff_block(&mut out, &[wrong_sub()]);
    assert_eq!(out, [
        0x81, 0x04, 0x00, 0x1C, 0x01, 0x00, // header: length 4 + 6 + 10 + 8 = 28
        0x00, 0x01,                         // NumberOfAPIs
        0x00, 0x00, 0x00, 0x00, 0x00, 0x01, // API 0, NumberOfModules 1
        0x00, 0x04, 0x00, 0x00, 0x00, 0x40, 0x00, 0x02, 0x00, 0x01, // slot 4, ident, proper, 1 submodule
        0x00, 0x01, 0x00, 0x00, 0x01, 0x40, 0x90, 0x00,             // subslot 1, ident, wrong
    ]);
}

#[test]
fn no_module_has_no_submodules_and_length_20() {
    let mut out = Vec::new();
    write_module_diff_block(&mut out, &[ModuleDiff { api: 0, slot: 4, state: ModuleState::NoModule,
        real_module_ident: 0, submodules: vec![] }]);
    assert_eq!(&out[..4], [0x81, 0x04, 0x00, 0x14]);
    assert_eq!(&out[14..], [0x00, 0x04, 0, 0, 0, 0, 0x00, 0x00, 0x00, 0x00]);
}

#[test]
fn substitute_and_no_submodule_wire_values() {
    assert_eq!(ModuleState::Substitute.to_wire(), 3);
    assert_eq!(SubmoduleState::NoSubmodule.to_wire(), 0x9800);
}

#[test]
fn modules_are_grouped_per_api_in_order_of_first_appearance() {
    let mut a = wrong_sub(); a.api = 0x100;
    let b = wrong_sub();
    let mut c = wrong_sub(); c.api = 0x100; c.slot = 5;
    let mut out = Vec::new();
    write_module_diff_block(&mut out, &[a, b, c]);
    // 4 + 2 * 6 + 3 * (10 + 8) = 70
    assert_eq!(&out[2..4], [0x00, 70]);
    assert_eq!(&out[6..8], [0x00, 0x02]);                    // two APIs
    assert_eq!(&out[8..14], [0, 0, 0x01, 0x00, 0x00, 0x02]); // API 0x100 first, two modules
}
```

- [ ] **Step 2: Run** `cargo test -p pnio --all-features cm::diff` — Expected: does not compile (module missing).
- [ ] **Step 3: Implement** the types and `write_module_diff_block` as specified. Build the body in a `Vec`, then `BlockHeader::write(out, ty::MODULE_DIFF_BLOCK, body.len() as u16)` (it adds the two version bytes to the length, as the other blocks do).
- [ ] **Step 4: Run** the same command — Expected: 5 passed.
- [ ] **Step 5: Commit** `feat(cm): ModuleDiffBlock types and writer`

---

### Task 2: `validate` classifies instead of refusing; the Connect response carries the block

**Files:**
- Modify: `crates/pnio/src/cm/connect.rs` (`ArParams`, `validate`, `check_iocr_data_length`, `build_connect_res`, tests), `crates/pnio/src/cm/mod.rs` (re-export `ExpectedIo`)
- Modify (tests that asserted a refusal on a model difference): `crates/pnio/src/cm/ar.rs` (`rejected_connect_stays_idle_with_status`), `crates/pnio/src/cm/mod.rs` (`rejected_connect_has_error_status_and_no_blocks`), and any other found by the test run

**Interfaces:**
- Consumes: Task 1's types and writer.
- Produces:

```rust
/// One expected submodule of the request: the lengths the controller laid the frame
/// out with, and whether it matches the device (exchanged) or differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedIo { pub slot: u16, pub subslot: u16, pub input_len: u16, pub output_len: u16, pub exchanged: bool }

// new fields of ArParams
pub expected: Vec<ExpectedIo>,       // request order, first occurrence of a (slot, subslot) wins
pub module_diff: Vec<ModuleDiff>,    // empty when everything matches
```

  `validate` keeps its signature `(&ConnectReq, &DeviceModel) -> Result<ArParams, PnioStatus>`: the diff travels inside `ArParams`, so `ArContext` holds it for the ApplicationReady (author's call: fewer call sites than a tuple).

  Classification, per expected `(api, slot)` entry then per submodule (spec table):

  | Model | `ModuleDiff.state`, ident | Submodule entries | `exchanged` |
  |---|---|---|---|
  | no such slot | `NoModule`, 0 | none | false for each |
  | `module_ident` differs | `Substitute`, model's | every requested: `Wrong` + model ident if the subslot exists, else `NoSubmodule` + 0 | false |
  | module matches, no such subslot | `Proper`, model's | `NoSubmodule`, 0 | false |
  | module matches, `submodule_ident` differs | `Proper` | `Wrong`, model's | false |
  | idents match, input or output length differs | `Proper` | `Wrong`, model's | false |
  | all match | not listed | — | true |

  One `ModuleDiff` per `(api, slot)`: a second expected entry for the same `(api, slot)` adds its differing submodules to the existing one. A `(slot, subslot)` listed twice is classified once. One `log::warn!` per differing module (slot, state, expected vs real ident).

  IOCR checks (replacing the model lookup in `check_iocr_data_length`, same status `(IocrBlock, DataLength)`): an IO data object or an IOCS object whose `(slot, subslot)` is not in `expected` is refused; an IO data object must fit `frame_offset + expected length for that direction + 1 <= data_length`; an IOCS object `frame_offset + 1`. The `NumberOfAPIs` check is unchanged.

  `build_connect_res`: `write_module_diff_block(&mut out, &params.module_diff)` between `write_alarm_cr_block_res` and the ARServerBlockRes.

- [ ] **Step 1: Write the failing tests** (`cm/connect.rs`, `mod tests`). Replace `mismatching_module_is_rejected_with_explicit_status`, `mismatching_module_ident_is_rejected` and `mismatching_submodule_ident_is_rejected` by:

```rust
fn diff_of(mutate: impl FnOnce(&mut DeviceModel)) -> ArParams {
    let mut model = DeviceModel::pnet_sample(DEVICE_MAC);
    mutate(&mut model);
    validate(&req(), &model).unwrap()
}
fn sub(state: SubmoduleState, ident: u32) -> Vec<SubmoduleDiff> {
    vec![SubmoduleDiff { subslot: 1, state, real_submodule_ident: ident }]
}
fn module(state: ModuleState, ident: u32, submodules: Vec<SubmoduleDiff>) -> Vec<ModuleDiff> {
    vec![ModuleDiff { api: 0, slot: 4, state, real_module_ident: ident, submodules }]
}

#[test]
fn a_matching_request_has_no_diff_and_every_submodule_exchanged() {
    let p = diff_of(|_| {});
    assert!(p.module_diff.is_empty());
    assert_eq!(p.expected.len(), 7);
    assert!(p.expected.iter().all(|e| e.exchanged));
    let echo = p.expected.iter().find(|e| e.slot == 4).unwrap();
    assert_eq!((echo.subslot, echo.input_len, echo.output_len), (1, 8, 8));
}

#[test]
fn each_difference_is_classified_per_the_design_table() {
    use ModuleState::*; use SubmoduleState::*;
    assert_eq!(diff_of(|m| { m.slots.pop(); }).module_diff, module(NoModule, 0, vec![]));
    assert_eq!(diff_of(|m| m.slots[4].module_ident = 0x41).module_diff,
               module(Substitute, 0x41, sub(Wrong, 0x140)));
    assert_eq!(diff_of(|m| { m.slots[4].module_ident = 0x41; m.slots[4].submodules.clear(); }).module_diff,
               module(Substitute, 0x41, sub(NoSubmodule, 0)));
    assert_eq!(diff_of(|m| m.slots[4].submodules.clear()).module_diff,
               module(Proper, 0x40, sub(NoSubmodule, 0)));
    assert_eq!(diff_of(|m| m.slots[4].submodules[0].submodule_ident = 0x141).module_diff,
               module(Proper, 0x40, sub(Wrong, 0x141)));
    assert_eq!(diff_of(|m| m.slots[4].submodules[0].input_len = 4).module_diff,
               module(Proper, 0x40, sub(Wrong, 0x140)));
}

#[test]
fn a_differing_submodule_keeps_the_controllers_lengths_and_is_not_exchanged() {
    let p = diff_of(|m| m.slots[4].submodules[0].input_len = 4);
    let e = p.expected.iter().find(|e| e.slot == 4).unwrap();
    assert_eq!((e.input_len, e.output_len, e.exchanged), (8, 8, false));
    assert_eq!(p.expected.iter().filter(|e| !e.exchanged).count(), 1);
}

#[test]
fn a_slot_expected_twice_gives_one_module_entry() {      // Review Focus 1
    let mut r = req();
    let dup = r.expected.iter().find(|b| b.apis[0].slot == 4).unwrap().clone();
    r.expected.push(dup);
    let mut model = DeviceModel::pnet_sample(DEVICE_MAC);
    model.slots[4].submodules[0].submodule_ident = 0x141;
    let p = validate(&r, &model).unwrap();
    assert_eq!(p.module_diff.len(), 1);
    assert_eq!(p.module_diff[0].submodules.len(), 1);
    assert_eq!(p.expected.iter().filter(|e| e.slot == 4).count(), 1);
}

#[test]
fn a_non_zero_api_is_echoed() {                           // Review Focus 5
    let mut r = req();
    r.expected.iter_mut().find(|b| b.apis[0].slot == 4).unwrap().apis[0].api = 0x100;
    let mut model = DeviceModel::pnet_sample(DEVICE_MAC);
    model.slots.pop();
    assert_eq!(validate(&r, &model).unwrap().module_diff[0].api, 0x100);
}

#[test]
fn an_iocr_object_outside_the_expected_list_is_refused() {
    let too_small = PnioStatus::connect_reject(ConnectBlock::IocrBlock, iocr_field::DATA_LENGTH);
    let model = DeviceModel::pnet_sample(DEVICE_MAC);
    let mut r = req();
    r.expected.retain(|b| b.apis[0].slot != 4);           // IOCRs still point at slot 4
    assert_eq!(validate(&r, &model).unwrap_err(), too_small);
    let mut r = req();
    r.iocrs[0].apis[0].iocs[0].slot = 9;                  // IOCS object, unknown slot
    assert_eq!(validate(&r, &model).unwrap_err(), too_small);
}

#[test]
fn the_connect_response_carries_the_block_before_the_ar_server_block() {
    let model = DeviceModel::pnet_sample(DEVICE_MAC);
    let nominal = build_connect_res(&validate(&req(), &model).unwrap(), &model);
    let mut differing = model.clone();
    differing.slots[4].submodules[0].submodule_ident = 0x141;
    let params = validate(&req(), &differing).unwrap();
    let res = build_connect_res(&params, &differing);
    let mut block = Vec::new();
    write_module_diff_block(&mut block, &params.module_diff);
    let cut = nominal.len() - 20;                         // ARServerBlockRes of "rt-labs-dev": 20 bytes
    assert_eq!(block.len(), 32);
    assert_eq!(res.len(), nominal.len() + 32);
    assert_eq!(&res[..cut], &nominal[..cut]);
    assert_eq!(&res[cut..cut + 32], &block[..]);
    assert_eq!(&res[cut + 32..], &nominal[cut..]);
}
```

  Keep `data_length_too_small_is_rejected` and every structural-refusal test as they are.

- [ ] **Step 2: Run** `cargo test -p pnio --all-features cm::connect` — Expected: does not compile (`expected`, `module_diff` missing).
- [ ] **Step 3: Implement** in `cm/connect.rs`: `ExpectedIo`, the two `ArParams` fields, the classification loop (replacing the five `return Err` of the expected-submodule loop), the IOCR checks against `expected`, the `build_connect_res` insertion. Update the doc comments of `validate` and `check_iocr_data_length`. Leave the `expected_submodule_field` constants in `status.rs` untouched.
- [ ] **Step 4: Run** `cargo test -p pnio --all-features` — Expected: the new tests pass; tests elsewhere that built a refusal from a popped slot now fail. Rewrite those two (`cm/ar.rs` `rejected_connect_stays_idle_with_status`, `cm/mod.rs` `rejected_connect_has_error_status_and_no_blocks`) to provoke a structural refusal instead (`req.ar.ar_type = 6` for the `Ar` test; for the `Cm` test, patch the ARType bytes of the `connect_req` PDU the same way an existing structural test in that file does), keeping their assertions. Any struct literal of `ArParams` gets `expected` / `module_diff` filled. Re-run: all pass.
- [ ] **Step 5: Commit** `feat(cm): accept a Connect with differing modules and report them`

---

### Task 3: Layout from the expected lengths, one status byte per object

**Files:**
- Modify: `crates/pnio/src/rt/layout.rs`, `crates/pnio/src/rt/engine.rs`
- Modify (struct literals of `IoObject` / `CsObject`, if any): found by the compiler

**Interfaces:**
- Consumes: `ArParams.expected: Vec<ExpectedIo>` (Task 2).
- Produces:

```rust
// rt/engine.rs
pub const IOXS_BAD_BY_DEVICE: u8 = 0x40;
// rt/layout.rs
pub struct IoObject { /* existing fields */ pub iops: u8 }   // status byte this device sends at iops_off
pub struct CsObject { /* existing fields */ pub iocs: u8 }   // status byte this device sends at iocs_off
```

  `Layout::from_ar(params, model)` keeps its signature.
  - Object length: the `ExpectedIo` of `(slot, subslot)` in `params.expected`, `input_len` for the input CR, `output_len` for the output CR. Not found → `LayoutError::UnknownSubmodule` (cannot happen after `validate`; kept for hand-built params). The bounds and overlap checks stay.
  - `iops` / `iocs`: `IOXS_GOOD` when that `ExpectedIo` is `exchanged`, else `IOXS_BAD_BY_DEVICE`. Set in both CRs; only the input CR's are sent.
  - `cells`: still one per model submodule, lengths from the model. `input_off` / `output_off` are `Some` only if the CR has an IO data object for it **and** its `ExpectedIo` is `exchanged`.
  - `RtEngine::on_tick`: `self.tx_csdu[obj.iops_off] = obj.iops;` and `self.tx_csdu[cs.iocs_off] = cs.iocs;`. Nothing else changes; update its doc comment.

- [ ] **Step 1: Write the failing tests.**

  `rt/layout.rs` — replace the second half of `out_of_bounds_and_unknown_are_errors` (the `model2.slots.pop()` case) by removing slot 4's entry from `params.expected` and expecting `UnknownSubmodule { slot: 4, .. }`; add:

```rust
fn layout_with(mutate: impl FnOnce(&mut DeviceModel)) -> Layout {
    let mut model = DeviceModel::pnet_sample(MAC);
    mutate(&mut model);
    let req = ConnectReq::parse(&golden("connect_req")[142..]).unwrap();
    Layout::from_ar(&validate(&req, &model).unwrap(), &model).unwrap()
}

#[test]
fn a_matching_layout_is_good_everywhere() {
    let l = layout();
    assert!(l.input_cr.objects.iter().all(|o| o.iops == 0x80));
    assert!(l.input_cr.iocs.iter().all(|c| c.iocs == 0x80));
}

#[test]
fn a_differing_submodule_keeps_the_controllers_length_and_is_bad() {   // Review Focus 3
    let l = layout_with(|m| m.slots[4].submodules[0].input_len = 4);
    assert_eq!(l.input_cr.data_length, 40);
    let o = l.input_cr.objects.iter().find(|o| o.slot == 4).unwrap();
    assert_eq!((o.data_off, o.data_len, o.iops_off, o.iops), (9, 8, 17, 0x40));
    let c = l.input_cr.iocs.iter().find(|c| c.slot == 4).unwrap();
    assert_eq!((c.iocs_off, c.iocs), (18, 0x40));
    assert_eq!(l.input_cr.objects.iter().filter(|o| o.iops != 0x80).count(), 1);
    assert_eq!(l.input_cr.iocs.iter().filter(|c| c.iocs != 0x80).count(), 1);
    let cell = l.cells.iter().find(|c| c.slot == 4).unwrap();
    assert_eq!((cell.input_len, cell.input_off, cell.output_off), (4, None, None));
    let other = l.cells.iter().find(|c| c.slot == 3).unwrap();
    assert_eq!((other.input_off, other.output_off), (Some(6), Some(7)));
}

#[test]
fn a_missing_module_leaves_no_cell_and_bad_status() {
    let l = layout_with(|m| { m.slots.pop(); });
    assert_eq!(l.cells.len(), 6);
    assert_eq!(l.input_cr.objects.iter().find(|o| o.slot == 4).unwrap().iops, 0x40);
}

#[test]
fn a_wholly_different_device_is_bad_everywhere_and_has_no_offsets() {  // Review Focus 2
    let l = layout_with(|m| for s in &mut m.slots { s.module_ident ^= 0x1000; });
    assert!(l.input_cr.objects.iter().all(|o| o.iops == 0x40));
    assert!(l.input_cr.iocs.iter().all(|c| c.iocs == 0x40));
    assert!(l.cells.iter().all(|c| c.input_off.is_none() && c.output_off.is_none()));
}
```

  `rt/engine.rs` — add a helper `engine_with(mutate: impl FnOnce(&mut DeviceModel)) -> RtEngine` next to `engine()` and:

```rust
#[test]
fn differing_submodules_are_sent_bad_and_the_others_good() {
    let mut e = engine_with(|m| m.slots[4].submodules[0].input_len = 4);
    let inputs = [0u8; 40];
    let out = e.on_tick(1, &inputs).to_vec();
    assert_eq!((out[RT_CSDU_OFF + 17], out[RT_CSDU_OFF + 18]), (0x40, 0x40));
    for off in [0, 1, 2, 4, 5, 7, 8] {
        assert_eq!(out[RT_CSDU_OFF + off], IOXS_GOOD, "status at {off}");
    }
    assert_eq!(&out[RT_CSDU_OFF + 9..RT_CSDU_OFF + 17], [0u8; 8]);
}

#[test]
fn a_wholly_different_device_ticks_without_panic() {                    // Review Focus 2
    let mut e = engine_with(|m| for s in &mut m.slots { s.module_ident ^= 0x1000; });
    let out = e.on_tick(1, &[0u8; 40]).to_vec();
    for off in [0, 1, 2, 4, 5, 7, 8, 17, 18] {
        assert_eq!(out[RT_CSDU_OFF + off], 0x40, "status at {off}");
    }
}
```

- [ ] **Step 2: Run** `cargo test -p pnio --all-features rt::` — Expected: does not compile (`iops`, `iocs` fields missing).
- [ ] **Step 3: Implement** as specified in Interfaces.
- [ ] **Step 4: Run** `cargo test -p pnio --all-features` — Expected: all pass, including the untouched `produced_frame_matches_pnet_except_counter_and_status`, `iocs_is_always_good_for_plugged_outputs` and `tests/rt_replay.rs`.
- [ ] **Step 5: Commit** `feat(rt): frame laid out from the expected lengths, BAD status on differing submodules`

---

### Task 4: ApplicationReady carries the block; `module_diff()` for the application

**Files:**
- Modify: `crates/pnio/src/cm/ar.rs` (both ApplicationReady build sites, first send and resend), `crates/pnio/src/device/mod.rs` (`Device::module_diff`), `crates/pnio/src/api.rs` (`IoDevice::module_diff`), `crates/pnio/src/lib.rs` (re-export if the crate root re-exports API types; follow what is done for `Diagnosis`)

**Interfaces:**
- Consumes: `ArParams.module_diff`, `write_module_diff_block`.
- Produces:

```rust
// cm/ar.rs, private: ControlBlock ApplicationReady followed by the ModuleDiffBlock (nothing when empty)
fn app_ready_blocks(params: &ArParams) -> Vec<u8>;
// device/mod.rs
impl Device<E, R> { pub fn module_diff(&self) -> Vec<ModuleDiff> }   // from cm.context(); empty without AR
// api.rs
impl IoDevice { pub fn module_diff(&self) -> Vec<ModuleDiff> }       // from the mirrored params; empty without AR
```

  `control::app_ready_req` keeps its signature (author's call: it returns a `ControlBlock`, the block is appended by the caller).

- [ ] **Step 1: Write the failing tests.**

  `cm/ar.rs`:

```rust
#[test]
fn application_ready_carries_the_module_diff_block_on_send_and_resend() {
    let mut model = DeviceModel::pnet_sample(MAC);
    model.slots[4].submodules[0].submodule_ident = 0x141;
    let mut ar = Ar::new(model);
    // Drive Connect then PrmEnd with the file's existing helpers; take the
    // Action::CallController blocks.
    // assert: blocks.len() == 32 + 32, blocks[32..36] == [0x81, 0x04, 0x00, 0x1C],
    //         blocks[..32] equals the nominal ApplicationReady of the same AR.
    // Then Tick past APP_READY_TIMEOUT: the resent CallController blocks are identical.
}

#[test]
fn a_differing_connect_reaches_data() {
    // same model; Connect, PrmEnd, AppReadyRsp OK -> ArState::Data,
    // ar.context().unwrap().params.module_diff.len() == 1
}
```

  `device/mod.rs` (mock transports, following the existing test that walks an AR to `Data`):

```rust
#[test]
fn module_diff_is_published_while_the_ar_is_up_and_emptied_after() {
    // setup.model with slot 4's submodule_ident = 0x141
    // before Connect: dev.module_diff().is_empty()
    // after Data: one ModuleDiff { slot: 4, state: Proper, submodules: [Wrong, 0x141] }
    // after Release: dev.module_diff().is_empty()
}

#[test]
fn a_matching_connect_after_a_differing_ar_is_clean() {                 // Review Focus 4
    // Two devices are not needed: build the device with the nominal model, send a
    // Connect whose slot-4 SubmoduleIdentNumber is patched in the PDU (differing),
    // reach Data, Release, then the unpatched golden Connect:
    // dev.module_diff().is_empty() and the Connect response equals pdu("connect_res").
}
```

  `api.rs` (following the existing `start_with` tests that reach `ready()`):

```rust
#[test]
fn a_differing_slot_fails_with_the_out_of_frame_errors_and_the_others_work() {
    // DeviceConfig as in the neighbouring tests, one slot's module ident changed with
    // .module_ident(Slot(n), ..) so the golden Connect differs on that slot.
    // dev.module_diff(): one entry, slot n, ModuleState::Substitute.
    // writing an input on slot n (or reading its outputs, per its direction):
    //   Err(ApiError::Image(ImageError::NoInput { .. })) / NoOutput
    // a matching slot: write and read succeed as in the neighbouring tests.
}
```

- [ ] **Step 2: Run** `cargo test -p pnio --all-features module_diff application_ready a_differing` — Expected: do not compile (`module_diff()` missing).
- [ ] **Step 3: Implement** `app_ready_blocks` and use it at both sites in `cm/ar.rs`; add the two `module_diff()` accessors with doc comments (what a difference means for the application: the slot is not exchanged, typed access fails with `NoInput` / `NoOutput`). Fill in the test bodies sketched above with the helpers each file already has.
- [ ] **Step 4: Run** `cargo test -p pnio --all-features` and `cargo doc -p pnio --all-features --no-deps` — Expected: all pass, no doc warning.
- [ ] **Step 5: Commit** `feat(api): ModuleDiffBlock in the ApplicationReady, module_diff() for the application`

---

### Task 5: Example options and documentation

**Files:**
- Modify: `crates/pnio/examples/linux/typed_bringup.rs`
- Modify: `CHANGELOG.md` (Unreleased), `README.md` (feature list), `ROADMAP.md` (item done), `FOLLOWUPS.md`, `docs/design/2026-12-12-pnio-module-diff-design.md` (status line: approved 2026-12-12; `validate` keeps its return type, the diff is in `ArParams`)

**Interfaces:**
- Consumes: `IoDevice::module_diff()`.
- Produces: option `--without-slot <n>` (repeatable, `u16`); `sample_config(station, idents, without: &[u16], shared)` leaves those slots out of the builder in both layouts.

  Behaviour of the example:
  - A slot is *skipped* when it is in `--without-slot` or named by `module_diff()`. The set is held in a `static SKIP: AtomicU32` (bit = slot number), refreshed each time `dev.ready()` goes from false to true, and cleared of the diff part when it goes back to false.
  - Non-shared cycle: the pair (outputs slot 3 → inputs slot 1) runs only if neither slot is skipped; same for (4 → 2).
  - Shared cycle: a skipped slot 1 or 2 is not read nor written and its bits stay false in slot 3's mirror; a skipped slot 3 is not written.
  - On the same false→true transition, one `log::warn!` per differing module: slot, state, real ident, and each submodule (subslot, state, real ident). The exit summary prints the last non-empty diff seen (or "no module difference").

- [ ] **Step 1: Write the failing test** (in the example's `mod tests`):

```rust
#[test]
fn without_slot_leaves_the_slot_out_of_both_sample_configs() {
    for shared in [false, true] {
        let model = sample_config("x", &[], &[2], shared).model(pnio::eth::MacAddr([0; 6]));
        assert!(model.slots.iter().all(|s| s.slot != 2));
        assert!(model.slots.iter().any(|s| s.slot == 1));
    }
}
```

- [ ] **Step 2: Run** `cargo test -p pnio --all-features --example typed_bringup` — Expected: does not compile (arity of `sample_config`).
- [ ] **Step 3: Implement** the option, the skip set, the logs and the summary line as specified.
- [ ] **Step 4: Run** `cargo test -p pnio --all-features` and `cargo build -p pnio --release --all-features --example typed_bringup` — Expected: pass, builds.
- [ ] **Step 5: Write the docs.** CHANGELOG Unreleased: under Changed (behaviour change: a Connect with differing modules is accepted and reported; `0xDB810306/07/0A/0B/0E` no longer produced; `ArParams` gains two fields, `IoObject` / `CsObject` one each) and Added (`module_diff()`, `--without-slot`). README feature line. ROADMAP: remove the item from the planned list. FOLLOWUPS: the three calls to check on the bench, the non-goals as open items (record `0xE002`, substitution, plug/pull alarms, ownership).
- [ ] **Step 6: Commit** `feat(example): --without-slot and module differences in typed_bringup; docs`

---

### Task 6: Bench runs and write-up (with the bench operator)

**Files:**
- Modify: `docs/bench-pnet-device.md` (new section `6n. HIL — ModuleDiffBlock`, before `7. Next steps`)

Not automatable end to end: the binary needs `setcap` on the edge (the bench operator), and what TIA shows is read by the operator. The 1515 carries `PnioBenchFast` (slots 1-4: REAL×16 in, BOOL×32 in, REAL×16 out, BOOL×32 out).

- [ ] **Step 1:** Build the release example, copy it to the bench edge (`~/bench/typed_bringup-diff`), ask the bench operator for the `setcap`.
- [ ] **Step 2: Nominal regression.** Same arguments as run c1 of §6m, 2 min, with a capture. Expected: PASS verdict, no `0x8104` block in the Connect response nor in the ApplicationReady, "no module difference" in the summary.
- [ ] **Step 3: Differing module.** Add `--module-ident 2:0x1ff`. Expected: AR reaches `Data`; the capture shows the block in both PDUs (slot 2, state 3, submodule `0x9000`); slots 1, 3, 4 exchange (slot 1 mirrors slot 3). Record as found: what TIA online shows for slot 2 and for the device, the CPU's diagnostic buffer entries, how Wireshark decodes the block.
- [ ] **Step 4: Missing module.** `--without-slot 2`. Expected: same with state 0 and no submodule entry. Record the same observations.
- [ ] **Step 5:** If TIA reads "substitute" badly in step 3, do not switch to "wrong module" here: report it to the bench operator (first of the three calls listed in the spec) and record the observation.
- [ ] **Step 6:** Write §6n (table of the three runs, findings, the three author's calls with their verdict), update FOLLOWUPS accordingly, commit `docs(bench): ModuleDiffBlock runs on the S7-1515`.
