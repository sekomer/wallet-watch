//! The endpoints of one network: rotation, backoff, and the check that an endpoint's logs can be
//! trusted.

use std::ops::Range;
use std::time::{Duration, Instant};

use crate::config::{Wallet, Watched};
use crate::log;
use crate::networks::Network;
use crate::rpc::{Client, Error, Result, Transport, host};
use crate::watch::{Snapshot, Transfer};

/// Reads stay this many blocks behind the head, where nodes agree and reorgs are rare.
const HEAD_MARGIN: u64 = 3;
/// The widest log query. The width halves after a failure and doubles after a round
/// without one.
const MAX_LOG_RANGE: u64 = 1000;
/// Limits one round after a long outage; the next round continues.
const MAX_LOG_QUERIES: u32 = 40;
/// How many log queries a round may spend on the overlap with earlier rounds, and again on
/// unproven blocks.
const MAX_RECHECK_QUERIES: u32 = 5;
/// How many of the newest blocks stay in line to be asked again while nothing proves an endpoint.
const UNPROVEN_BLOCKS: u64 = 1000;
/// How long a second opinion on empty answers may hold up a round.
const CROSS_CHECK_BUDGET: Duration = Duration::from_secs(5);
const PROOF_LIFETIME: Duration = Duration::from_secs(3600);

const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
const LOGS_BACKOFF: Duration = Duration::from_secs(300);

const MISSING_TRANSFER: Error = Error::Malformed("answer: a transfer that exists is missing");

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
    /// The same for blocks that were answered before. They must not narrow the queries for new ones.
    recheck_range: u64,
    /// When this endpoint last showed that it returns transfers that exist.
    logs_proven_at: Option<Instant>,
}

pub struct Pool {
    network: String,
    chain_id: Option<u64>,
    endpoints: Vec<Endpoint>,
    /// The endpoint that worked last.
    current: usize,
    /// Where asking an unproven endpoint again goes on, so that it reaches every block in turn.
    recheck: u64,
    /// So many unproven blocks are worth asking a second endpoint: about five minutes.
    cross_check_after: u64,
}

pub struct Logs {
    pub transfers: Vec<Transfer>,
    pub coverage: Coverage,
    pub error: Option<String>,
}

/// How far the transfer logs of a network have been read.
#[derive(Clone, Debug)]
pub struct Coverage {
    /// Every block up to this one has been answered.
    pub scanned: u64,
    /// The parts of it that only one endpoint answered while nobody could vouch for it, so that an
    /// empty answer may be a wrong one. Oldest first.
    unproven: Vec<Unproven>,
    /// Where the overlap of the last round was left unread, if it was.
    unread_overlap: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
struct Unproven {
    blocks: Range<u64>,
    /// The endpoint that answered. It cannot confirm itself.
    by: usize,
}

impl Coverage {
    pub fn starting_after(block: u64) -> Self {
        Self {
            scanned: block,
            unproven: Vec::new(),
            unread_overlap: None,
        }
    }

    /// Where the overlap of the next round starts: `overlap` blocks back, or earlier to make up for
    /// one that was not read, but never more than `limit` blocks back.
    pub fn overlap_start(&self, overlap: u64, limit: u64) -> u64 {
        let next = self.scanned + 1;
        let start = next.saturating_sub(overlap);
        let unread = self.unread_overlap.unwrap_or(start);
        start.min(unread).max(next.saturating_sub(limit))
    }

    /// The oldest block that can be asked for again, apart from the overlap of the rounds.
    pub fn oldest_open(&self) -> u64 {
        let oldest = self.unproven.first();
        oldest.map_or(self.scanned + 1, |open| open.blocks.start)
    }

    /// Takes in an answer. It settles the blocks if the endpoint is proven, or if another one
    /// answered for them before.
    fn add(&mut self, answered: Range<u64>, by: usize, proven: bool) {
        if answered.is_empty() {
            return;
        }
        self.settle(&answered, |open| proven || open.by != by);
        let new = answered.start.max(self.scanned + 1)..answered.end;
        if !proven && !new.is_empty() {
            match self.unproven.last_mut() {
                Some(last) if last.by == by && last.blocks.end == new.start => {
                    last.blocks.end = new.end;
                }
                _ => self.unproven.push(Unproven { blocks: new, by }),
            }
        }
        self.scanned = self.scanned.max(answered.end - 1);
    }

    /// Cuts `blocks` out of the unproven parts that `applies` picks.
    fn settle(&mut self, blocks: &Range<u64>, applies: impl Fn(&Unproven) -> bool) {
        let mut left = Vec::new();
        for open in self.unproven.drain(..) {
            if !applies(&open) {
                left.push(open);
                continue;
            }
            let Range { start, end } = open.blocks;
            for blocks in [start..end.min(blocks.start), start.max(blocks.end)..end] {
                if !blocks.is_empty() {
                    left.push(Unproven { blocks, ..open });
                }
            }
        }
        self.unproven = left;
    }
}

/// Consecutive blocks to read logs of, and how far that got.
struct Scan {
    /// The first block that was answered.
    start: u64,
    next: u64,
    to: u64,
    /// The first query may reach back to here if that takes no further query.
    reach: u64,
    queries: u32,
    /// The blocks were answered before.
    again: bool,
    /// A query failed.
    failed: bool,
}

impl Scan {
    fn new_blocks(next: u64, to: u64, reach: u64) -> Self {
        Self {
            start: next,
            next,
            to,
            reach,
            queries: MAX_LOG_QUERIES,
            again: false,
            failed: false,
        }
    }

    fn again(blocks: Range<u64>) -> Self {
        Self {
            start: blocks.start,
            next: blocks.start,
            to: blocks.end.saturating_sub(1),
            reach: blocks.start,
            queries: MAX_RECHECK_QUERIES,
            again: true,
            failed: false,
        }
    }

    fn answered(&self) -> Range<u64> {
        self.start..self.next
    }

    /// The first block of a query over `width` blocks.
    fn query_start(&self, width: u64) -> u64 {
        if self.next > self.start {
            return self.next;
        }
        let left = self.to - self.next + 1;
        let room = left.next_multiple_of(width) - left;
        self.next.saturating_sub(room).max(self.reach)
    }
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
    pub fn new(network: &Network, now: Instant) -> Self {
        let endpoints = network.rpcs.iter().map(|url| Endpoint {
            url: url.clone(),
            verified: false,
            failures: 0,
            retry_at: now,
            logs_retry_at: now,
            logs_failing: false,
            log_range: MAX_LOG_RANGE,
            recheck_range: MAX_LOG_RANGE,
            logs_proven_at: None,
        });
        Self {
            network: network.name.clone(),
            chain_id: network.chain_id,
            endpoints: endpoints.collect(),
            current: 0,
            recheck: 0,
            cross_check_after: network.lookback,
        }
    }

    /// Known once an endpoint has answered.
    pub fn chain_id(&self) -> Option<u64> {
        self.chain_id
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

    /// Asks the endpoints in turn until one has an answer. `Ok(None)` means that none has it.
    ///
    /// This is for what may be missing in one place and known in another, so a failure is not held
    /// against an endpoint.
    pub fn ask<T>(
        &mut self,
        round: Round,
        question: impl Fn(Client) -> Result<Option<T>>,
    ) -> std::result::Result<Option<T>, String> {
        let mut problem = None;
        for index in self.order(round.now, |endpoint| endpoint.retry_at) {
            let verified = self.verify(index, round);
            let client = round.client(&self.endpoints[index].url);
            match verified.and_then(|()| question(client)) {
                Ok(Some(answer)) => return Ok(Some(answer)),
                Ok(None) => {}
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

    /// Reads the transfers of the wallets in an inclusive block range, across endpoints if needed:
    /// the blocks nobody has answered for come first, then a few queries go to the ones before
    /// them, and to older ones whose answers are still unproven.
    pub fn read_logs(
        &mut self,
        round: Round,
        wallets: &[Wallet],
        (from, to): (u64, u64),
        mut coverage: Coverage,
    ) -> Logs {
        let mut next = coverage.scanned + 1;
        coverage.unread_overlap = Some(from);
        let mut transfers = Vec::new();
        let mut last_error = Some("no endpoint".to_owned());
        for index in self.log_order(round.now) {
            let mut new = Scan::new_blocks(next, to, from);
            let result = self.verify(index, round);
            let endpoint = &mut self.endpoints[index];
            let result = result
                .and_then(|()| endpoint.prove_logs(round, to))
                .and_then(|()| endpoint.read_logs(round, wallets, &mut new, &mut transfers));
            next = new.next;
            let mut overlap = Scan::again(from..new.start);
            if result.is_ok() {
                // a failure is no problem of this round: the next one starts where it happened
                let _ = endpoint.read_logs(round, wallets, &mut overlap, &mut transfers);
                coverage.unread_overlap = (overlap.next < new.start).then_some(overlap.next);
            }
            let proven = endpoint.logs_proven_at.is_some();
            coverage.add(new.answered(), index, proven);
            coverage.add(overlap.answered(), index, proven);
            if let Err(error) = result {
                last_error = Some(self.logs_failed(index, round.now, &error));
                continue;
            }
            endpoint.logs_failing = false;
            last_error = None;
            if endpoint.logs_proven_at.is_some() || self.endpoints.len() == 1 {
                self.recheck(index, round, wallets, from, &mut coverage, &mut transfers);
            } else {
                self.cross_check(index, round, wallets, &mut coverage, &mut transfers);
            }
            // only now, so that the older blocks were read with a width that is known to work
            if !new.failed {
                let range = &mut self.endpoints[index].log_range;
                *range = wider(*range);
            }
            break;
        }
        Logs {
            transfers,
            coverage,
            error: last_error,
        }
    }

    /// Asks all endpoints for logs again, with wide queries: they failed at blocks that are given up.
    pub fn forget_log_failures(&mut self) {
        for endpoint in &mut self.endpoints {
            endpoint.logs_retry_at = endpoint.retry_at;
            endpoint.log_range = MAX_LOG_RANGE;
            endpoint.recheck_range = MAX_LOG_RANGE;
        }
    }

    /// Leaves the logs of an endpoint alone for a while.
    fn logs_failed(&mut self, index: usize, now: Instant, error: &Error) -> String {
        let endpoint = &mut self.endpoints[index];
        endpoint.logs_retry_at = now + LOGS_BACKOFF;
        endpoint.logs_proven_at = None;
        let error = format!("{}: transfer logs: {error}", host(&endpoint.url));
        if !std::mem::replace(&mut endpoint.logs_failing, true) {
            log!("warning: {}: {error}", self.network);
        }
        error
    }

    /// Asks for unproven blocks at an endpoint other than the one that answered for them, once
    /// the oldest are a few minutes old. They are settled when it agrees that there is nothing, or
    /// shows what the first one left out. While no other endpoint answers, they stay open. Two
    /// endpoints that both hide their logs are believed.
    ///
    /// `reader` has just read the new blocks, so a failure here is not held against it.
    fn cross_check(
        &mut self,
        reader: usize,
        round: Round,
        wallets: &[Wallet],
        coverage: &mut Coverage,
        transfers: &mut Vec<Transfer>,
    ) {
        if coverage.scanned + 1 - coverage.oldest_open() < self.cross_check_after {
            return;
        }
        let ready = self.log_order(round.now);
        let checkable = |open: &&Unproven| ready.iter().any(|index| *index != open.by);
        let Some(open) = coverage.unproven.iter().find(checkable).cloned() else {
            return;
        };
        let round = Round {
            deadline: round.deadline.min(Instant::now() + CROSS_CHECK_BUDGET),
            ..round
        };
        let known = transfers.len();
        let mut scan = Scan::again(open.blocks);
        for index in ready.into_iter().filter(|index| *index != open.by) {
            let result = self.verify(index, round).and_then(|()| {
                self.endpoints[index].read_logs(round, wallets, &mut scan, transfers)
            });
            match result {
                Ok(()) => {
                    self.endpoints[index].logs_failing = false;
                    break;
                }
                Err(_) if index == reader => {}
                Err(error) => {
                    self.logs_failed(index, round.now, &error);
                }
            }
        }
        coverage.settle(&scan.answered(), |_| true);
        if transfers.len() > known {
            self.logs_failed(open.by, round.now, &MISSING_TRANSFER);
        }
    }

    /// Asks an endpoint again for unproven blocks before `from`. A proven one settles them. From an
    /// unproven one only a transfer it missed before is news.
    ///
    /// A failure here costs nothing but the attempt: the new blocks have been read.
    fn recheck(
        &mut self,
        index: usize,
        round: Round,
        wallets: &[Wallet],
        from: u64,
        coverage: &mut Coverage,
        transfers: &mut Vec<Transfer>,
    ) {
        let endpoint = &mut self.endpoints[index];
        let newest = coverage.unproven.last().map_or(0, |open| open.blocks.end);
        let mut open = coverage.oldest_open()..newest;
        let proven = endpoint.logs_proven_at.is_some();
        if !proven {
            open.end = open.end.min(from);
        }
        if !open.is_empty() {
            let start = if !proven && open.contains(&self.recheck) {
                self.recheck
            } else {
                open.start
            };
            let mut scan = Scan::again(start..open.end);
            let _ = endpoint.read_logs(round, wallets, &mut scan, transfers);
            self.recheck = scan.next;
            coverage.add(scan.answered(), index, endpoint.logs_proven_at.is_some());
        }
        // On a quiet network there may never be a proof, so the oldest blocks are let go in time.
        // This is the limit of a network with a single endpoint: if that one hides its logs and no
        // block near the head has a transfer to test it with, transfers of unknown tokens are
        // missed. Coins and TOKENS are not affected, since their balances are watched.
        if endpoint.logs_proven_at.is_none() {
            let oldest = (coverage.scanned + 1).saturating_sub(UNPROVEN_BLOCKS);
            coverage.settle(&(0..oldest), |_| true);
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

    fn log_order(&self, now: Instant) -> Vec<usize> {
        self.order(now, |endpoint| {
            endpoint.retry_at.max(endpoint.logs_retry_at)
        })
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
    /// Renews the proof that this endpoint returns logs once it is old. Without a transfer to test
    /// with, the endpoint stays unproven, and that is no error.
    fn prove_logs(&mut self, round: Round, newest: u64) -> Result<()> {
        let fresh = |at: Instant| round.now.saturating_duration_since(at) < PROOF_LIFETIME;
        if !self.logs_proven_at.is_some_and(fresh) {
            let proven = prove_logs(round.client(&self.url), newest)?;
            self.logs_proven_at = proven.then_some(round.now);
        }
        Ok(())
    }

    /// Appends what it finds and moves `scan` past every block that has been answered.
    fn read_logs(
        &mut self,
        round: Round,
        wallets: &[Wallet],
        scan: &mut Scan,
        transfers: &mut Vec<Transfer>,
    ) -> Result<()> {
        let client = round.client(&self.url);
        let range = if scan.again {
            // what was too wide for the new blocks needs no second refusal
            self.recheck_range = self.recheck_range.min(self.log_range);
            &mut self.recheck_range
        } else {
            &mut self.log_range
        };
        while scan.next <= scan.to && scan.queries > 0 {
            scan.queries -= 1;
            let start = scan.query_start(*range);
            let end = scan.to.min(start + *range - 1);
            let blocks = end - start + 1;
            match client.transfers(wallets, start, end) {
                Ok(found) => {
                    if !found.is_empty() {
                        self.logs_proven_at.get_or_insert(round.now);
                    }
                    transfers.extend(found);
                    scan.start = scan.start.min(start);
                    scan.next = end + 1;
                }
                Err(error) => {
                    // Every provider words its range limit differently, and some just time out.
                    // So any failure makes the next query smaller; a refusal is retried at once.
                    *range = (blocks / 2).max(1);
                    scan.failed = true;
                    if blocks == 1 || !matches!(error, Error::Rpc { .. }) {
                        return Err(error);
                    }
                }
            }
        }
        if scan.again && !scan.failed {
            *range = wider(*range);
        }
        Ok(())
    }
}

fn wider(range: u64) -> u64 {
    (range * 2).min(MAX_LOG_RANGE)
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
        Err(MISSING_TRANSFER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The unproven blocks as (first, end, endpoint).
    fn open(coverage: &Coverage) -> Vec<(u64, u64, usize)> {
        let open = coverage.unproven.iter();
        open.map(|open| (open.blocks.start, open.blocks.end, open.by))
            .collect()
    }

    #[test]
    fn coverage_keeps_what_is_unproven_until_it_is_proven() {
        let mut coverage = Coverage::starting_after(100);
        coverage.add(90..111, 0, true);
        assert_eq!((coverage.scanned, coverage.oldest_open()), (110, 111));

        coverage.add(101..121, 0, false);
        assert_eq!(
            open(&coverage),
            [(111, 121, 0)],
            "proven blocks stay proven"
        );
        coverage.add(111..131, 0, false);
        assert_eq!(open(&coverage), [(111, 131, 0)]);

        coverage.add(121..121, 0, true);
        assert_eq!(open(&coverage), [(111, 131, 0)], "no answer proves nothing");
        coverage.add(121..141, 0, true);
        assert_eq!(open(&coverage), [(111, 121, 0)]);
        coverage.add(113..116, 0, true);
        assert_eq!(open(&coverage), [(111, 113, 0), (116, 121, 0)]);
        coverage.add(111..121, 0, true);
        assert_eq!((coverage.scanned, coverage.oldest_open()), (140, 141));
    }

    #[test]
    fn coverage_is_settled_by_a_second_endpoint_but_not_by_the_same_one() {
        let mut coverage = Coverage::starting_after(100);
        coverage.add(101..121, 0, false);
        coverage.add(111..131, 1, false);
        assert_eq!(open(&coverage), [(101, 111, 0), (121, 131, 1)]);
        coverage.add(101..131, 0, false);
        assert_eq!(open(&coverage), [(101, 111, 0)]);
    }
}
