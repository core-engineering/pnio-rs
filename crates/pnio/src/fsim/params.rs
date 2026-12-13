//! F-parameter record of the simulated F-device (SIMULATOR - NOT A SAFETY DEVICE).
//!
//! Chosen subset of the record: protocol seed 0, 3-octet CRC2, no
//! passivation, block id 0, parameter version 1.

use super::crc::crc16;

/// Record index of the F-parameters.
pub const F_RECORD_INDEX: u16 = 1;
/// Length of the F-parameter record in octets.
pub const F_RECORD_LEN: usize = 10;

/// Safety integrity level carried by `F_SIL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sil {
    /// SIL 1.
    Sil1,
    /// SIL 2.
    Sil2,
    /// SIL 3.
    Sil3,
}

/// Accepted F-parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FParams {
    /// Safety integrity level.
    pub sil: Sil,
    /// `F_Source_Add`.
    pub source_add: u16,
    /// `F_Dest_Add`.
    pub dest_add: u16,
    /// `F_WD_Time` in milliseconds.
    pub wd_time_ms: u16,
    /// `F_Par_CRC`.
    pub par_crc: u16,
}

/// First failed check of an F-parameter record, in checking order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamError {
    /// Wrong record length (the length received).
    Length(usize),
    /// `F_Par_CRC` does not match the record.
    ParCrc {
        /// Value received.
        got: u16,
        /// Value computed over the record.
        computed: u16,
    },
    /// `F_Par_Version` is not 1.
    ParVersion(u8),
    /// `F_Block_ID` is not 0.
    BlockId(u8),
    /// `F_CRC_Length` is not 3 octets (code 0).
    CrcLength(u8),
    /// `F_CRC_Seed` is not 0.
    CrcSeed,
    /// `F_Passivation` is not 0.
    Passivation,
    /// `F_Check_iPar` is set.
    CheckIPar,
    /// `F_SIL` code is not 0, 1 or 2.
    Sil,
    /// `F_Source_Add` is 0 or `0xFFFF`.
    SourceAdd(u16),
    /// `F_Dest_Add` differs from the device address.
    DestAdd {
        /// Value received.
        got: u16,
        /// Address of this device.
        want: u16,
    },
    /// `F_WD_Time` is 0.
    WdTime,
}

impl ParamError {
    /// True when `F_Par_CRC` (`record[8..10]`) matched the record, so the
    /// caller may use it as the CRC2 seed.
    pub fn has_valid_crc(&self) -> bool {
        !matches!(self, ParamError::Length(_) | ParamError::ParCrc { .. })
    }
}

fn be16(record: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([record[at], record[at + 1]])
}

/// Checks a record against the chosen subset; `dest_add` is the expected
/// `F_Dest_Add` of this device.
pub fn check(record: &[u8], dest_add: u16) -> Result<FParams, ParamError> {
    if record.len() != F_RECORD_LEN {
        return Err(ParamError::Length(record.len()));
    }
    let computed = crc16(0, &record[..8]);
    let got = be16(record, 8);
    if got != computed {
        return Err(ParamError::ParCrc { got, computed });
    }
    let (flag1, flag2) = (record[0], record[1]);
    let version = flag2 >> 6;
    if version != 1 {
        return Err(ParamError::ParVersion(version));
    }
    let block_id = (flag2 >> 3) & 0x07;
    if block_id != 0 {
        return Err(ParamError::BlockId(block_id));
    }
    let crc_length = (flag1 >> 4) & 0x03;
    if crc_length != 0 {
        return Err(ParamError::CrcLength(crc_length));
    }
    if flag1 & 0x40 != 0 {
        return Err(ParamError::CrcSeed);
    }
    if flag2 & 0x01 != 0 {
        return Err(ParamError::Passivation);
    }
    if flag1 & 0x02 != 0 {
        return Err(ParamError::CheckIPar);
    }
    let sil = match (flag1 >> 2) & 0x03 {
        0 => Sil::Sil1,
        1 => Sil::Sil2,
        2 => Sil::Sil3,
        _ => return Err(ParamError::Sil),
    };
    let source_add = be16(record, 2);
    if source_add == 0 || source_add == 0xFFFF {
        return Err(ParamError::SourceAdd(source_add));
    }
    let got_dest = be16(record, 4);
    if got_dest != dest_add {
        return Err(ParamError::DestAdd {
            got: got_dest,
            want: dest_add,
        });
    }
    let wd_time_ms = be16(record, 6);
    if wd_time_ms == 0 {
        return Err(ParamError::WdTime);
    }
    Ok(FParams {
        sil,
        source_add,
        dest_add: got_dest,
        wd_time_ms,
        par_crc: got,
    })
}

/// Builds a record of the chosen subset with its `F_Par_CRC`.
pub fn encode(sil: Sil, source_add: u16, dest_add: u16, wd_time_ms: u16) -> [u8; F_RECORD_LEN] {
    let sil_bits = match sil {
        Sil::Sil1 => 0u8,
        Sil::Sil2 => 1,
        Sil::Sil3 => 2,
    };
    let mut r = [0u8; F_RECORD_LEN];
    r[0] = sil_bits << 2;
    r[1] = 1 << 6;
    r[2..4].copy_from_slice(&source_add.to_be_bytes());
    r[4..6].copy_from_slice(&dest_add.to_be_bytes());
    r[6..8].copy_from_slice(&wd_time_ms.to_be_bytes());
    let crc = crc16(0, &r[..8]);
    r[8..].copy_from_slice(&crc.to_be_bytes());
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const REF: [u8; 10] = [0x08, 0x40, 0x00, 0x01, 0x00, 0x01, 0x00, 0xC8, 0xC3, 0xF7]; // F_Par_CRC 50167

    /// Copy of `REF` with the CRC recomputed after `mutate`.
    fn mutated(mutate: impl FnOnce(&mut [u8; 10])) -> [u8; 10] {
        let mut r = REF;
        mutate(&mut r);
        let crc = crc16(0, &r[..8]);
        r[8..].copy_from_slice(&crc.to_be_bytes());
        r
    }

    #[test]
    fn reference_record_is_accepted() {
        let p = check(&REF, 1).unwrap();
        assert_eq!(
            p,
            FParams {
                sil: Sil::Sil3,
                source_add: 1,
                dest_add: 1,
                wd_time_ms: 200,
                par_crc: 50167
            }
        );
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
    fn every_check_reports_its_own_error() {
        let e = |r: [u8; 10]| check(&r, 1).unwrap_err();
        assert_eq!(e(mutated(|r| r[1] = 0x80)), ParamError::ParVersion(2));
        assert_eq!(e(mutated(|r| r[1] = 0x48)), ParamError::BlockId(1));
        assert_eq!(e(mutated(|r| r[0] = 0x28)), ParamError::CrcLength(2));
        assert_eq!(e(mutated(|r| r[0] = 0x48)), ParamError::CrcSeed);
        assert_eq!(e(mutated(|r| r[1] = 0x41)), ParamError::Passivation);
        assert_eq!(e(mutated(|r| r[0] = 0x0A)), ParamError::CheckIPar);
        assert_eq!(e(mutated(|r| r[0] = 0x0C)), ParamError::Sil);
        assert_eq!(
            e(mutated(|r| r[2..4].copy_from_slice(&0u16.to_be_bytes()))),
            ParamError::SourceAdd(0)
        );
        assert_eq!(
            e(mutated(
                |r| r[2..4].copy_from_slice(&0xFFFFu16.to_be_bytes())
            )),
            ParamError::SourceAdd(0xFFFF)
        );
        assert_eq!(check(&REF, 7), Err(ParamError::DestAdd { got: 1, want: 7 }));
        assert_eq!(
            e(mutated(|r| r[6..8].copy_from_slice(&0u16.to_be_bytes()))),
            ParamError::WdTime
        );
        let mut bad = REF;
        bad[9] = 0xF6;
        assert_eq!(
            check(&bad, 1),
            Err(ParamError::ParCrc {
                got: 0xC3F6,
                computed: 0xC3F7
            })
        );
    }

    #[test]
    fn only_length_and_crc_errors_lack_a_valid_crc() {
        assert!(!ParamError::Length(0).has_valid_crc());
        assert!(!ParamError::ParCrc {
            got: 0,
            computed: 1
        }
        .has_valid_crc());
        assert!(ParamError::DestAdd { got: 1, want: 2 }.has_valid_crc());
    }
}
