# Simulated F-device proof: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One simulated F-input submodule, in `pnio` behind the feature `fsim`, that holds an F exchange with the bench F-CPU and lets three faults be provoked.

**Architecture:** A module `pnio::fsim` of pure logic (CRCs, F-parameter check, F-device driver, GSDML description, fault schedule), plus thin glue: a slot declaration in the config builder, an F description in the GSDML generator, a store for records written to unknown indices, and a runtime that polls an `IoDevice`. Everything is compiled only with `--features fsim`.

**Tech Stack:** Rust (MSRV of the workspace), no new dependency. Dev-dependencies already present: `clap`, `env_logger`, `roxmltree`.

**Spec:** `docs/design/2026-12-13-pnio-fsim-proof-design.md`. Standard: IEC 61784-3-3:2021 (ed. 4.0); clause, figure and table numbers below refer to it.

## Global Constraints

- **Test tool only.** Every user-facing name or text of the F layer carries the word "simulator". Module docs, README section, example banner and GSDML texts carry: `SIMULATOR - NOT A SAFETY DEVICE`.
- Branch `feat/fsim-proof`. No push, no merge into `main`, no publication.
- No text of the IEC standard in the repository: values, clause, figure and table numbers only. No third-party GSDML content either: numeric values only.
- A build without the feature is unchanged: no `fsim` symbol, same behaviour, same generated GSDML. `default` features stay `["capture"]`.
- No new dependency. No `unsafe`.
- `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings` and `cargo clippy --all-targets --features fsim -- -D warnings` are clean; `cargo test --all` and `cargo test -p pnio --features fsim` pass, at every commit.
- Use `CARGO_TARGET_DIR=$HOME/.cache/pnio-target-021`.
- Commits: conventional prefix, repo-local author, last line `Co-Authored-By: Claude Fable 5.2 <noreply@anthropic.com>`.
- Protocol subset: `F_CRC_Seed` = 0, 3-octet CRC2, `F_Passivation` = 0, `F_Block_ID` = 0, `F_Par_Version` = 1. Anything else received is a parameter error.

## Evidence levels of the constants below

- **Checked against the standard or an independent GSDML:** CRC tables, CRC0 `0xDBF9`, F-parameter record layout and `F_Par_CRC` (50167 for the record `08 40 00 01 00 01 00 C8`), structure CRC version 1 (41297 and 1211).
- **Self-consistent only:** the three CRC2 reference values. They come from an independent script written from Figure 22; no external vector exists. They guard against regressions. The bench is the proof.

## Changes decided during execution

- `activate_FV` follows Table 13 strictly (no `FV_activated`).
- Only a new record restarts the driver; a validity blip does not.
- The CRC fault corrupts an acknowledgment the host has not read yet.
- Reserved bits of the two flag octets are ignored by the parameter check.
- Test names and counts in Tasks 3 and 6 grew accordingly (see the code).
- Run start, fault timeline and verdict follow the device side (Running, `FV_activated` clear), not `process_outputs`.
- Fail-safe time: after the run start, status with `FV_activated` or `Device_Fault`, plus the Silent faults.
- The CRC fault also ends twice `F_WD_Time` after the corruption began.
- GSDML texts of the F slot say "Simulated" (channels, input data, trailer).

## Review Focus

1. Host octets all zero, or no connection: the driver must not treat them as a PDU nor start its timer (Task 3, `all_zero_host_pdu_is_ignored`).
2. Reconnection or new F-parameter record while running: driver restarts, fail-safe values again (Task 6, `new_record_restarts_the_driver`).
3. Record of wrong length or oversize written at the F index: no panic, not stored beyond the cap, device stays silent on the F channel (Task 2 `wrong_length_is_rejected`, Task 5 `oversize_record_is_not_stored`).
4. Provoked silence shorter than `F_WD_Time`: must not cause a fault by itself (Task 6, `short_silence_does_not_fault`).
5. Wrong F-destination address: `Device_Fault` held, never process values (Task 6, `wrong_dest_add_never_leaves_fail_safe`).

---

## File structure

| File | Responsibility |
|---|---|
| `crates/pnio/Cargo.toml` | feature `fsim`, example entry |
| `crates/pnio/src/lib.rs` | `#[cfg(feature = "fsim")] pub mod fsim;` |
| `crates/pnio/src/fsim/mod.rs` | warning, module docs, re-exports |
| `crates/pnio/src/fsim/crc.rs` | CRC-16 and CRC-24 |
| `crates/pnio/src/fsim/params.rs` | F-parameter record |
| `crates/pnio/src/fsim/driver.rs` | CRC2, F-device state machine |
| `crates/pnio/src/fsim/testhost.rs` | `#[cfg(test)]` minimal F-host model |
| `crates/pnio/src/fsim/desc.rs` | description CRCs, GSDML fragment |
| `crates/pnio/src/fsim/fault.rs` | fault schedule |
| `crates/pnio/src/fsim/runtime.rs` | `FPort`, `FSim`; `IoDevice` port (Linux) |
| `crates/pnio/src/config.rs`, `src/gsdml.rs` | F slot declaration and rendering (cfg-gated) |
| `crates/pnio/src/cm/records.rs`, `src/cm/mod.rs`, `src/api.rs` | written-record store (cfg-gated) |
| `crates/pnio/examples/fsim_bringup.rs` | proof binary |
| `.github/workflows/ci.yml` | lint and test with the feature |
| `README.md`, `CHANGELOG.md`, `FOLLOWUPS.md` | documentation |
| `docs/fsim-investigation.md` | study note |

---

### Task 1: Feature scaffold and CRCs

**Files:**
- Modify: `crates/pnio/Cargo.toml`, `crates/pnio/src/lib.rs`, `.github/workflows/ci.yml`
- Create: `crates/pnio/src/fsim/mod.rs`, `crates/pnio/src/fsim/crc.rs`

**Interfaces:**
- Produces:
  - `pub fn crc16(seed: u16, data: &[u8]) -> u16` (polynomial `0x4EAB`)
  - `pub fn crc24(seed: u32, data: &[u8]) -> u32` (polynomial `0x5D6DCB`, result masked to 24 bits)

Both are the MSB-first bitwise procedure of Figure A.1, generalised to the width; a lookup table is optional.

- [ ] **Step 1: Add the feature and the empty module.** `fsim = []` in `[features]`, with a comment line saying: experimental simulated F-device, test tool only. `fsim/mod.rs` opens with a `//!` block: the warning line of Global Constraints, then "experimental: outside the semantic-versioning promise of the crate". `lib.rs` gains the cfg-gated `pub mod fsim;`.

- [ ] **Step 2: Write the failing tests** in `crc.rs`:

```rust
#[test]
fn crc24_matches_the_first_entries_of_table_a1() {
    assert_eq!(crc24(0, &[1]), 0x5D6DCB);
    assert_eq!(crc24(0, &[2]), 0xBADB96);
    assert_eq!(crc24(0, &[3]), 0xE7B65D);
}
#[test]
fn crc16_matches_the_first_entries_of_table_a3() {
    assert_eq!(crc16(0, &[1]), 0x4EAB);
    assert_eq!(crc16(0, &[2]), 0x9D56);
    assert_eq!(crc16(0, &[3]), 0xD3FD);
}
#[test]
fn seed_is_the_running_value() {
    let whole = crc24(0, &[0x12, 0x34, 0x56]);
    assert_eq!(crc24(crc24(0, &[0x12]), &[0x34, 0x56]), whole);
    assert_eq!(crc16(crc16(0, &[0x12]), &[0x34]), crc16(0, &[0x12, 0x34]));
}
```

- [ ] **Step 3: Run** `cargo test -p pnio --features fsim fsim::crc` — expected: compile error (functions missing).
- [ ] **Step 4: Implement** `crc16` and `crc24`.
- [ ] **Step 5: Run** the same command — expected: 3 passed.
- [ ] **Step 6: CI.** In `ci.yml`, next to the existing lint and test lines, add `cargo clippy --all-targets --features fsim -- -D warnings` and `cargo test -p pnio --features fsim`; add `--features fsim` to the `cargo doc` job as a second line.
- [ ] **Step 7: Run** the full set of Global Constraints commands. Expected: all clean.
- [ ] **Step 8: Commit** `feat(fsim): feature scaffold and CRC-16/CRC-24`.

---

### Task 2: F-parameter record

**Files:**
- Create: `crates/pnio/src/fsim/params.rs`
- Modify: `crates/pnio/src/fsim/mod.rs`

**Interfaces:**
- Consumes: `crc16`.
- Produces:

```rust
pub const F_RECORD_INDEX: u16 = 1;
pub const F_RECORD_LEN: usize = 10;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sil { Sil1, Sil2, Sil3 }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FParams { pub sil: Sil, pub source_add: u16, pub dest_add: u16, pub wd_time_ms: u16, pub par_crc: u16 }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamError {
    Length(usize), ParCrc { got: u16, computed: u16 }, ParVersion(u8), BlockId(u8),
    CrcLength(u8), CrcSeed, Passivation, CheckIPar, Sil, SourceAdd(u16),
    DestAdd { got: u16, want: u16 }, WdTime,
}
impl ParamError { pub fn has_valid_crc(&self) -> bool }   // false for Length and ParCrc only
pub fn check(record: &[u8], dest_add: u16) -> Result<FParams, ParamError>
pub fn encode(sil: Sil, source_add: u16, dest_add: u16, wd_time_ms: u16) -> [u8; F_RECORD_LEN]
```

Record layout (Figure 47, chosen subset), big-endian words: octet 0 `F_Prm_Flag1`, octet 1 `F_Prm_Flag2`, 2-3 `F_Source_Add`, 4-5 `F_Dest_Add`, 6-7 `F_WD_Time`, 8-9 `F_Par_CRC`. `F_Prm_Flag1`: bit 1 `F_Check_iPar`, bits 3..2 `F_SIL` (0, 1, 2 = SIL 1, 2, 3; 3 is an error), bits 5..4 `F_CRC_Length` (0 = 3 octets), bit 6 `F_CRC_Seed`. `F_Prm_Flag2`: bit 0 `F_Passivation`, bits 5..3 `F_Block_ID`, bits 7..6 `F_Par_Version` (1). `F_Par_CRC` = `crc16(0, octets 0..8)`. `check` reports the first failure in the order of the `ParamError` variants. `SourceAdd` rejects 0 and `0xFFFF`; `DestAdd` rejects any value other than `dest_add`. When an error `has_valid_crc()`, the caller may use `record[8..10]` as the CRC2 seed (Task 3, Task 6).

- [ ] **Step 1: Write the failing tests:**

```rust
const REF: [u8; 10] = [0x08, 0x40, 0x00, 0x01, 0x00, 0x01, 0x00, 0xC8, 0xC3, 0xF7]; // F_Par_CRC 50167
#[test]
fn reference_record_is_accepted() {
    let p = check(&REF, 1).unwrap();
    assert_eq!(p, FParams { sil: Sil::Sil3, source_add: 1, dest_add: 1, wd_time_ms: 200, par_crc: 50167 });
}
#[test]
fn encode_round_trips_and_matches_the_reference() {
    assert_eq!(encode(Sil::Sil3, 1, 1, 200), REF);
    assert_eq!(&encode(Sil::Sil3, 1, 1, 150)[8..], &48021u16.to_be_bytes());
}
#[test]
fn wrong_length_is_rejected() {
    assert_eq!(check(&REF[..9], 1), Err(ParamError::Length(9)));
    assert_eq!(check(&[], 1), Err(ParamError::Length(0)));
}
#[test]
fn every_check_reports_its_own_error() { /* one mutated record per variant, CRC recomputed
    with crc16 so that only the targeted check fails: flag2 0x80 -> ParVersion(2);
    flag2 0x48 -> BlockId(1); flag1 0x28 -> CrcLength(2); flag1 0x48 -> CrcSeed;
    flag2 0x41 -> Passivation; flag1 0x0A -> CheckIPar; flag1 0x0C -> Sil;
    source 0 -> SourceAdd(0); source 0xFFFF -> SourceAdd(0xFFFF);
    check(&REF, 7) -> DestAdd { got: 1, want: 7 }; wd 0 -> WdTime;
    REF with last octet 0xF6 -> ParCrc { got: 0xC3F6, computed: 0xC3F7 } */ }
#[test]
fn only_length_and_crc_errors_lack_a_valid_crc() {
    assert!(!ParamError::Length(0).has_valid_crc());
    assert!(!ParamError::ParCrc { got: 0, computed: 1 }.has_valid_crc());
    assert!(ParamError::DestAdd { got: 1, want: 2 }.has_valid_crc());
}
```

- [ ] **Step 2: Run** `cargo test -p pnio --features fsim fsim::params` — expected: compile error.
- [ ] **Step 3: Implement** the items of the Interfaces block.
- [ ] **Step 4: Run** — expected: 5 passed.
- [ ] **Step 5: Commit** `feat(fsim): F-parameter record check`.

---

### Task 3: CRC2 and the F-device driver

**Files:**
- Create: `crates/pnio/src/fsim/driver.rs`, `crates/pnio/src/fsim/testhost.rs`
- Modify: `crates/pnio/src/fsim/mod.rs`

**Interfaces:**
- Consumes: `crc24`, `FParams`, `ParamError`.
- Produces:

```rust
pub mod status  { pub const IPAR_OK: u8 = 0x01; pub const DEVICE_FAULT: u8 = 0x02; pub const CE_CRC: u8 = 0x04;
                  pub const WD_TIMEOUT: u8 = 0x08; pub const FV_ACTIVATED: u8 = 0x10; pub const TOGGLE_D: u8 = 0x20;
                  pub const CONS_NR_R: u8 = 0x40; }
pub mod control { pub const IPAR_EN: u8 = 0x01; pub const OA_REQ: u8 = 0x02; pub const R_CONS_NR: u8 = 0x04;
                  pub const USE_TO2: u8 = 0x08; pub const ACTIVATE_FV: u8 = 0x10; pub const TOGGLE_H: u8 = 0x20;
                  pub const CHF_ACK: u8 = 0x40; pub const LOOPCHECK: u8 = 0x80; }
pub const TRAILER_LEN: usize = 4;

/// CRC2 for F_CRC_Seed = 0 (Figure 22). Never returns 0.
pub fn crc2(crc_fp: u16, mnr: u32, status_or_control: u8, data: &[u8]) -> u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State { AwaitFirst, Running, Fault, Silent }   // 20-21, 23-25, 26-28, no usable parameters
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters { pub acks: u64, pub crc_errors: u64, pub wd_timeouts: u64 }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepInfo { pub state: State, pub status: u8, pub process_outputs: bool }

pub struct Driver { /* private */ }
impl Driver {
    /// `in_len`/`out_len`: F-I/O data octets, trailer excluded.
    pub fn new(params: Result<FParams, ParamError>, par_crc_if_valid: Option<u16>, in_len: usize, out_len: usize) -> Driver;
    /// `host`: latest host octets (`out_len + 4`), or `None` when there is no valid host data.
    /// `now`: monotonic time. `inputs`: process inputs (`in_len`). `pdu`: device octets (`in_len + 4`), rewritten.
    pub fn step(&mut self, host: Option<&[u8]>, now: std::time::Duration, inputs: &[u8], device_fault: bool, pdu: &mut [u8]) -> StepInfo;
    pub fn counters(&self) -> Counters;
    pub fn wd_time(&self) -> Option<std::time::Duration>;
}
```

`testhost.rs` (`#[cfg(test)] pub(crate)`): `TestHost::new(params: FParams, out_len: usize)`, `fn pdu(&mut self, control_extra: u8) -> Vec<u8>` (builds the next host PDU with the current toggle and monitoring number), `fn accept(&mut self, device_pdu: &[u8], in_len: usize) -> Result<u8 /*status*/, ()>` (checks the device CRC2; on a toggle match advances the monitoring number and flips its toggle), `fn reset(&mut self)` (sets `R_cons_nr`, monitoring number 0, per Table 6). Its first PDU has `Toggle_h` = 1. It is a test fixture, not an F-host implementation.

**Rules the driver must follow.** Trace each to Table 13 and Figure 27 in comments by transition number.

- *PDU layout.* Device: `inputs`, status octet, CRC2 (3 octets, most significant first). Host: outputs, control octet, CRC2.
- *CRC2.* `crc24` seeded with `crc_fp as u32`, fed with: the status or control octet; the F-I/O data octets from last to first; the monitoring number least significant octet first (3 octets); one octet 0. A result of 0 becomes 1.
- *Monitoring number* (Table 7): 24 bits, initial value `0xFFFFF0`; reset sets it to 0 and sets `cons_nr_R`; run clears `cons_nr_R` and counts 1..=`0xFFFFFF`, wrapping to 1.
- *Message received* means: `host` is `Some`, has the right length and is not all zeros. Anything else is "no message": no state change, timers keep running.
- *AwaitFirst* (states 20-22): device PDU is all zeros. T22 fires on a message with `Toggle_h` = 1: reset if `R_cons_nr` is set, else initial value. CRC2 good: T23. CRC2 bad: T33.
- *Running* (states 23-25): a message with a changed `Toggle_h` steps the monitoring number (reset if `R_cons_nr`), then CRC2 is checked: good T26, bad T34. Unchanged toggle with good CRC2: T27 (no timer restart). `F_WD_Time` elapsed without an accepted toggle change: T35. `Use_TO2` is ignored (T36 not built).
- *Fault* (states 26-28): only a message with a changed toggle is processed (T29); CRC2 is checked only if `R_cons_nr` is 0; T30 when CRC2 is good and `ok_nr_cycles` >= 2, else T31. `F_WD_Time` elapsed: T32.
- *Fail-safe values.* `FV_activated` is set, and `process_outputs` is false, until `ok_nr_cycles` reaches 4 (T26). `activate_FV` from the host forces fail-safe outputs (`process_outputs` false) without setting `FV_activated` (Table 13, T26 and T27). Process inputs are always sent (Table 13 "use PVi"), except under `device_fault`.
- *`device_fault` argument.* Sets `Device_Fault`, sends inputs as zeros, sets `FV_activated`. Cleared when the argument returns to false.
- *Fault bits.* `CE_CRC` and `WD_timeout` follow the counters of T31 to T35 (set for one to two acknowledgments).
- *Unusable parameters.* `params` is `Err`: if `par_crc_if_valid` is `None`, state `Silent`, PDU all zeros forever. Otherwise run the state machine with that seed, `wd_time` 1 s, and `device_fault` forced.
- The device timer starts at T23, restarts at T26 and on every transition into `Fault`.

- [ ] **Step 1: Write the failing tests for `crc2`:**

```rust
#[test]
fn crc2_reference_values() {   // self-consistent only, see "Evidence levels"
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
```

- [ ] **Step 2: Write `testhost.rs` and the failing driver tests.** Each test builds `Driver::new(Ok(p), Some(p.par_crc), 1, 0)` with `p = check(&encode(Sil::Sil3, 1, 1, 150), 1)`, and a `TestHost`. A helper `exchange(&mut host, &mut drv, now, inputs) -> u8` sends one host PDU, steps, and asserts `host.accept(..)` is `Ok`. Tests and their assertions:

  - `first_reset_pdu_is_acknowledged_with_fail_safe_values`: host starts with `reset()`; status has `FV_ACTIVATED | CONS_NR_R | TOGGLE_D`, not `CE_CRC`, not `WD_TIMEOUT`; state `Running`.
  - `process_values_from_the_fourth_good_cycle`: over 6 exchanges, `FV_ACTIVATED` set on acknowledgments 1 to 3 and clear from 4; `process_outputs` follows; input octet `0xA5` is present in every device PDU.
  - `all_zero_host_pdu_is_ignored`: `step(Some(&[0; 4]), ..)` and `step(None, ..)` 1 000 times with advancing time leave state `AwaitFirst`, PDU all zeros, counters zero.
  - `unchanged_toggle_does_not_step_the_monitoring_number`: the same host PDU stepped 5 times yields 5 identical device PDUs and one `acks` increment per distinct toggle.
  - `corrupted_host_crc_sets_ce_crc_then_recovers`: flip one CRC bit of a host PDU while running: status has `CE_CRC | FV_ACTIVATED`, `crc_errors` = 1, state `Fault`; then host `reset()` and exchanges: `CE_CRC` clear within 3 acknowledgments, `FV_ACTIVATED` clear within 8, state `Running`.
  - `host_silence_past_wd_time_sets_wd_timeout`: running, then `step` with the same host PDU at `now + 151 ms`: status has `WD_TIMEOUT | FV_ACTIVATED`, `wd_timeouts` = 1; at `now + 149 ms` in a fresh run: no fault.
  - `activate_fv_forces_fail_safe_values`: host control with `ACTIVATE_FV` while running: `process_outputs` false; cleared on the next PDU without it.
  - `device_fault_sets_the_bit_and_zeroes_inputs`: `device_fault = true`: status has `DEVICE_FAULT | FV_ACTIVATED`, input octet 0; back to false: bit clear, inputs back.
  - `monitoring_number_wraps_to_one`: with a test-only constructor that presets the monitoring number of driver and host to `0xFFFFFF`, the next exchange is accepted and the following one too.
  - `no_usable_parameters_is_silent`: `Driver::new(Err(ParamError::Length(3)), None, 1, 0)`: PDU all zeros after valid-looking host PDUs, state `Silent`.
  - `parameter_error_with_valid_crc_holds_device_fault`: `Driver::new(Err(ParamError::DestAdd { got: 1, want: 7 }), Some(p.par_crc), 1, 0)`: every acknowledgment over 20 exchanges has `DEVICE_FAULT | FV_ACTIVATED`.

- [ ] **Step 3: Run** `cargo test -p pnio --features fsim fsim::driver` — expected: compile error.
- [ ] **Step 4: Implement** `crc2`, then `Driver`.
- [ ] **Step 5: Run** — expected: 13 passed.
- [ ] **Step 6: Commit** `feat(fsim): CRC2 and F-device driver`.

---

### Task 4: F slot declaration and GSDML description

**Files:**
- Create: `crates/pnio/src/fsim/desc.rs`
- Modify: `crates/pnio/src/config.rs`, `crates/pnio/src/gsdml.rs`, `crates/pnio/src/fsim/mod.rs`

**Interfaces:**
- Consumes: `crc16`, `encode`, `F_RECORD_INDEX`.
- Produces:

```rust
// fsim/desc.rs
pub const F_INPUT_MODULE_IDENT: u32 = 0x0000_0F08;
pub const F_WD_TIME_DEFAULT_MS: u16 = 150;
pub const F_INPUT_LEN: u16 = 5;   // 1 data octet + trailer
pub const F_OUTPUT_LEN: u16 = 4;  // trailer only
pub fn default_par_crc() -> u16;                      // 48021
pub fn param_desc_crc() -> u16;                       // 49717
pub fn structure_crc_v1(items: &[u16; 12]) -> u16;    // big-endian items, crc16 seed 0
pub fn f_input_structure_crc() -> u16;                // 23402
pub(crate) fn f_input_submodule_xml(n: u16, texts: &mut Vec<(String, String)>) -> String;

// config.rs, cfg(feature = "fsim")
impl DeviceConfigBuilder { pub fn f_input_simulator(self, slot: Slot) -> Self }
impl DeviceConfig { pub fn is_f_slot(&self, slot: Slot) -> bool }
```

`f_input_simulator` declares an ordinary submodule named `F-DI 8 simulator` with inputs `[Bool; 8]` then one `Dint`, outputs one `Dint`, sets the module ident of the slot to `F_INPUT_MODULE_IDENT`, and records the slot in a cfg-gated set carried into `DeviceConfig`. Two F slots are a `ConfigError` reported by `build()` (add a cfg-gated variant `TooManyFSlots`).

**CRC0 serialisation** (Table 19), per visible parameter in record order: ASCII name; one octet type (0 bit or bit area, 2 Unsigned16); one octet bit offset; default as u16 little-endian; then either minimum and maximum as u16 little-endian, or for an enumeration each (ASCII name, u16 little-endian value). Our parameter set, in order:

| Name | Type | Offset | Default | Allowed |
|---|---|---|---|---|
| `F_SIL` | 0 | 2 | 2 | enumeration `SIL1` 0, `SIL2` 1, `SIL3` 2 |
| `F_CRC_Length` | 0 | 4 | 0 | 0..0 |
| `F_Par_Version` | 0 | 6 | 1 | 1..1 |
| `F_Source_Add` | 2 | 0 | 1 | 1..65534 |
| `F_Dest_Add` | 2 | 0 | 1 | 1..65534 |
| `F_WD_Time` | 2 | 0 | 150 | 1..65535 |
| `F_Par_CRC` | 2 | 0 | 48021 | 0..65535 |

`F_Check_iPar` and `F_Block_ID` are declared invisible and are not serialised.

**Structure CRC, version 1** (Table 24 without the version item and without the two items added by version 2): six u16 per direction, input then output: total length with trailer, composite octets, boolean channels, boolean octets, Integer16 count, Float32 count. Ours: `[5, 0, 8, 1, 0, 0, 4, 0, 0, 0, 0, 0]`.

**XML emitted for an F slot** in place of the ordinary submodule element (indentation as the surrounding template; `{n}` is the slot number):

```xml
<VirtualSubmoduleItem ID="M{n}_SM" SubmoduleIdentNumber="0x00000001" PROFIsafeSupported="true" MayIssueProcessAlarm="false">
  <IOData F_IO_StructureDescVersion="1" F_IO_StructureDescCRC="23402">
    <Input Consistency="All items consistency">
      <DataItem DataType="Unsigned8" UseAsBits="true" TextId="M{n}_In0">
        <BitDataItem BitOffset="0" TextId="M{n}_In0_b0"/>   <!-- ... through BitOffset 7 -->
      </DataItem>
      <DataItem DataType="F_MessageTrailer4Byte" TextId="M{n}_FTrailer"/>
    </Input>
    <Output Consistency="All items consistency">
      <DataItem DataType="F_MessageTrailer4Byte" TextId="M{n}_FTrailer"/>
    </Output>
  </IOData>
  <RecordDataList>
    <F_ParameterRecordDataItem Index="1" F_ParamDescCRC="49717">
      <F_Check_iPar DefaultValue="NoCheck" AllowedValues="NoCheck" Visible="false" Changeable="false"/>
      <F_SIL DefaultValue="SIL3" AllowedValues="SIL1 SIL2 SIL3" Changeable="true"/>
      <F_CRC_Length DefaultValue="3-Byte-CRC" Visible="true"/>
      <F_Block_ID DefaultValue="0" Visible="false" Changeable="false"/>
      <F_Par_Version/>
      <F_Source_Add DefaultValue="1" AllowedValues="1..65534"/>
      <F_Dest_Add DefaultValue="1" AllowedValues="1..65534"/>
      <F_WD_Time DefaultValue="150" AllowedValues="1..65535"/>
      <F_Par_CRC DefaultValue="48021"/>
    </F_ParameterRecordDataItem>
  </RecordDataList>
  <ModuleInfo> <!-- as the ordinary submodule --> </ModuleInfo>
</VirtualSubmoduleItem>
```

The numbers in the XML come from the functions, not from literals. Texts: module name `F-DI 8 simulator`, info `SIMULATOR - NOT A SAFETY DEVICE. Slot {n}: 8 simulated F input channels`, trailer `F message trailer`, channels `Channel 0`..`Channel 7`.

- [ ] **Step 1: Write the failing tests** in `desc.rs`:

```rust
#[test]
fn crc0_of_the_table_22_example_is_dbf9() { /* serialise, with the same private helper the
    production code uses, the ten parameters of Table 22 (F_SIL enum default 2; F_CRC_Length
    2, 2..2; F_CRC_Seed bit offset 6, 1, 1..1; F_Passivation offset 0, 0, 0..0; F_Block_ID
    offset 3, 0, 0..0; F_Par_Version 1, 1..1; F_Source_Add 1, 1..65534; F_Dest_Add 1,
    1..65534; F_WD_Time 500, 10..2000; F_Par_CRC 21211, 0..65535) -> 0xDBF9 */ }
#[test]
fn crc0_of_an_independent_description_is_36516() { /* our set with F_WD_Time 200,
    200..65535 and F_Par_CRC 50167 -> 36516 */ }
#[test]
fn our_description_crcs() {
    assert_eq!(default_par_crc(), 48021);
    assert_eq!(param_desc_crc(), 49717);
    assert_eq!(f_input_structure_crc(), 23402);
}
#[test]
fn structure_crc_v1_of_two_independent_descriptions() {
    assert_eq!(structure_crc_v1(&[12, 0, 48, 6, 1, 0, 10, 0, 32, 4, 1, 0]), 41297);
    assert_eq!(structure_crc_v1(&[14, 0, 48, 6, 2, 0, 10, 0, 32, 4, 1, 0]), 1211);
}
```

- [ ] **Step 2: Write the failing tests** in `config.rs` and `gsdml.rs` (cfg-gated test modules):

  - `f_slot_is_five_octets_in_and_four_out`: builder with `.f_input_simulator(Slot(1))`: `input_len` 5, `output_len` 4, `module_ident` `F_INPUT_MODULE_IDENT`, `is_f_slot(Slot(1))`, not `is_f_slot(Slot(2))`.
  - `two_f_slots_are_rejected`.
  - `f_slot_renders_the_f_description`: the rendered GSDML parses with `roxmltree`; the `VirtualSubmoduleItem` of the F module has `PROFIsafeSupported="true"`; `IOData` has the two structure attributes with `23402`; exactly one `F_ParameterRecordDataItem` with `Index="1"` and `F_ParamDescCRC="49717"`; `F_Par_CRC` default `48021`; input has one `Unsigned8` item with 8 `BitDataItem` and one `F_MessageTrailer4Byte`; output has only the trailer; the text list contains the warning line.
  - `ordinary_slots_render_the_same_next_to_an_f_slot`: for a config with slots 1 (4 `Real` in) and 2 (F), the `ModuleItem` of slot 1 is string-identical to the one rendered without the F slot.

- [ ] **Step 3: Run** `cargo test -p pnio --features fsim` — expected: compile error.
- [ ] **Step 4: Implement** `desc.rs`, then the config and generator changes.
- [ ] **Step 5: Run** `cargo test -p pnio --features fsim` and `cargo test --all` — expected: all pass, including every existing GSDML test in both builds.
- [ ] **Step 6: Commit** `feat(fsim): F slot declaration and GSDML description`.

---

### Task 5: Records written to unknown indices

**Files:**
- Modify: `crates/pnio/src/cm/records.rs`, `crates/pnio/src/cm/mod.rs`, `crates/pnio/src/device/mod.rs` and `crates/pnio/src/api.rs` (as the existing `module_diff()` mirror does)

**Interfaces:**
- Produces, all cfg-gated on `fsim`:

```rust
// cm/records.rs
pub const WRITTEN_RECORD_MAX_LEN: usize = 256;
pub const WRITTEN_RECORD_MAX_COUNT: usize = 16;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenRecord { pub seq: u64, pub data: Vec<u8> }
#[derive(Debug, Default)]
pub struct WrittenRecords { /* private: (slot, subslot, index) -> WrittenRecord, next seq */ }
impl WrittenRecords {
    pub fn store(&mut self, slot: u16, subslot: u16, index: u16, data: &[u8]) -> bool;
    pub fn get(&self, slot: u16, subslot: u16, index: u16) -> Option<&WrittenRecord>;
}
// api.rs
impl IoDevice { pub fn written_record(&self, slot: Slot, index: u16) -> Option<WrittenRecord> }   // subslot 1
```

Behaviour: in `Cm::write_statuses`, the final `_ =>` arm (indices `pnio` does not interpret) stores the record when the feature is on and the submodule exists in the model; the status stays `PnioStatus::OK` in every case. `seq` starts at 1 and increases with every stored write, device-wide. A record longer than the maximum, or a new key beyond the count, is not stored (`store` returns false). In `read_record`, the final `_ =>` arm returns the stored data for the same key, else `None` as today. The store is shared with the application thread the way the module-difference mirror is; it is not cleared when a connection ends.

- [ ] **Step 1: Write the failing tests:**

  - `store_and_get_round_trip_with_increasing_seq` (unit, `WrittenRecords`): two writes to the same key give `seq` 1 then 2 and the second data.
  - `oversize_record_is_not_stored`: 257 octets: `store` false, `get` `None`; a previous record of the key is kept.
  - `seventeenth_key_is_not_stored`.
  - `unknown_index_write_is_stored_and_answered_ok` (in the `cm` tests, same fixture style as the existing write tests): a Write of index 1 on a known submodule is answered OK and visible through the store; the same Write on an unknown submodule is answered as today and not stored.
  - `unknown_index_read_returns_the_stored_record`: Read of the same key returns the data; Read of another index is refused as today.

- [ ] **Step 2: Run** `cargo test -p pnio --features fsim cm::` — expected: compile error.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p pnio --features fsim` and `cargo test --all` — expected: all pass.
- [ ] **Step 5: Commit** `feat(fsim): keep records written to unknown indices`.

---

### Task 6: Fault schedule, runtime, proof binary, documentation

**Files:**
- Create: `crates/pnio/src/fsim/fault.rs`, `crates/pnio/src/fsim/runtime.rs`, `crates/pnio/examples/fsim_bringup.rs`
- Modify: `crates/pnio/src/fsim/mod.rs`, `crates/pnio/Cargo.toml`, `README.md`, `CHANGELOG.md`, `FOLLOWUPS.md`

**Interfaces:**
- Consumes: everything above; `IoDevice::{ready, outputs, with_inputs, written_record}`.
- Produces:

```rust
// fault.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind { CorruptCrc, Silent, DeviceFault }
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fault { pub kind: FaultKind, pub at: Duration, pub duration: Option<Duration> }
impl std::str::FromStr for Fault   // "crc@30", "silent@60", "silent@60:0.4", "device-fault@90:5"
#[derive(Debug, Clone, Default)]
pub struct Schedule(/* private */);
impl Schedule { pub fn new(faults: Vec<Fault>) -> Schedule }

// runtime.rs
pub trait FPort {
    fn host(&mut self) -> Option<Vec<u8>>;                       // None: no valid host data
    fn record(&mut self) -> Option<(u64, Vec<u8>)>;              // (seq, F-parameter record)
    fn send(&mut self, pdu: &[u8]);
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event { Parameters(Result<FParams, ParamError>), State(State), FaultStart(FaultKind), FaultEnd(FaultKind) }
pub struct FSim<P: FPort> { /* private */ }
impl<P: FPort> FSim<P> {
    pub fn new(port: P, dest_add: u16, schedule: Schedule) -> FSim<P>;
    /// One cycle. `channels`: the 8 simulated inputs. Returns what changed since the last call.
    pub fn poll(&mut self, now: Duration, channels: u8) -> Vec<Event>;
    pub fn state(&self) -> State;
    pub fn status(&self) -> u8;
    pub fn counters(&self) -> Counters;
    pub fn fail_safe_time(&self) -> Duration;
}
#[cfg(target_os = "linux")]
pub struct DevicePort<'a> { /* &IoDevice, Slot */ }
#[cfg(target_os = "linux")]
impl<'a> DevicePort<'a> { pub fn new(dev: &'a IoDevice, slot: Slot) -> Self }
```

Behaviour of `FSim::poll`:

- No record yet: send all zeros. A record whose `seq` differs from the last one seen: build a new `Driver` (`check(record, dest_add)`; seed `Some(record[8..10])` when the error `has_valid_crc()`), emit `Event::Parameters`. A poll without valid host data is "no message": the driver is stepped with `None`, its timer keeps running, and it is not restarted (every Connect rewrites the record, which restarts it).
- Fault times count from the first moment the driver reports `process_outputs` true (the run start). Before that, no fault is applied.
- `CorruptCrc` at `at`: armed at that moment; the last CRC2 octet is inverted on the next acknowledgment that answers a new host message and on its repeats, until the following new host message. `Silent`: for `duration` (default twice `F_WD_Time`), the port keeps receiving the last PDU sent before the fault and the driver is not stepped. `DeviceFault`: `device_fault` true for `duration` (default 5 s).
- `fail_safe_time` accumulates time during which the driver reports `process_outputs` false after the run start.

`DevicePort`: `host` is `None` unless `dev.ready()` and the output snapshot of the slot is valid (provider running, data-hold not expired, as the validity structure reports); `record` reads `written_record(slot, F_RECORD_INDEX)`; `send` writes the 8 booleans and the trailer as one `Dint` (big-endian of the 4 trailer octets) through `with_inputs`. Errors of the device API in `send` are logged once per state change, not per cycle.

`fsim_bringup` (example, `required-features = ["fsim"]`, Linux; follow `typed_bringup` for interface selection, start options, signal handling and logging): one device, slot 1 `f_input_simulator`. Flags: `--interface`, `--station-name` (default `pnio-fsim`), `--f-dest-add <1..65534>` (required to run), `--pattern fixed:<hex octet>|walk` (default `walk`: one bit set, moving every second), `--inject <fault>` repeatable, `--write-gsdml <dir>` (writes the GSDML, prints the path, exits). Banner at start: the warning line. Loop at 1 ms. Log at `info`: each `Event`; at exit: counters, fail-safe time, verdict line `F exchange reached process values: yes|no`.

Documentation:

- `README.md`: section "Simulated F-device (experimental)": warning block, what it is for, feature name, how to generate the GSDML and run the example, the protocol subset, "not part of the compatibility promise".
- `CHANGELOG.md` `[Unreleased]`: one entry.
- `FOLLOWUPS.md`, section "From the simulated F-device proof": expanded protocol; output F-module; F diagnosis messages (the channel error type is a closed set); controller provider status not visible to applications; a general record handler and opaque submodules for ordinary applications; `F_WD_Time_2` and R/H switchover; driving the simulator from test scenarios.

- [ ] **Step 1: Write the failing tests** (`fault.rs`): `parses_the_three_fault_forms` (the four strings above, exact values), `rejects_malformed_faults` (`"crc"`, `"crc@"`, `"boom@3"`, `"silent@-1"`, `"silent@1:x"`).
- [ ] **Step 2: Write the failing tests** (`runtime.rs`), with a fake port that owns a `TestHost` and steps it whenever `send` delivers a PDU with a matching toggle:

  - `reaches_process_values_and_reports_events`: after a record and enough polls, events contain `Parameters(Ok(_))` and `State(Running)`; `status()` has no `FV_ACTIVATED`.
  - `new_record_restarts_the_driver`: a second record (new `seq`) while running: `Parameters` emitted again, `FV_ACTIVATED` set again for three acknowledgments.
  - `host_loss_and_return_restarts_the_driver`.
  - `wrong_dest_add_never_leaves_fail_safe`: `FSim::new(port, 7, ..)` with a record for address 1: `Parameters(Err(DestAdd { got: 1, want: 7 }))`, and over 5 s of polls `status()` always has `DEVICE_FAULT | FV_ACTIVATED`.
  - `corrupt_crc_fault_is_seen_by_the_host`: the fake host rejects exactly the PDUs of one monitoring number, then (after `reset()`) the exchange recovers.
  - `silent_fault_freezes_the_acknowledgment`: for the default duration (300 ms with `F_WD_Time` 150) the port receives identical PDUs; the driver then reports `WD_TIMEOUT`.
  - `short_silence_does_not_fault`: `silent@1:0.05`: no `WD_TIMEOUT`, `wd_timeouts` 0, state stays `Running`.
  - `device_fault_lasts_its_duration`: `DEVICE_FAULT` set for 5 s of polls, clear after; `FaultStart` and `FaultEnd` emitted once each.
  - `faults_wait_for_the_run_start`: `crc@0` with a host that never leaves start-up: no corruption applied.

- [ ] **Step 3: Run** `cargo test -p pnio --features fsim fsim::` — expected: compile error.
- [ ] **Step 4: Implement** `fault.rs`, `runtime.rs`.
- [ ] **Step 5: Run** — expected: all pass.
- [ ] **Step 6: Write the example and its test** (`[[example]] name = "fsim_bringup"`, `test = true`, `required-features = ["fsim"]`): `write_gsdml_produces_a_file_with_the_f_description` (temporary directory, file exists, contains `F_ParamDescCRC="49717"`), `cli_rejects_a_missing_or_out_of_range_f_dest_add`.
- [ ] **Step 7: Run** `cargo test -p pnio --features fsim --example fsim_bringup` and `cargo build -p pnio --features fsim --example fsim_bringup --release` — expected: pass, binary built.
- [ ] **Step 8: Write the documentation** listed above.
- [ ] **Step 9: Run** every command of Global Constraints, plus `cargo doc --no-deps -p pnio --features fsim`. Expected: clean.
- [ ] **Step 10: Commit** `feat(fsim): fault schedule, runtime and proof binary`.

---

### Task 7: Bench session and study note (with the bench owner)

**Files:**
- Create: `docs/fsim-investigation.md`
- Modify: `docs/bench-pnet-device.md` (new section), `FOLLOWUPS.md`

Not for a subagent. Manual steps are the owner's; they are given to her one group at a time, numbered, in full.

- [ ] **Step 1: Prepare.** Build the release example for the edge, copy it and the GSDML. Owner: `setcap` on the binary.
- [ ] **Step 2: TIA, hardware (owner).** Copy of the R/H bench project; install the GSDML; add the device and its `F-DI 8 simulator` module; device name `pnio-fsim`; F-destination address noted; `F_WD_Time` 150 ms. Compile hardware. **Gate 1:** installation and compilation without error. On failure: record the exact message, stop, report.
- [ ] **Step 3: TIA, safety program (owner).** Minimal safety program: copy the 8 channels to a data block; reintegration acknowledgment of the F-I/O data block wired to a standard tag. Compile, download.
- [ ] **Step 4: Run 1, nominal.** Start `fsim_bringup --f-dest-add <n>` with a capture of the first 30 s. **Gate 2:** after acknowledgment the F-I/O data block shows the module not passivated, and the walking bit is seen in the safety program. On failure: capture, simulator log, CPU diagnostic export; stop, report; the expanded protocol is planned separately.
- [ ] **Step 5: Run 2, endurance.** 10 minutes. Pass: no passivation, `crc_errors` and `wd_timeouts` zero.
- [ ] **Step 6: Runs 3 to 5, provoked faults.** `--inject crc@30`, `--inject silent@30`, `--inject device-fault@30:5`. For each: passivation seen, diagnostic buffer entry exported, reintegration after acknowledgment, simulator counters consistent.
- [ ] **Step 7: Run 6, wrong address.** `--f-dest-add <n+1>`. Pass: module stays passivated.
- [ ] **Step 8: Record what TIA and the F-I/O data block expose** for this device (signals, value status, texts), with screenshots kept outside the repository.
- [ ] **Step 9: Write `docs/fsim-investigation.md`**: requirements summary by clause and table number; gaps of `pnio` and how each was closed; bench results by run with evidence level (measured, self-consistent, assumed); findings; what a full tool needs. Add the bench section and update FOLLOWUPS.
- [ ] **Step 10: Commit** `docs(fsim): bench results and investigation note`.

---

### Task 8: Publication conditions (blocks any push, not the work)

- [ ] **Step 1:** Look up the conditions the PROFIBUS and PROFINET organisation attaches to PROFIsafe: licence or membership requirements, patents, the PROFIsafe policy, use of the name.
- [ ] **Step 2:** Report to the owner with sources; she decides whether and where the branch is published. Record the decision in `docs/fsim-investigation.md`.
