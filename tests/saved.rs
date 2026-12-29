//! What a watch knows after a stop, with and without saved state.

mod common;

use std::collections::HashMap;
use std::fs;
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;
use wallet_watch::amount::U256;
use wallet_watch::saved::{Saved, SavedAccount, StateDir};

/// Blocks of a stop of many hours. The look-back is 100.
const LONG: u64 = 10_000;

/// A watch with saved state, whose first round is over.
fn started(urls: &[&str], dir: &TempDir) -> Setup {
    let mut setup = Setup::new(urls);
    setup.restart(watched(urls), dir);
    setup.round();
    setup.inbox.none();
    setup
}

/// An endpoint that keeps the state of its newest blocks only.
fn no_archive(history: u64) -> Faults {
    Faults {
        history: Some(history),
        ..Faults::default()
    }
}

fn assert_has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
}

type Change = fn(&World);

#[test]
fn a_move_during_a_long_stop_is_told_and_rings() {
    let changes: [(&str, Change); 3] = [
        ("OUT 2 COIN, balance 3 COIN", |world| {
            world.native(9000, 3 * ETHER, 2);
        }),
        ("nonce 1 -> 2, balance unchanged", |world| {
            world.native(9000, 5 * ETHER, 2);
        }),
        ("OUT 30 USDT, balance 70 USDT", |world| {
            world.usdt(9000, 70_000_000);
        }),
    ];
    for (expected, change) in changes {
        for keeps_state in [true, false] {
            let dir = TempDir::new("long_stop");
            let mut setup = started(&[A], &dir);
            setup.world.set(A, no_archive(10));
            change(&setup.world);
            setup.world.mine(LONG);
            if keeps_state {
                setup.restart(watched(&[A]), &dir);
            } else {
                setup.monitor = wallet_watch::monitor::Monitor::new(watched(&[A]), setup.now);
            }
            setup.round();
            assert_eq!(setup.monitor.take_alarm(), keeps_state, "{expected}");
            let messages = setup.inbox.take();
            if !keeps_state {
                assert!(messages.is_empty(), "{messages:#?}");
                continue;
            }
            let message = messages.last().unwrap();
            assert!(!message.silent);
            let since = "just started, this happened since block 1000";
            assert_has(&message.text, &[expected, since]);
            for _ in 0..5 {
                setup.world.mine(5);
                setup.round();
            }
            setup.inbox.none();
            assert!(!setup.monitor.take_alarm());
        }
    }
}

#[test]
fn a_transaction_the_endpoint_still_has_is_linked_after_a_long_stop() {
    let dir = TempDir::new("recent_link");
    let mut setup = started(&[A], &dir);
    setup.world.set(A, no_archive(110));
    let block = 1003 + 5000 - 50;
    setup.world.transaction(block, 1, WALLET, STRANGER, ETHER);
    setup.world.native(block, 4 * ETHER, 2);
    setup.world.mine(5000);
    setup.restart(watched(&[A]), &dir);
    setup.round();
    assert_has(&setup.inbox.one().text, &["OUT 1 COIN", &hash(1)]);
}

#[test]
fn a_restart_repeats_nothing() {
    let dir = TempDir::new("no_repeats");
    let mut setup = started(&[A], &dir);
    setup.world.native(1002, 6 * ETHER, 1);
    setup
        .world
        .transfer(1003, 1, USDT, STRANGER, WALLET, 1_000_000);
    setup.world.usdt(1003, 101_000_000);
    setup.world.transfer(1003, 2, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(5);
    setup.round();
    setup.inbox.one();
    assert!(setup.monitor.take_alarm());
    for _ in 0..3 {
        // the block may still be the saved one
        setup.restart(watched(&[A]), &dir);
        setup.round();
        assert_has(&setup.monitor.balances(), &["6 COIN, 101 USDT"]);
        assert!(!setup.monitor.take_alarm());
        setup.world.mine(5);
        setup.round();
        assert!(!setup.monitor.take_alarm());
    }
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_restart_with_damaged_state_but_no_movement_never_rings() {
    let dir = TempDir::new("damaged_quiet");
    let mut setup = started(&[A], &dir);
    fs::write(dir.file(), "").unwrap();
    setup.world.mine(5);
    setup.restart(watched(&[A]), &dir);
    setup.round();
    assert_has(&setup.inbox.one().text, &["cannot use the saved state"]);
    assert!(!setup.monitor.take_alarm());

    setup.world.mine(5);
    setup.round();
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_restart_before_the_message_was_accepted_tells_and_rings_again() {
    let dir = TempDir::new("undelivered");
    let mut setup = started(&[A], &dir);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.inbox.accept.set(Some(0));
    setup.round();
    assert!(setup.monitor.take_alarm());
    setup.world.mine(LONG);
    setup.restart(watched(&[A]), &dir);
    setup.inbox.accept.set(None);
    setup.round();
    assert!(setup.monitor.take_alarm());
    let messages = setup.inbox.take();
    assert_has(&messages.last().unwrap().text, &["IN 1 COIN"]);
}

#[test]
fn changed_settings_are_matched_by_address() {
    let dir = TempDir::new("changed_settings");
    let one = format!("test:{WALLET}=Main,test:{STRANGER}=Gone");
    let mut setup = Setup::new(&[A]);
    let other_token = "0xcccccccccccccccccccccccccccccccccccccccc";
    let tokens = format!("test:{other_token}=OLD:1,test:{USDT}=USDT:6");
    setup.restart(watched_list(&[A], &one, &tokens), &dir);
    setup.round();
    setup.inbox.none();

    setup.world.native(1500, 4 * ETHER, 2);
    setup.world.usdt(1500, 70_000_000);
    setup.world.mine(1000);
    let two = format!("test:{SECOND}=New,test:{WALLET}=Main");
    let tokens = format!("test:{USDT}=USDT:6,test:{SPAM}=NEW:2");
    setup.restart(watched_list(&[A], &two, &tokens), &dir);
    setup.round();
    let text = setup.inbox.one().text;
    assert_has(&text, &["Main\nOUT 1 COIN", "OUT 30 USDT"]);
    assert!(!text.contains("New\n") && !text.contains("NEW"), "{text}");
}

#[test]
fn a_new_wallet_is_looked_back_for_and_not_further() {
    let dir = TempDir::new("new_wallet");
    let old = format!("test:{SECOND}=Old");
    let tokens = format!("test:{USDT}=USDT:6");
    let mut setup = Setup::new(&[A]);
    setup.restart(watched_list(&[A], &old, &tokens), &dir);
    setup.round();

    // long before the look-back of the new wallet, and part of its balance then
    setup.world.native(1100, 9 * ETHER, 1);
    setup
        .world
        .transfer(1100, 1, USDT, STRANGER, WALLET, 1_000_000);
    setup.world.usdt(1100, 101_000_000);
    setup.world.transfer(1101, 2, SPAM, STRANGER, WALLET, 1);
    setup.world.transfer(1102, 3, SPAM, STRANGER, SECOND, 1);
    setup.world.mine(1000);
    // within it
    setup.world.transaction(1950, 4, WALLET, STRANGER, ETHER);
    setup.world.native(1950, 8 * ETHER, 2);
    setup
        .world
        .transfer(1951, 5, USDT, WALLET, STRANGER, 21_000_000);
    setup.world.usdt(1951, 80_000_000);
    let both = format!("test:{SECOND}=Old,test:{WALLET}=New");
    setup.restart(watched_list(&[A], &both, &tokens), &dir);
    setup.round();
    let text = setup.inbox.one().text;
    let expected = ["New\nOUT 1 COIN", &hash(4), "OUT 21 USDT", &hash(5)];
    assert_has(&text, &expected);
    assert_has(&text, &["Old\nunknown token", &hash(3)]);
    assert!(!text.contains(&hash(1)) && !text.contains(&hash(2)));
    assert!(!text.contains("no transfer event"), "{text}");
}

#[test]
fn a_new_wallet_does_not_hold_up_the_others() {
    let dir = TempDir::new("new_wallet_failing");
    let mut setup = started(&[A], &dir);
    let busy = Faults {
        history_error: Some("rate limit exceeded"),
        ..no_archive(10)
    };
    setup.world.set(A, busy);
    setup.world.native(1500, 4 * ETHER, 2);
    setup.world.mine(1000);
    let both = format!("test:{WALLET}=Main,test:{SECOND}=New");
    setup.restart(watched_list(&[A], &both, ""), &dir);
    setup.round();
    let messages = setup.inbox.take();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert_has(
        &messages[0].text,
        &["new wallets", "block 2000", "rate limit"],
    );
    assert_has(&messages[1].text, &["Main\nOUT 1 COIN"]);
}

#[test]
fn transfers_of_a_long_stop_are_read_as_far_as_is_reasonable() {
    let dir = TempDir::new("log_limit");
    let mut setup = started(&[A], &dir);
    setup.world.transfer(3000, 1, SPAM, WALLET, STRANGER, 1);
    setup.world.transfer(5000, 2, SPAM, WALLET, STRANGER, 1);
    setup.world.mine(LONG);
    setup.world.calls.borrow_mut().clear();
    setup.restart(watched(&[A]), &dir);
    setup.round();
    let messages = setup.inbox.take();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert_eq!(
        messages[0].text,
        "test: token transfers in blocks 1001 to 3800 were not checked, the service was stopped \
         for too long. Coin and TOKENS balances were"
    );
    assert_has(&messages[1].text, &[&hash(2)]);
    assert!(setup.world.count(A, "eth_getLogs") / 2 <= 10);
    assert!(!setup.monitor.take_alarm());
    // said once
    setup.world.mine(5);
    setup.restart(watched(&[A]), &dir);
    setup.round();
    setup.inbox.none();
}

#[test]
fn old_transfers_that_no_endpoint_has_do_not_hold_up_new_ones() {
    let faults = [
        Faults {
            log_history: Some(250),
            ..Faults::default()
        },
        Faults {
            busy_before: Some(3000),
            ..Faults::default()
        },
    ];
    for faults in faults {
        let dir = TempDir::new("pruned_logs");
        let mut setup = started(&[A], &dir);
        setup.world.set(A, faults);
        setup.world.mine(3000);
        setup.restart(watched(&[A]), &dir);
        for _ in 0..10 {
            setup.world.mine(5);
            setup.round();
        }
        setup.inbox.none();
        let new = setup.world.chain.borrow().head;
        setup.world.transfer(new, 1, SPAM, STRANGER, WALLET, 1);
        setup.world.calls.borrow_mut().clear();
        for _ in 0..3 {
            setup.world.mine(5);
            setup.round();
        }
        let messages = setup.inbox.take();
        assert_eq!(messages.len(), 2, "{messages:#?}");
        let lost = ["blocks 1001 to 3", "not checked, no endpoint has them"];
        assert_has(&messages[0].text, &lost);
        assert_has(&messages[1].text, &[&hash(1)]);
        let queries = setup.world.count(A, "eth_getLogs") / 2;
        assert!(queries <= 20, "{queries} queries in 3 rounds");
        for _ in 0..15 {
            setup.world.mine(5);
            setup.round();
        }
        setup.inbox.none();
    }
}

/// Breaks the file with `damage`, and expects one warning and the look-back of a watch without
/// saved state, also from the runs after it.
fn assert_falls_back(name: &str, reason: &str, damage: impl Fn(&TempDir)) {
    let dir = TempDir::new(name);
    let mut setup = started(&[A], &dir);
    damage(&dir);
    setup.world.mine(1000);
    setup.world.native(1500, 9 * ETHER, 1);
    setup.world.native(1950, 8 * ETHER, 2);
    setup.restart(watched(&[A]), &dir);
    setup.round();
    let messages = setup.inbox.take();
    assert_eq!(messages.len(), 2, "{name}: {messages:#?}");
    assert_eq!(
        messages[0].text,
        format!(
            "test: cannot use the saved state, {reason}. Moves made while the service was stopped \
             may be missing"
        )
    );
    assert_has(&messages[1].text, &["OUT 1 COIN, balance 8 COIN"]);

    setup.world.native(2500, 7 * ETHER, 3);
    setup.world.mine(1000);
    setup.restart(watched(&[A]), &dir);
    setup.round();
    assert_has(&setup.inbox.one().text, &["since block 2000", "OUT 1 COIN"]);
}

#[test]
fn a_file_that_cannot_be_used_is_warned_about_and_replaced() {
    let edit = |dir: &TempDir, name: &str, value: serde_json::Value| {
        let mut state = dir.read();
        state[name] = value;
        fs::write(dir.file(), state.to_string()).unwrap();
    };
    assert_falls_back("cut_off", "it is damaged", |dir| {
        let text = fs::read(dir.file()).unwrap();
        fs::write(dir.file(), &text[..text.len() / 2]).unwrap();
    });
    assert_falls_back("empty", "it is damaged", |dir| {
        fs::write(dir.file(), "").unwrap();
    });
    assert_falls_back("no_accounts", "it is damaged", |dir| {
        edit(dir, "accounts", json!({"0x11": {}}));
    });
    assert_falls_back("bad_scan", "it is damaged", |dir| {
        edit(dir, "scanned", json!(u64::MAX));
    });
    assert_falls_back("format", "it has another format", |dir| {
        edit(dir, "format", json!(0));
    });
    assert_falls_back("chain", "it is of another chain", |dir| {
        edit(dir, "chain_id", json!(8));
    });
    for block in [10_000, u64::MAX] {
        assert_falls_back("future", "it is ahead of the chain", |dir| {
            edit(dir, "block", json!(block));
        });
    }
}

#[test]
fn an_endpoint_that_is_behind_the_saved_block_is_waited_for() {
    let dir = TempDir::new("behind");
    let mut setup = started(&[A], &dir);
    let behind = Faults {
        behind: 20,
        ..Faults::default()
    };
    setup.world.set(A, behind);
    setup.restart(watched(&[A]), &dir);
    setup.round();
    assert!(setup.monitor.has_state());
    setup.inbox.none();
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.world.set(A, Faults::default());
    setup.round();
    assert_has(&setup.inbox.one().text, &["since block 1000", "IN 1 COIN"]);
}

#[test]
fn a_stuck_endpoint_is_no_reason_to_give_up_the_saved_state() {
    let dir = TempDir::new("stuck");
    let mut setup = started(&[A, B], &dir);
    let stuck = Faults {
        behind: 1000,
        ..Faults::default()
    };
    setup.world.set(A, stuck);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(500);
    setup.restart(watched(&[A, B]), &dir);
    setup.round();
    assert_has(&setup.inbox.one().text, &["since block 1000", "IN 1 COIN"]);
}

#[test]
fn a_directory_that_cannot_be_written_does_not_stop_the_watch() {
    let dir = TempDir::new("missing");
    assert_eq!(
        StateDir::open(dir.0.clone()).describe(),
        "saved state: on, nothing saved yet"
    );
    fs::remove_dir(&dir.0).unwrap();
    let missing = StateDir::open(dir.0.clone());
    assert!(!missing.is_working());
    assert_has(
        &missing.describe(),
        &["saved state: NOT working, No such file"],
    );
    let mut setup = started(&[A], &dir);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one().text, &["IN 1 COIN"]);

    // it is used as soon as it is there
    fs::create_dir(&dir.0).unwrap();
    setup.world.mine(5);
    setup.round();
    assert_eq!(dir.read()["block"], 1010);
    assert_eq!(StateDir::open(dir.0.clone()).describe(), "saved state: on");
}

#[test]
fn a_quiet_watch_writes_every_few_minutes_only() {
    let dir = TempDir::new("quiet");
    let mut setup = started(&[A], &dir);
    let mut blocks = Vec::new();
    for _ in 0..10 {
        setup.world.mine(5);
        setup.round();
        blocks.push(dir.read()["block"].as_u64().unwrap());
    }
    blocks.dedup();
    assert_eq!(blocks, [1000, 1025, 1050]);
    setup.world.native(1055, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    assert_eq!(dir.read()["block"], 1055);
}

fn saved(block: u64) -> Saved {
    let account = SavedAccount {
        balance: U256::MAX,
        nonce: block,
        tokens: HashMap::from([(USDT, U256::from(block))]),
    };
    Saved {
        chain_id: CHAIN_ID,
        block,
        scanned: block - 1,
        accounts: HashMap::from([(WALLET, account)]),
        reported: HashMap::from([((hash(1), 2), block - 3)]),
    }
}

#[test]
fn an_older_instance_does_not_overwrite_a_newer_one() {
    let dir = TempDir::new("two_instances");
    let open = || StateDir::open(dir.0.clone()).file("test");
    let (mut old, mut new) = (open(), open());
    let now = Instant::now();
    assert_eq!(new.load(), Ok(None));
    old.save(saved(10), now);
    new.save(saved(20), now);
    assert_eq!(old.load(), Ok(Some(saved(20))));
    old.save(saved(15), now);
    assert_eq!(new.load(), Ok(Some(saved(20))));
    // and goes on once it has caught up
    old.save(saved(21), now);
    assert_eq!(new.load(), Ok(Some(saved(21))));
}

#[test]
fn instances_that_write_at_once_leave_the_newest_state() {
    let dir = TempDir::new("at_once");
    std::thread::scope(|scope| {
        for offset in 0..4 {
            let mut file = StateDir::open(dir.0.clone()).file("test");
            scope.spawn(move || {
                let mut highest = 0;
                for step in 1..50 {
                    let now = Instant::now() + Duration::from_secs(step * 1000);
                    file.save(saved(step * 10 + offset), now);
                    // nothing is there yet while another one writes the first state
                    let block = file.load().unwrap().map_or(0, |saved| saved.block);
                    assert!(block >= highest, "{block} after {highest}");
                    highest = block;
                }
            });
        }
    });
}
