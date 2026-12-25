//! 256-bit amounts: parsing from hex and exact decimal formatting. No floats.

pub use ruint::aliases::U256;

/// Decodes `0x`-prefixed hex with an even number of digits.
pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let (pairs, []) = text.strip_prefix("0x")?.as_bytes().as_chunks::<2>() else {
        return None;
    };
    pairs
        .iter()
        .map(|&[high, low]| {
            let digit = |byte| char::from(byte).to_digit(16);
            u8::try_from(digit(high)? * 16 + digit(low)?).ok()
        })
        .collect()
}

/// Parses a JSON-RPC quantity such as `0x1a`. An empty `0x` is not a number.
pub fn parse_quantity(text: &str) -> Option<U256> {
    let digits = text.strip_prefix("0x")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    U256::from_str_radix(digits, 16).ok()
}

/// Reads the first 32-byte word of ABI data.
pub fn first_word(data: &[u8]) -> Option<U256> {
    data.get(..32).map(U256::from_be_slice)
}

/// Formats a raw amount with `decimals` places, exactly and without trailing zeros.
pub fn format_units(raw: U256, decimals: u8) -> String {
    let decimals = usize::from(decimals);
    let digits = format!("{:0>width$}", raw.to_string(), width = decimals + 1);
    let (whole, fraction) = digits.split_at(digits.len() - decimals);
    match fraction.trim_end_matches('0') {
        "" => whole.to_owned(),
        fraction => format!("{whole}.{fraction}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quantities_up_to_256_bits() {
        assert_eq!(parse_quantity("0x0"), Some(U256::ZERO));
        assert_eq!(parse_quantity("0x1A"), Some(U256::from(26)));
        let max = format!("0x{}", "f".repeat(64));
        assert_eq!(parse_quantity(&max), Some(U256::MAX));
    }

    #[test]
    fn rejects_what_is_not_a_quantity() {
        let too_big = format!("0x1{}", "0".repeat(64));
        for bad in ["", "0x", "12", "0xzz", "0x1_0", "-0x1", "0x-1", &too_big] {
            assert_eq!(parse_quantity(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn formats_exactly() {
        let ether = U256::from(10).pow(U256::from(18));
        assert_eq!(format_units(U256::ZERO, 18), "0");
        assert_eq!(format_units(U256::from(1), 18), "0.000000000000000001");
        assert_eq!(format_units(ether, 18), "1");
        assert_eq!(format_units(ether * U256::from(1500), 18), "1500");
        assert_eq!(format_units(U256::from(1_500_000), 6), "1.5");
        assert_eq!(format_units(U256::from(42), 0), "42");
    }

    #[test]
    fn formats_amounts_beyond_u128() {
        assert_eq!(
            format_units(U256::MAX, 18),
            "115792089237316195423570985008687907853269984665640564039457.584007913129639935"
        );
        assert!(format_units(U256::MAX, u8::MAX).starts_with("0.0"));
    }

    #[test]
    fn decodes_hex() {
        assert_eq!(decode_hex("0x"), Some(vec![]));
        assert_eq!(decode_hex("0x00ff"), Some(vec![0, 255]));
        for bad in ["00", "0x0", "0xgg", "0xé"] {
            assert_eq!(decode_hex(bad), None, "{bad:?}");
        }
    }
}
