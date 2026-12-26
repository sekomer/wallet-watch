//! A chain in memory, served by endpoints that misbehave on request.

// every test binary uses its own part of this
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wallet_watch::address::Address;
use wallet_watch::amount::{U256, parse_quantity};
use wallet_watch::config::{Config, Env, Watched};
use wallet_watch::monitor::Monitor;
use wallet_watch::networks::DEFAULT_LOOKBACK;
use wallet_watch::rpc::{Call, Error, Result, TRANSFER_TOPIC, Transport};
use wallet_watch::saved::StateDir;
use wallet_watch::telegram::{Message, Notifier};

pub const WALLET: Address = Address([0x11; 20]);
/// Has nothing and never moves.
pub const SECOND: Address = Address([0x22; 20]);
pub const STRANGER: Address = Address([0x33; 20]);
pub const USDT: Address = Address([0xaa; 20]);
pub const SPAM: Address = Address([0xbb; 20]);

pub const A: &str = "https://a.example";
pub const B: &str = "https://b.example";

pub const CHAIN_ID: u64 = 7;
pub const ETHER: u64 = 1_000_000_000_000_000_000;

/// How an endpoint misbehaves. The default is a healthy one.
#[derive(Clone, Default)]
pub struct Faults {
    pub down: bool,
    pub wrong_chain: bool,
    /// Answers every log query with an empty list.
    pub empty_logs: bool,
    /// Rejects log queries without a contract address.
    pub refuses_logs: bool,
    /// Rejects log queries over more blocks than this.
    pub max_log_range: Option<u64>,
    /// Times out on log queries over more blocks than this.
    pub slow_log_range: Option<u64>,
    /// Is too busy for log queries that start before this block.
    pub busy_before: Option<u64>,
    /// Refuses log queries that start more than this many blocks back.
    pub log_history: Option<u64>,
    /// Has no state older than this many blocks.
    pub history: Option<u64>,
    /// What it says then, in place of a refusal that names the reason.
    pub history_error: Option<&'static str>,
    /// Is this many blocks behind.
    pub behind: u64,
    /// Is behind for log queries only, as when a load balancer picks another node.
    pub logs_behind: u64,
    pub no_blocks: bool,
    /// Has no logs yet for this many of its newest blocks, and does not say so.
    pub index_behind: u64,
}

pub struct Chain {
    pub head: u64,
    /// Whether every block has a transfer between strangers.
    pub busy: bool,
    native: BTreeMap<u64, (U256, u64)>,
    usdt: BTreeMap<u64, U256>,
    pub usdt_is_broken: bool,
    transactions: BTreeMap<u64, Vec<Value>>,
    pub logs: Vec<(u64, Value)>,
}

pub struct World {
    pub chain: RefCell<Chain>,
    pub faults: RefCell<HashMap<&'static str, Faults>>,
    /// Every call as (url, method).
    pub calls: RefCell<Vec<(String, &'static str)>>,
}

pub fn hash(seed: u64) -> String {
    format!("0x{seed:064x}")
}

impl World {
    pub fn new() -> Self {
        let chain = Chain {
            head: 1003,
            busy: true,
            native: BTreeMap::from([(0, (U256::from(5 * ETHER), 1))]),
            usdt: BTreeMap::from([(0, U256::from(100_000_000))]),
            usdt_is_broken: false,
            transactions: BTreeMap::new(),
            logs: Vec::new(),
        };
        Self {
            chain: RefCell::new(chain),
            faults: RefCell::default(),
            calls: RefCell::default(),
        }
    }

    pub fn set(&self, url: &'static str, faults: Faults) {
        self.faults.borrow_mut().insert(url, faults);
    }

    pub fn mine(&self, blocks: u64) {
        self.chain.borrow_mut().head += blocks;
    }

    pub fn native(&self, block: u64, balance: u64, nonce: u64) {
        self.chain
            .borrow_mut()
            .native
            .insert(block, (U256::from(balance), nonce));
    }

    pub fn usdt(&self, block: u64, balance: u64) {
        self.chain
            .borrow_mut()
            .usdt
            .insert(block, U256::from(balance));
    }

    pub fn transaction(&self, block: u64, seed: u64, from: Address, to: Address, value: u64) {
        let transaction = json!({
            "hash": hash(seed),
            "from": from.to_string(),
            "to": to.to_string(),
            "value": format!("{value:#x}"),
        });
        self.chain
            .borrow_mut()
            .transactions
            .entry(block)
            .or_default()
            .push(transaction);
    }

    pub fn transfer(
        &self,
        block: u64,
        seed: u64,
        token: Address,
        from: Address,
        to: Address,
        amount: u64,
    ) {
        self.log(block, seed, token, from, to, &format!("0x{amount:064x}"));
    }

    pub fn log(
        &self,
        block: u64,
        seed: u64,
        token: Address,
        from: Address,
        to: Address,
        data: &str,
    ) {
        let log = transfer_log(block, seed, token, from, to, data);
        self.chain.borrow_mut().logs.push((block, log));
    }

    pub fn count(&self, url: &str, method: &str) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(u, m)| u == url && *m == method)
            .count()
    }
}

pub fn transfer_log(
    block: u64,
    seed: u64,
    token: Address,
    from: Address,
    to: Address,
    data: &str,
) -> Value {
    json!({
        "address": token.to_string(),
        "topics": [TRANSFER_TOPIC, from.to_topic(), to.to_topic()],
        "data": data,
        "blockNumber": format!("{block:#x}"),
        "transactionHash": hash(seed),
        "logIndex": "0x0",
        "removed": false,
    })
}

fn refused(message: &str) -> Error {
    Error::Rpc {
        code: -32000,
        message: message.to_owned(),
    }
}

fn number(value: &Value) -> u64 {
    parse_quantity(value.as_str().unwrap()).unwrap().to()
}

fn at<T: Copy>(history: &BTreeMap<u64, T>, block: u64) -> T {
    *history.range(..=block).next_back().unwrap().1
}

impl Chain {
    fn logs_in(&self, from: u64, to: u64) -> Vec<Value> {
        let own = self
            .logs
            .iter()
            .filter(|(block, _)| (from..=to).contains(block));
        let mut logs: Vec<Value> = own.map(|(_, log)| log.clone()).collect();
        if self.busy {
            logs.extend((from..=to).map(background));
        }
        logs
    }

    fn answer(&self, faults: &Faults, call: &Call) -> Result<Value> {
        let head = self.head - faults.behind;
        let params = &call.params;
        let state = |block: &Value| {
            let block = number(block);
            if block > head {
                return Err(refused("header not found"));
            }
            if faults.history.is_some_and(|history| block + history < head) {
                return Err(refused(faults.history_error.unwrap_or("missing trie node")));
            }
            Ok(block)
        };
        let result = match call.method {
            "eth_chainId" => json!(format!(
                "{:#x}",
                if faults.wrong_chain { 1 } else { CHAIN_ID }
            )),
            "eth_blockNumber" => json!(format!("{:#x}", head - faults.logs_behind)),
            "eth_getBalance" | "eth_getTransactionCount" => {
                let block = state(&params[1])?;
                let (balance, nonce) = if params[0] == json!(WALLET.to_string()) {
                    at(&self.native, block)
                } else {
                    (U256::ZERO, 0)
                };
                match call.method {
                    "eth_getBalance" => json!(format!("{balance:#x}")),
                    _ => json!(format!("{nonce:#x}")),
                }
            }
            "eth_call" => self.contract(params, state)?,
            "eth_getBlockByNumber" if faults.no_blocks => Value::Null,
            "eth_getBlockByNumber" => {
                let block = number(&params[0]);
                let mut transactions = self.transactions.get(&block).cloned().unwrap_or_default();
                if params[1] == false {
                    let logs = self.logs_in(block, block);
                    transactions = logs
                        .iter()
                        .map(|log| log["transactionHash"].clone())
                        .collect();
                }
                json!({"transactions": transactions})
            }
            "eth_getTransactionReceipt" => {
                let mut logs = self.logs_in(0, self.head);
                logs.retain(|log| log["transactionHash"] == params[0]);
                json!({"logs": logs})
            }
            "eth_getLogs" => self.query_logs(faults, &params[0])?,
            other => panic!("unexpected call {other}"),
        };
        Ok(result)
    }

    fn contract(&self, params: &Value, state: impl Fn(&Value) -> Result<u64>) -> Result<Value> {
        let data = params[0]["data"].as_str().unwrap();
        let is_usdt = params[0]["to"] == json!(USDT.to_string());
        match &data[..10] {
            "0x70a08231" if self.usdt_is_broken => Ok(json!("0x")),
            "0x70a08231" if is_usdt && data.ends_with(&WALLET.to_topic()[2..]) => Ok(json!(
                format!("0x{:064x}", at(&self.usdt, state(&params[1])?))
            )),
            "0x70a08231" => Ok(json!(
                U256::ZERO
                    .to_be_bytes::<32>()
                    .iter()
                    .fold("0x".to_owned(), |hex, byte| format!("{hex}{byte:02x}"))
            )),
            "0x95d89b41" => Ok(json!(format!("0x{:0<64}", "465245452e4554482e78797a"))), // FREE.ETH.xyz
            "0x313ce567" => Ok(json!(format!("0x{:064x}", 2))),
            other => panic!("unexpected contract call {other}"),
        }
    }

    fn query_logs(&self, faults: &Faults, filter: &Value) -> Result<Value> {
        if faults.refuses_logs {
            return Err(refused("please specify an address"));
        }
        let (from, to) = (number(&filter["fromBlock"]), number(&filter["toBlock"]));
        assert!(from <= to, "an inverted range");
        if faults.max_log_range.is_some_and(|max| to - from >= max) {
            return Err(refused("block range too large"));
        }
        if faults.slow_log_range.is_some_and(|max| to - from >= max) {
            return Err(Error::Transport("timeout".to_owned()));
        }
        if faults.busy_before.is_some_and(|block| from < block) {
            return Err(Error::Http(429));
        }
        if faults
            .log_history
            .is_some_and(|kept| from + kept < self.head)
        {
            return Err(refused("only the latest blocks are served"));
        }
        if faults.empty_logs {
            return Ok(json!([]));
        }
        let mut logs = self.logs_in(
            from,
            to.min(self.head - faults.logs_behind - faults.index_behind),
        );
        logs.retain(|log| {
            let wanted = filter["topics"].as_array().unwrap().iter().enumerate();
            wanted.into_iter().all(|(position, wanted)| match wanted {
                Value::Null => true,
                Value::Array(any) => any.contains(&log["topics"][position]),
                exact => *exact == log["topics"][position],
            })
        });
        Ok(json!(logs))
    }
}

fn background(block: u64) -> Value {
    let (from, to) = (Address([0x98; 20]), Address([0x99; 20]));
    transfer_log(block, 0xffff_0000 + block, USDT, from, to, &hash(1))
}

impl Transport for World {
    fn send(&self, url: &str, calls: &[Call], _: Duration) -> Result<Vec<Result<Value>>> {
        let methods = calls.iter().map(|call| (url.to_owned(), call.method));
        self.calls.borrow_mut().extend(methods);
        let mut faults = self.faults.borrow().get(url).cloned().unwrap_or_default();
        if !calls.iter().any(|call| call.method == "eth_getLogs") {
            faults.logs_behind = 0;
        }
        if faults.down {
            return Err(Error::Http(503));
        }
        let chain = self.chain.borrow();
        Ok(calls
            .iter()
            .map(|call| chain.answer(&faults, call))
            .collect())
    }
}

/// A Telegram that keeps what it accepted.
#[derive(Default)]
pub struct Inbox {
    pub messages: RefCell<Vec<Message>>,
    /// Accept this many messages, then refuse. `None` accepts all.
    pub accept: Cell<Option<usize>>,
}

impl Notifier for Inbox {
    fn send(&self, message: &Message) -> std::result::Result<(), String> {
        match self.accept.get() {
            Some(0) => return Err("refused".to_owned()),
            Some(left) => self.accept.set(Some(left - 1)),
            None => {}
        }
        self.messages.borrow_mut().push(message.clone());
        Ok(())
    }
}

impl Inbox {
    pub fn take(&self) -> Vec<Message> {
        self.messages.take()
    }

    /// The only message since the last look.
    pub fn one(&self) -> Message {
        let mut messages = self.take();
        assert_eq!(messages.len(), 1, "{messages:#?}");
        messages.remove(0)
    }

    pub fn none(&self) {
        let messages = self.take();
        assert!(messages.is_empty(), "{messages:#?}");
    }
}

pub fn watched(urls: &[&str]) -> Watched {
    let (watch, tokens) = (format!("test:{WALLET}=Main"), format!("test:{USDT}=USDT:6"));
    watched_list(urls, &watch, &tokens)
}

pub fn watched_list(urls: &[&str], watch: &str, tokens: &str) -> Watched {
    let env = Env::new([
        (
            "NETWORK_TEST".to_owned(),
            format!("COIN|https://scan.example|{}", urls.join(",")),
        ),
        ("WATCH".to_owned(), watch.to_owned()),
        ("TOKENS".to_owned(), tokens.to_owned()),
    ]);
    let mut watched = Config::from_env(&env).unwrap().watched.remove(0);
    watched.network.chain_id = Some(CHAIN_ID);
    watched
}

/// A monitor with its world, its inbox and a clock.
pub struct Setup {
    pub world: World,
    pub inbox: Inbox,
    pub monitor: Monitor,
    pub now: Instant,
}

impl Setup {
    pub fn new(urls: &[&str]) -> Self {
        Self::with_lookback(urls, DEFAULT_LOOKBACK)
    }

    pub fn with_lookback(urls: &[&str], lookback: u64) -> Self {
        let now = Instant::now();
        let mut watched = watched(urls);
        watched.network.lookback = lookback;
        Self {
            world: World::new(),
            inbox: Inbox::default(),
            monitor: Monitor::new(watched, now),
            now,
        }
    }

    /// Ends the run and starts another one, which keeps its state in `dir`.
    pub fn restart(&mut self, watched: Watched, dir: &TempDir) {
        self.monitor = Monitor::new(watched, self.now).keep_in(&StateDir::open(dir.0.clone()));
    }

    /// Runs one round, a minute after the last one.
    pub fn round(&mut self) {
        self.now += Duration::from_secs(60);
        self.monitor.poll(&self.world, self.now);
        let _ = self.monitor.deliver(&self.inbox);
    }
}

/// A directory of its own for each test.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn file(&self) -> PathBuf {
        self.0.join("test.json")
    }

    pub fn read(&self) -> Value {
        serde_json::from_slice(&fs::read(self.file()).unwrap()).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
