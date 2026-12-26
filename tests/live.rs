//! Every built-in endpoint, for real. Run with `cargo test --test live -- --ignored`.
//!
//! These are free public endpoints: one thread per network, no loops, no retries.

use std::time::{Duration, Instant};

use wallet_watch::config::{Config, Env, Watched};
use wallet_watch::monitor::Monitor;
use wallet_watch::rpc::{Client, Error, Http};

/// The same contract on nearly every EVM network.
const MULTICALL3: &str = "0xca11bde05977b3631167028862be2a173976ca11";

fn watch(network: &str) -> Watched {
    let watch = format!("{network}:{MULTICALL3}=Multicall3");
    let env = Env::new([("WATCH".to_owned(), watch)]);
    Config::from_env(&env).unwrap().watched.remove(0)
}

fn check(network: &str) {
    let transport = Http::new();
    let watched = watch(network);
    let mut broken = Vec::new();
    for url in &watched.network.rpcs {
        let client = Client {
            transport: &transport,
            url,
            deadline: Instant::now() + Duration::from_secs(20),
        };
        let read = client.chain_and_head().and_then(|(chain_id, head)| {
            assert_eq!(Some(chain_id), watched.network.chain_id, "{url}");
            client.accounts(&watched.wallets, &watched.tokens, head - 3)
        });
        println!("{url}: {read:?}");
        if let Ok((_, head)) = client.chain_and_head() {
            let block = head - watched.network.lookback;
            let earlier = client.accounts(&watched.wallets, &watched.tokens, block);
            println!("  look-back: {:?}", earlier.map(drop));
            let known = client.sample_transfer(head - 3).ok().flatten();
            let found = known.map(|known| client.finds(&known));
            println!("  finds a transfer that exists: {found:?}");
            if found == Some(Ok(false)) {
                broken.push(format!("{url}: hides its logs"));
            }
            let first = head - watched.network.log_overlap();
            let logs = client.transfers(&watched.wallets, first, head - 3);
            println!("  logs of half the look-back: {:?}", logs.map(drop));
        }
        // being throttled is normal on a free endpoint and says nothing about this code
        if let Err(error) = read
            && error != Error::Http(429)
        {
            broken.push(format!("{url}: {error}"));
        }
    }

    let now = Instant::now();
    let mut monitor = Monitor::new(watched, now);
    monitor.poll(&transport, now);
    println!("{}\n{}", monitor.balances(), monitor.describe_endpoints());
    assert!(monitor.has_state());
    assert!(broken.is_empty(), "{broken:#?}");
}

#[test]
#[ignore = "uses the internet"]
fn arbitrum() {
    check("arbitrum");
}

#[test]
#[ignore = "uses the internet"]
fn avalanche() {
    check("avalanche");
}

#[test]
#[ignore = "uses the internet"]
fn base() {
    check("base");
}

#[test]
#[ignore = "uses the internet"]
fn bnb() {
    check("bnb");
}

#[test]
#[ignore = "uses the internet"]
fn dymension() {
    check("dymension");
}

#[test]
#[ignore = "uses the internet"]
fn ethereum() {
    check("ethereum");
}

#[test]
#[ignore = "uses the internet"]
fn megaeth() {
    check("megaeth");
}

#[test]
#[ignore = "uses the internet"]
fn optimism() {
    check("optimism");
}

#[test]
#[ignore = "uses the internet"]
fn polygon() {
    check("polygon");
}

#[test]
#[ignore = "uses the internet"]
fn sei() {
    check("sei");
}
