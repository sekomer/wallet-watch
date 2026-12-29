//! The behaviour of one network's watch, round by round, against a chain in memory.

mod common;

use std::time::Duration;

use common::*;
use wallet_watch::telegram::Message;

fn assert_has(message: &Message, parts: &[&str]) {
    for part in parts {
        assert!(
            message.text.contains(part),
            "no {part:?} in:\n{}",
            message.text
        );
    }
}

/// A monitor whose first round is over.
fn started(urls: &[&str]) -> Setup {
    let mut setup = Setup::new(urls);
    setup.round();
    setup.inbox.none();
    assert!(setup.monitor.has_state());
    setup
}

#[test]
fn a_quiet_wallet_sends_nothing() {
    let mut setup = started(&[A]);
    for _ in 0..5 {
        setup.world.mine(5);
        setup.round();
    }
    setup.inbox.none();
    assert_has(
        &Message {
            text: setup.monitor.balances(),
            silent: false,
        },
        &["test, block 1025", "Main 0x1111", ": 5 COIN, 100 USDT"],
    );
}

#[test]
fn an_outgoing_payment_waits_until_the_block_is_three_deep() {
    let mut setup = started(&[A]);
    setup.world.transaction(1003, 1, WALLET, STRANGER, ETHER);
    setup.world.native(1003, 4 * ETHER, 2);
    setup.world.mine(2);
    setup.round();
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());

    setup.world.mine(1);
    setup.round();
    let message = setup.inbox.one();
    assert!(!message.silent);
    assert_has(&message, &["OUT 1 COIN, balance 4 COIN", &hash(1)]);
    assert!(setup.monitor.take_alarm());

    setup.world.mine(5);
    setup.round();
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_tip_movement_that_disappears_before_the_margin_does_not_ring() {
    let mut setup = started(&[A]);
    setup.world.native(1003, 4 * ETHER, 2);
    setup.world.mine(2);
    setup.round();
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());

    // A competing branch replaces the tentative block with the original wallet state.
    setup.world.native(1003, 5 * ETHER, 1);
    setup.world.mine(1);
    setup.round();
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_removed_token_log_is_not_reported() {
    let mut setup = started(&[A]);
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 12345);
    setup.world.chain.borrow_mut().logs[0].1["removed"] = serde_json::json!(true);
    setup.world.mine(5);
    setup.round();
    setup.inbox.none();
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn an_outgoing_payment_is_reported_with_its_transaction() {
    let mut setup = started(&[A]);
    setup
        .world
        .transaction(1002, 1, WALLET, STRANGER, 2 * ETHER);
    setup.world.native(1002, 3 * ETHER, 2);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert!(!message.silent);
    assert_has(
        &message,
        &[
            "Main\nOUT 2 COIN, balance 3 COIN",
            &format!("to {STRANGER}\nhttps://scan.example/tx/{}", hash(1)),
            &format!("wallet: https://scan.example/address/{WALLET}"),
        ],
    );
    setup.world.mine(5);
    setup.round();
    setup.inbox.none();
}

#[test]
fn several_payments_in_one_round_are_all_found() {
    let mut setup = started(&[A]);
    setup.world.transaction(1002, 1, STRANGER, WALLET, ETHER);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.transaction(1040, 2, WALLET, STRANGER, ETHER);
    setup.world.native(1040, 5 * ETHER, 2);
    setup.world.mine(100);
    setup.round();
    let message = setup.inbox.one();
    // the balance ended where it began: only the nonce tells
    assert_has(
        &message,
        &[
            "nonce 1 -> 2, balance unchanged at 5 COIN",
            &hash(1),
            &hash(2),
        ],
    );
}

#[test]
fn an_internal_transfer_is_reported_with_its_block() {
    let mut setup = started(&[A]);
    setup.world.native(1003, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    assert_has(
        &setup.inbox.one(),
        &[
            "IN 1 COIN, balance 6 COIN",
            "https://scan.example/block/1003",
        ],
    );
}

#[test]
fn a_failed_lookup_never_holds_back_the_alert() {
    let mut setup = started(&[A]);
    let faults = Faults {
        history: Some(4),
        no_blocks: true,
        ..Faults::default()
    };
    setup.world.set(A, faults);
    setup.world.native(1003, 6 * ETHER, 1);
    setup.world.mine(100);
    setup.round();
    assert_has(&setup.inbox.one(), &["IN 1 COIN, balance 6 COIN"]);
}

#[test]
fn a_known_token_transfer_is_loud() {
    let mut setup = started(&[A]);
    setup
        .world
        .transfer(1002, 1, USDT, WALLET, STRANGER, 30_000_000);
    setup.world.usdt(1002, 70_000_000);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert!(!message.silent);
    assert_has(
        &message,
        &[
            "OUT 30 USDT, balance 70 USDT",
            &format!("to {STRANGER}"),
            &hash(1),
        ],
    );
    assert!(!message.text.contains("no transfer event"));
}

#[test]
fn a_known_token_is_reported_even_when_logs_silently_return_nothing() {
    let empty = Faults {
        empty_logs: true,
        ..Faults::default()
    };
    let mut setup = Setup::new(&[A]);
    setup.world.set(A, empty);
    setup.round();
    setup.world.usdt(1002, 70_000_000);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert!(!message.silent);
    assert_has(
        &message,
        &["OUT 30 USDT, balance 70 USDT (no transfer event found)"],
    );
}

#[test]
fn an_unknown_token_is_silent_and_marked() {
    let mut setup = started(&[A]);
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 12345);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert!(message.silent);
    let contract = format!("contract {SPAM}");
    assert_has(
        &message,
        &[
            "unknown token: IN 123.45 \"FREE_ETH_xyz\"",
            &contract,
            &hash(1),
        ],
    );
}

#[test]
fn a_real_movement_next_to_spam_is_loud() {
    let mut setup = started(&[A]);
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 12345);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert!(!message.silent);
    let known = message.text.find("IN 1 COIN").unwrap();
    assert!(known < message.text.find("unknown token").unwrap());
}

#[test]
fn a_change_of_a_known_balance_raises_the_alarm_once() {
    let changes: [fn(&mut World); 4] = [
        |world| world.native(1002, 6 * ETHER, 1),
        |world| world.native(1002, 5 * ETHER, 2),
        |world| world.usdt(1002, 70_000_000),
        |world| {
            world.transfer(1002, 1, USDT, STRANGER, WALLET, 1_000_000);
            world.usdt(1002, 101_000_000);
            world.transfer(1002, 2, SPAM, STRANGER, WALLET, 1);
        },
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut setup = started(&[A]);
        assert!(!setup.monitor.take_alarm());
        change(&mut setup.world);
        setup.world.mine(5);
        setup.round();
        assert!(setup.monitor.take_alarm(), "change {index}");
        assert!(!setup.monitor.take_alarm(), "change {index}");
        setup.world.mine(5);
        setup.round();
        assert!(!setup.monitor.take_alarm(), "change {index}");
    }
}

#[test]
fn unknown_tokens_and_warnings_do_not_raise_the_alarm() {
    let mut setup = started(&[A]);
    setup.world.transfer(1002, 1, SPAM, WALLET, STRANGER, 12345);
    setup.world.mine(5);
    setup.round();
    assert!(setup.inbox.one().silent);
    assert!(!setup.monitor.take_alarm());
    let down = Faults {
        down: true,
        ..Faults::default()
    };
    setup.world.set(A, down);
    for _ in 0..15 {
        setup.round();
        assert!(!setup.monitor.take_alarm());
    }
    assert!(!setup.inbox.one().silent);
    setup.world.set(A, Faults::default());
    setup.world.mine(5);
    setup.round();
    assert_eq!(setup.inbox.one().text, "test: watching again");
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_movement_that_telegram_refuses_raises_the_alarm_once() {
    let mut setup = started(&[A]);
    setup.inbox.accept.set(Some(0));
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    assert!(setup.monitor.take_alarm());
    for _ in 0..3 {
        setup.world.mine(5);
        setup.round();
    }
    setup.inbox.accept.set(None);
    setup.round();
    setup.inbox.one();
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_flood_of_spam_is_counted_not_listed() {
    let mut setup = started(&[A]);
    for seed in 0..500 {
        setup.world.transfer(1002, seed, SPAM, STRANGER, WALLET, 1);
    }
    setup.world.mine(5);
    setup.round();
    let messages = setup.inbox.take();
    assert!(messages.len() <= 2, "{}", messages.len());
    assert_has(
        messages.last().unwrap(),
        &["and 480 more unknown token transfers"],
    );
}

#[test]
fn a_flood_of_spam_does_not_hide_an_outgoing_transfer() {
    let mut setup = started(&[A]);
    for seed in 0..30 {
        setup.world.transfer(1002, seed, SPAM, STRANGER, WALLET, 1);
    }
    setup.world.transfer(1003, 99, SPAM, WALLET, STRANGER, 500);
    setup.world.mine(5);
    setup.round();
    let messages = setup.inbox.take();
    let outgoing = messages[0].text.find("unknown token: OUT 5 ").unwrap();
    assert!(outgoing < messages[0].text.find("unknown token: IN").unwrap());
    assert_has(&messages[0], &[&hash(99)]);
    assert_has(
        messages.last().unwrap(),
        &["and 11 more unknown token transfers"],
    );
}

#[test]
fn zero_amounts_are_dropped() {
    let mut setup = started(&[A]);
    setup.world.transfer(1002, 1, SPAM, WALLET, STRANGER, 0);
    setup.world.transfer(1002, 2, USDT, WALLET, STRANGER, 0);
    setup.world.mine(5);
    setup.round();
    setup.inbox.none();
}

#[test]
fn a_broken_token_cannot_stop_the_watch() {
    let mut setup = started(&[A]);
    let huge = format!("0x{}", "f".repeat(64));
    for (seed, data) in ["0x", "0x01", &huge].into_iter().enumerate() {
        setup
            .world
            .log(1002, seed as u64, SPAM, STRANGER, WALLET, data);
    }
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert_has(
        &message,
        &[
            "IN 1 COIN",
            "(unreadable amount)",
            "1157920892373161954235709",
        ],
    );
}

#[test]
fn a_bad_tokens_entry_does_not_blind_the_network() {
    let mut setup = Setup::new(&[A]);
    setup.world.chain.borrow_mut().usdt_is_broken = true;
    setup.round();
    assert!(
        setup
            .monitor
            .balances()
            .contains("USDT: the contract gives no balance")
    );
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &["IN 1 COIN"]);
}

#[test]
fn a_token_balance_that_was_unreadable_for_a_while_is_compared_with_the_last_good_one() {
    let mut setup = started(&[A]);
    setup.world.set(
        A,
        Faults {
            empty_logs: true,
            ..Faults::default()
        },
    );
    setup.world.chain.borrow_mut().usdt_is_broken = true;
    setup.world.usdt(1002, 70_000_000);
    setup.world.mine(5);
    setup.round();
    setup.inbox.none();
    setup.world.chain.borrow_mut().usdt_is_broken = false;
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &["OUT 30 USDT, balance 70 USDT"]);
}

#[test]
fn an_endpoint_that_hides_logs_is_found_out() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            empty_logs: true,
            ..Faults::default()
        },
    );
    setup.round();
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &["unknown token", &hash(1)]);
    assert!(
        setup
            .monitor
            .describe_endpoints()
            .ends_with("logs: b.example")
    );
}

#[test]
fn an_endpoint_that_refuses_log_queries_still_serves_balances() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            refuses_logs: true,
            ..Faults::default()
        },
    );
    setup.round();
    for block in 0..3 {
        setup
            .world
            .transfer(1002 + 5 * block, block, SPAM, STRANGER, WALLET, 1);
        setup.world.mine(5);
        setup.round();
        assert_has(&setup.inbox.one(), &[&hash(block)]);
    }
    assert_eq!(
        setup.monitor.describe_endpoints(),
        "state: a.example, logs: b.example"
    );
    // one refusal is enough for a while
    assert_eq!(setup.world.count(A, "eth_getLogs"), 1);
}

#[test]
fn a_quiet_network_does_not_fail_the_logs_check() {
    let mut setup = Setup::new(&[A]);
    setup.world.chain.borrow_mut().busy = false;
    for _ in 0..20 {
        setup.round();
        setup.world.mine(5);
    }
    setup.inbox.none();
    setup.world.transfer(1100, 1, SPAM, STRANGER, WALLET, 1);
    setup.round();
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn a_transfer_a_few_blocks_back_proves_the_logs_of_a_quiet_network() {
    let mut setup = Setup::new(&[A]);
    setup.world.chain.borrow_mut().busy = false;
    setup.world.transfer(996, 1, SPAM, STRANGER, STRANGER, 1);
    setup.round();
    assert!(
        setup
            .monitor
            .describe_endpoints()
            .ends_with("logs: a.example")
    );
}

#[test]
fn empty_answers_nobody_could_verify_are_asked_again_elsewhere() {
    // On a quiet network an endpoint that hides logs looks healthy at first. Once a block shows
    // a transfer it is found out, and the blocks it answered for are read from another one.
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            empty_logs: true,
            ..Faults::default()
        },
    );
    setup.world.chain.borrow_mut().busy = false;
    setup.round();
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(50);
    setup.round();
    setup.inbox.none();
    setup.world.chain.borrow_mut().busy = true;
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn a_quiet_network_checks_empty_answers_with_a_second_endpoint() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            empty_logs: true,
            ..Faults::default()
        },
    );
    setup.world.chain.borrow_mut().busy = false;
    setup.round();
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 1);
    for _ in 0..40 {
        setup.world.mine(30);
        setup.round();
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
    assert_eq!(
        setup.monitor.describe_endpoints(),
        "state: a.example, logs: b.example"
    );
}

#[test]
fn empty_answers_wait_for_a_second_endpoint_that_is_down() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            empty_logs: true,
            ..Faults::default()
        },
    );
    let down = Faults {
        down: true,
        ..Faults::default()
    };
    setup.world.set(B, down);
    setup.world.chain.borrow_mut().busy = false;
    setup.round();
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 1);
    for _ in 0..40 {
        setup.world.mine(30);
        setup.round();
    }
    setup.inbox.none();
    setup.world.set(B, Faults::default());
    for _ in 0..10 {
        setup.world.mine(30);
        setup.round();
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn an_endpoint_never_confirms_its_own_empty_answers() {
    let hides_logs = Faults {
        empty_logs: true,
        ..Faults::default()
    };
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(A, hides_logs.clone());
    setup.world.chain.borrow_mut().busy = false;
    setup.round();
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(80);
    setup.round();

    // B takes over, too late to see the transfer in its overlap
    let down = Faults {
        down: true,
        ..Faults::default()
    };
    setup.world.set(A, down);
    setup.world.mine(5);
    setup.round();
    setup.world.set(A, hides_logs);
    setup.inbox.none();
    for _ in 0..10 {
        setup.world.mine(5);
        setup.round();
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
    assert_eq!(
        setup.monitor.describe_endpoints(),
        "state: b.example, logs: b.example"
    );
}

#[test]
fn the_second_endpoint_is_asked_only_now_and_then() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.chain.borrow_mut().busy = false;
    setup.round();
    setup.world.calls.borrow_mut().clear();
    for _ in 0..40 {
        setup.world.mine(10);
        setup.round();
    }
    setup.inbox.none();
    // 400 blocks, and a look-back of 100
    assert_eq!(setup.world.count(B, "eth_getLogs") / 2, 4);
}

#[test]
fn log_queries_shrink_to_the_range_the_endpoint_accepts() {
    let mut setup = Setup::new(&[A]);
    setup.world.set(
        A,
        Faults {
            max_log_range: Some(10),
            ..Faults::default()
        },
    );
    setup.world.transfer(901, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.transfer(1000, 2, SPAM, STRANGER, WALLET, 1);
    setup.round();
    assert_has(&setup.inbox.one(), &[&hash(1), &hash(2)]);
}

#[test]
fn a_long_gap_is_caught_up_over_several_rounds() {
    let mut setup = started(&[A]);
    setup.world.set(
        A,
        Faults {
            max_log_range: Some(10),
            ..Faults::default()
        },
    );
    setup.world.transfer(1900, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(1000);
    for _ in 0..6 {
        setup.round();
        setup.world.mine(1);
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

/// A network without any transfer to test an endpoint with, and small log queries.
fn started_quiet(faults: &Faults) -> Setup {
    let mut setup = Setup::new(&[A]);
    setup.world.chain.borrow_mut().busy = false;
    setup.world.set(A, faults.clone());
    setup.round();
    setup.inbox.none();
    setup
}

fn small_log_range() -> Faults {
    Faults {
        max_log_range: Some(10),
        ..Faults::default()
    }
}

#[test]
fn new_blocks_are_reached_while_the_logs_are_unproven() {
    let mut setup = started_quiet(&small_log_range());
    setup.world.transfer(1700, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(1000);
    for _ in 0..4 {
        setup.round();
        setup.world.mine(1);
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn unproven_blocks_are_asked_again_after_the_new_ones() {
    let mut setup = started_quiet(&Faults {
        empty_logs: true,
        ..small_log_range()
    });
    setup.world.transfer(1010, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(300);
    for _ in 0..3 {
        setup.round();
        setup.world.mine(1);
    }
    setup.inbox.none();

    setup.world.set(A, small_log_range());
    let new = setup.world.chain.borrow().head;
    setup.world.transfer(new, 2, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(5);
    setup.world.calls.borrow_mut().clear();
    setup.round();
    let message = setup.inbox.one();
    assert_has(&message, &[&hash(2)]);
    assert!(!message.text.contains(&hash(1)), "one round does not do it");
    let queries = setup.world.count(A, "eth_getLogs") / 2;
    assert!(queries <= 15, "{queries} queries in one round");
    for _ in 0..10 {
        setup.world.mine(5);
        setup.round();
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn new_blocks_are_reached_when_the_overlap_takes_more_queries_than_a_round_has() {
    let mut setup = Setup::with_lookback(&[A], 650);
    setup.world.chain.borrow_mut().busy = false;
    setup.world.set(A, small_log_range());
    for _ in 0..20 {
        setup.round();
        setup.world.mine(130);
    }
    setup.inbox.none();
    let new = setup.world.chain.borrow().head;
    setup.world.transfer(new, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn a_lone_endpoint_that_is_slow_on_wide_ranges_still_catches_up() {
    let mut setup = started(&[A]);
    setup.world.set(
        A,
        Faults {
            slow_log_range: Some(50),
            ..Faults::default()
        },
    );
    setup.world.transfer(1500, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(1000);
    for _ in 0..8 {
        setup.round();
        setup.world.mine(1);
    }
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn moves_during_a_restart_are_reported() {
    let mut setup = Setup::new(&[A]);
    setup.world.transaction(950, 1, WALLET, STRANGER, ETHER);
    setup.world.native(950, 4 * ETHER, 2);
    setup.world.transfer(960, 2, SPAM, STRANGER, WALLET, 1);
    setup.world.native(850, 5 * ETHER, 1);
    setup.round();
    let message = setup.inbox.one();
    assert_has(
        &message,
        &["OUT 1 COIN, balance 4 COIN", &hash(1), &hash(2)],
    );
    assert_has(&message, &["may repeat"]);

    setup.world.native(1002, 3 * ETHER, 3);
    setup.world.mine(5);
    setup.round();
    let message = setup.inbox.one();
    assert!(!message.text.contains("may repeat"), "{}", message.text);
}

#[test]
fn history_is_taken_from_the_endpoint_that_has_it() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            history: Some(10),
            ..Faults::default()
        },
    );
    setup.world.native(950, 4 * ETHER, 2);
    setup.round();
    assert_has(&setup.inbox.one(), &["OUT 1 COIN"]);
}

#[test]
fn without_any_history_the_watch_starts_at_the_head() {
    let mut setup = Setup::new(&[A]);
    setup.world.set(
        A,
        Faults {
            history: Some(10),
            ..Faults::default()
        },
    );
    setup.world.native(950, 4 * ETHER, 2);
    setup.round();
    setup.inbox.none();
    setup.world.native(1002, 3 * ETHER, 3);
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &["OUT 1 COIN, balance 3 COIN"]);
}

/// An endpoint that is too busy to answer for older blocks.
fn busy_with_history() -> Faults {
    Faults {
        history: Some(10),
        history_error: Some("rate limit exceeded"),
        ..Faults::default()
    }
}

#[test]
fn a_failed_look_back_is_repeated_from_the_same_block() {
    let mut setup = Setup::new(&[A]);
    setup.world.set(A, busy_with_history());
    setup.world.native(950, 4 * ETHER, 2);
    setup.world.transfer(960, 1, SPAM, STRANGER, WALLET, 1);
    for _ in 0..3 {
        setup.round();
        setup.world.mine(50);
    }
    setup.inbox.none();
    assert!(setup.monitor.balances().contains("4 COIN"));
    setup.world.set(A, Faults::default());
    setup.round();
    assert_has(
        &setup.inbox.one(),
        &["OUT 1 COIN, balance 4 COIN", &hash(1)],
    );
}

#[test]
fn missing_history_is_believed_only_when_every_endpoint_says_so() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            history: Some(10),
            ..Faults::default()
        },
    );
    setup.world.set(B, busy_with_history());
    setup.world.native(950, 4 * ETHER, 2);
    setup.round();
    setup.inbox.none();
    setup.world.mine(5);
    setup.world.set(B, Faults::default());
    setup.round();
    assert_has(&setup.inbox.one(), &["OUT 1 COIN, balance 4 COIN"]);
}

#[test]
fn a_look_back_that_keeps_failing_is_given_up_with_one_line() {
    let mut setup = Setup::new(&[A]);
    setup.world.set(A, busy_with_history());
    setup.world.native(950, 4 * ETHER, 2);
    setup.round();
    // a move while the look-back is being repeated is not lost
    setup.world.native(1003, 3 * ETHER, 3);
    for _ in 0..9 {
        setup.world.mine(5);
        setup.round();
    }
    setup.inbox.none();
    for _ in 0..12 {
        setup.world.mine(5);
        setup.round();
    }
    let messages = setup.inbox.take();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert_eq!(messages[0].text.lines().count(), 1);
    assert_has(
        &messages[0],
        &["test: ", "10 minutes", "block 1000", "rate limit exceeded"],
    );
    assert_has(&messages[1], &["OUT 1 COIN, balance 3 COIN"]);
}

#[test]
fn nothing_is_lost_or_repeated_when_telegram_is_down() {
    let mut setup = started(&[A]);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.inbox.accept.set(Some(0));
    for _ in 0..3 {
        setup.round();
        setup.world.mine(5);
    }
    assert!(!setup.monitor.delivered());
    setup.world.native(1010, 7 * ETHER, 1);
    setup.inbox.accept.set(None);
    setup.round();
    assert_has(&setup.inbox.one(), &["IN 1 COIN, balance 6 COIN"]);
    setup.round();
    assert_has(&setup.inbox.one(), &["IN 1 COIN, balance 7 COIN"]);
    setup.round();
    setup.inbox.none();
}

#[test]
fn a_long_message_resumes_at_the_part_that_failed() {
    let mut setup = started(&[A]);
    for seed in 0..60 {
        setup
            .world
            .transfer(1002, seed, USDT, WALLET, STRANGER, 1_000_000);
    }
    setup.world.usdt(1002, 40_000_000);
    setup.world.mine(5);
    setup.inbox.accept.set(Some(1));
    setup.round();
    assert_eq!(setup.inbox.messages.borrow().len(), 1);
    setup.inbox.accept.set(None);
    setup.round();
    let text: String = setup
        .inbox
        .take()
        .into_iter()
        .map(|message| message.text)
        .collect();
    for seed in 0..60 {
        assert_eq!(text.matches(&hash(seed)).count(), 1, "transfer {seed}");
    }
}

#[test]
fn a_failing_endpoint_is_replaced_and_left_alone_for_a_while() {
    let mut setup = started(&[A, B]);
    setup.world.set(
        A,
        Faults {
            down: true,
            ..Faults::default()
        },
    );
    setup.world.calls.borrow_mut().clear();
    setup.world.native(1002, 6 * ETHER, 1);
    for _ in 0..4 {
        setup.world.mine(5);
        setup.round();
    }
    assert_has(&setup.inbox.one(), &["IN 1 COIN"]);
    assert_eq!(
        setup.world.count(A, "eth_blockNumber"),
        1,
        "B works, so A is not needed"
    );
}

#[test]
fn a_lone_endpoint_is_tried_every_round() {
    let mut setup = started(&[A]);
    setup.world.set(
        A,
        Faults {
            down: true,
            ..Faults::default()
        },
    );
    for _ in 0..8 {
        setup.world.mine(5);
        setup.round();
    }
    setup.world.native(1010, 6 * ETHER, 1);
    setup.world.set(A, Faults::default());
    setup.round();
    assert_has(&setup.inbox.one(), &["IN 1 COIN"]);
}

#[test]
fn an_endpoint_of_another_chain_is_never_used() {
    let mut setup = Setup::new(&[A, B]);
    setup.world.set(
        A,
        Faults {
            wrong_chain: true,
            ..Faults::default()
        },
    );
    setup.round();
    assert!(setup.monitor.has_state());
    assert_eq!(setup.world.count(A, "eth_getBalance"), 0);
    assert_eq!(setup.world.count(A, "eth_getLogs"), 0);
}

#[test]
fn a_stuck_endpoint_does_not_hide_new_blocks() {
    let mut setup = started(&[A, B]);
    setup.world.native(1002, 6 * ETHER, 1);
    setup.world.mine(5);
    setup.world.set(
        A,
        Faults {
            behind: 5,
            ..Faults::default()
        },
    );
    setup.round();
    assert_has(&setup.inbox.one(), &["IN 1 COIN"]);
}

#[test]
fn logs_are_not_taken_from_a_node_that_has_not_seen_the_blocks() {
    let mut setup = started(&[A, B]);
    setup.world.transfer(1005, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(5);
    setup.world.set(
        A,
        Faults {
            logs_behind: 5,
            ..Faults::default()
        },
    );
    setup.round();
    assert_has(&setup.inbox.one(), &[&hash(1)]);
}

#[test]
fn a_transfer_that_is_indexed_late_is_still_reported_once() {
    let mut setup = started(&[A]);
    setup.world.mine(5);
    setup.round();
    setup.world.transfer(1002, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(5);
    setup.round();
    assert_has(&setup.inbox.one(), &[&hash(1)]);
    setup.world.mine(1);
    setup.round();
    setup.inbox.none();
}

#[test]
fn a_log_index_that_falls_behind_the_head_loses_nothing() {
    let mut setup = started(&[A]);
    setup.world.mine(50);
    setup.world.set(
        A,
        Faults {
            index_behind: 40,
            ..Faults::default()
        },
    );
    setup.world.transfer(1015, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.transfer(1005, 2, SPAM, STRANGER, WALLET, 1);
    setup.round();
    let message = setup.inbox.one();
    assert_has(&message, &[&hash(2)]);
    assert!(!message.text.contains(&hash(1)));
    setup.world.set(A, Faults::default());
    for _ in 0..3 {
        setup.world.mine(5);
        setup.round();
    }
    // the one that was reported before is read again, but not sent again
    let message = setup.inbox.one();
    assert_has(&message, &[&hash(1)]);
    assert!(!message.text.contains(&hash(2)));
}

#[test]
fn an_overlap_that_could_not_be_read_is_read_later() {
    let mut setup = Setup::with_lookback(&[A], 25);
    setup.round();
    setup.world.set(
        A,
        Faults {
            index_behind: 12,
            ..Faults::default()
        },
    );
    setup.world.transfer(1001, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.transfer(1008, 2, SPAM, STRANGER, WALLET, 1);
    setup.world.mine(10);
    setup.round();
    let message = setup.inbox.one();
    assert_has(&message, &[&hash(1)]);
    assert!(!message.text.contains(&hash(2)));

    // new blocks are read, the ones before them are not
    for (mined, first_new) in [(10, 1011), (5, 1021)] {
        setup.world.set(
            A,
            Faults {
                busy_before: Some(first_new),
                ..small_log_range()
            },
        );
        setup.world.mine(mined);
        setup.round();
        setup.inbox.none();
    }
    setup.world.set(A, small_log_range());
    for _ in 0..3 {
        setup.world.mine(5);
        setup.round();
    }
    let message = setup.inbox.one();
    assert_has(&message, &[&hash(2)]);
    assert!(!message.text.contains(&hash(1)), "reported before");
}

#[test]
fn an_outage_gives_one_warning_and_one_recovery() {
    let mut setup = started(&[A]);
    setup.world.set(
        A,
        Faults {
            down: true,
            ..Faults::default()
        },
    );
    for _ in 0..9 {
        setup.round();
    }
    setup.inbox.none();
    for _ in 0..20 {
        setup.round();
    }
    let warning = setup.inbox.one();
    assert!(!warning.silent);
    assert_has(
        &warning,
        &[
            "test: not watching",
            "10 minutes",
            "a.example: HTTP status 503",
        ],
    );

    setup.world.native(1010, 6 * ETHER, 1);
    setup.world.mine(20);
    setup.world.set(A, Faults::default());
    setup.round();
    let messages = setup.inbox.take();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].text, "test: watching again");
    assert_has(&messages[1], &["IN 1 COIN"]);
}

#[test]
fn startup_rpc_outage_and_recovery_without_a_movement_never_ring() {
    let mut setup = Setup::new(&[A]);
    setup.world.set(
        A,
        Faults {
            down: true,
            ..Faults::default()
        },
    );
    for _ in 0..15 {
        setup.round();
        assert!(!setup.monitor.take_alarm());
    }
    assert_has(&setup.inbox.one(), &["not watching"]);

    setup.world.set(A, Faults::default());
    setup.world.mine(5);
    setup.round();
    assert_eq!(setup.inbox.one().text, "test: watching again");
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_chain_that_stands_still_counts_as_an_outage() {
    let mut setup = started(&[A]);
    for _ in 0..15 {
        setup.round();
    }
    assert_has(&setup.inbox.one(), &["not watching", "no new block"]);
}

#[test]
fn unreadable_logs_are_warned_about_while_balances_stay_watched() {
    let mut setup = Setup::new(&[A]);
    setup.world.set(
        A,
        Faults {
            refuses_logs: true,
            ..Faults::default()
        },
    );
    for _ in 0..15 {
        setup.round();
        assert!(!setup.monitor.take_alarm());
        setup.world.mine(5);
    }
    assert_has(
        &setup.inbox.one(),
        &["token transfers unreadable for 10 minutes"],
    );

    // the transfers of the whole gap arrive once an endpoint serves them
    setup.world.transfer(1010, 1, SPAM, STRANGER, WALLET, 1);
    setup.world.set(A, Faults::default());
    setup.round();
    let messages = setup.inbox.take();
    assert_eq!(messages[0].text, "test: token transfers are readable again");
    assert_has(&messages[1], &[&hash(1)]);
    assert!(!setup.monitor.take_alarm());
}

#[test]
fn a_round_stays_small() {
    let mut setup = started(&[A]);
    setup.world.calls.borrow_mut().clear();
    setup.world.mine(5);
    setup.round();
    let calls = setup.world.calls.borrow().len();
    assert!(calls <= 8, "{calls} calls in a quiet round");
}

#[test]
fn rounds_stay_small_on_an_endpoint_with_a_narrow_log_range() {
    // the overlap of a network with 12 second blocks
    let mut setup = Setup::with_lookback(&[A], 25);
    setup.world.set(A, small_log_range());
    setup.round();
    setup.world.calls.borrow_mut().clear();
    for _ in 0..60 {
        setup.world.mine(5);
        setup.round();
    }
    let queries = setup.world.count(A, "eth_getLogs") / 2;
    assert!(queries <= 4 * 60, "{queries} queries in 60 rounds");
}

#[test]
fn a_time_limit_ends_a_round_cleanly() {
    use wallet_watch::rpc::Client;
    let world = World::new();
    let client = Client {
        transport: &world,
        url: A,
        deadline: std::time::Instant::now(),
    };
    let late = client.with_budget(Duration::from_secs(5));
    assert!(
        late.native(WALLET, 1).is_err(),
        "a budget cannot extend the deadline"
    );
    assert!(world.calls.borrow().is_empty());
}
