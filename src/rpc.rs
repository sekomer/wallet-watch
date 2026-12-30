//! JSON-RPC over HTTP: the transport, and typed reads that treat anything odd as an error.

use std::fmt;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::address::Address;
use crate::amount::{U256, decode_hex, first_word, parse_quantity};
use crate::config::{Token, Wallet};
use crate::watch::{Account, Quantity, Transfer};

/// `Transfer(address,address,uint256)`, shared by ERC-20 and ERC-721.
pub const TRANSFER_TOPIC: &str =
    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Large enough for a full block, small enough to keep memory bounded.
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
/// Free endpoints reject or throttle long batches. The strictest built-in one takes 5 calls.
const MAX_BATCH: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No usable HTTP answer.
    Transport(String),
    /// An HTTP status without a JSON-RPC error in the body, or any form of "too many requests".
    Http(u16),
    /// The endpoint understood the call and refused it.
    Rpc { code: i64, message: String },
    /// An answer that is not what the call promises.
    Malformed(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(reason) => f.write_str(reason),
            Self::Http(status) => write!(f, "HTTP status {status}"),
            Self::Rpc { code, message } => write!(f, "RPC error {code}: {message}"),
            Self::Malformed(what) => write!(f, "malformed {what}"),
        }
    }
}

impl Error {
    /// Whether the endpoint says that it no longer keeps the state of a block. Nodes word this
    /// differently. What is not listed here counts as a failure that may pass.
    pub fn is_missing_history(&self) -> bool {
        const WORDINGS: [&str; 8] = [
            "missing trie node",
            "historical state",
            "pruned",
            "pruning",
            "changeset",
            "lowest height",
            "archive",
            "behind chain head",
        ];
        let Self::Rpc { message, .. } = self else {
            return false;
        };
        let message = message.to_ascii_lowercase();
        WORDINGS.iter().any(|wording| message.contains(wording))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Call {
    pub method: &'static str,
    pub params: Value,
}

impl Call {
    fn new(method: &'static str, params: Value) -> Self {
        Self { method, params }
    }
}

/// Sends a batch of calls to one endpoint. The seam between the logic and the internet.
pub trait Transport {
    /// Returns exactly one result per call, in order.
    fn send(&self, url: &str, calls: &[Call], timeout: Duration) -> Result<Vec<Result<Value>>>;
}

pub struct Http {
    agent: ureq::Agent,
}

impl Http {
    pub fn new() -> Self {
        Self {
            agent: http_agent(),
        }
    }
}

impl Default for Http {
    fn default() -> Self {
        Self::new()
    }
}

/// An agent that hands back error statuses as responses: their bodies carry the reason.
pub fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .user_agent("wallet-watch")
        .build()
        .into()
}

impl Transport for Http {
    fn send(&self, url: &str, calls: &[Call], timeout: Duration) -> Result<Vec<Result<Value>>> {
        let request = |id: usize, call: &Call| {
            let Call { method, params } = call;
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        };
        let body = match calls {
            [call] => request(0, call),
            calls => calls
                .iter()
                .enumerate()
                .map(|(id, call)| request(id, call))
                .collect(),
        };
        // the reason may quote the URL, which may hold an API key
        let transport = |error: ureq::Error| {
            Error::Transport(clean(&error.to_string().replace(url, host(url))))
        };
        let mut response = self
            .agent
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("content-type", "application/json")
            .send(body.to_string())
            .map_err(transport)?;
        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_vec()
            .map_err(transport)?;
        parse_response(status, &bytes, calls.len())
    }
}

fn parse_response(status: u16, body: &[u8], calls: usize) -> Result<Vec<Result<Value>>> {
    if status == 429 {
        return Err(Error::Http(status));
    }
    let not_json = if status == 200 {
        Error::Malformed("JSON")
    } else {
        Error::Http(status)
    };
    let body: Value = serde_json::from_slice(body).map_err(|_| not_json)?;
    let replies = match body {
        Value::Array(replies) => replies,
        reply if calls == 1 => return Ok(vec![throttled(parse_reply(status, reply))?]),
        // one error object can answer a whole batch
        reply => {
            return Err(parse_reply(status, reply)
                .err()
                .unwrap_or(Error::Malformed("batch")));
        }
    };
    let mut results: Vec<Option<Result<Value>>> = vec![None; calls];
    for reply in replies {
        let id = reply.get("id").and_then(Value::as_u64);
        let slot = id
            .and_then(|id| results.get_mut(usize::try_from(id).ok()?))
            .ok_or(Error::Malformed("reply id"))?;
        *slot = Some(throttled(parse_reply(status, reply))?);
    }
    results
        .into_iter()
        .collect::<Option<_>>()
        .ok_or(Error::Malformed("batch: missing reply"))
}

fn parse_reply(status: u16, mut reply: Value) -> Result<Value> {
    if let Some(error) = reply.get("error").filter(|error| !error.is_null()) {
        return Err(Error::Rpc {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            message: clean(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message"),
            ),
        });
    }
    if status != 200 {
        return Err(Error::Http(status));
    }
    reply
        .get_mut("result")
        .map(Value::take)
        .ok_or(Error::Malformed("reply"))
}

/// Lifts a throttled call out of its batch, so the whole request counts as throttled.
fn throttled(result: Result<Value>) -> Result<Result<Value>> {
    match result {
        Err(Error::Rpc { code: 429, .. }) => Err(Error::Http(429)),
        result => Ok(result),
    }
}

/// Makes remote text safe for one log or message line.
pub(crate) fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// The host of a URL: what logs and messages show, since a path may hold an API key.
pub fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit('@').next().unwrap_or_default()
}

/// Typed reads from one endpoint, all of them finished by `deadline`.
#[derive(Clone, Copy)]
pub struct Client<'a> {
    pub transport: &'a dyn Transport,
    pub url: &'a str,
    pub deadline: Instant,
}

pub struct Transaction {
    pub hash: String,
    pub from: Address,
    /// `None` when the transaction creates a contract.
    pub to: Option<Address>,
    pub value: U256,
}

/// A transaction with everything that tells where its money went.
pub struct Sent {
    pub block: u64,
    pub from: Address,
    /// `None` when the transaction creates a contract.
    pub to: Option<Address>,
    pub value: U256,
    pub input: Vec<u8>,
    /// Otherwise it was undone, and nothing moved.
    pub succeeded: bool,
    pub transfers: Vec<Transfer>,
}

impl Client<'_> {
    /// The same endpoint with less time.
    pub fn with_budget(self, budget: Duration) -> Self {
        Self {
            deadline: self.deadline.min(Instant::now() + budget),
            ..self
        }
    }

    fn try_batch(&self, calls: &[Call]) -> Result<Vec<Result<Value>>> {
        let mut results = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(MAX_BATCH) {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Transport("out of time".to_owned()));
            }
            let replies = self
                .transport
                .send(self.url, chunk, left.min(REQUEST_TIMEOUT))?;
            if replies.len() != chunk.len() {
                return Err(Error::Malformed("batch"));
            }
            results.extend(replies);
        }
        Ok(results)
    }

    fn batch(&self, calls: &[Call]) -> Result<Vec<Value>> {
        self.try_batch(calls)?.into_iter().collect()
    }

    /// The chain id and the newest block number.
    pub fn chain_and_head(&self) -> Result<(u64, u64)> {
        let replies = self.batch(&[
            Call::new("eth_chainId", json!([])),
            Call::new("eth_blockNumber", json!([])),
        ])?;
        Ok((
            small(&replies[0], "chain id")?,
            small(&replies[1], "block number")?,
        ))
    }

    /// The code and the nonce of each address.
    pub fn codes(&self, addresses: &[Address], block: u64) -> Result<Vec<(Vec<u8>, u64)>> {
        let calls: Vec<Call> = addresses
            .iter()
            .flat_map(|address| {
                let params = json!([address.to_string(), tag(block)]);
                let code = Call::new("eth_getCode", params.clone());
                [code, Call::new("eth_getTransactionCount", params)]
            })
            .collect();
        let replies = self.batch(&calls)?;
        let codes = replies.chunks(2).map(|replies| {
            let code = replies[0].as_str().and_then(decode_hex);
            Ok((
                code.ok_or(Error::Malformed("code"))?,
                small(&replies[1], "nonce")?,
            ))
        });
        codes.collect()
    }

    pub fn native(&self, address: Address, block: u64) -> Result<(U256, u64)> {
        let replies = self.batch(&native_calls(address, block))?;
        parse_native(&replies)
    }

    /// Everything that can raise an alarm, at one block.
    ///
    /// A token contract that reverts or answers nothing gives `None`: one bad `TOKENS` entry must
    /// not blind the whole network. Any other failed call fails the read.
    pub fn accounts(
        &self,
        wallets: &[Wallet],
        tokens: &[Token],
        block: u64,
    ) -> Result<Vec<Account>> {
        let mut calls = Vec::new();
        for wallet in wallets {
            calls.extend(native_calls(wallet.address, block));
            for token in tokens {
                let data = format!("0x70a08231{}", &wallet.address.to_topic()[2..]);
                calls.push(eth_call(token.address, &data, &tag(block)));
            }
        }
        let replies = self.try_batch(&calls)?;
        replies
            .chunks(2 + tokens.len())
            .map(|replies| {
                let native: Vec<Value> = replies[..2].iter().cloned().collect::<Result<_>>()?;
                let (balance, nonce) = parse_native(&native)?;
                let tokens = replies[2..].iter().cloned().map(parse_token_balance);
                Ok(Account {
                    block,
                    balance,
                    nonce,
                    tokens: tokens.collect::<Result<_>>()?,
                })
            })
            .collect()
    }

    /// `Transfer` logs from or to the wallets in an inclusive block range.
    pub fn transfers(&self, wallets: &[Wallet], from: u64, to: u64) -> Result<Vec<Transfer>> {
        self.transfers_of(Value::Null, wallets, (from, to))
    }

    /// The same for some contracts only, which endpoints answer that refuse to look at all of them.
    /// The queries are narrow enough for most free endpoints.
    pub fn token_transfers(
        &self,
        tokens: &[Token],
        wallets: &[Wallet],
        from: u64,
        to: u64,
    ) -> Result<Vec<Transfer>> {
        const BLOCKS: u64 = 100;
        let contracts: Vec<String> = (tokens.iter())
            .map(|token| token.address.to_string())
            .collect();
        let mut transfers = Vec::new();
        for start in (from..=to).step_by(BLOCKS as usize) {
            let blocks = (start, to.min(start + BLOCKS - 1));
            transfers.extend(self.transfers_of(json!(contracts), wallets, blocks)?);
        }
        Ok(transfers)
    }

    /// `contracts` is null for all of them.
    fn transfers_of(
        &self,
        contracts: Value,
        wallets: &[Wallet],
        (from, to): (u64, u64),
    ) -> Result<Vec<Transfer>> {
        let topics: Vec<String> = wallets
            .iter()
            .map(|wallet| wallet.address.to_topic())
            .collect();
        let mut calls = [
            Call::new("eth_blockNumber", json!([])),
            logs_call(from, to, json!([TRANSFER_TOPIC, topics])),
            logs_call(from, to, json!([TRANSFER_TOPIC, null, topics])),
        ];
        if !contracts.is_null() {
            for call in &mut calls[1..] {
                call.params[0]["address"] = contracts.clone();
            }
        }
        let replies = self.batch(&calls)?;
        // a node that has not seen the range yet answers with an empty list, not with an error
        if small(&replies[0], "block number")? < to {
            return Err(Error::Malformed("log range: the node is behind"));
        }
        let mut transfers: Vec<Transfer> = Vec::new();
        for logs in &replies[1..] {
            for log in logs.as_array().ok_or(Error::Malformed("logs"))? {
                if let Some(transfer) = parse_transfer(log)?
                    && !transfers.iter().any(|known| known.id() == transfer.id())
                {
                    transfers.push(transfer);
                }
            }
        }
        transfers.sort_by_key(|transfer| (transfer.block, transfer.index));
        Ok(transfers)
    }

    /// One `Transfer` that a receipt proves, if a few transactions of the newest blocks have one.
    pub fn sample_transfer(&self, newest: u64) -> Result<Option<Transfer>> {
        const BLOCKS: u64 = 5;
        const RECEIPTS: usize = 10;
        let blocks: Vec<Call> = (newest.saturating_sub(BLOCKS - 1)..=newest)
            .rev()
            .map(|block| Call::new("eth_getBlockByNumber", json!([tag(block), false])))
            .collect();
        let mut calls = Vec::new();
        for block in self.batch(&blocks)? {
            let hashes = block.get("transactions").and_then(Value::as_array);
            for hash in hashes.ok_or(Error::Malformed("block"))? {
                if calls.len() < RECEIPTS {
                    calls.push(Call::new("eth_getTransactionReceipt", json!([hash])));
                }
            }
        }
        for receipt in self.batch(&calls)? {
            let logs = receipt.get("logs").and_then(Value::as_array);
            for log in logs.ok_or(Error::Malformed("receipt"))? {
                if let Some(transfer) = parse_transfer(log)? {
                    return Ok(Some(transfer));
                }
            }
        }
        Ok(None)
    }

    /// Whether a log query of the kind this service depends on finds a transfer known to exist.
    pub fn finds(&self, known: &Transfer) -> Result<bool> {
        let topics = json!([TRANSFER_TOPIC, [known.from.to_topic()]]);
        let replies = self.batch(&[logs_call(known.block, known.block, topics)])?;
        let logs = replies[0].as_array().ok_or(Error::Malformed("logs"))?;
        for log in logs {
            if parse_transfer(log)?.is_some_and(|found| found.id() == known.id()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn transactions(&self, block: u64) -> Result<Vec<Transaction>> {
        let replies =
            self.batch(&[Call::new("eth_getBlockByNumber", json!([tag(block), true]))])?;
        let transactions = replies[0].get("transactions").and_then(Value::as_array);
        transactions
            .ok_or(Error::Malformed("block"))?
            .iter()
            .map(parse_transaction)
            .collect()
    }

    /// The transactions of a block that `wallet` signed, each with its nonce.
    pub fn signed_by(&self, wallet: Address, block: u64) -> Result<Vec<(u64, String)>> {
        const MALFORMED: Error = Error::Malformed("transaction");
        let replies =
            self.batch(&[Call::new("eth_getBlockByNumber", json!([tag(block), true]))])?;
        let transactions = replies[0].get("transactions").and_then(Value::as_array);
        let transactions = transactions.ok_or(Error::Malformed("block"))?.iter();
        let own = transactions.filter(|transaction| {
            text(transaction, "from").and_then(Address::parse) == Some(wallet)
        });
        own.map(|transaction| {
            let nonce = small(transaction.get("nonce").ok_or(MALFORMED)?, "transaction")?;
            Ok((nonce, parse_hash(transaction, "hash").ok_or(MALFORMED)?))
        })
        .collect()
    }

    /// `None` for a transaction that is not known here, or not in a block yet.
    pub fn sent(&self, hash: &str) -> Result<Option<Sent>> {
        const MALFORMED: Error = Error::Malformed("transaction");
        let replies = self.batch(&[
            Call::new("eth_getTransactionByHash", json!([hash])),
            Call::new("eth_getTransactionReceipt", json!([hash])),
        ])?;
        let [transaction, receipt] = &replies[..] else {
            return Err(Error::Malformed("batch"));
        };
        let block = transaction.get("blockNumber").filter(|it| !it.is_null());
        let (Some(block), false) = (block, receipt.is_null()) else {
            return Ok(None);
        };
        let Transaction {
            from, to, value, ..
        } = parse_transaction(transaction)?;
        let logs = receipt.get("logs").and_then(Value::as_array);
        let mut transfers = Vec::new();
        for log in logs.ok_or(Error::Malformed("receipt"))? {
            transfers.extend(parse_transfer(log)?);
        }
        Ok(Some(Sent {
            block: small(block, "transaction")?,
            from,
            to,
            value,
            input: text(transaction, "input")
                .and_then(decode_hex)
                .ok_or(MALFORMED)?,
            succeeded: text(receipt, "status") != Some("0x0"),
            transfers,
        }))
    }

    /// The raw answers of a token's `symbol()` and `decimals()`; `None` where the call failed.
    pub fn token_metadata(&self, token: Address) -> Result<[Option<Vec<u8>>; 2]> {
        let symbol = eth_call(token, "0x95d89b41", "latest");
        let decimals = eth_call(token, "0x313ce567", "latest");
        let replies = self.try_batch(&[symbol, decimals])?;
        let data = |index: usize| {
            let reply: &Result<Value> = &replies[index];
            decode_hex(reply.as_ref().ok()?.as_str()?)
        };
        Ok([data(0), data(1)])
    }
}

fn tag(block: u64) -> String {
    format!("{block:#x}")
}

fn native_calls(address: Address, block: u64) -> [Call; 2] {
    let params = json!([address.to_string(), tag(block)]);
    [
        Call::new("eth_getBalance", params.clone()),
        Call::new("eth_getTransactionCount", params),
    ]
}

fn eth_call(to: Address, data: &str, block: &str) -> Call {
    Call::new(
        "eth_call",
        json!([{"to": to.to_string(), "data": data}, block]),
    )
}

fn logs_call(from: u64, to: u64, topics: Value) -> Call {
    let filter = json!({"fromBlock": tag(from), "toBlock": tag(to), "topics": topics});
    Call::new("eth_getLogs", json!([filter]))
}

fn quantity(value: &Value, what: &'static str) -> Result<U256> {
    value
        .as_str()
        .and_then(parse_quantity)
        .ok_or(Error::Malformed(what))
}

fn small(value: &Value, what: &'static str) -> Result<u64> {
    quantity(value, what)?
        .try_into()
        .map_err(|_| Error::Malformed(what))
}

fn parse_native(replies: &[Value]) -> Result<(U256, u64)> {
    Ok((
        quantity(&replies[0], "balance")?,
        small(&replies[1], "nonce")?,
    ))
}

fn parse_token_balance(reply: Result<Value>) -> Result<Option<U256>> {
    let data = match reply {
        Ok(data) => data,
        Err(Error::Rpc { code, message }) if code == 3 || message.contains("revert") => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let data = data
        .as_str()
        .and_then(decode_hex)
        .ok_or(Error::Malformed("token balance"))?;
    Ok(first_word(&data))
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field)?.as_str()
}

/// A transaction hash, checked because it ends up in a link.
fn parse_hash(value: &Value, field: &str) -> Option<String> {
    let hash = text(value, field)?;
    (decode_hex(hash)?.len() == 32).then(|| hash.to_owned())
}

/// `None` for a log that is not an ERC-20 or ERC-721 transfer, or that a reorg removed.
///
/// The endpoint writes the envelope (block, hash, index), so an error there fails the round. The
/// contract writes the amount, so an odd one is only `Unreadable`: otherwise anyone could stop
/// the watch by sending a broken token.
fn parse_transfer(log: &Value) -> Result<Option<Transfer>> {
    const MALFORMED: Error = Error::Malformed("log");
    if log.get("removed").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let topics = log
        .get("topics")
        .and_then(Value::as_array)
        .ok_or(MALFORMED)?;
    let topic = |index: usize| topics.get(index).and_then(Value::as_str);
    if !topic(0).is_some_and(|topic| topic.eq_ignore_ascii_case(TRANSFER_TOPIC)) {
        return Ok(None);
    }
    let (Some(from), Some(to)) = (topic(1), topic(2)) else {
        return Ok(None);
    };
    let data = text(log, "data").and_then(decode_hex).ok_or(MALFORMED)?;
    let quantity = match topic(3) {
        Some(id) => parse_quantity(id).map(Quantity::Nft),
        None => first_word(&data).map(Quantity::Amount),
    };
    Ok(Some(Transfer {
        block: small(log.get("blockNumber").ok_or(MALFORMED)?, "log")?,
        index: small(log.get("logIndex").ok_or(MALFORMED)?, "log")?,
        tx: parse_hash(log, "transactionHash").ok_or(MALFORMED)?,
        token: text(log, "address")
            .and_then(Address::parse)
            .ok_or(MALFORMED)?,
        from: Address::from_topic(from).ok_or(MALFORMED)?,
        to: Address::from_topic(to).ok_or(MALFORMED)?,
        quantity: quantity.unwrap_or(Quantity::Unreadable),
    }))
}

fn parse_transaction(transaction: &Value) -> Result<Transaction> {
    const MALFORMED: Error = Error::Malformed("transaction");
    let to = match transaction.get("to") {
        None | Some(Value::Null) => None,
        Some(to) => Some(to.as_str().and_then(Address::parse).ok_or(MALFORMED)?),
    };
    Ok(Transaction {
        hash: parse_hash(transaction, "hash").ok_or(MALFORMED)?,
        from: text(transaction, "from")
            .and_then(Address::parse)
            .ok_or(MALFORMED)?,
        to,
        value: quantity(transaction.get("value").ok_or(MALFORMED)?, "transaction")?,
    })
}
