//! F slot description of the simulated F-device (SIMULATOR - NOT A SAFETY DEVICE):
//! the description CRC (CRC0), the structure CRC and the GSDML submodule element.

use super::crc::crc16;
use super::params::{encode, Sil, F_RECORD_INDEX};

/// ModuleIdentNumber of the simulated F input module.
pub const F_INPUT_MODULE_IDENT: u32 = 0x0000_0F08;
/// Default `F_WD_Time` in milliseconds.
pub const F_WD_TIME_DEFAULT_MS: u16 = 150;
/// Input length of the F slot: one data octet plus the message trailer.
pub const F_INPUT_LEN: u16 = 5;
/// Output length of the F slot: the message trailer only.
pub const F_OUTPUT_LEN: u16 = 4;

/// Allowed values of one F-parameter in the description.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Allowed {
    /// Inclusive range; one allowed value is `(v, v)`.
    Range(u16, u16),
    /// Name and value pairs, by increasing value.
    Enum(&'static [(&'static str, u16)]),
}

/// One visible F-parameter as serialised for CRC0.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Param {
    pub(crate) name: &'static str,
    /// 0 = bit or bit area, 2 = Unsigned16.
    pub(crate) ty: u8,
    pub(crate) bit_offset: u8,
    pub(crate) default: u16,
    pub(crate) allowed: Allowed,
}

/// Serialises the visible parameters for CRC0 and returns the CRC.
pub(crate) fn crc0(params: &[Param]) -> u16 {
    let mut s: Vec<u8> = Vec::new();
    for p in params {
        s.extend_from_slice(p.name.as_bytes());
        s.push(p.ty);
        s.push(p.bit_offset);
        s.extend_from_slice(&p.default.to_le_bytes());
        match p.allowed {
            Allowed::Range(min, max) => {
                s.extend_from_slice(&min.to_le_bytes());
                s.extend_from_slice(&max.to_le_bytes());
            }
            Allowed::Enum(items) => {
                for (name, value) in items {
                    s.extend_from_slice(name.as_bytes());
                    s.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
    crc16(0, &s)
}

/// The `F_Par_CRC` of the default record (SIL3, addresses 1, default watchdog).
pub fn default_par_crc() -> u16 {
    let r = encode(Sil::Sil3, 1, 1, F_WD_TIME_DEFAULT_MS);
    u16::from_be_bytes([r[8], r[9]])
}

/// Our visible F-parameters, in record order, with the given `F_Par_CRC` default.
fn our_params(wd_default: u16, wd_min: u16, par_crc: u16) -> [Param; 7] {
    let range = |name, ty, bit_offset, default, min, max| Param {
        name,
        ty,
        bit_offset,
        default,
        allowed: Allowed::Range(min, max),
    };
    [
        Param {
            name: "F_SIL",
            ty: 0,
            bit_offset: 2,
            default: 2,
            allowed: Allowed::Enum(&[("SIL1", 0), ("SIL2", 1), ("SIL3", 2)]),
        },
        range("F_CRC_Length", 0, 4, 0, 0, 0),
        range("F_Par_Version", 0, 6, 1, 1, 1),
        range("F_Source_Add", 2, 0, 1, 1, 65534),
        range("F_Dest_Add", 2, 0, 1, 1, 65534),
        range("F_WD_Time", 2, 0, wd_default, wd_min, 65535),
        range("F_Par_CRC", 2, 0, par_crc, 0, 65535),
    ]
}

/// `F_ParamDescCRC` of our description.
pub fn param_desc_crc() -> u16 {
    crc0(&our_params(F_WD_TIME_DEFAULT_MS, 1, default_par_crc()))
}

/// Structure CRC, version 1: the twelve items (input then output) serialised
/// big-endian, CRC seed 0.
pub fn structure_crc_v1(items: &[u16; 12]) -> u16 {
    let mut s = [0u8; 24];
    for (i, v) in items.iter().enumerate() {
        s[2 * i..2 * i + 2].copy_from_slice(&v.to_be_bytes());
    }
    crc16(0, &s)
}

/// Structure CRC of the F input slot.
pub fn f_input_structure_crc() -> u16 {
    structure_crc_v1(&[F_INPUT_LEN, 0, 8, 1, 0, 0, F_OUTPUT_LEN, 0, 0, 0, 0, 0])
}

/// The `VirtualSubmoduleItem` of the F slot `n`, at the indentation of the ordinary
/// one; pushes its texts (not the module name, which the caller owns).
pub(crate) fn f_input_submodule_xml(n: u16, texts: &mut Vec<(String, String)>) -> String {
    let structure = f_input_structure_crc();
    let desc = param_desc_crc();
    let par = default_par_crc();
    let wd = F_WD_TIME_DEFAULT_MS;
    let idx = F_RECORD_INDEX;
    let mut bits = String::new();
    for b in 0..8 {
        bits.push_str(&format!(
            "                    <BitDataItem BitOffset=\"{b}\" TextId=\"M{n}_In0_b{b}\"/>\n"
        ));
        texts.push((format!("M{n}_In0_b{b}"), format!("Simulated channel {b}")));
    }
    texts.push((
        format!("M{n}_Info"),
        format!("SIMULATOR - NOT A SAFETY DEVICE. Slot {n}: 8 simulated F input channels"),
    ));
    texts.push((
        format!("M{n}_In0"),
        "Simulated F input channels 0..7".into(),
    ));
    texts.push((
        format!("M{n}_FTrailer"),
        "Simulated F message trailer".into(),
    ));
    format!(
        r#"            <VirtualSubmoduleItem ID="M{n}_SM" SubmoduleIdentNumber="0x00000001" PROFIsafeSupported="true" MayIssueProcessAlarm="false">
              <IOData F_IO_StructureDescVersion="1" F_IO_StructureDescCRC="{structure}">
                <Input Consistency="All items consistency">
                  <DataItem DataType="Unsigned8" UseAsBits="true" TextId="M{n}_In0">
{bits}                  </DataItem>
                  <DataItem DataType="F_MessageTrailer4Byte" TextId="M{n}_FTrailer"/>
                </Input>
                <Output Consistency="All items consistency">
                  <DataItem DataType="F_MessageTrailer4Byte" TextId="M{n}_FTrailer"/>
                </Output>
              </IOData>
              <RecordDataList>
                <F_ParameterRecordDataItem Index="{idx}" F_ParamDescCRC="{desc}">
                  <F_Check_iPar DefaultValue="NoCheck" AllowedValues="NoCheck" Visible="false" Changeable="false"/>
                  <F_SIL DefaultValue="SIL3" AllowedValues="SIL1 SIL2 SIL3" Changeable="true"/>
                  <F_CRC_Length DefaultValue="3-Byte-CRC" Visible="true"/>
                  <F_Block_ID DefaultValue="0" Visible="false" Changeable="false"/>
                  <F_Par_Version/>
                  <F_Source_Add DefaultValue="1" AllowedValues="1..65534"/>
                  <F_Dest_Add DefaultValue="1" AllowedValues="1..65534"/>
                  <F_WD_Time DefaultValue="{wd}" AllowedValues="1..65535"/>
                  <F_Par_CRC DefaultValue="{par}"/>
                </F_ParameterRecordDataItem>
              </RecordDataList>
              <ModuleInfo>
                <Name TextId="M{n}_Name"/>
                <InfoText TextId="M{n}_Info"/>
              </ModuleInfo>
            </VirtualSubmoduleItem>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(name: &'static str, ty: u8, off: u8, default: u16, min: u16, max: u16) -> Param {
        Param {
            name,
            ty,
            bit_offset: off,
            default,
            allowed: Allowed::Range(min, max),
        }
    }

    #[test]
    fn crc0_of_the_table_22_example_is_dbf9() {
        let p = [
            Param {
                name: "F_SIL",
                ty: 0,
                bit_offset: 2,
                default: 2,
                allowed: Allowed::Enum(&[("SIL1", 0), ("SIL2", 1), ("SIL3", 2)]),
            },
            r("F_CRC_Length", 0, 4, 2, 2, 2),
            r("F_CRC_Seed", 0, 6, 1, 1, 1),
            r("F_Passivation", 0, 0, 0, 0, 0),
            r("F_Block_ID", 0, 3, 0, 0, 0),
            r("F_Par_Version", 0, 6, 1, 1, 1),
            r("F_Source_Add", 2, 0, 1, 1, 65534),
            r("F_Dest_Add", 2, 0, 1, 1, 65534),
            r("F_WD_Time", 2, 0, 500, 10, 2000),
            r("F_Par_CRC", 2, 0, 21211, 0, 65535),
        ];
        assert_eq!(crc0(&p), 0xDBF9);
    }

    #[test]
    fn crc0_of_an_independent_description_is_36516() {
        assert_eq!(crc0(&our_params(200, 200, 50167)), 36516);
    }

    #[test]
    fn our_description_crcs() {
        assert_eq!(default_par_crc(), 48021);
        assert_eq!(param_desc_crc(), 49717);
        assert_eq!(f_input_structure_crc(), 23402);
    }

    #[test]
    fn structure_crc_v1_of_two_independent_descriptions() {
        assert_eq!(
            structure_crc_v1(&[12, 0, 48, 6, 1, 0, 10, 0, 32, 4, 1, 0]),
            41297
        );
        assert_eq!(
            structure_crc_v1(&[14, 0, 48, 6, 2, 0, 10, 0, 32, 4, 1, 0]),
            1211
        );
    }
}
