//! The decision of what moved. Pure: old state + new state + transfer logs -> movements.
//!
//! State is the alarm and logs are the detail. A changed native balance, nonce or configured token
//! balance always gives a movement, whether or not any log explains it.

use crate::address::Address;
use crate::amount::U256;
use crate::config::Watched;

/// What a wallet looked like at one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub block: u64,
    pub balance: U256,
    pub nonce: u64,
    /// In the order of the configured tokens; `None` when the token gave no balance.
    pub tokens: Vec<Option<U256>>,
}

/// All wallets of a network, in configuration order, at one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub block: u64,
    pub accounts: Vec<Account>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quantity {
    Amount(U256),
    /// The id of an ERC-721 token.
    Nft(U256),
    /// The contract emitted something that is not an amount.
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub block: u64,
    pub index: u64,
    pub tx: String,
    pub token: Address,
    pub from: Address,
    pub to: Address,
    pub quantity: Quantity,
}

impl Transfer {
    pub fn id(&self) -> (&str, u64) {
        (&self.tx, self.index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    In,
    Out,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Movement {
    /// Index into the watched wallets.
    pub wallet: usize,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The native balance or the nonce changed.
    Native { before: Account, after: Account },
    /// A transfer of a configured token.
    Token {
        token: usize,
        direction: Direction,
        transfer: Transfer,
        /// It is older than the balance this round started from, so that balance had it already.
        late: bool,
    },
    /// A change of a configured token's balance that the transfers do not add up to.
    TokenBalance {
        token: usize,
        direction: Direction,
        amount: U256,
    },
    /// A transfer of any other token.
    Unknown {
        direction: Direction,
        transfer: Transfer,
    },
}

impl Movement {
    pub fn transfer(&self) -> Option<&Transfer> {
        match &self.kind {
            Kind::Token { transfer, .. } | Kind::Unknown { transfer, .. } => Some(transfer),
            Kind::Native { .. } | Kind::TokenBalance { .. } => None,
        }
    }
}

/// The change between two amounts, or `None` when they are equal.
pub fn change(before: U256, after: U256) -> Option<(Direction, U256)> {
    match before.cmp(&after) {
        std::cmp::Ordering::Less => Some((Direction::In, after - before)),
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Greater => Some((Direction::Out, before - after)),
    }
}

/// `transfers` must hold only what earlier rounds did not report.
pub fn diff(
    watched: &Watched,
    before: &Snapshot,
    after: &Snapshot,
    transfers: &[Transfer],
) -> Vec<Movement> {
    let mut movements = Vec::new();
    for (wallet, (old, new)) in before.accounts.iter().zip(&after.accounts).enumerate() {
        let address = watched.wallets[wallet].address;
        let mut push = |kind| movements.push(Movement { wallet, kind });

        if (old.balance, old.nonce) != (new.balance, new.nonce) {
            push(Kind::Native {
                before: old.clone(),
                after: new.clone(),
            });
        }

        // zero-amount transfers cost an attacker nothing and move nothing
        let own = transfers
            .iter()
            .filter(|transfer| transfer.quantity != Quantity::Amount(U256::ZERO))
            .filter_map(|transfer| Some((direction(address, transfer)?, transfer)));
        // old + received - sent == new, rearranged so that nothing goes below zero
        let mut explained: Vec<(U256, U256)> = vec![(U256::ZERO, U256::ZERO); watched.tokens.len()];
        for (direction, transfer) in own {
            let known = watched
                .tokens
                .iter()
                .position(|token| token.address == transfer.token);
            let transfer = transfer.clone();
            let Some(token) = known else {
                push(Kind::Unknown {
                    direction,
                    transfer,
                });
                continue;
            };
            let late = transfer.block <= old.block;
            if let Quantity::Amount(amount) = transfer.quantity
                && !late
                && transfer.from != transfer.to
            {
                let (received, sent) = &mut explained[token];
                match direction {
                    Direction::In => *received = received.saturating_add(amount),
                    Direction::Out => *sent = sent.saturating_add(amount),
                }
            }
            push(Kind::Token {
                token,
                direction,
                transfer,
                late,
            });
        }

        for (token, (received, sent)) in explained.into_iter().enumerate() {
            let (Some(old), Some(new)) = (old.tokens[token], new.tokens[token]) else {
                continue;
            };
            let expected = old.saturating_add(received);
            let actual = new.saturating_add(sent);
            if let Some((direction, amount)) = change(expected, actual) {
                push(Kind::TokenBalance {
                    token,
                    direction,
                    amount,
                });
            }
        }
    }
    movements
}

fn direction(wallet: Address, transfer: &Transfer) -> Option<Direction> {
    if transfer.from == wallet {
        Some(Direction::Out)
    } else if transfer.to == wallet {
        Some(Direction::In)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Env};

    const A: Address = Address([0x11; 20]);
    const B: Address = Address([0x22; 20]);
    const OTHER: Address = Address([0x33; 20]);
    const KNOWN: Address = Address([0xaa; 20]);
    const UNKNOWN: Address = Address([0xbb; 20]);

    fn watched() -> Watched {
        let env = Env::new([
            ("WATCH".to_owned(), format!("ethereum:{A}=A,ethereum:{B}=B")),
            ("TOKENS".to_owned(), format!("ethereum:{KNOWN}=KNOWN:6")),
        ]);
        Config::from_env(&env).unwrap().watched.remove(0)
    }

    fn account(balance: u64, nonce: u64, token: u64) -> Account {
        Account {
            block: 0,
            balance: U256::from(balance),
            nonce,
            tokens: vec![Some(U256::from(token))],
        }
    }

    /// Wallet B never changes.
    fn snapshot(block: u64, a: Account) -> Snapshot {
        let accounts = [a, account(5, 0, 50)];
        Snapshot {
            block,
            accounts: accounts.map(|a| Account { block, ..a }).to_vec(),
        }
    }

    fn transfer(token: Address, from: Address, to: Address, amount: u64) -> Transfer {
        Transfer {
            block: 15,
            index: 0,
            tx: format!("0x{}", "ab".repeat(32)),
            token,
            from,
            to,
            quantity: Quantity::Amount(U256::from(amount)),
        }
    }

    fn run(old: Account, new: Account, transfers: &[Transfer]) -> Vec<Movement> {
        diff(
            &watched(),
            &snapshot(10, old),
            &snapshot(20, new),
            transfers,
        )
    }

    #[test]
    fn nothing_changed_is_nothing_moved() {
        assert_eq!(run(account(1, 1, 1), account(1, 1, 1), &[]), []);
    }

    #[test]
    fn a_native_change_alone_is_a_movement() {
        for new in [
            account(9, 1, 1),
            account(11, 1, 1),
            account(10, 2, 1),
            account(10, 0, 1),
        ] {
            let movements = run(account(10, 1, 1), new, &[]);
            assert_eq!(movements.len(), 1);
            assert_eq!(movements[0].wallet, 0);
            assert!(matches!(movements[0].kind, Kind::Native { .. }));
        }
    }

    #[test]
    fn a_token_balance_change_without_logs_is_a_movement() {
        let movements = run(account(1, 1, 100), account(1, 1, 30), &[]);
        let expected = Kind::TokenBalance {
            token: 0,
            direction: Direction::Out,
            amount: U256::from(70),
        };
        assert_eq!(
            movements,
            [Movement {
                wallet: 0,
                kind: expected
            }]
        );
    }

    #[test]
    fn transfers_that_explain_the_balance_are_reported_once() {
        let transfers = [transfer(KNOWN, A, OTHER, 70), transfer(KNOWN, OTHER, A, 20)];
        let movements = run(account(1, 1, 100), account(1, 1, 50), &transfers);
        assert_eq!(movements.len(), 2);
        assert!(
            movements
                .iter()
                .all(|m| matches!(m.kind, Kind::Token { late: false, .. }))
        );
    }

    #[test]
    fn transfers_that_net_to_zero_are_still_reported() {
        let transfers = [transfer(KNOWN, A, OTHER, 70), transfer(KNOWN, OTHER, A, 70)];
        assert_eq!(
            run(account(1, 1, 100), account(1, 1, 100), &transfers).len(),
            2
        );
    }

    #[test]
    fn the_unexplained_rest_of_a_balance_change_is_reported() {
        // a missing log, a token with a transfer fee, or a rebase
        let transfers = [transfer(KNOWN, OTHER, A, 20)];
        let movements = run(account(1, 1, 100), account(1, 1, 115), &transfers);
        let rest = Kind::TokenBalance {
            token: 0,
            direction: Direction::Out,
            amount: U256::from(5),
        };
        assert_eq!(movements.len(), 2);
        assert_eq!(movements[1].kind, rest);
    }

    #[test]
    fn a_late_transfer_does_not_count_against_the_balance() {
        let mut late = transfer(KNOWN, OTHER, A, 20);
        late.block = 10;
        let movements = run(account(1, 1, 100), account(1, 1, 100), &[late]);
        assert_eq!(movements.len(), 1);
        assert!(matches!(movements[0].kind, Kind::Token { late: true, .. }));
    }

    #[test]
    fn a_transfer_between_two_wallets_is_reported_for_both() {
        let movements = run(
            account(1, 1, 1),
            account(1, 1, 1),
            &[transfer(UNKNOWN, A, B, 5)],
        );
        let sides: Vec<_> = movements
            .iter()
            .map(|movement| match &movement.kind {
                Kind::Unknown { direction, .. } => (movement.wallet, *direction),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(sides, [(0, Direction::Out), (1, Direction::In)]);
    }

    #[test]
    fn a_transfer_to_itself_is_one_movement() {
        let transfers = [transfer(KNOWN, A, A, 5)];
        assert_eq!(run(account(1, 1, 9), account(1, 1, 9), &transfers).len(), 1);
    }

    #[test]
    fn zero_amounts_and_strangers_are_dropped_but_nft_zero_is_not() {
        let zero = transfer(UNKNOWN, OTHER, A, 0);
        let strangers = transfer(UNKNOWN, OTHER, OTHER, 5);
        let nft = Transfer {
            quantity: Quantity::Nft(U256::ZERO),
            ..zero.clone()
        };
        let movements = run(account(1, 1, 1), account(1, 1, 1), &[zero, strangers, nft]);
        assert_eq!(movements.len(), 1);
    }

    #[test]
    fn a_token_without_a_balance_does_not_hide_its_transfers() {
        let missing = Account {
            tokens: vec![None],
            ..account(1, 1, 0)
        };
        let movements = run(account(1, 1, 100), missing, &[transfer(KNOWN, A, OTHER, 5)]);
        assert_eq!(movements.len(), 1);
    }

    #[test]
    fn amounts_near_the_limit_do_not_panic() {
        let mut huge = transfer(KNOWN, OTHER, A, 1);
        huge.quantity = Quantity::Amount(U256::MAX);
        let transfers = [huge.clone(), huge];
        assert!(!run(account(1, 1, 100), account(1, 1, 100), &transfers).is_empty());
    }
}
