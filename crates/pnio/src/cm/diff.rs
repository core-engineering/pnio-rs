//! ModuleDiffBlock: the slots and subslots whose real configuration differs from the
//! controller's expectation, reported in the Connect response.

use super::block::{ty, BlockHeader};

/// State of a module in a [`ModuleDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModuleState {
    /// No module is plugged in the slot (wire value 0).
    NoModule,
    /// The module is the expected one (wire value 2).
    Proper,
    /// A different module is plugged in the slot (wire value 3).
    Substitute,
}

impl ModuleState {
    /// The wire value of this state.
    pub fn to_wire(self) -> u16 {
        match self {
            ModuleState::NoModule => 0,
            ModuleState::Proper => 2,
            ModuleState::Substitute => 3,
        }
    }
}

/// State of a submodule in a [`SubmoduleDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubmoduleState {
    /// A different submodule is plugged in the subslot (wire value 0x9000). Also
    /// reported for a submodule whose identities match but whose input or output data
    /// length differs, and for every existing submodule under a
    /// [`ModuleState::Substitute`] module.
    Wrong,
    /// No submodule is plugged in the subslot (wire value 0x9800).
    NoSubmodule,
}

impl SubmoduleState {
    /// The wire value of this state.
    pub fn to_wire(self) -> u16 {
        match self {
            SubmoduleState::Wrong => 0x9000,
            SubmoduleState::NoSubmodule => 0x9800,
        }
    }
}

/// One differing submodule of a [`ModuleDiff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleDiff {
    /// Subslot number.
    pub subslot: u16,
    /// Why the submodule differs.
    pub state: SubmoduleState,
    /// Ident number of the submodule actually present (0 when none).
    pub real_submodule_ident: u32,
}

/// One differing module (slot) and its differing submodules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleDiff {
    /// API number.
    pub api: u32,
    /// Slot number.
    pub slot: u16,
    /// State of the module.
    pub state: ModuleState,
    /// Ident number of the module actually present (0 when none).
    pub real_module_ident: u32,
    /// The differing submodules of this module.
    pub submodules: Vec<SubmoduleDiff>,
}

/// Appends one ModuleDiffBlock; appends nothing when `diff` is empty.
///
/// Modules are grouped per API, in order of first appearance of each API.
pub fn write_module_diff_block(out: &mut Vec<u8>, diff: &[ModuleDiff]) {
    if diff.is_empty() {
        return;
    }
    let mut apis: Vec<u32> = Vec::new();
    for d in diff {
        if !apis.contains(&d.api) {
            apis.push(d.api);
        }
    }
    let mut body = Vec::new();
    body.extend_from_slice(&(apis.len() as u16).to_be_bytes());
    for api in apis {
        let modules: Vec<&ModuleDiff> = diff.iter().filter(|d| d.api == api).collect();
        body.extend_from_slice(&api.to_be_bytes());
        body.extend_from_slice(&(modules.len() as u16).to_be_bytes());
        for m in modules {
            body.extend_from_slice(&m.slot.to_be_bytes());
            body.extend_from_slice(&m.real_module_ident.to_be_bytes());
            body.extend_from_slice(&m.state.to_wire().to_be_bytes());
            body.extend_from_slice(&(m.submodules.len() as u16).to_be_bytes());
            for s in &m.submodules {
                body.extend_from_slice(&s.subslot.to_be_bytes());
                body.extend_from_slice(&s.real_submodule_ident.to_be_bytes());
                body.extend_from_slice(&s.state.to_wire().to_be_bytes());
            }
        }
    }
    BlockHeader::write(out, ty::MODULE_DIFF_BLOCK, body.len() as u16);
    out.extend_from_slice(&body);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrong_sub() -> ModuleDiff {
        ModuleDiff {
            api: 0,
            slot: 4,
            state: ModuleState::Proper,
            real_module_ident: 0x40,
            submodules: vec![SubmoduleDiff {
                subslot: 1,
                state: SubmoduleState::Wrong,
                real_submodule_ident: 0x140,
            }],
        }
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
        assert_eq!(
            out,
            [
                0x81, 0x04, 0x00, 0x1C, 0x01, 0x00, // header: length 4 + 6 + 10 + 8 = 28
                0x00, 0x01, // NumberOfAPIs
                0x00, 0x00, 0x00, 0x00, 0x00, 0x01, // API 0, NumberOfModules 1
                0x00, 0x04, 0x00, 0x00, 0x00, 0x40, 0x00, 0x02, 0x00,
                0x01, // slot 4, ident, proper, 1 submodule
                0x00, 0x01, 0x00, 0x00, 0x01, 0x40, 0x90, 0x00, // subslot 1, ident, wrong
            ]
        );
    }

    #[test]
    fn no_module_has_no_submodules_and_length_20() {
        let mut out = Vec::new();
        write_module_diff_block(
            &mut out,
            &[ModuleDiff {
                api: 0,
                slot: 4,
                state: ModuleState::NoModule,
                real_module_ident: 0,
                submodules: vec![],
            }],
        );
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
        let mut a = wrong_sub();
        a.api = 0x100;
        let b = wrong_sub();
        let mut c = wrong_sub();
        c.api = 0x100;
        c.slot = 5;
        let mut out = Vec::new();
        write_module_diff_block(&mut out, &[a, b, c]);
        // 4 + 2 * 6 + 3 * (10 + 8) = 70
        assert_eq!(&out[2..4], [0x00, 70]);
        assert_eq!(&out[6..8], [0x00, 0x02]); // two APIs
        assert_eq!(&out[8..14], [0, 0, 0x01, 0x00, 0x00, 0x02]); // API 0x100 first, two modules
    }
}
