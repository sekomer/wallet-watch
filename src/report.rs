//! The text of the messages.

use std::collections::HashMap;

use crate::address::Address;
use crate::amount::{U256, format_units};
use crate::config::Watched;
use crate::enrich::{Change, TokenInfo};
use crate::telegram::Message;
use crate::watch::{Account, Direction, Kind, Movement, Quantity, Snapshot, Transfer, change};

const COIN_DECIMALS: u8 = 18;
/// Unknown token transfers beyond this are only counted.
const MAX_UNKNOWN: usize = 20;

/// What the best-effort lookups found.
#[derive(Default)]
pub struct Details {
    /// Native balance changes by wallet index.
    pub changes: HashMap<usize, Vec<Change>>,
    pub tokens: HashMap<Address, TokenInfo>,
}

/// What a round is compared with.
#[derive(Clone, Copy)]
pub enum Since {
    LastRound,
    /// A few minutes before the start. An earlier run may have reported the same.
    LookBack,
    /// The block at which an earlier run ended.
    SavedState(u64),
}

/// One message for all movements of a network in a round, known things first. It is silent only
/// when all of it is about unknown tokens.
pub fn movements(
    watched: &Watched,
    now: &Snapshot,
    movements: &[Movement],
    details: &Details,
    since: Since,
) -> Message {
    let (mut unknown, known): (Vec<&Movement>, Vec<&Movement>) = movements
        .iter()
        .partition(|movement| matches!(movement.kind, Kind::Unknown { .. }));

    let omitted = unknown.len().saturating_sub(MAX_UNKNOWN);
    if omitted > 0 {
        // anyone can send spam in, so what goes out takes the places first
        unknown.sort_by_key(|movement| is_incoming(movement));
        unknown.truncate(MAX_UNKNOWN);
        unknown.sort_by_key(|movement| movement.wallet);
    }

    let mut lines = vec![format!("{}, block {}", watched.network.name, now.block)];
    match since {
        Since::LastRound => {}
        Since::LookBack => {
            lines.push("just started, this may repeat what was sent before a restart".to_owned());
        }
        Since::SavedState(block) => {
            lines.push(format!("just started, this happened since block {block}"));
        }
    }
    push_section(&mut lines, watched, now, &known, details);
    push_section(&mut lines, watched, now, &unknown, details);
    if omitted > 0 {
        lines.push(String::new());
        lines.push(format!("and {omitted} more unknown token transfers"));
    }
    Message {
        text: lines.join("\n"),
        silent: known.is_empty(),
    }
}

fn is_incoming(movement: &Movement) -> bool {
    matches!(
        movement.kind,
        Kind::Unknown {
            direction: Direction::In,
            ..
        }
    )
}

/// Writes movements, already sorted by wallet, under one heading per wallet.
fn push_section(
    lines: &mut Vec<String>,
    watched: &Watched,
    now: &Snapshot,
    movements: &[&Movement],
    details: &Details,
) {
    let explorer = &watched.network.explorer;
    for group in movements.chunk_by(|a, b| a.wallet == b.wallet) {
        let index = group[0].wallet;
        let wallet = &watched.wallets[index];
        lines.push(String::new());
        lines.push(wallet.label.clone());
        for movement in group {
            push_movement(lines, watched, &now.accounts[index], movement, details);
        }
        lines.push(format!("wallet: {explorer}/address/{}", wallet.address));
    }
}

fn push_movement(
    lines: &mut Vec<String>,
    watched: &Watched,
    account: &Account,
    movement: &Movement,
    details: &Details,
) {
    let explorer = &watched.network.explorer;
    let balance_now = |token: usize| match account.tokens[token] {
        Some(balance) => {
            let token = &watched.tokens[token];
            format!(
                ", balance {} {}",
                format_units(balance, token.decimals),
                token.symbol
            )
        }
        None => String::new(),
    };
    match &movement.kind {
        Kind::Native { before, after } => {
            let coin = &watched.network.coin;
            let balance = format_units(after.balance, COIN_DECIMALS);
            lines.push(match change(before.balance, after.balance) {
                Some((direction, amount)) => {
                    let amount = format_units(amount, COIN_DECIMALS);
                    format!(
                        "{} {amount} {coin}, balance {balance} {coin}",
                        word(direction)
                    )
                }
                None => format!(
                    "nonce {} -> {}, balance unchanged at {balance} {coin}",
                    before.nonce, after.nonce
                ),
            });
            for change in details.changes.get(&movement.wallet).into_iter().flatten() {
                push_change(lines, explorer, change);
            }
        }
        Kind::Token {
            token,
            direction,
            transfer,
            late,
        } => {
            let known = &watched.tokens[*token];
            let what = describe(transfer.quantity, Some(known.decimals), &known.symbol);
            let when = if *late {
                format!(" (block {}, already in the last balance)", transfer.block)
            } else {
                balance_now(*token)
            };
            lines.push(format!("{} {what}{when}", word(*direction)));
            push_transfer(lines, explorer, *direction, transfer);
        }
        Kind::TokenBalance {
            token,
            direction,
            amount,
        } => {
            let known = &watched.tokens[*token];
            let amount = format_units(*amount, known.decimals);
            let (word, symbol, balance) = (word(*direction), &known.symbol, balance_now(*token));
            lines.push(format!(
                "{word} {amount} {symbol}{balance} (no transfer event found)"
            ));
        }
        Kind::Unknown {
            direction,
            transfer,
        } => {
            let info = details
                .tokens
                .get(&transfer.token)
                .cloned()
                .unwrap_or_default();
            let symbol = info
                .symbol
                .map_or_else(|| "?".to_owned(), |symbol| format!("\"{symbol}\""));
            let what = describe(transfer.quantity, info.decimals, &symbol);
            lines.push(format!("unknown token: {} {what}", word(*direction)));
            lines.push(format!("contract {}", transfer.token));
            push_transfer(lines, explorer, *direction, transfer);
        }
    }
}

fn push_change(lines: &mut Vec<String>, explorer: &str, change: &Change) {
    if change.transactions.is_empty() {
        lines.push(format!(
            "no direct transaction, block: {explorer}/block/{}",
            change.block
        ));
    }
    for found in &change.transactions {
        lines.push(match found.counterparty {
            Some(address) => format!("{} {address}", preposition(found.direction)),
            None => "contract creation".to_owned(),
        });
        lines.push(format!("{explorer}/tx/{}", found.hash));
    }
}

fn push_transfer(
    lines: &mut Vec<String>,
    explorer: &str,
    direction: Direction,
    transfer: &Transfer,
) {
    let counterparty = match direction {
        Direction::In => transfer.from,
        Direction::Out => transfer.to,
    };
    lines.push(format!("{} {counterparty}", preposition(direction)));
    lines.push(format!("{explorer}/tx/{}", transfer.tx));
}

fn describe(quantity: Quantity, decimals: Option<u8>, symbol: &str) -> String {
    match (quantity, decimals) {
        (Quantity::Amount(amount), Some(decimals)) => {
            format!("{} {symbol}", format_units(amount, decimals))
        }
        (Quantity::Amount(amount), None) => {
            format!("{amount} {symbol} (raw amount, decimals unknown)")
        }
        (Quantity::Nft(id), _) => format!("{symbol} NFT #{id}"),
        (Quantity::Unreadable, _) => format!("{symbol} (unreadable amount)"),
    }
}

fn word(direction: Direction) -> &'static str {
    match direction {
        Direction::In => "IN",
        Direction::Out => "OUT",
    }
}

fn preposition(direction: Direction) -> &'static str {
    match direction {
        Direction::In => "from",
        Direction::Out => "to",
    }
}

/// All wallets of a network with their balances, for the start message and `--check`.
pub fn balances(watched: &Watched, now: Option<&Snapshot>) -> String {
    let network = &watched.network;
    let mut lines = vec![match now {
        Some(now) => format!("{}, block {}", network.name, now.block),
        None => format!("{}: no working endpoint yet, still trying", network.name),
    }];
    for (index, wallet) in watched.wallets.iter().enumerate() {
        let mut line = format!("{} {}", wallet.label, wallet.address);
        if let Some(account) = now.map(|now| &now.accounts[index]) {
            line += &format!(
                ": {} {}",
                format_units(account.balance, COIN_DECIMALS),
                network.coin
            );
            for (token, balance) in watched.tokens.iter().zip(&account.tokens) {
                line += &match balance {
                    Some(balance) => {
                        let balance: U256 = *balance;
                        format!(
                            ", {} {}",
                            format_units(balance, token.decimals),
                            token.symbol
                        )
                    }
                    None => format!(
                        ", {}: the contract gives no balance, check TOKENS",
                        token.symbol
                    ),
                };
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}
