# Simulated F-device: investigation and minimal proof

Status: draft, awaiting approval. Date: 2026-12-13.

> **Test tool only.** What this document describes is a simulator used to
> exercise F programs on a bench. It is not a safety component, it is not
> certified, and it must never stand in for a real F-device in an
> installation. A test passed against it proves nothing about real
> hardware (reaction times, channel diagnostics, short-circuit tests).

## Intent

Integration tests of the PLC programs drive the program through I/O tags
today: a scenario writes the safety inputs and their value status, and
reads the safety outputs. The F-I/O modules themselves are never in the
loop, so passivation, reintegration, the F monitoring time and the
signals of the F-I/O data block are never exercised.

The goal, later, is a simulated device that stands where the ET 200SP
F-DI and F-DQ modules stand in the projects, as a generic equivalent
(own GSDML, modules of the same shape), in a test variant of the TIA
project. The real hardware configuration is not imitated.

This document covers the first step only: find out whether that is
feasible on top of `pnio`, and prove it with the smallest thing that
talks to a real F-CPU.

Two risks carry the whole idea, and neither can be settled on paper:

1. TIA Portal accepts a GSDML of ours that declares an F-submodule, and
   compiles the hardware and the safety program with it.
2. The F-CPU accepts our safety PDUs: F-parameter check, CRC2, monitoring
   number, timing.

## Goals

- A written study: what IEC 61784-3-3 ed. 4.0 requires of an F-device,
  what `pnio` lacks, what the bench showed.
- One simulated F-submodule shaped like a digital input module, holding
  a nominal F exchange with the bench F-CPU (S7-1518HF pair).
- One passivation and one reintegration seen in TIA Portal, for each of
  three provoked faults: corrupted PDU, late PDU, device fault.
- The F layer lives in `pnio` as an experimental module behind a
  compile-time feature that is off by default. A build without the
  feature is unchanged.

## Non-goals

- Imitating a Siemens ET 200SP (identity, module parameter records,
  PROFIsafe address assignment by the engineering tool).
- An output F-module, analog F-modules, several F-submodules.
- The expanded protocol (`F_CRC_Seed` = 1, 4-octet CRC2, channel-granular
  passivation with qualifiers). See Approaches.
- iParameters, iPar-Server, `F_WD_Time_2` and the secondary watchdog.
- F diagnosis messages to the controller (the channel error codes of
  Table 4). Faults are logged by the simulator; see What is left.
- Driving the simulator from the integration test scenarios.
- Publishing anything. See Constraints.

## Anti-goals

- Anything that lets the simulator be mistaken for a safety device: no
  wording, file name or GSDML text that omits the word "simulator".
- Text of the IEC standard in the repository. Values, clause and table
  numbers only.
- F code compiled into a default build of `pnio`, or any change of
  behaviour or of generated GSDML when the feature is off.

## Constraints

- The bench F-CPU is the S7-1518HF R/H pair. The S7-1515 is not an F-CPU.
- TIA Openness can neither install a GSD nor download to an F pair:
  GSD installation, safety program and download are done by hand by the
  bench owner. The plan must list these as numbered manual steps.
- `sudo` on the edge needs a password: `setcap` on each new binary is a
  manual step too.
- The F work lives on a dedicated branch (`feat/fsim-proof`). It is not
  merged into `main` and not pushed without the owner's decision; other
  work continues on `main` and the branch is rebased on it as needed.
- Before any push, the conditions the PROFIBUS and PROFINET
  organisation attaches to PROFIsafe (licence, patents, policy of
  clause 10) are checked and reported to the owner.
- MSRV, lint and test rules of the repository apply unchanged.

## Approaches

**Protocol version.** Two versions exist (Table 45).

- *Loop-back extension, `F_CRC_Seed` = 0.* 3-octet CRC2 with polynomial
  `0x5D6DCB`, seeded with the 16-bit CRC over the F-parameters; 24-bit
  counter as monitoring number (Table 7); whole-module passivation. The
  GSDML omits `F_CRC_Seed` and `F_Passivation`.
- *Expanded protocol, `F_CRC_Seed` = 1.* 4-octet CRC2 with polynomial
  `0xF4ACFB13`, monitoring numbers derived from the codename with 64-bit
  arithmetic (Table 9), first PDU exempt from the CRC2 check, optional
  channel-granular passivation.

Chosen: loop-back extension. It is about half the code, and it answers
both risks. The expanded protocol becomes the fallback if TIA or the CPU
refuses the first, and a follow-up otherwise.

**Where the F code lives.**

- *A separate unpublished crate.* Keeps F code out of the published
  crate, but forces `pnio` to grow public hooks designed in a hurry
  (record handler, opaque submodule, GSDML override) for a proof that
  may be rewritten.
- *A separate private repository.* Same, plus a second repository to
  keep in step.
- *Inside `pnio`, module `fsim`, behind the feature `fsim`, off by
  default.* One crate. The F layer uses the internal layers directly, so
  no new general-purpose public API is needed. The code is published
  with the crate once pushed.

Chosen: inside `pnio`, behind the feature. `pnio` itself is an
uncertified stack published with warnings; the same treatment applies
to the F layer, with a harder warning because misuse is graver: the
module forges, on purpose, the evidence an F-host relies on. The module
is marked experimental and sits outside the semantic-versioning promise
of the crate.

## Design

### What the standard requires of the device (summary)

- **Safety PDU** (7.1): F-I/O data, then one status octet (device to
  host) or control octet (host to device), then CRC2. One PDU per
  submodule, carried as that submodule's cyclic data.
- **Status octet** bits 0..6: `iPar_OK`, `Device_Fault`, `CE_CRC`,
  `WD_timeout`, `FV_activated`, `Toggle_d`, `cons_nr_R`; bit 7 is 0.
  **Control octet** bits 0..7: `iPar_EN`, `OA_Req`, `R_cons_nr`,
  `Use_TO2`, `activate_FV`, `Toggle_h`, `ChF_Ack`, loop-back check.
- **Monitoring number** (7.1.5): not transmitted. Each side counts, and
  steps on each edge of the peer's toggle bit; the value enters CRC2.
- **CRC2** (7.1.7, Figures 21 and 22): over the F-parameter CRC, the
  monitoring number, the status or control octet and the F-I/O data, in
  the octet order of Figure 22. A result of 0 is sent as 1.
- **F-parameter record** (8.1, Figure 47): `F_Prm_Flag1`, `F_Prm_Flag2`,
  `F_Source_Add`, `F_Dest_Add`, `F_WD_Time`, `F_Par_CRC` (10 octets for
  the chosen subset). Written by the controller to the F-submodule at
  start-up, at the record index the GSDML declares. `F_Par_CRC` uses
  polynomial `0x4EAB`, seed 0 (8.1.8, 8.3.3.2).
- **F-device driver** (7.2.3, Figure 27, Table 13): states 20 to 28,
  transitions T21 to T36. Fail-safe values for at least 3 good cycles
  after start-up and after any fault; fault bits held for 1 to 2 cycles.
- **GSDML** (8.3.2.2, 8.3.3.3, 8.4.2): the F-submodule carries an
  `F_ParameterRecordDataItem` whose `F_ParamDescCRC` is computed by the
  algorithm of Table 19, and an `IOData` whose `F_IO_StructureDescCRC` is
  computed over the items of Table 24.
- **Test vectors in the standard**: the CRC0 example of Table 22
  (`0xDBF9`), the structure CRC examples of Tables 25 to 32, the CRC
  tables of Annex A. They become unit tests (values only).

### What `pnio` lacks today

1. **Records.** A write to an index `pnio` does not know is answered OK
   and dropped (`Cm::write_statuses`); a read is refused. Nothing
   reaches the application.
2. **Opaque process data.** A slot is declared with typed fields only;
   input octets can be written raw only through a hidden accessor.
3. **GSDML.** The generator has no notion of an F-submodule: no
   `PROFIsafeSupported`, no `F_ParameterRecordDataItem`, no description
   CRCs, no message trailer data type.

All three are closed inside the crate, compiled only with the feature.
No new public API outside `pnio::fsim`. A general record handler or
opaque submodule for ordinary applications is a separate subject, noted
in FOLLOWUPS.

### The `fsim` module

`crates/pnio/src/fsim/`, compiled with `--features fsim`. The module
documentation and the README section open with the test-tool warning,
and state that the module is experimental and exempt from the
compatibility promise. The protocol logic is pure, with no I/O, so
everything except the bench is unit tested:

- `crc`: the 16-bit and 24-bit polynomials, checked against Annex A.
  (The 32-bit one is only needed by the expanded protocol and by
  version 2 of the structure description; neither is built here.)
- `params`: parse and check the F-parameter record: `F_Par_CRC`,
  `F_Dest_Add` equal to the address given to the simulator,
  `F_Source_Add` and `F_WD_Time` non-zero, `F_CRC_Length` = 3 octets,
  `F_Par_Version` = V2, `F_Block_ID` = 0, `F_SIL` not above the declared
  one. A failed check keeps the driver in fail-safe values with
  `Device_Fault` set and is logged.
- `driver`: the F-device state machine of Table 13 as a step function:
  input is the latest output octets from the host (or none), the elapsed
  time and the process inputs; output is the PDU to send and the process
  outputs to use. Time is passed in, not read.
- `gsdml`: the F-submodule description and both description CRCs.
- `fault`: a schedule of provoked faults applied between the driver and
  the wire: corrupt the CRC2 of one PDU, withhold the acknowledgment for
  a duration, raise `Device_Fault` for a duration.

Glue to the rest of the crate, also behind the feature:

- Configuration: a slot can be declared as a simulated F-input
  submodule. Internally it is an ordinary slot of 5 input and 4 output
  octets; the application must leave it to the F layer.
- Records: the F-parameter record written to that submodule is kept and
  handed to the F layer; a read returns the last record written.
- Cyclic data: the F layer reads the host octets with the existing
  validity information and writes the device octets.
- GSDML: the generator emits the F description for such a slot.
- Public surface: what an application needs to run the simulator
  (declare the slot, set the F-destination address, set the channel
  values, schedule faults, read the driver state and counters).

### The proof binary

An example of `pnio` that requires the feature (Linux, same pattern as
`typed_bringup`):

- Device: the usual DAP plus one F-submodule, 1 octet of inputs (8
  boolean channels), no outputs. PDU: 5 octets in, 4 octets out.
- Flags: interface, station name, `--f-dest-add <n>`, `--pattern`
  (how the 8 channels move: fixed, walking bit), and
  `--inject <fault>@<seconds>[:<duration>]`, repeatable.
- Loop at 1 ms: read host bytes, step the driver, write device bytes.
- Log: F-parameters received and the check result, each state change of
  the driver, each fault injected, a summary at exit (PDUs sent, CRC
  errors seen, watchdog expiries, time in fail-safe values).
- Banner at start and GSDML info text both say "simulator, not a safety
  device".

### Bench session (with the owner)

A test variant of the R/H bench project: the simulated device with its
F-submodule, and a minimal safety program that copies the 8 channels to
a data block and wires the reintegration acknowledgment to a standard
tag. Manual steps: GSD installation, F-destination address, safety
program, compile, download.

Success means, in this order:

1. TIA Portal V21 installs the GSDML and compiles hardware and safety
   program without error.
2. The F exchange starts: the F-I/O data block shows the module not
   passivated after acknowledgment, and the channel pattern is seen in
   the safety program.
3. Ten minutes without a spurious passivation.
4. Each of the three provoked faults passivates the module, is reported
   in the diagnostic buffer, and reintegrates after acknowledgment.
5. A wrong `--f-dest-add` keeps the module passivated.

Captures and the CPU diagnostic export are kept beside the earlier bench
runs. If step 1 or 2 fails with the loop-back extension, the finding is
written down and the expanded protocol is planned as a separate step.

### The study note

`docs/fsim-investigation.md`: the summary above expanded with clause and
table numbers, the gap list of `pnio`, the bench results, what the F-I/O
data block and TIA expose for a GSD-based F-device (value status
included), and what a full tool would still need (output module,
expanded protocol, diagnosis messages, scenario control, R/H switchover
with `F_WD_Time_2`).

## Planning notes

- **Shape of the plan.** The plan covers the loop-back extension only and
  ends at the bench session. Bench steps 1 and 2 are a gate: on failure,
  stop, write the finding, and plan the expanded protocol separately.
  The driver is not parameterised for the expanded protocol.
- **Repeated host data.** The driver is level-driven. The loop may read
  the same host octets many times between two controller updates; that
  is harmless. The monitoring number steps only on an edge of
  `Toggle_h`, and the device timer restarts only when a valid PDU with a
  new toggle value is accepted. A PDU of all zeros is ignored (Table 12).
  No per-cycle freshness indicator is needed.
- **Validity.** No connection, provider stopped or data-hold expired, as
  reported by the existing validity information, maps to "no host data".
  The controller's own provider status is not available to applications
  today and is not used; this limit goes in the study note. The device's
  provider status stays good while fail-safe values are sent. The driver
  restarts in state 20 and checks the F-parameters again (7.2.4) each
  time a new F-parameter record is written, which every connection
  set-up does; a mere gap in valid host data does not restart it.
- **F-parameter record.** It arrives in the parameter phase. The handler
  runs synchronously before the write response is sent, so the
  parameters are known before the controller ends parameterisation. The
  simulator always accepts the write; a failed check never refuses the
  record nor aborts the connection. A read of the same index returns the
  last record written.
- **GSDML model.** The schema version `pnio` emits today (V2.4) already
  carries the F elements. An installed third-party GSDML of that version
  with loop-back F-submodules (found in the TIA Portal GSD store of the
  development machine) serves as the model for element and attribute
  names, and its two description CRCs as extra offline test vectors.
  Values only: the file is not copied into the repository.
- **Fault evidence.** No F diagnosis message is sent, so diagnostic
  buffer entries come from the CPU's own F monitoring. Expected for each
  fault: passivation and one entry. Whether the F-I/O data block or the
  buffer tells the three causes apart is a finding to record, not a
  criterion.
- **R/H pair.** The existing R/H bench project and its connection mode
  are reused unchanged. No switchover is provoked during the runs. A
  passivation that coincides with a switchover is recorded as a finding
  for the full tool (`F_WD_Time_2`).
- **Times.** `F_WD_Time` on the bench: 150 ms. Default duration of the
  late-PDU fault: twice the `F_WD_Time` received. Default duration of the
  device fault: 5 s.

## What is left to the builder

- Names and signatures of the `fsim` public surface and of the internal
  glue.
- Record index of the F-parameter record and the submodule identifiers.
- Internal structure of the driver, as long as it is a pure step
  function traceable to Table 13 transition by transition.
- Whether the GSDML schema version must be raised, and to which.
- The form of the fault schedule.

## Decisions taken by the author, open to correction

- Loop-back extension first, expanded protocol as fallback.
- Branch local until the PROFIsafe conditions are checked.
- No F diagnosis messages in the proof (the `pnio` channel error type is
  a closed set today); logged in FOLLOWUPS as a need of the full tool.
- F-destination address given on the command line.
- Input-only module for the proof.
