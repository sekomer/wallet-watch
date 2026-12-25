//! The endpoints of one network: rotation, backoff, and the check that an endpoint's logs can be
//! trusted.

use std::time::{Duration, Instant};

use crate::config::{Wallet, Watched};
use crate::log;
use crate::rpc::{Client, Error, Result, Transport, host};
use crate::watch::{Snapshot, Transfer};

/// Reads stay this many blocks behind the head, where nodes agree and reorgs are rare.
const HEAD_MARGIN: u64 = 3;
/// The widest log query. The width halves after a failure and doubles after a round
/// without one.
const MAX_LOG_RANGE: u64 = 1000;
/// Limits one round after a long outage; the next round continues.
const MAX_LOG_QUERIES: u32 = 40;
/// How many blocks of empty log answers are asked again while an endpoint is unproven.
const UNPROVEN_BLOCKS: u64 = 1000;
const PROOF_LIFETIME: Duration = Duration::from_secs(3600);

const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
const LOGS_BACKOFF: Duration = Duration::from_secs(300);

struct Endpoint {
    url: String,
    /// The chain id has been checked.
    verified: bool,
    failures: u32,
    retry_at: Instant,
    /// Log queries fail on their own: some endpoints serve balances but no logs.
    logs_retry_at: Instant,
    logs_failing: bool,
    log_range: u64,
    /// When this endpoint last showed that it returns transfers that exist.
    logs_proven_at: Option<Instant>,
}

pub struct Pool {
    network: String,
    chain_id: Option<u64>,
    endpoints: Vec<Endpoint>,
    /// The endpoint that worked last.
    current: usize,
}

pub struct Logs {
    pub transfers: Vec<Transfer>,
    /// Every block up to this one is covered.
    pub covered: u64,
    pub error: Option<String>,
}

/// The limits of one round.
#[derive(Clone, Copy)]
pub struct Round<'a> {
    pub transport: &'a dyn Transport,
    pub now: Instant,
    pub deadline: Instant,
}

impl<'a> Round<'a> {
    fn client(self, url: &'a str) -> Client<'a> {
        Client {
            transport: self.transport,
            url,
            deadline: self.deadline,
        }
    }
}

impl Pool {
    pub fn new(network: &str, chain_id: Option<u64>, urls: &[String], now: Instant) -> Self {
        let endpoints = urls.iter().map(|url| Endpoint {
            url: url.clone(),
            verified: false,
            failures: 0,
            retry_at: now,
            logs_retry_at: now,
            logs_failing: false,
            log_range: MAX_LOG_RANGE,
            logs_proven_at: None,
        });
        Self {
            network: network.to_owned(),
            chain_id,
            endpoints: endpoints.collect(),
            current: 0,
        }
    }

    /// The endpoint that worked last. Good for best-effort lookups.
    pub fn client<'a>(&'a self, round: Round<'a>) -> Client<'a> {
        round.client(&self.endpoints[self.current].url)
    }

    /// Reads all balances at one block newer than `known`.
    ///
    /// `Ok(None)` means that endpoints answer but none has a newer block.
    pub fn read_state(
        &mut self,
        round: Round,
        watched: &Watched,
        known: Option<u64>,
    ) -> std::result::Result<Option<Snapshot>, String> {
        let mut last_error = None;
        for index in self.order(round.now, |endpoint| endpoint.retry_at) {
            let result = self.read_state_from(index, round, watched, known);
            let endpoint = &mut self.endpoints[index];
            match result {
                Ok(snapshot) => {
                    endpoint.failures = 0;
                    // without a new block this one may be stuck: ask the others
                    if snapshot.is_some() {
                        self.current = index;
                        return Ok(snapshot);
                    }
                }
                Err(error) => {
                    let factor = 1 << endpoint.failures.min(8);
                    endpoint.retry_at = round.now + (FIRST_BACKOFF * factor).min(MAX_BACKOFF);
                    let error = format!("{}: {error}", host(&endpoint.url));
                    // one line per outage, not one per round
                    if endpoint.failures == 0 {
                        log!("warning: {}: {error}", self.network);
                    }
                    endpoint.failures = endpoint.failures.saturating_add(1);
                    last_error = Some(error);
                }
            }
        }
        last_error.map_or(Ok(None), Err)
    }

    /// Reads all balances at an older block, from any endpoint that still has them.
    ///
    /// `Ok(None)` means that every endpoint says it does not. One that fails in another way, or is
    /// being left alone after a failure, may still have them, and that is an error.
    pub fn read_history(
        &mut self,
        round: Round,
        watched: &Watched,
        block: u64,
    ) -> std::result::Result<Option<Snapshot>, String> {
        let ready = self.order(round.now, |endpoint| endpoint.retry_at);
        let resting = (0..self.endpoints.len()).find(|index| !ready.contains(index));
        let mut problem =
            resting.map(|index| format!("{}: failed earlier", host(&self.endpoints[index].url)));
        for index in ready {
            let verified = self.verify(index, round);
            let client = round.client(&self.endpoints[index].url);
            match verified.and_then(|()| read_snapshot(client, watched, block)) {
                Ok(snapshot) => {
                    self.current = index;
                    return Ok(Some(snapshot));
                }
                Err(error) if error.is_missing_history() => {}
                Err(error) => problem = Some(format!("{}: {error}", host(client.url))),
            }
        }
        problem.map_or(Ok(None), Err)
    }

    fn read_state_from(
        &mut self,
        index: usize,
        round: Round,
        watched: &Watched,
        known: Option<u64>,
    ) -> Result<Option<Snapshot>> {
        let head = self.verified_head(index, round)?;
        let block = head.saturating_sub(HEAD_MARGIN);
        if block == 0 {
            return Err(Error::Malformed("head: the node has no blocks"));
        }
        if known.is_some_and(|known| block <= known) {
            return Ok(None);
        }
        let client = round.client(&self.endpoints[index].url);
        read_snapshot(client, watched, block).map(Some)
    }

    fn verify(&mut self, index: usize, round: Round) -> Result<()> {
        if self.endpoints[index].verified {
            return Ok(());
        }
        self.verified_head(index, round).map(drop)
    }

    /// The head block, once the endpoint is known to serve the right chain.
    fn verified_head(&mut self, index: usize, round: Round) -> Result<u64> {
        let endpoint = &mut self.endpoints[index];
        let (chain_id, head) = round.client(&endpoint.url).chain_and_head()?;
        if *self.chain_id.get_or_insert(chain_id) != chain_id {
            return Err(Error::Malformed("chain id: this is another network"));
        }
        endpoint.verified = true;
        Ok(head)
    }

    /// Reads the transfers of the wallets in an inclusive block range, across endpoints if needed.
    pub fn read_logs(&mut self, round: Round, wallets: &[Wallet], from: u64, to: u64) -> Logs {
        let mut next = from;
        let mut transfers = Vec::new();
        let mut last_error = Some("no endpoint".to_owned());
        for index in self.order(round.now, |endpoint| {
            endpoint.retry_at.max(endpoint.logs_retry_at)
        }) {
            let result = self.verify(index, round);
            let endpoint = &mut self.endpoints[index];
            let result = result
                .and_then(|()| endpoint.read_logs(round, wallets, &mut next, to, &mut transfers));
            let Err(error) = result else {
                endpoint.logs_failing = false;
                last_error = None;
                break;
            };
            endpoint.logs_retry_at = round.now + LOGS_BACKOFF;
            endpoint.logs_proven_at = None;
            let error = format!("{}: transfer logs: {error}", host(&endpoint.url));
            if !std::mem::replace(&mut endpoint.logs_failing, true) {
                log!("warning: {}: {error}", self.network);
            }
            last_error = Some(error);
        }
        Logs {
            transfers,
            covered: next.saturating_sub(1),
            error: last_error,
        }
    }

    /// Endpoints to try, the current one first. When all are backing off, the one due next is
    /// tried anyway: a gentle request per round beats not looking.
    fn order(&self, now: Instant, due: impl Fn(&Endpoint) -> Instant) -> Vec<usize> {
        let count = self.endpoints.len();
        let due = |index: &usize| due(&self.endpoints[*index]);
        let all = (0..count).map(|offset| (self.current + offset) % count);
        let ready: Vec<usize> = all.clone().filter(|index| due(index) <= now).collect();
        if ready.is_empty() {
            all.min_by_key(due).into_iter().collect()
        } else {
            ready
        }
    }

    /// One line for `--check`: where the state came from, and whether logs are proven there.
    pub fn describe(&self) -> String {
        let proven = self
            .endpoints
            .iter()
            .find(|endpoint| endpoint.logs_proven_at.is_some());
        let logs = proven.map_or("not proven yet", |endpoint| host(&endpoint.url));
        format!(
            "state: {}, logs: {logs}",
            host(&self.endpoints[self.current].url)
        )
    }
}

impl Endpoint {
    /// Appends what it finds and moves `next` past every block that is reliably covered.
    fn read_logs(
        &mut self,
        round: Round,
        wallets: &[Wallet],
        next: &mut u64,
        to: u64,
        transfers: &mut Vec<Transfer>,
    ) -> Result<()> {
        let client = round.client(&self.url);
        let fresh = |at: Instant| round.now.saturating_duration_since(at) < PROOF_LIFETIME;
        if !self.logs_proven_at.is_some_and(fresh) {
            self.logs_proven_at = prove_logs(client, to)?.then_some(round.now);
        }
        let mut block = *next;
        let mut failed = false;
        for _ in 0..MAX_LOG_QUERIES {
            if block > to {
                break;
            }
            let end = to.min(block + self.log_range - 1);
            let blocks = end - block + 1;
            match client.transfers(wallets, block, end) {
                Ok(found) => {
                    if !found.is_empty() {
                        self.logs_proven_at.get_or_insert(round.now);
                    }
                    transfers.extend(found);
                    block = end + 1;
                    if self.logs_proven_at.is_some() {
                        *next = block;
                    }
                }
                Err(error) => {
                    // Every provider words its range limit differently, and some just time out.
                    // So any failure makes the next query smaller; a refusal is retried at once.
                    self.log_range = (blocks / 2).max(1);
                    failed = true;
                    if blocks == 1 || !matches!(error, Error::Rpc { .. }) {
                        return Err(error);
                    }
                }
            }
        }
        if !failed {
            self.log_range = (self.log_range * 2).min(MAX_LOG_RANGE);
        }
        // An unproven "nothing" is asked again next round, but not forever on a quiet network.
        *next = (*next).max(block.saturating_sub(UNPROVEN_BLOCKS));
        Ok(())
    }
}

fn read_snapshot(client: Client, watched: &Watched, block: u64) -> Result<Snapshot> {
    let accounts = client.accounts(&watched.wallets, &watched.tokens, block)?;
    Ok(Snapshot { block, accounts })
}

/// Some endpoints answer every log query with an empty list and no error. This takes a transfer
/// that a receipt proves and asks for it through the kind of query the service depends on.
///
/// `Ok(false)` means that there was no transfer to test with, which is normal on a quiet network
/// and says nothing about the endpoint.
fn prove_logs(client: Client, newest: u64) -> Result<bool> {
    let known = match client.sample_transfer(newest) {
        Ok(Some(known)) => known,
        Err(error @ (Error::Transport(_) | Error::Http(_))) => return Err(error),
        Ok(None) | Err(_) => return Ok(false),
    };
    if client.finds(&known)? {
        Ok(true)
    } else {
        Err(Error::Malformed(
            "answer: a transfer that exists is missing",
        ))
    }
}
