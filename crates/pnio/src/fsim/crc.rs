//! CRC-16 and CRC-24 of the simulated F-device (SIMULATOR - NOT A SAFETY DEVICE).

/// CRC-16, polynomial `0x4EAB`, MSB first; `seed` is the running value.
pub fn crc16(seed: u16, data: &[u8]) -> u16 {
    let mut crc = seed;
    for &byte in data {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x4EAB
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-24, polynomial `0x5D6DCB`, MSB first, result masked to 24 bits;
/// `seed` is the running value.
pub fn crc24(seed: u32, data: &[u8]) -> u32 {
    let mut crc = seed & 0xFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte) << 16;
        for _ in 0..8 {
            crc = if crc & 0x80_0000 != 0 {
                (crc << 1) ^ 0x5D_6DCB
            } else {
                crc << 1
            };
            crc &= 0xFF_FFFF;
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
