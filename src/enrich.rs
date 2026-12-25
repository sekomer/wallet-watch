//! Best-effort details for an alert that goes out either way: which transaction moved the coin,
//! and what an unknown token calls itself. Every lookup stops at the client's deadline.

use crate::address::Address;
use crate::amount::{U256, first_word};
use crate::rpc::{Client, Result};
use crate::watch::{Account, Direction};

/// How many separate balance changes of one wallet are looked up per round.
const MAX_CHANGES: usize = 3;
const MAX_SYMBOL_CHARS: usize = 16;
/// More decimals than any real token has; beyond this the raw amount is easier to read.
const MAX_DECIMALS: u8 = 36;

/// A block in which a wallet's native balance or nonce changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub block: u64,
    /// Empty when no transaction names the wallet, as with a transfer made inside a contract.
    pub transactions: Vec<Match>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub hash: String,
    pub direction: Direction,
    /// `None` for a contract creation.
    pub counterparty: Option<Address>,
}

/// What an unknown token claims about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenInfo {
    pub symbol: Option<String>,
    pub decimals: Option<u8>,
}

/// Finds the blocks, and in them the transactions, that changed a wallet between two blocks.
/// Returns what it found before the first failure.
pub fn find_changes(
    client: Client,
    wallet: Address,
    (first, before): (u64, &Account),
    (last, after): (u64, &Account),
) -> Vec<Change> {
    let after = (after.balance, after.nonce);
    let mut state = (before.balance, before.nonce);
    let mut block = first;
    let mut changes = Vec::new();
    while state != after && changes.len() < MAX_CHANGES {
        let Ok(next) = next_change(client, wallet, (block, state), (last, after)) else {
            break;
        };
        (block, state) = next;
        let Ok(transactions) = matching_transactions(client, wallet, block) else {
            break;
        };
        changes.push(Change {
            block,
            transactions,
        });
    }
    changes
}

type State = (U256, u64);

/// Binary search for a block whose state differs from the one before it.
fn next_change(
    client: Client,
    wallet: Address,
    (mut low, before): (u64, State),
    (mut high, mut after): (u64, State),
) -> Result<(u64, State)> {
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        let state = client.native(wallet, middle)?;
        if state == before {
            low = middle;
        } else {
            (high, after) = (middle, state);
        }
    }
    Ok((high, after))
}

fn matching_transactions(client: Client, wallet: Address, block: u64) -> Result<Vec<Match>> {
    let matches = client.transactions(block)?.into_iter().filter_map(|tx| {
        let (direction, counterparty) = if tx.from == wallet {
            (Direction::Out, tx.to)
        } else if tx.to == Some(wallet) && !tx.value.is_zero() {
            (Direction::In, Some(tx.from))
        } else {
            return None;
        };
        Some(Match {
            hash: tx.hash,
            direction,
            counterparty,
        })
    });
    Ok(matches.collect())
}

pub fn token_info(client: Client, token: Address) -> Result<TokenInfo> {
    let [symbol, decimals] = client.token_metadata(token)?;
    Ok(TokenInfo {
        symbol: symbol.as_deref().and_then(decode_symbol),
        decimals: decimals
            .and_then(|data| u8::try_from(first_word(&data)?).ok())
            .filter(|&decimals| decimals <= MAX_DECIMALS),
    })
}

/// Reads an ABI `string`, or the `bytes32` that some old tokens return.
fn decode_symbol(data: &[u8]) -> Option<String> {
    let raw = if data.len() == 32 {
        data
    } else {
        let offset = usize::try_from(first_word(data)?).ok()?;
        let tail = data.get(offset..)?;
        let length = usize::try_from(first_word(tail)?).ok()?;
        tail[32..].get(..length)?
    };
    let symbol = sanitize_symbol(&String::from_utf8_lossy(raw));
    (!symbol.is_empty()).then_some(symbol)
}

/// A stranger chose this text. Only letters, digits and a few signs stay, so it cannot break the
/// layout, reverse the text direction or show up as a link.
fn sanitize_symbol(symbol: &str) -> String {
    let visible = symbol
        .trim_matches('\0')
        .trim()
        .chars()
        .filter(|c| !c.is_control());
    let safe = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '$' | '-' | '+' | '_');
    visible
        .map(|c| if safe(c) { c } else { '_' })
        .take(MAX_SYMBOL_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abi_string(text: &str) -> Vec<u8> {
        let mut data = U256::from(32).to_be_bytes::<32>().to_vec();
        data.extend(U256::from(text.len()).to_be_bytes::<32>());
        data.extend(text.as_bytes());
        data.resize(data.len().next_multiple_of(32), 0);
        data
    }

    #[test]
    fn decodes_both_symbol_encodings() {
        assert_eq!(decode_symbol(&abi_string("USDC")).unwrap(), "USDC");
        let mut bytes32 = b"MKR".to_vec();
        bytes32.resize(32, 0);
        assert_eq!(decode_symbol(&bytes32).unwrap(), "MKR");
    }

    #[test]
    fn rejects_broken_symbols_without_panicking() {
        let mut long_length = abi_string("X");
        long_length[32..64].fill(0xff);
        let mut far_offset = abi_string("X");
        far_offset[..32].fill(0xff);
        let mut edge_offset = abi_string("X");
        edge_offset[31] = 96;
        for bad in [
            vec![],
            vec![1; 31],
            long_length,
            far_offset,
            edge_offset,
            abi_string(""),
        ] {
            assert_eq!(decode_symbol(&bad), None);
        }
    }

    #[test]
    fn a_symbol_cannot_carry_links_or_control_characters() {
        assert_eq!(
            sanitize_symbol("claim at evil.example/x"),
            "claim at evil_ex"
        );
        assert_eq!(sanitize_symbol("A\nB\u{202e}C"), "AB_C");
        assert_eq!(sanitize_symbol("\0\0"), "");
    }
}
