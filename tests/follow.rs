//! Following the money: what is watched after it left, what rings, and what is only said.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use common::*;
use serde_json::{Value, json};
use wallet_watch::address::Address;
use wallet_watch::alarm::Phones;
use wallet_watch::bark::Bark;
use wallet_watch::config::{BarkSettings, Watched};
use wallet_watch::follow::{Follower, poll_all};
use wallet_watch::rpc::{Call, Error, Result, Transport};
use wallet_watch::saved::StateDir;
use wallet_watch::telegram::Message;

const THIRD: Address = Address([0x44; 20]);
const FOURTH: Address = Address([0x55; 20]);
const ROUTER: Address = Address([0x66; 20]);
const POOL: Address = Address([0x77; 20]);
const CODE: &str = "0x6001600155";
const USDC: u64 = 1_000_000;

/// A watch and the one that follows its money, as the service runs them.
struct Follow {
    setup: Setup,
    follower: Follower,
    /// Whether the last round raised the alarm, for watched wallets and for followed ones.
    rang: (bool, bool),
}

impl Follow {
    fn new(urls: &[&str]) -> Self {
        let setup = Setup::new(urls);
        let mut follow = Self {
            follower: Follower::new(&watched(urls), setup.now),
            setup,
            rang: (false, false),
        };
        follow.round();
        follow.setup.inbox.none();
        follow
    }

    fn kept_in(urls: &[&str], dir: &TempDir) -> Self {
        let mut follow = Self::new(urls);
        follow.restart(watched(urls), dir);
        follow.round();
        follow.setup.inbox.none();
        follow
    }

    fn restart(&mut self, watched: Watched, dir: &TempDir) {
        let state = StateDir::open(dir.0.clone());
        self.follower = Follower::new(&watched, self.setup.now).keep_in(&state);
        self.setup.restart(watched, dir);
    }

    fn watch(&mut self) {
        let Setup {
            world,
            inbox,
            monitor,
            now,
        } = &mut self.setup;
        *now += Duration::from_secs(60);
        monitor.poll(world, *now);
        self.rang.0 = monitor.take_alarm();
        self.follower.note(monitor);
        let _ = monitor.deliver(inbox);
    }

    fn follow(&mut self, time: Duration) {
        let Setup {
            world, inbox, now, ..
        } = &mut self.setup;
        let rang = &mut self.rang.1;
        *rang = false;
        let deadline = Instant::now() + time;
        self.follower
            .poll(world, *now, deadline, &mut || *rang = true);
        let _ = self.follower.deliver(inbox);
    }

    fn round(&mut self) {
        self.watch();
        self.follow(Duration::from_secs(30));
    }

    /// Some blocks and a round.
    fn mine(&mut self, blocks: u64) {
        self.setup.world.mine(blocks);
        self.round();
    }

    fn world(&self) -> &World {
        &self.setup.world
    }

    fn set(&self, faults: Faults) {
        self.setup.world.set(A, faults);
    }

    /// The messages since the last look, as one text.
    fn told(&self) -> String {
        text(&self.setup.inbox.take())
    }

    fn quiet(&self) {
        self.setup.inbox.none();
    }
}

/// A wallet that nobody else pays.
fn numbered(number: u64) -> Address {
    let mut address = [0xcd; 20];
    address[12..].copy_from_slice(&number.to_be_bytes());
    Address(address)
}

fn text(messages: &[Message]) -> String {
    let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
    texts.join("\n---\n")
}

fn assert_has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
}

fn assert_lacks(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(!text.contains(part), "{part:?} in:\n{text}");
    }
}

fn following(address: Address) -> String {
    format!("now following {address}")
}

/// `STRANGER` is followed: it got 2 coins and 50 USDT from the watched wallet.
fn followed(urls: &[&str]) -> Follow {
    let mut follow = Follow::new(urls);
    fund(&mut follow);
    follow
}

fn fund(follow: &mut Follow) {
    let block = follow.world().chain.borrow().head;
    let world = follow.world();
    world.pay(block - 1, 1, WALLET, STRANGER, 2 * ETHER);
    world.pay_usdt(block, 2, WALLET, STRANGER, 50 * USDC);
    follow.mine(5);
    assert_has(&follow.told(), &[&following(STRANGER)]);
    assert_eq!(follow.follower.count(), 1);
}

#[test]
fn the_destination_of_a_payment_is_followed_and_rings_when_it_moves_on() {
    let mut follow = Follow::new(&[A]);
    follow.world().pay(1002, 1, WALLET, STRANGER, 2 * ETHER);
    follow.mine(5);
    assert_eq!(follow.rang, (true, false), "the funding rings once");
    let messages = follow.setup.inbox.take();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert_has(&messages[0].text, &["Main\nOUT 2 COIN, balance 3 COIN"]);
    assert!(messages[1].silent, "it comes right after a loud one");
    let explorer = "https://scan.example";
    assert_eq!(
        messages[1].text,
        format!(
            "test: where the money went\n\nMain\n{explorer}/tx/{}\nnow following {STRANGER}, step \
             1\n{explorer}/address/{STRANGER}",
            hash(1)
        )
    );
    follow.mine(5);
    follow.quiet();
    assert_eq!(follow.rang, (false, false));

    follow.world().pay(1015, 2, STRANGER, THIRD, ETHER);
    follow.mine(10);
    assert_eq!(follow.rang, (false, true));
    let messages = follow.setup.inbox.take();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert!(!messages[0].silent);
    assert_has(
        &messages[0].text,
        &[
            "followed from Main, step 1\nOUT 1 COIN, balance 1 COIN",
            &format!("to {THIRD}\n{explorer}/tx/{}", hash(2)),
            &format!("wallet: {explorer}/address/{STRANGER}"),
        ],
    );
    assert_has(
        &messages[1].text,
        &["followed from Main, step 1\n", &following(THIRD), "step 2"],
    );
    follow.mine(5);
    follow.quiet();
    assert_eq!(follow.follower.count(), 2);
}

#[test]
fn a_known_token_is_followed_too() {
    let mut follow = Follow::new(&[A]);
    follow
        .world()
        .pay_usdt(1002, 1, WALLET, STRANGER, 30 * USDC);
    follow.mine(5);
    let text = follow.told();
    // the transaction is seen twice, by its nonce and by its transfer
    assert_eq!(text.matches("now following").count(), 1, "{text}");
    follow.world().pay_usdt(1010, 2, STRANGER, THIRD, 20 * USDC);
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    let text = follow.told();
    assert_has(&text, &["OUT 20 USDT, balance 10 USDT", &following(THIRD)]);
    assert_lacks(&text, &["no transfer event"]);
}

#[test]
fn two_hops_in_one_round_are_both_found() {
    for token in [false, true] {
        let mut follow = Follow::new(&[A]);
        let world = follow.world();
        if token {
            world.pay_usdt(1001, 1, WALLET, STRANGER, 30 * USDC);
            world.pay_usdt(1002, 2, STRANGER, THIRD, 30 * USDC);
            world.pay_usdt(1003, 3, THIRD, FOURTH, 30 * USDC);
        } else {
            world.pay(1001, 1, WALLET, STRANGER, 2 * ETHER);
            world.pay(1002, 2, STRANGER, THIRD, 2 * ETHER);
            world.pay(1003, 3, THIRD, FOURTH, 2 * ETHER);
        }
        follow.mine(5);
        assert_eq!(follow.rang, (true, true));
        let text = follow.told();
        let hops = [&following(STRANGER), &following(THIRD), &following(FOURTH)];
        assert_has(&text, &hops.map(String::as_str));
        let amount = if token { "OUT 30 USDT" } else { "OUT 2 COIN" };
        assert_eq!(text.matches(amount).count(), 3, "{text}");
        follow.mine(5);
        follow.quiet();
        assert_eq!(follow.rang, (false, false));
    }
}

#[test]
fn a_move_in_the_very_block_of_the_funding_is_not_missed() {
    let mut follow = Follow::new(&[A]);
    follow.world().pay(1002, 1, WALLET, STRANGER, 2 * ETHER);
    follow.world().pay(1002, 2, STRANGER, THIRD, 2 * ETHER);
    follow.mine(5);
    assert_eq!(follow.rang, (true, true));
    let text = follow.told();
    assert_has(&text, &["nonce 0 -> 1", &hash(2), &following(THIRD)]);
}

#[test]
fn what_only_comes_in_to_a_followed_wallet_is_silent() {
    let mut follow = followed(&[A]);
    follow.world().pay(1010, 3, THIRD, STRANGER, 0);
    follow.world().move_coin(1010, STRANGER, ETHER, 0, 0);
    follow.world().move_coin(1010, FOURTH, ETHER, 0, 0);
    follow.world().usdt_of(FOURTH, 1000, 9 * USDC);
    follow
        .world()
        .usdt_leaves(1010, 4, FOURTH, STRANGER, 9 * USDC);
    follow.mine(5);
    assert_eq!(follow.rang, (false, false));
    let message = follow.setup.inbox.one();
    assert!(message.silent);
    assert_has(&message.text, &["IN 1 COIN", "IN 9 USDT"]);

    // both at once: something left
    follow.world().move_coin(1015, STRANGER, 3 * ETHER, 0, 1);
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    assert!(!follow.setup.inbox.take()[0].silent);
}

#[test]
fn nobody_outside_can_ring_or_get_an_address_followed() {
    let mut follow = followed(&[A]);
    let world = follow.world();
    // a fake token claims that it left the wallets
    for (index, wallet) in [WALLET, STRANGER].into_iter().enumerate() {
        let seed = 10 + index as u64;
        world.call(1010, seed, THIRD, SPAM, 0, "0x");
        world.transfer(1010, seed, SPAM, wallet, FOURTH, 1_000_000_000);
        // anyone may move nothing out of any wallet
        world.transaction(1010, 20 + seed, THIRD, USDT, 0);
        world.transfer(1010, 20 + seed, USDT, wallet, FOURTH, 0);
    }
    // dust comes in
    world.move_coin(1010, THIRD, 1, 0, 0);
    world.pay(1010, 30, THIRD, STRANGER, 1);
    follow.mine(5);
    assert_eq!(follow.rang, (false, false));
    let messages = follow.setup.inbox.take();
    assert!(messages.iter().all(|message| message.silent));
    assert_lacks(&text(&messages), &["now following", "trail"]);
    assert_eq!(follow.follower.count(), 1);
    for _ in 0..12 {
        follow.mine(5);
    }
    follow.quiet();
}

#[test]
fn a_payment_that_comes_in_is_not_followed_back() {
    let mut follow = Follow::new(&[A]);
    follow.world().move_coin(1000, STRANGER, ETHER, 0, 0);
    follow.world().pay(1002, 1, STRANGER, WALLET, ETHER);
    follow.mine(5);
    assert_has(&follow.setup.inbox.one().text, &["IN 1 COIN"]);
    assert_eq!(follow.follower.count(), 0);
}

#[test]
fn a_busy_address_is_named_and_not_followed() {
    for (nonce, busy) in [(999, false), (1000, true)] {
        let mut follow = Follow::new(&[A]);
        follow.world().account(STRANGER, 1000, ETHER, nonce);
        follow.world().pay(1002, 1, WALLET, STRANGER, ETHER);
        follow.mine(5);
        let text = follow.told();
        let line =
            format!("{STRANGER}: busy address, may be an exchange or a service, not followed");
        assert_eq!(text.contains(&line), busy, "{text}");
        assert_eq!(follow.follower.count(), usize::from(!busy));
    }
}

#[test]
fn a_contract_is_where_the_trail_ends() {
    let delegated = format!("0xef0100{}", "ab".repeat(20));
    let longer = format!("{delegated}00");
    let other = format!("0xef0200{}", "ab".repeat(20));
    for (code, ends) in [
        (CODE, true),
        (delegated.as_str(), false),
        (longer.as_str(), true),
        (other.as_str(), true),
    ] {
        for token in [false, true] {
            let mut follow = Follow::new(&[A]);
            let world = follow.world();
            world.code(STRANGER, code);
            if token {
                world.pay_usdt(1002, 1, WALLET, STRANGER, 5 * USDC);
            } else {
                world.pay(1002, 1, WALLET, STRANGER, ETHER);
            }
            follow.mine(5);
            let text = follow.told();
            let line = "went into a contract, the trail ends here";
            assert_eq!(text.contains(line), ends, "{code} {text}");
            assert_eq!(follow.follower.count(), usize::from(!ends));
        }
    }
}

/// The watched wallet gives a coin to the router, which pays out 3 coins to `THIRD`.
fn swap(world: &World, input: &str) {
    world.code(ROUTER, CODE);
    world.move_coin(1000, ROUTER, 9 * ETHER, 0, 1);
    world.call(1002, 1, WALLET, ROUTER, ETHER, input);
    world.move_coin(1002, WALLET, 0, ETHER, 1);
    world.move_coin(1002, ROUTER, ETHER, 3 * ETHER, 0);
    world.move_coin(1002, THIRD, 3 * ETHER, 0, 0);
}

#[test]
fn the_receiver_of_a_swap_is_found_in_the_call() {
    let amount = format!("0x{ETHER:064x}");
    let word = THIRD.to_topic();
    let idle = FOURTH.to_topic();
    let plain = calldata(&[&amount, &idle, &word]);
    // a call inside the call: its words are shifted by its selector
    let nested = format!("{}87654321{}", calldata(&[&amount]), &word[2..]);
    for input in [plain, nested] {
        let mut follow = Follow::new(&[A]);
        // it is named in the call, but gets nothing
        follow.world().account(FOURTH, 1000, ETHER, 3);
        swap(follow.world(), &input);
        follow.mine(5);
        let text = follow.told();
        assert_has(&text, &[&following(THIRD)]);
        assert_lacks(&text, &["trail ends", &following(FOURTH)]);
        assert_eq!(follow.rang, (true, false), "its funding does not ring");
        follow.mine(5);
        follow.quiet();
    }
}

#[test]
fn a_call_that_names_no_receiver_ends_the_trail() {
    let own = calldata(&[
        &WALLET.to_topic(),
        &USDT.to_topic(),
        &format!("0x{:064x}", 7),
    ]);
    // the upper bytes of an address word are zero
    let packed = calldata(&[&format!("0x01{}", &THIRD.to_topic()[4..])]);
    for input in ["0x", "0x1234", &own, &packed] {
        let mut follow = Follow::new(&[A]);
        swap(follow.world(), input);
        follow.mine(5);
        let line = format!("{ROUTER}: went into a contract, the trail ends here");
        assert_has(&follow.told(), &[&line]);
        assert_eq!(follow.follower.count(), 0);
    }
}

#[test]
fn a_token_swap_is_traced_from_the_pool_to_the_receiver() {
    let mut follow = Follow::new(&[A]);
    let world = follow.world();
    world.code(ROUTER, CODE);
    world.code(POOL, CODE);
    world.move_coin(1000, POOL, 9 * ETHER, 0, 1);
    let input = calldata(&[&USDT.to_topic(), &THIRD.to_topic()]);
    world.call(1002, 1, WALLET, ROUTER, 0, &input);
    world.move_coin(1002, WALLET, 0, 0, 1);
    world.usdt_leaves(1002, 1, WALLET, POOL, 40 * USDC);
    world.move_coin(1002, POOL, 0, ETHER, 0);
    world.move_coin(1002, THIRD, ETHER, 0, 0);
    follow.mine(5);
    let text = follow.told();
    assert_has(&text, &["OUT 40 USDT", &following(THIRD)]);
    assert_lacks(&text, &["trail ends"]);
}

#[test]
fn a_withdrawal_from_a_contract_is_followed_and_an_approval_is_not() {
    let mut follow = Follow::new(&[A]);
    let world = follow.world();
    world.code(ROUTER, CODE);
    world.move_coin(1000, ROUTER, 9 * ETHER, 0, 1);
    world.call(1002, 1, WALLET, ROUTER, 0, &calldata(&[&THIRD.to_topic()]));
    world.move_coin(1002, WALLET, 0, 0, 1);
    world.move_coin(1002, ROUTER, 0, ETHER, 0);
    world.move_coin(1002, THIRD, ETHER, 0, 0);
    follow.mine(5);
    assert_has(&follow.told(), &[&following(THIRD)]);

    follow
        .world()
        .call(1010, 2, WALLET, USDT, 0, &calldata(&[&FOURTH.to_topic()]));
    follow.world().move_coin(1010, WALLET, 0, 0, 1);
    follow.mine(5);
    let message = follow.setup.inbox.one();
    assert_has(&message.text, &["nonce 2 -> 3"]);
    assert_eq!(follow.follower.count(), 1);
}

#[test]
fn a_call_with_many_addresses_is_checked_up_to_a_limit() {
    let mut follow = Follow::new(&[A]);
    let names: Vec<String> = (1..=20)
        .map(|byte| Address([byte; 20]).to_topic())
        .chain([THIRD.to_topic()])
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    swap(follow.world(), &calldata(&names));
    follow.mine(5);
    assert_has(
        &follow.told(),
        &[
            "only the first 16 addresses in the call were checked",
            "went into a contract, the trail ends here",
        ],
    );
    let codes = follow.world().count(A, "eth_getCode");
    assert!(codes <= 17, "{codes}");
}

#[test]
fn a_receiver_that_is_busy_is_named_and_one_that_is_known_ends_nothing() {
    let input = calldata(&[&THIRD.to_topic()]);
    let mut follow = Follow::new(&[A]);
    follow.world().account(THIRD, 1000, 0, 5000);
    swap(follow.world(), &input);
    follow.mine(5);
    assert_has(&follow.told(), &[&format!("{THIRD}: busy address")]);

    let watch = format!("test:{WALLET}=Main,test:{THIRD}=Own");
    let watched = watched_list(&[A], &watch, "");
    let mut follow = Follow::new(&[A]);
    follow.follower = Follower::new(&watched, follow.setup.now);
    follow.setup.monitor = wallet_watch::monitor::Monitor::new(watched, follow.setup.now);
    follow.round();
    swap(follow.world(), &input);
    follow.mine(5);
    let text = follow.told();
    assert_has(&text, &["Own\nIN 3 COIN"]);
    assert_lacks(&text, &["trail ends", "now following"]);
}

#[test]
fn what_is_already_known_is_not_followed() {
    let mut follow = followed(&[A]);
    let world = follow.world();
    world.pay(1010, 11, WALLET, STRANGER, ETHER / 100);
    world.pay(1010, 12, WALLET, Address([0; 20]), ETHER / 100);
    world.pay(1010, 13, WALLET, USDT, ETHER / 100);
    // to itself
    world.transaction(1011, 14, WALLET, WALLET, ETHER / 100);
    world.move_coin(1011, WALLET, 0, 0, 1);
    world.pay(1012, 15, STRANGER, WALLET, ETHER / 100);
    follow.mine(8);
    let text = follow.told();
    assert_lacks(&text, &["now following", "not followed", "trail ends"]);
    assert_eq!(follow.follower.count(), 1);
}

#[test]
fn dust_is_not_followed_and_said() {
    let least = ETHER / 1000;
    for (coin, amount, line) in [
        (true, least - 1, "got less than 0.001 COIN"),
        (true, least, ""),
        (false, USDC - 1, "got less than 1 USDT"),
        (false, USDC, ""),
    ] {
        let mut follow = Follow::new(&[A]);
        if coin {
            follow.world().pay(1002, 1, WALLET, STRANGER, amount);
        } else {
            follow.world().pay_usdt(1002, 1, WALLET, STRANGER, amount);
        }
        follow.mine(5);
        let text = follow.told();
        assert_eq!(follow.follower.count(), usize::from(line.is_empty()));
        assert_has(&text, &[line]);
        assert_eq!(text.contains("not followed"), !line.is_empty(), "{text}");
    }
}

#[test]
fn a_transaction_that_failed_moved_nothing() {
    let mut follow = Follow::new(&[A]);
    follow.world().transaction(1002, 1, WALLET, STRANGER, ETHER);
    follow.world().move_coin(1002, WALLET, 0, 1000, 1);
    follow.world().fail(1);
    follow.mine(5);
    follow.setup.inbox.one();
    assert_eq!(follow.follower.count(), 0);
}

#[test]
fn a_token_that_somebody_else_moves_out_is_followed_to_a_wallet() {
    for contract in [false, true] {
        let mut follow = Follow::new(&[A]);
        let world = follow.world();
        let input = calldata(&[&WALLET.to_topic(), &THIRD.to_topic()]);
        world.call(1002, 1, FOURTH, USDT, 0, &input);
        let to = if contract { POOL } else { STRANGER };
        world.code(POOL, CODE);
        world.usdt_leaves(1002, 1, WALLET, to, 40 * USDC);
        // it got something in that block, but the wallet did not sign this
        world.usdt_of(THIRD, 1002, USDC);
        follow.mine(5);
        let text = follow.told();
        assert_eq!(text.contains(&following(STRANGER)), !contract, "{text}");
        assert_eq!(text.contains("trail ends here"), contract, "{text}");
        assert_lacks(&text, &[&following(THIRD)]);
    }
}

#[test]
fn a_coin_that_leaves_without_a_signature_is_said() {
    let mut follow = Follow::new(&[A]);
    follow.world().move_coin(1002, WALLET, 0, ETHER, 0);
    follow.mine(5);
    assert_has(
        &follow.told(),
        &["Main\ncoin left without a transaction of this wallet, its destination is not followed"],
    );
    follow.mine(5);
    follow.quiet();
}

#[test]
fn a_token_without_a_transfer_event_is_looked_for_by_its_contract() {
    let mut follow = Follow::new(&[A]);
    follow.set(Faults {
        refuses_logs: true,
        ..Faults::default()
    });
    let world = follow.world();
    world.transaction(1002, 1, FOURTH, ROUTER, 0);
    world.usdt_leaves(1002, 1, WALLET, STRANGER, 40 * USDC);
    follow.mine(5);
    let text = follow.told();
    assert_has(&text, &["no transfer event found", &following(STRANGER)]);
    // a followed wallet needs no query that is refused
    follow.world().transaction(1010, 2, FOURTH, ROUTER, 0);
    follow
        .world()
        .usdt_leaves(1010, 2, STRANGER, THIRD, 40 * USDC);
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    assert_has(&follow.told(), &["OUT 40 USDT", &following(THIRD)]);
}

#[test]
fn a_signed_payment_needs_no_logs_at_all() {
    let mut follow = Follow::new(&[A]);
    follow.set(Faults {
        empty_logs: true,
        ..Faults::default()
    });
    follow.world().pay_usdt(1002, 1, WALLET, STRANGER, USDC);
    follow.mine(5);
    assert_has(&follow.told(), &[&following(STRANGER)]);
    for _ in 0..12 {
        follow.mine(5);
    }
    let text = follow.told();
    assert_lacks(&text, &["could not be found"]);
}

fn no_transactions() -> Faults {
    Faults {
        no_transactions: true,
        ..Faults::default()
    }
}

#[test]
fn a_destination_that_cannot_be_found_yet_is_tried_again() {
    let mut follow = Follow::new(&[A]);
    follow.set(no_transactions());
    follow.world().pay(1002, 1, WALLET, STRANGER, 2 * ETHER);
    // before anybody knew the address
    follow.world().pay(1020, 2, STRANGER, THIRD, ETHER);
    follow.mine(5);
    assert_eq!(follow.rang, (true, false), "the alarm does not wait");
    assert_has(&follow.setup.inbox.one().text, &["OUT 2 COIN"]);
    for _ in 0..5 {
        follow.mine(5);
    }
    follow.quiet();
    follow.set(Faults::default());
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    let text = follow.told();
    assert_has(&text, &[&following(STRANGER), &following(THIRD)]);
}

#[test]
fn a_destination_that_is_never_found_is_said_once() {
    let mut follow = Follow::new(&[A]);
    follow.set(no_transactions());
    follow.world().pay(1002, 1, WALLET, STRANGER, 2 * ETHER);
    follow.mine(5);
    follow.setup.inbox.one();
    for _ in 0..8 {
        follow.mine(5);
    }
    follow.quiet();
    for _ in 0..12 {
        follow.mine(5);
        assert_eq!(follow.rang, (false, false));
    }
    let message = follow.setup.inbox.one();
    assert!(!message.silent);
    assert_has(
        &message.text,
        &["Main", "could not be found for 10 minutes", &hash(1)],
    );
    // nothing is left to ask for
    follow.set(Faults::default());
    follow.mine(5);
    follow.quiet();
    assert_eq!(follow.follower.count(), 0);
}

#[test]
fn a_nonce_without_a_transaction_does_not_hide_the_next_one() {
    let mut follow = Follow::new(&[A]);
    // as when somebody else brings in an authorization that the wallet signed
    follow.world().move_coin(1002, WALLET, 0, 0, 1);
    follow.world().pay(1002, 1, WALLET, STRANGER, ETHER);
    follow.world().pay(1003, 2, WALLET, THIRD, ETHER);
    follow.mine(5);
    assert_has(&follow.told(), &[&following(STRANGER), &following(THIRD)]);
    for _ in 0..12 {
        follow.mine(5);
    }
    let text = follow.setup.inbox.one().text;
    assert_has(&text, &["1 transaction ", "could not be found"]);
}

#[test]
fn many_payments_in_one_round_are_all_followed() {
    let mut follow = Follow::new(&[A]);
    for index in 0..8 {
        let to = numbered(index);
        let block = 1001 + index / 3;
        follow.world().pay(block, 1 + index, WALLET, to, ETHER / 10);
    }
    follow.mine(5);
    assert_eq!(follow.follower.count(), 8);
}

#[test]
fn without_history_the_current_balance_is_the_baseline_and_that_is_said() {
    let mut follow = Follow::new(&[A]);
    follow.set(Faults {
        history: Some(3),
        ..Faults::default()
    });
    follow.world().pay_usdt(1002, 1, WALLET, STRANGER, 5 * USDC);
    follow.mine(20);
    assert_has(
        &follow.told(),
        &[
            &following(STRANGER),
            "its moves before block 1020 are not known",
        ],
    );
    follow.mine(5);
    follow.quiet();
    follow.world().pay_usdt(1027, 2, STRANGER, THIRD, 5 * USDC);
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
}

#[test]
fn history_is_taken_from_any_endpoint_that_has_it() {
    let mut follow = Follow::new(&[A, B]);
    let pruned = Faults {
        history: Some(3),
        ..Faults::default()
    };
    follow.setup.world.set(B, pruned);
    follow.world().pay(1002, 1, WALLET, STRANGER, 2 * ETHER);
    follow.world().pay(1010, 2, STRANGER, THIRD, ETHER);
    follow.mine(20);
    assert_eq!(follow.rang, (true, true));
    let text = follow.told();
    assert_lacks(&text, &["not known"]);
    assert_has(&text, &[&following(THIRD)]);
}

#[test]
fn five_steps_are_followed_and_the_sixth_is_said() {
    let mut follow = Follow::new(&[A]);
    let mut from = WALLET;
    for step in 1..=6 {
        let to = numbered(step);
        follow.world().pay(1000 + step, step, from, to, ETHER);
        from = to;
    }
    follow.mine(10);
    let text = follow.told();
    assert_eq!(text.matches("now following").count(), 5, "{text}");
    assert_has(
        &text,
        &[&format!(
            "{from}: 6 steps from a watched wallet, only 5 are followed"
        )],
    );
    assert_eq!(follow.follower.count(), 5);
}

#[test]
fn fifty_wallets_are_followed_and_the_limit_is_said_once() {
    let mut follow = Follow::new(&[A]);
    follow.world().native(1000, 5 * ETHER, 1);
    for round in 0..3u64 {
        for index in 0..20u64 {
            let to = numbered(round * 20 + index);
            let block = 1001 + round * 10;
            follow
                .world()
                .pay(block, 1 + round * 20 + index, WALLET, to, ETHER / 100);
        }
        follow.mine(10);
    }
    assert_eq!(follow.follower.count(), 50);
    let messages = follow.setup.inbox.take();
    let limit = "50 wallets are followed, which is the most";
    assert_eq!(text(&messages).matches(limit).count(), 1);
    follow
        .world()
        .pay(1040, 99, WALLET, numbered(99), ETHER / 100);
    follow.mine(10);
    assert_lacks(&follow.told(), &[limit, "now following"]);
}

#[test]
fn a_followed_wallet_that_turns_busy_is_dropped_with_one_message() {
    let mut follow = followed(&[A]);
    follow.world().account(STRANGER, 1010, ETHER, 999);
    follow.mine(5);
    follow.told();
    assert_eq!(follow.follower.count(), 1);
    follow.world().pay(1015, 9, STRANGER, THIRD, ETHER / 2);
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    let text = follow.told();
    let line = format!("no longer following {STRANGER}");
    assert_has(&text, &["OUT 0.5 COIN", &following(THIRD), &line]);
    follow.world().account(STRANGER, 1020, 0, 1001);
    for _ in 0..12 {
        follow.mine(5);
    }
    assert_lacks(&follow.told(), &[&line, "OUT"]);
    assert_eq!(follow.follower.count(), 1, "only the new one");
}

#[test]
fn followed_wallets_that_cannot_be_read_change_nothing_for_the_watched_ones() {
    let mut follow = followed(&[A]);
    follow.set(Faults {
        busy_for: Some(STRANGER),
        ..Faults::default()
    });
    for round in 0..25 {
        let block = 1010 + 5 * round;
        follow.world().move_coin(block, WALLET, 1, 0, 0);
        follow.mine(5);
        assert_eq!(follow.rang, (true, false));
    }
    let messages = follow.setup.inbox.take();
    let (own, other): (Vec<&Message>, Vec<&Message>) = messages
        .iter()
        .partition(|message| message.text.contains("Main\nIN"));
    assert_eq!(own.len(), 25, "every round");
    assert_eq!(other.len(), 1, "{other:#?}");
    assert_has(
        &other[0].text,
        &[
            "test: not watching the followed wallets",
            "10 minutes",
            "rate limit",
        ],
    );
    // and goes on where it stopped
    follow.world().pay(1020, 3, STRANGER, THIRD, ETHER);
    follow.set(Faults::default());
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    assert_has(
        &follow.told(),
        &["watching the followed wallets again", "OUT 1 COIN"],
    );
}

#[test]
fn a_followed_wallet_without_time_waits_for_the_next_round() {
    let mut follow = followed(&[A]);
    follow.world().pay(1010, 3, STRANGER, THIRD, ETHER);
    follow.world().move_coin(1010, WALLET, 1, 0, 0);
    follow.setup.world.mine(5);
    follow.watch();
    let calls = follow.world().calls.borrow().len();
    follow.follow(Duration::ZERO);
    assert_eq!(follow.world().calls.borrow().len(), calls);
    assert_eq!(follow.rang, (true, false));
    follow.setup.inbox.one();
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
}

/// The calls, messages and alarms of the watched wallets alone.
fn watch_alone(follow_money: bool) -> (Vec<(String, &'static str)>, Vec<Message>, Vec<bool>) {
    let mut follow = Follow::new(&[A, B]);
    let mut calls = Vec::new();
    let mut messages = Vec::new();
    let mut alarms = Vec::new();
    follow.world().pay(1002, 1, WALLET, STRANGER, ETHER);
    follow.world().pay_usdt(1007, 2, WALLET, THIRD, 9 * USDC);
    follow.world().pay(1012, 3, STRANGER, THIRD, ETHER / 2);
    follow.world().transfer(1013, 4, SPAM, THIRD, WALLET, 5);
    for round in 0..20 {
        let down = Faults {
            down: (5..18).contains(&round),
            busy_for: Some(STRANGER),
            ..Faults::default()
        };
        follow.setup.world.set(A, down.clone());
        follow.setup.world.set(B, down);
        follow.setup.world.mine(5);
        follow.world().calls.borrow_mut().clear();
        follow.watch();
        calls.extend(follow.world().calls.take());
        messages.extend(follow.setup.inbox.take());
        alarms.push(follow.rang.0);
        if follow_money {
            follow.follow(Duration::from_secs(30));
            follow.setup.inbox.take();
        }
    }
    (calls, messages, alarms)
}

#[test]
fn the_watch_itself_is_the_same_with_and_without_following() {
    assert_eq!(watch_alone(true), watch_alone(false));
}

#[test]
fn following_nothing_asks_nothing() {
    let mut follow = Follow::new(&[A]);
    follow.setup.world.mine(5);
    follow.watch();
    let calls = follow.world().calls.borrow().len();
    follow.follow(Duration::from_secs(30));
    assert_eq!(follow.world().calls.borrow().len(), calls);
}

#[test]
fn a_quiet_round_of_followed_wallets_stays_small() {
    let mut follow = followed(&[A]);
    follow.setup.world.mine(5);
    follow.watch();
    follow.world().calls.borrow_mut().clear();
    follow.follow(Duration::from_secs(30));
    // chain and head, three balances, one log query in each direction and the head again
    assert_eq!(follow.world().calls.borrow().len(), 8);
}

#[test]
fn followed_wallets_are_read_from_another_endpoint_if_there_is_one() {
    let mut follow = followed(&[A, B]);
    follow.setup.world.mine(5);
    follow.watch();
    follow.world().calls.borrow_mut().clear();
    follow.follow(Duration::from_secs(30));
    assert_eq!(follow.world().count(A, "eth_getBalance"), 0);
    assert_eq!(follow.world().count(B, "eth_getBalance"), 1);
}

#[test]
fn a_message_that_telegram_refuses_is_neither_lost_nor_rung_again() {
    let mut follow = followed(&[A]);
    follow.world().pay(1010, 3, STRANGER, THIRD, ETHER);
    follow.setup.inbox.accept.set(Some(0));
    follow.mine(5);
    assert_eq!(follow.rang, (false, true), "the phone does not wait");
    assert!(!follow.follower.delivered());
    for _ in 0..3 {
        follow.mine(5);
        assert_eq!(follow.rang, (false, false));
    }
    follow.setup.inbox.accept.set(None);
    follow.round();
    let text = follow.told();
    assert_eq!(text.matches("OUT 1 COIN").count(), 1, "{text}");
    assert_has(&text, &[&following(THIRD)]);
}

#[test]
fn a_move_during_a_stop_is_told_and_rings() {
    let dir = TempDir::new("follow_stop");
    let mut follow = Follow::kept_in(&[A], &dir);
    fund(&mut follow);
    // no archive node is needed
    follow.set(Faults {
        history: Some(200),
        ..Faults::default()
    });
    follow.world().pay_usdt(5000, 3, STRANGER, THIRD, 50 * USDC);
    follow.setup.world.mine(10_000);
    follow.restart(watched(&[A]), &dir);
    follow.round();
    assert_eq!(follow.rang, (false, true));
    let text = follow.told();
    assert_has(&text, &["since block 1005", "OUT 50 USDT"]);
    assert_has(
        &text,
        &["token transfers of followed wallets in blocks 1006 to"],
    );

    follow.restart(watched(&[A]), &dir);
    follow.round();
    follow.mine(5);
    follow.quiet();
    assert_eq!(follow.rang, (false, false), "a restart repeats nothing");
}

#[test]
fn an_unresolved_destination_survives_a_restart() {
    let dir = TempDir::new("follow_lead");
    let mut follow = Follow::kept_in(&[A], &dir);
    follow.world().pay(1002, 1, WALLET, STRANGER, ETHER);
    follow.world().usdt_leaves(1003, 2, WALLET, THIRD, 5 * USDC);
    follow.world().transaction(1003, 2, FOURTH, ROUTER, 0);
    // stopped right after the message about the watched wallet
    follow.setup.world.mine(5);
    follow.watch();
    follow.setup.inbox.one();
    follow.restart(watched(&[A]), &dir);
    follow.mine(5);
    let text = follow.told();
    assert_has(&text, &[&following(STRANGER), &following(THIRD)]);
    assert_lacks(&text, &["OUT"]);
}

#[test]
fn a_restart_before_a_message_was_accepted_tells_and_rings_again() {
    let dir = TempDir::new("follow_undelivered");
    let mut follow = Follow::kept_in(&[A], &dir);
    fund(&mut follow);
    follow.world().pay(1010, 3, STRANGER, THIRD, ETHER);
    follow.setup.inbox.accept.set(Some(0));
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    follow.restart(watched(&[A]), &dir);
    follow.setup.inbox.accept.set(None);
    follow.round();
    assert_eq!(follow.rang, (false, true));
    let text = follow.told();
    assert_eq!(text.matches("OUT 1 COIN").count(), 1, "{text}");
    assert_eq!(text.matches(&following(THIRD)).count(), 1, "{text}");
    follow.restart(watched(&[A]), &dir);
    follow.mine(5);
    assert_eq!(follow.rang, (false, false));
    follow.quiet();
}

#[test]
fn a_followed_wallet_that_is_watched_later_is_reported_once() {
    let dir = TempDir::new("follow_promoted");
    let mut follow = Follow::kept_in(&[A], &dir);
    fund(&mut follow);
    let watch = format!("test:{WALLET}=Main,test:{STRANGER}=Second");
    let both = watched_list(&[A], &watch, &format!("test:{USDT}=USDT:6"));
    follow.setup.world.mine(200);
    follow.restart(both, &dir);
    follow.round();
    assert_eq!(follow.follower.count(), 0);
    follow.quiet();
    follow.world().pay(1210, 3, STRANGER, THIRD, ETHER);
    follow.mine(10);
    assert_eq!(follow.rang, (true, false));
    let text = follow.told();
    assert_eq!(text.matches("OUT 1 COIN").count(), 1, "{text}");
    assert_has(&text, &["Second\nOUT", &following(THIRD), "step 1"]);
}

#[test]
fn damaged_follow_data_costs_only_the_following() {
    type Damage = fn(&mut Value);
    let damages: [(&str, Damage); 4] = [
        ("it is damaged", |file| file["wallets"] = json!([{}])),
        ("it has another format", |file| file["format"] = json!(2)),
        ("it is of another chain", |file| file["chain_id"] = json!(8)),
        ("it is ahead of the chain", |file| {
            file["wallets"][0]["block"] = json!(u64::MAX);
        }),
    ];
    for (reason, damage) in damages {
        let dir = TempDir::new("follow_damaged");
        let mut follow = Follow::kept_in(&[A], &dir);
        fund(&mut follow);
        let path = dir.0.join("test.follow");
        let mut file = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        damage(&mut file);
        fs::write(&path, file.to_string()).unwrap();
        follow.world().move_coin(1500, WALLET, 0, ETHER / 2, 1);
        follow
            .world()
            .transaction(1500, 5, WALLET, FOURTH, ETHER / 2);
        follow.setup.world.mine(1000);
        follow.restart(watched(&[A]), &dir);
        follow.round();
        assert!(follow.rang.0, "{reason}");
        follow.round();
        let text = follow.told();
        let line = format!("cannot use the list of followed wallets, {reason}");
        assert_eq!(text.matches(&line).count(), 1, "{text}");
        assert_has(&text, &["Main\nOUT 0.5 COIN"]);
        for _ in 0..2 {
            follow.mine(5);
        }
        assert_eq!(follow.follower.count(), 1, "{reason}: starts again");
        follow.told();
        follow.restart(watched(&[A]), &dir);
        follow.mine(5);
        follow.quiet();
        assert_eq!(follow.follower.count(), 1, "{reason}: and is kept");
    }
}

/// Written by the version before there was anything to follow.
const OLD_STATE: &str = r#"{"accounts":{"0x1111111111111111111111111111111111111111":{"balance":
"0x4563918244f40000","nonce":1,"tokens":{"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa":"0x5f5e100"}}}
,"block":1000,"chain_id":7,"format":1,"reported":[["0x01",0,990]],"scanned":1000}"#;

#[test]
fn the_state_of_the_watched_wallets_keeps_its_format() {
    let dir = TempDir::new("follow_old_state");
    fs::write(dir.file(), OLD_STATE).unwrap();
    let mut follow = Follow::new(&[A]);
    follow.world().pay(1500, 1, WALLET, STRANGER, ETHER);
    follow.setup.world.mine(1000);
    follow.restart(watched(&[A]), &dir);
    follow.round();
    assert_eq!(follow.rang, (true, false));
    let text = follow.told();
    assert_has(
        &text,
        &["since block 1000", "OUT 1 COIN", &following(STRANGER)],
    );

    // what an older version reads is as it was
    let old: Value = serde_json::from_str(OLD_STATE).unwrap();
    let new = dir.read();
    let keys =
        |value: &Value| -> Vec<String> { value.as_object().unwrap().keys().cloned().collect() };
    assert_eq!(keys(&new), keys(&old));
    assert_eq!(new["format"], 1);
    let own = json!(WALLET.to_string());
    assert_eq!(keys(&new["accounts"]), [own.as_str().unwrap()]);

    // and without following nothing of it is used
    follow.world().pay(2010, 2, STRANGER, THIRD, ETHER);
    follow.setup.restart(watched(&[A]), &dir);
    follow.setup.world.mine(20);
    follow.watch();
    follow.quiet();
    assert!(!follow.rang.0);
}

#[test]
fn a_part_of_the_chain_itself_is_no_wallet() {
    let mut precompile = [0; 20];
    precompile[18] = 0x10;
    let mut follow = Follow::new(&[A]);
    follow
        .world()
        .pay(1002, 1, WALLET, Address(precompile), ETHER);
    follow.mine(5);
    assert_has(&follow.told(), &["the trail ends here"]);
    assert_eq!(follow.follower.count(), 0);
}

#[test]
fn transfers_that_stay_unreadable_are_warned_about_after_ten_minutes_of_following() {
    let mut follow = Follow::new(&[A]);
    for _ in 0..30 {
        follow.mine(5);
    }
    let block = follow.world().chain.borrow().head;
    follow.world().pay(block, 1, WALLET, STRANGER, ETHER);
    follow.set(logs_behind());
    follow.mine(5);
    follow.told();
    for _ in 0..8 {
        follow.mine(5);
    }
    follow.quiet();
    for _ in 0..12 {
        follow.mine(5);
    }
    let text = follow.told();
    let line = "test: token transfers of followed wallets unreadable for 10 minutes";
    assert_eq!(text.matches(line).count(), 1, "{text}");
    follow.set(Faults::default());
    follow.mine(5);
    let again = "token transfers of followed wallets are readable again";
    assert_has(&follow.told(), &[again]);
}

fn logs_behind() -> Faults {
    Faults {
        logs_behind: 100,
        ..Faults::default()
    }
}

#[test]
fn a_token_that_only_passed_through_shows_once_the_transfers_are_readable() {
    let mut follow = followed(&[A]);
    follow.set(logs_behind());
    let world = follow.world();
    world.usdt_of(FOURTH, 1000, 9 * USDC);
    for (seed, from, to) in [(5, FOURTH, STRANGER), (6, STRANGER, THIRD)] {
        world.transaction(1010, seed, FOURTH, ROUTER, 0);
        world.usdt_leaves(1010, seed, from, to, 9 * USDC);
    }
    follow.mine(5);
    follow.quiet();
    follow.set(Faults::default());
    follow.mine(5);
    assert_eq!(follow.rang, (false, true));
    assert_has(&follow.told(), &["OUT 9 USDT", &following(THIRD)]);
}

#[test]
fn the_funding_is_not_reported_when_older_transfers_are_read_again() {
    let mut follow = followed(&[A]);
    follow.set(logs_behind());
    follow.mine(5);
    follow.world().pay_usdt(1012, 5, WALLET, THIRD, 9 * USDC);
    follow.mine(5);
    assert_has(&follow.told(), &[&following(THIRD)]);
    follow.set(Faults::default());
    follow.mine(5);
    // the watch itself has the transfer now
    let text = follow.told();
    assert_lacks(&text, &["followed from", "now following"]);
}

#[test]
fn a_call_to_a_token_or_to_the_own_delegate_is_read_like_any_other() {
    let mut follow = Follow::new(&[A]);
    let input = calldata(&[&FOURTH.to_topic(), &THIRD.to_topic()]);
    let world = follow.world();
    // the wallet spends what somebody else allowed it to
    world.usdt_of(FOURTH, 1000, 9 * USDC);
    world.call(1002, 1, WALLET, USDT, 0, &input);
    world.move_coin(1002, WALLET, 0, 0, 1);
    world.usdt_leaves(1002, 1, FOURTH, THIRD, 9 * USDC);
    // and its own code sends coins
    let input = calldata(&[&STRANGER.to_topic()]);
    world.call(1003, 2, WALLET, WALLET, 0, &input);
    world.move_coin(1003, WALLET, 0, ETHER, 1);
    world.move_coin(1003, STRANGER, ETHER, 0, 0);
    follow.mine(5);
    assert_has(&follow.told(), &[&following(THIRD), &following(STRANGER)]);
}

#[test]
fn what_another_instance_found_during_the_start_is_not_lost() {
    let dir = TempDir::new("follow_overlap");
    let mut old = Follow::kept_in(&[A], &dir);
    let state = StateDir::open(dir.0.clone());
    let mut follower = Follower::new(&watched(&[A]), old.setup.now).keep_in(&state);
    let monitor = wallet_watch::monitor::Monitor::new(watched(&[A]), old.setup.now);
    let mut monitor = monitor.keep_in(&state);
    // the new instance cannot read anything yet, and the old one sees a payment and saves
    let down = Faults {
        down: true,
        ..Faults::default()
    };
    old.set(down);
    monitor.poll(old.world(), old.setup.now);
    follower.note(&mut monitor);
    old.set(Faults::default());
    old.world().pay(1002, 1, WALLET, STRANGER, ETHER);
    old.setup.world.mine(5);
    old.watch();
    old.told();
    (old.follower, old.setup.monitor) = (follower, monitor);
    old.mine(5);
    let text = old.told();
    assert_has(&text, &[&following(STRANGER)]);
}

/// Never answers before the time is up.
struct Hanging(std::cell::Cell<u32>);

impl Transport for Hanging {
    fn send(&self, _: &str, _: &[Call], timeout: Duration) -> Result<Vec<Result<Value>>> {
        self.0.set(self.0.get() + 1);
        std::thread::sleep(timeout);
        Err(Error::Transport("timeout".to_owned()))
    }
}

#[test]
fn hanging_endpoints_take_only_the_time_that_is_left() {
    let mut followers: Vec<Follower> = (0..3).map(|_| followed(&[A]).follower).collect();
    let hanging = Hanging(Default::default());
    let mut phones = Phones::new(Vec::new());
    let time = Duration::from_millis(300);
    let start = Instant::now();
    poll_all(&mut followers, &hanging, &mut phones, time, time);
    let took = start.elapsed();
    assert!(took >= time && took < time * 2, "{took:?}");
    assert_eq!(hanging.0.get(), 3, "each network has its turn");
}

/// Two watched wallets pay `STRANGER`, which pays `THIRD` in between. The one that pays last is the
/// first in the settings. `last` is the block of its payment. The other one can pay by way of a
/// contract.
fn funded_twice(last: u64, by_contract: bool) -> Follow {
    let mut follow = Follow::new(&[A]);
    let watch = format!("test:{WALLET}=First,test:{FOURTH}=Second");
    let watched = watched_list(&[A], &watch, &format!("test:{USDT}=USDT:6"));
    follow.follower = Follower::new(&watched, follow.setup.now);
    follow.setup.monitor = wallet_watch::monitor::Monitor::new(watched, follow.setup.now);
    follow.world().account(FOURTH, 900, 5 * ETHER, 1);
    follow.round();
    follow.quiet();
    let world = follow.world();
    if by_contract {
        world.code(ROUTER, CODE);
        let input = calldata(&[&STRANGER.to_topic()]);
        world.call(1001, 1, FOURTH, ROUTER, 2 * ETHER, &input);
        world.move_coin(1001, FOURTH, 0, 2 * ETHER, 1);
        world.move_coin(1001, STRANGER, 2 * ETHER, 0, 0);
    } else {
        world.pay(1001, 1, FOURTH, STRANGER, 2 * ETHER);
    }
    world.pay(1002, 2, STRANGER, THIRD, ETHER);
    world.pay(last, 3, WALLET, STRANGER, ETHER);
    follow
}

#[test]
fn the_earliest_of_two_fundings_in_a_round_is_the_baseline() {
    // in the newest block of the round, too
    for (last, by_contract) in [(1003, false), (1005, false), (1003, true)] {
        let mut follow = funded_twice(last, by_contract);
        follow.mine(5);
        assert_eq!(follow.rang, (true, true), "{last}");
        let text = follow.told();
        assert_has(&text, &["followed from First, step 1", &hash(2)]);
        assert_has(&text, &[&following(THIRD)]);
        assert_eq!(text.matches(&following(STRANGER)).count(), 1, "{text}");
        assert_lacks(&text, &["trail ends"]);
        assert_eq!(follow.follower.count(), 2);
        follow.mine(5);
        follow.quiet();
        assert_eq!(follow.rang, (false, false));
    }
}

#[test]
fn dust_from_before_the_funding_changes_nothing() {
    let mut follow = funded_twice(1003, false);
    // the earlier payment is not worth following, so what came after it is not either
    follow
        .world()
        .chain
        .borrow_mut()
        .replace_value(1, ETHER / 5000);
    follow.mine(5);
    assert_eq!(follow.rang, (true, false));
    let text = follow.told();
    assert_has(&text, &[&following(STRANGER)]);
    assert_lacks(&text, &["not followed", &following(THIRD)]);
}

#[test]
fn an_earlier_funding_found_later_does_not_ring_again() {
    let mut follow = Follow::new(&[A]);
    let world = follow.world();
    world.transaction(1001, 1, FOURTH, ROUTER, 0);
    world.move_coin(1001, STRANGER, ETHER, 0, 0);
    world.usdt_leaves(1001, 1, WALLET, STRANGER, 9 * USDC);
    world.pay(1002, 2, STRANGER, THIRD, ETHER / 2);
    world.pay(1003, 3, WALLET, STRANGER, ETHER);
    // the transfer of the first one cannot be read, the payment can
    follow.set(Faults {
        empty_logs: true,
        ..Faults::default()
    });
    follow.mine(5);
    assert_eq!(follow.rang, (true, false));
    assert_has(&follow.told(), &[&following(STRANGER)]);
    follow.mine(5);
    follow.quiet();
    follow.set(Faults::default());
    for _ in 0..3 {
        follow.mine(5);
        assert!(!follow.rang.1);
    }
    let text = follow.told();
    assert_lacks(&text, &["now following", "followed from"]);
    assert_eq!(follow.follower.count(), 1);
}

#[test]
fn networks_without_followed_wallets_take_no_time_from_the_others() {
    let mut followers: Vec<Follower> = (0..4).map(|_| Follow::new(&[A]).follower).collect();
    // one with a message that waits is not read either
    let mut waiting = followed(&[A]);
    waiting.world().pay(1010, 3, STRANGER, THIRD, ETHER);
    waiting.setup.inbox.accept.set(Some(0));
    waiting.mine(5);
    assert!(!waiting.follower.delivered());
    followers.push(waiting.follower);
    followers.insert(1, followed(&[A]).follower);
    let hanging = Hanging(Default::default());
    let mut phones = Phones::new(Vec::new());
    let time = Duration::from_millis(300);
    let start = Instant::now();
    poll_all(&mut followers, &hanging, &mut phones, time, time);
    let took = start.elapsed();
    assert!(took >= time, "{took:?}");
    assert_eq!(hanging.0.get(), 1);
}

#[test]
fn the_file_of_a_quiet_list_is_kept_fresh_after_a_restart() {
    let dir = TempDir::new("follow_quiet");
    let mut follow = Follow::kept_in(&[A], &dir);
    fund(&mut follow);
    let scanned = || {
        let file = fs::read(dir.0.join("test.follow")).unwrap();
        let file: Value = serde_json::from_slice(&file).unwrap();
        file["wallets"][0]["scanned"].as_u64().unwrap()
    };
    follow.restart(watched(&[A]), &dir);
    let before = scanned();
    for _ in 0..7 {
        follow.mine(200);
    }
    assert!(scanned() >= before + 1000, "{before} {}", scanned());
    follow.restart(watched(&[A]), &dir);
    follow.mine(200);
    follow.quiet();
}

/// Answers like the world, but never comes back from some calls.
struct Stuck<'a> {
    world: &'a World,
    on: fn(&Call) -> bool,
    since: std::cell::Cell<Option<Instant>>,
}

impl Transport for Stuck<'_> {
    fn send(&self, url: &str, calls: &[Call], timeout: Duration) -> Result<Vec<Result<Value>>> {
        if !calls.iter().any(self.on) {
            return self.world.send(url, calls, timeout);
        }
        self.since.set(self.since.get().or(Some(Instant::now())));
        std::thread::sleep(timeout);
        Err(Error::Transport("timeout".to_owned()))
    }
}

/// Accepts one push and tells when it came.
fn phone() -> (Phones, Receiver<Instant>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", server.local_addr().unwrap());
    let settings = BarkSettings {
        token: "not-a-real-key".to_owned(),
        name: None,
    };
    let (tell, rang) = channel();
    std::thread::spawn(move || {
        let (mut connection, _) = server.accept().unwrap();
        let at = Instant::now();
        let mut request = Vec::new();
        while !request.ends_with(b"}") {
            let mut byte = [0];
            connection.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let reply = r#"{"code":200}"#;
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", reply.len());
        connection.write_all((head + reply).as_bytes()).unwrap();
        tell.send(at).unwrap();
    });
    (Phones::new(vec![Bark::new(&api, settings)]), rang)
}

#[test]
fn a_ring_does_not_wait_for_what_is_looked_up_about_the_move() {
    // the transfers, the links of the message, and the destination
    let stuck: [fn(&Call) -> bool; 3] = [
        |call| call.method == "eth_getLogs",
        |call| call.method == "eth_getBlockByNumber",
        |call| call.method == "eth_getTransactionByHash",
    ];
    for (index, on) in stuck.into_iter().enumerate() {
        let mut follow = followed(&[A]);
        follow.world().pay(1010, 3, STRANGER, THIRD, ETHER);
        follow.setup.world.mine(5);
        rings_before_it_is_stuck(&mut follow, on, index);
        assert_has(&follow.told(), &["OUT 1 COIN"]);
    }
}

#[test]
fn a_ring_for_a_later_hop_does_not_wait_either() {
    let mut follow = Follow::new(&[A]);
    follow.world().pay(1001, 1, WALLET, STRANGER, 2 * ETHER);
    follow.world().pay(1002, 2, STRANGER, THIRD, ETHER);
    follow.setup.world.mine(5);
    follow.watch();
    follow.told();
    // where the first payment went is found, and the second one hangs
    let second =
        |call: &Call| call.method == "eth_getTransactionByHash" && call.params[0] == json!(hash(2));
    rings_before_it_is_stuck(&mut follow, second, 0);
    assert_has(&follow.told(), &[&following(STRANGER), "OUT 1 COIN"]);
}

#[test]
fn a_ring_does_not_wait_for_the_other_payments_of_the_round() {
    let mut follow = Follow::new(&[A]);
    follow.world().pay(1001, 1, WALLET, STRANGER, 2 * ETHER);
    follow.world().pay(1002, 2, STRANGER, THIRD, ETHER);
    follow.world().pay(1003, 3, WALLET, FOURTH, ETHER);
    follow.setup.world.mine(5);
    follow.watch();
    follow.told();
    let last =
        |call: &Call| call.method == "eth_getTransactionByHash" && call.params[0] == json!(hash(3));
    rings_before_it_is_stuck(&mut follow, last, 0);
    assert_has(&follow.told(), &[&following(STRANGER), "OUT 1 COIN"]);
    // the rest comes with the next round, and does not ring for the same again
    follow.mine(5);
    assert_eq!(follow.rang, (false, false));
    let text = follow.told();
    assert_has(&text, &[&following(THIRD), &following(FOURTH)]);
    assert_lacks(&text, &["OUT 1 COIN"]);
}

/// Looks once at the followed wallets, with little time, and delivers.
fn rings_before_it_is_stuck(follow: &mut Follow, on: fn(&Call) -> bool, case: usize) {
    let (mut phones, rang) = phone();
    let stuck = Stuck {
        world: &follow.setup.world,
        on,
        since: Default::default(),
    };
    let (time, round_left) = (Duration::from_millis(500), Duration::from_secs(60));
    let followers = std::slice::from_mut(&mut follow.follower);
    poll_all(followers, &stuck, &mut phones, time, round_left);
    let rang = rang.recv_timeout(Duration::from_secs(1));
    let (rang, stuck) = (rang.expect("no ring"), stuck.since.get().unwrap());
    assert!(rang < stuck, "case {case}: {:?} late", rang - stuck);
    // one ring, and the next one is not due before its time
    assert!(phones.due_in(Instant::now()).unwrap() > Duration::from_secs(30));
    follow.follower.deliver(&follow.setup.inbox).unwrap();
}

#[test]
fn one_move_rings_once() {
    // it shows when the wallet is found, when it is compared, and by its transfer
    let mut follow = Follow::new(&[A]);
    follow.world().pay_usdt(1001, 1, WALLET, STRANGER, 9 * USDC);
    follow.world().pay_usdt(1002, 2, STRANGER, THIRD, 9 * USDC);
    follow.setup.world.mine(5);
    follow.watch();
    let Setup { world, now, .. } = &follow.setup;
    let mut rings = 0;
    let deadline = Instant::now() + Duration::from_secs(30);
    let follower = &mut follow.follower;
    follower.poll(world, *now, deadline, &mut || rings += 1);
    assert_eq!(rings, 1);
}
