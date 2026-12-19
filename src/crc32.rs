//! IEEE 802.3 CRC-32 implementation for Sony DualSense Bluetooth HID reports.
//!
//! - Bluetooth Input Reports (`0x31`, 78 bytes) use prefix seed byte `0xA1`.
//! - Bluetooth Output Reports (`0x31`, 78 bytes) use prefix seed byte `0xA2`.
//! - Bluetooth Feature Reports (`0x05`, `0x09`) use prefix seed byte `0xA3`.

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes the IEEE 802.3 CRC-32 checksum over a single prefix seed byte followed by `data`.
#[inline]
pub fn compute_seeded_crc32(seed_byte: u8, data: &[u8]) -> u32 {
    let mut crc = !0u32;
    let idx = ((crc ^ (seed_byte as u32)) & 0xFF) as usize;
    crc = (crc >> 8) ^ CRC32_TABLE[idx];

    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }

    !crc
}

/// Validates a 78-byte DualSense Bluetooth Input Report (`0x31`).
/// Prevents wireless interference from causing phantom button presses or stick snaps.
#[inline]
pub fn validate_bt_input_crc32(report: &[u8; 78]) -> bool {
    let expected = compute_seeded_crc32(0xA1, &report[..74]);
    let actual = u32::from_le_bytes([report[74], report[75], report[76], report[77]]);
    expected == actual
}

/// Computes and writes the trailing 4-byte little-endian CRC-32 for a 78-byte
/// DualSense Bluetooth Output Report (`0x31`).
#[inline]
pub fn sign_bt_output_crc32(report: &mut [u8; 78]) {
    let crc = compute_seeded_crc32(0xA2, &report[..74]);
    let bytes = crc.to_le_bytes();
    report[74] = bytes[0];
    report[75] = bytes[1];
    report[76] = bytes[2];
    report[77] = bytes[3];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bt_output_sign_and_verify() {
        let mut out_report = [0u8; 78];
        out_report[0] = 0x31;
        out_report[1] = 0x02;
        out_report[2] = 0x03;
        sign_bt_output_crc32(&mut out_report);

        let expected = compute_seeded_crc32(0xA2, &out_report[..74]);
        let stored = u32::from_le_bytes([
            out_report[74],
            out_report[75],
            out_report[76],
            out_report[77],
        ]);
        assert_eq!(expected, stored);
        assert_ne!(stored, 0);
    }

    #[test]
    fn test_bt_input_corruption_detected() {
        let mut in_report = [0u8; 78];
        in_report[0] = 0x31;
        in_report[1] = 0x02;
        in_report[2] = 0x80; // LX center
        in_report[3] = 0x80; // LY center
        let crc = compute_seeded_crc32(0xA1, &in_report[..74]).to_le_bytes();
        in_report[74..78].copy_from_slice(&crc);

        assert!(validate_bt_input_crc32(&in_report));

        // Flip a button bit (simulated wireless bit-flip)
        in_report[9] ^= 0x20;
        assert!(!validate_bt_input_crc32(&in_report));
    }
}
