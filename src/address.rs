//! A 20-byte account or contract address.

use std::fmt;

use crate::amount::decode_hex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Address(pub [u8; 20]);

impl Address {
    pub fn parse(text: &str) -> Option<Self> {
        decode_hex(text)?.try_into().ok().map(Self)
    }

    /// The address in an indexed event argument: the low 20 bytes of a 32-byte topic.
    pub fn from_topic(topic: &str) -> Option<Self> {
        let word: [u8; 32] = decode_hex(topic)?.try_into().ok()?;
        word[12..].try_into().ok().map(Self)
    }

    /// The address left-padded to 32 bytes, as used in topics and call data.
    pub fn to_topic(self) -> String {
        format!("0x{:0>64}", self.hex())
    }

    /// `0x1234…abcd`, for wallets without a label.
    pub fn short(self) -> String {
        let hex = self.hex();
        format!("0x{}…{}", &hex[..4], &hex[36..])
    }

    fn hex(self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", self.hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_a_topic() {
        let address = Address::parse("0xCA11bde05977b3631167028862bE2a173976CA11").unwrap();
        assert_eq!(
            address.to_string(),
            "0xca11bde05977b3631167028862be2a173976ca11"
        );
        assert_eq!(address.short(), "0xca11…ca11");
        let topic = address.to_topic();
        assert_eq!(topic.len(), 66);
        assert_eq!(Address::from_topic(&topic), Some(address));
    }

    #[test]
    fn rejects_wrong_lengths() {
        for bad in ["", "0x", "0x11", "ca11bde05977b3631167028862be2a173976ca11"] {
            assert_eq!(Address::parse(bad), None, "{bad:?}");
        }
        assert_eq!(Address::from_topic("0x11"), None);
    }
}
