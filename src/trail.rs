//! What is still to be found out about money that left a wallet, and how a transaction is read for
//! where it went.

use std::ops::Range;
use std::time::Instant;

use serde_json::{Value, json};

use crate::address::Address;
use crate::rpc::{Client, Result};
use crate::watch::{Direction, Kind, Movement};

/// A wallet on the trail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub address: Address,
    /// The label of the watched wallet that the trail starts at.
    pub label: String,
    /// How far from there it is; 0 for the watched wallet itself.
    pub step: u32,
}

impl Place {
    pub fn name(&self) -> String {
        match self.step {
            0 => self.label.clone(),
            step => format!("followed from {}, step {step}", self.label),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"address": self.address.to_string(), "label": self.label, "step": self.step})
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            address: Address::parse(value.get("address")?.as_str()?)?,
            label: value.get("label")?.as_str()?.to_owned(),
            step: value.get("step")?.as_u64()?.try_into().ok()?,
        })
    }
}

/// Something that left a wallet, and it is not known yet where it went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lead {
    pub from: Place,
    pub what: What,
    /// The last block it can be in.
    pub to: u64,
    pub since: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// The wallet signed transactions with these nonces after this block.
    Signed {
        nonces: Range<u64>,
        after: u64,
    },
    Transaction(String),
    /// A balance of this token went down after this block, and no transfer explains it.
    Token {
        token: Address,
        after: u64,
    },
    /// The coin went down, but the wallet signed nothing.
    Unsigned,
}

impl What {
    /// What a movement after the block `after` leaves to find out. Never anything about an unknown
    /// token: whoever wrote its contract can make it say that it left any wallet.
    pub fn of(movement: &Movement, after: u64, tokens: &[Address]) -> Option<Self> {
        match &movement.kind {
            Kind::Native { before, after } if after.nonce > before.nonce => Some(Self::Signed {
                nonces: before.nonce..after.nonce,
                after: before.block,
            }),
            Kind::Native { before, after } => {
                (after.balance < before.balance).then_some(Self::Unsigned)
            }
            Kind::Token {
                direction: Direction::Out,
                transfer,
                ..
            } => Some(Self::Transaction(transfer.tx.clone())),
            Kind::TokenBalance {
                token,
                direction: Direction::Out,
                ..
            } => Some(Self::Token {
                token: tokens[*token],
                after,
            }),
            Kind::Token { .. } | Kind::TokenBalance { .. } | Kind::Unknown { .. } => None,
        }
    }
}

impl Lead {
    pub fn to_json(&self) -> Value {
        let mut value = match &self.what {
            What::Signed { nonces, after } => {
                json!({"nonces": [nonces.start, nonces.end], "after": after})
            }
            What::Transaction(hash) => json!({"transaction": hash}),
            What::Token { token, after } => json!({"token": token.to_string(), "after": after}),
            What::Unsigned => json!({}),
        };
        value["from"] = self.from.to_json();
        value["to"] = json!(self.to);
        value
    }

    /// The time it may still take starts again.
    pub fn from_json(value: &Value, since: Instant) -> Option<Self> {
        let after = value.get("after").and_then(Value::as_u64);
        let what = if let Some(nonces) = value.get("nonces") {
            What::Signed {
                nonces: nonces.get(0)?.as_u64()?..nonces.get(1)?.as_u64()?,
                after: after?,
            }
        } else if let Some(hash) = value.get("transaction") {
            What::Transaction(hash.as_str()?.to_owned())
        } else if let Some(token) = value.get("token") {
            What::Token {
                token: Address::parse(token.as_str()?)?,
                after: after?,
            }
        } else {
            What::Unsigned
        };
        Some(Self {
            from: Place::from_json(value.get("from")?)?,
            what,
            to: value.get("to")?.as_u64()?,
            since,
        })
    }
}

/// Finds the transaction with the first of the nonces, and those that follow it in the same block.
/// The block comes with them. `low` is a block before it, `high` one that has it or comes later.
///
/// A block that is no longer kept is taken for an older one. If that is wrong, nothing is found.
pub fn find_signed(
    client: Client,
    wallet: Address,
    nonces: &Range<u64>,
    (mut low, mut high): (u64, u64),
) -> Result<Option<(u64, Vec<String>)>> {
    while high.saturating_sub(low) > 1 {
        let middle = low + (high - low) / 2;
        match client.native(wallet, middle) {
            Ok((_, nonce)) if nonce > nonces.start => high = middle,
            Ok(_) => low = middle,
            Err(error) if error.is_missing_history() => low = middle,
            Err(error) => return Err(error),
        }
    }
    let mut own = client.signed_by(wallet, high)?;
    own.sort();
    own.retain(|(nonce, _)| nonces.contains(nonce));
    let in_line = nonces.clone().zip(own);
    let found: Vec<String> = in_line
        .take_while(|(expected, (nonce, _))| expected == nonce)
        .map(|(_, (_, hash))| hash)
        .collect();
    Ok((!found.is_empty()).then_some((high, found)))
}

/// Whether an address with this code belongs to somebody with a key: it has none, or only the
/// pointer of an EIP-7702 delegation.
pub fn is_wallet(address: Address, code: &[u8]) -> bool {
    // the contracts that are part of a chain have the first few addresses, and may show no code
    let is_built_in = address.0[..16] == [0; 16];
    let is_delegated = code.len() == 23 && code.starts_with(&[0xef, 0x01, 0x00]);
    !is_built_in && (code.is_empty() || is_delegated)
}

/// The addresses that call data may name: words with twelve zero bytes in front. Words of a call
/// inside the call are shifted by the four bytes of its selector.
pub fn named_addresses(input: &[u8]) -> Vec<Address> {
    let mut found = Vec::new();
    let words = |start: usize| input.get(start..).unwrap_or_default().as_chunks::<32>().0;
    for word in words(4).iter().chain(words(8)) {
        let (padding, address) = word.split_at(12);
        // no amount of a token is that large, and no address is that small by chance
        let is_number = address[..4] == [0; 4];
        if padding.iter().all(|byte| *byte == 0)
            && !is_number
            && let Ok(address) = address.try_into().map(Address)
            && !found.contains(&address)
        {
            found.push(address);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Address = Address([0x11; 20]);

    fn word(address: Address) -> Vec<u8> {
        [&[0; 12][..], &address.0].concat()
    }

    #[test]
    fn addresses_are_told_from_other_words() {
        let mut large = [0; 32];
        large[16..].fill(0xff);
        let mut dirty = word(ONE);
        dirty[11] = 1;
        for (data, expected) in [
            (vec![], vec![]),
            (vec![1; 3], vec![]),
            (vec![0; 31], vec![]),
            (word(ONE)[..31].to_vec(), vec![]),
            (large.to_vec(), vec![]),
            (dirty, vec![]),
            (word(ONE), vec![ONE]),
            ([word(ONE), word(ONE)].concat(), vec![ONE]),
            ([vec![0; 32], vec![9; 4], word(ONE)].concat(), vec![ONE]),
        ] {
            let input = [&[1, 2, 3, 4][..], &data].concat();
            assert_eq!(named_addresses(&input), expected, "{data:?}");
        }
        assert_eq!(named_addresses(&[]), []);
    }

    #[test]
    fn leads_survive_the_file() {
        let since = Instant::now();
        let whats = [
            What::Signed {
                nonces: 3..5,
                after: 9,
            },
            What::Transaction("0x12".to_owned()),
            What::Token {
                token: ONE,
                after: 9,
            },
            What::Unsigned,
        ];
        for what in whats {
            let lead = Lead {
                from: Place {
                    address: ONE,
                    label: "One".to_owned(),
                    step: 2,
                },
                what,
                to: 12,
                since,
            };
            assert_eq!(Lead::from_json(&lead.to_json(), since), Some(lead));
        }
        assert_eq!(Lead::from_json(&json!({"to": 1}), since), None);
    }
}
