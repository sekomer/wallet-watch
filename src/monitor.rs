//! One network's watch: reads a round, turns it into messages, and moves on only when those
//! messages have been accepted.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::address::Address;
use crate::config::Watched;
use crate::enrich::{self, TokenInfo};
use crate::log;
use crate::pool::{Coverage, Pool, Round};
use crate::report::{self, Details};
use crate::rpc::Transport;
use crate::telegram::{Message, Notifier, split};
use crate::watch::{Kind, Movement, Snapshot, Transfer, diff};

/// No round may hold up the other networks for longer than this.
const ROUND_BUDGET: Duration = Duration::from_secs(45);
/// How long an alert may wait for its transaction links.
const ENRICH_BUDGET: Duration = Duration::from_secs(5);
const OUTAGE: Duration = Duration::from_secs(600);
const MAX_CACHED_TOKENS: usize = 256;

/// Everything a network remembers between rounds.
struct State {
    snapshot: Snapshot,
    /// Falls behind the snapshot when logs fail.
    coverage: Coverage,
    /// Transfers already reported from blocks that are asked again, with their block.
    reported: HashMap<(String, u64), u64>,
}

/// The first good read, kept until the state from before it is known. The look-back must not move
/// along with the head while it is being repeated.
struct Start {
    since: Instant,
    /// The block to look back to.
    from: u64,
    first: Snapshot,
}

pub struct Monitor {
    watched: Watched,
    pool: Pool,
    start: Option<Start>,
    state: Option<State>,
    /// The state to adopt once `outbox` is empty.
    next: Option<State>,
    outbox: VecDeque<Message>,
    /// A known balance moved and nobody has asked about it yet.
    alarm: bool,
    tokens: HashMap<Address, TokenInfo>,
    rpc_health: Health,
    logs_health: Health,
}

struct Health {
    last_good: Instant,
    warned: bool,
}

impl Health {
    /// Returns whether an earlier warning is over.
    fn good(&mut self, now: Instant) -> bool {
        self.last_good = now;
        std::mem::take(&mut self.warned)
    }

    /// Returns whether it is time for the one warning.
    fn bad(&mut self, now: Instant) -> bool {
        let due = !self.warned && now.saturating_duration_since(self.last_good) >= OUTAGE;
        self.warned |= due;
        due
    }
}

impl Monitor {
    pub fn new(watched: Watched, now: Instant) -> Self {
        let pool = Pool::new(&watched.network, now);
        let health = || Health {
            last_good: now,
            warned: false,
        };
        Self {
            watched,
            pool,
            start: None,
            state: None,
            next: None,
            outbox: VecDeque::new(),
            alarm: false,
            tokens: HashMap::new(),
            rpc_health: health(),
            logs_health: health(),
        }
    }

    /// Reads what happened since the last delivered round and queues messages about it. Does
    /// nothing while messages wait: the next read then starts from the last delivered state.
    pub fn poll(&mut self, transport: &dyn Transport, now: Instant) {
        if !self.delivered() {
            return;
        }
        let round = Round {
            transport,
            now,
            deadline: Instant::now() + ROUND_BUDGET,
        };
        let known = self.latest().map(|snapshot| snapshot.block);
        let name = self.watched.network.name.clone();
        let problem = match self.pool.read_state(round, &self.watched, known) {
            Ok(Some(snapshot)) => {
                if self.rpc_health.good(now) {
                    self.notice(format!("{name}: watching again"));
                }
                self.process(round, snapshot);
                return;
            }
            Ok(None) => "endpoints answer but have no new block".to_owned(),
            Err(error) => error,
        };
        // without state there is no log query either, so its clock must not run
        self.logs_health.last_good = now;
        if self.rpc_health.bad(now) {
            self.notice(format!(
                "{name}: not watching, no working endpoint for {} minutes\nlast problem: {problem}",
                OUTAGE.as_secs() / 60
            ));
        }
    }

    /// What a watch that has just started compares with: older balances, and the block from which
    /// transfers are read. `None` means to try again next round.
    ///
    /// Only an endpoint that no longer has the old balances is a reason to do without them.
    /// Anything else may pass, and going on would lose the moves made while the service was down.
    fn look_back(&mut self, round: Round, now: &Snapshot) -> Option<(Snapshot, u64)> {
        let lookback = self.watched.network.lookback;
        let start = self.start.get_or_insert_with(|| Start {
            since: round.now,
            from: now.block.saturating_sub(lookback),
            first: now.clone(),
        });
        let (since, from) = (start.since, start.from);
        let first = start.first.clone();
        let name = &self.watched.network.name;
        match self.pool.read_history(round, &self.watched, from) {
            Ok(earlier) => Some((earlier.unwrap_or(first), from)),
            Err(problem) if round.now.saturating_duration_since(since) < OUTAGE => {
                // one line per start, not one per round
                if since == round.now {
                    log!("warning: {name}: balances from before the start: {problem}");
                }
                None
            }
            Err(problem) => {
                self.notice(format!(
                    "{name}: balances from before the start unreadable for {} minutes, moves before \
                     block {} may be missing (last problem: {problem})",
                    OUTAGE.as_secs() / 60,
                    first.block
                ));
                Some((first, from))
            }
        }
    }

    fn process(&mut self, round: Round, now: Snapshot) {
        let name = self.watched.network.name.clone();
        let (before, coverage, mut reported) = match &self.state {
            Some(state) => (
                state.snapshot.clone(),
                state.coverage.clone(),
                state.reported.clone(),
            ),
            None => {
                let Some((before, from)) = self.look_back(round, &now) else {
                    // no log query in this round, so its clock must not run
                    self.logs_health.last_good = round.now;
                    return;
                };
                (before, Coverage::starting_after(from), HashMap::new())
            }
        };

        let lookback = self.watched.network.lookback;
        let from = match self.state {
            Some(_) => coverage.overlap_start(self.watched.network.log_overlap(), lookback),
            None => coverage.scanned + 1,
        };
        let logs = self
            .pool
            .read_logs(round, &self.watched.wallets, (from, now.block), coverage);
        match &logs.error {
            None => {
                if self.logs_health.good(round.now) {
                    self.notice(format!("{name}: token transfers are readable again"));
                }
            }
            Some(error) => {
                if self.logs_health.bad(round.now) {
                    self.notice(format!(
                        "{name}: token transfers unreadable for {} minutes, coin and TOKENS balances \
                         are still watched\nlast problem: {error}",
                        OUTAGE.as_secs() / 60
                    ));
                }
            }
        }
        let mut transfers: Vec<Transfer> = Vec::new();
        for transfer in logs.transfers {
            let (tx, index) = transfer.id();
            if reported
                .insert((tx.to_owned(), index), transfer.block)
                .is_none()
            {
                transfers.push(transfer);
            }
        }
        let oldest = logs.coverage.oldest_open();
        reported.retain(|_, block| *block + lookback >= oldest);

        let movements = diff(&self.watched, &before, &now, &transfers);
        if !movements.is_empty() {
            let details = self.look_up(round, &before, &now, &movements);
            let catching_up = self.state.is_none();
            let message = report::movements(&self.watched, &now, &movements, &details, catching_up);
            log!(
                "{name}: {} movements up to block {}",
                movements.len(),
                now.block
            );
            self.alarm |= !message.silent;
            self.queue(message);
        }

        self.next = Some(State {
            snapshot: keep_known_balances(&before, now),
            coverage: logs.coverage,
            reported,
        });
        self.start = None;
    }

    fn look_up(
        &mut self,
        round: Round,
        before: &Snapshot,
        now: &Snapshot,
        movements: &[Movement],
    ) -> Details {
        let client = self.pool.client(round).with_budget(ENRICH_BUDGET);
        let mut details = Details::default();
        for movement in movements {
            match &movement.kind {
                Kind::Native {
                    before: old,
                    after: new,
                } => {
                    let wallet = self.watched.wallets[movement.wallet].address;
                    let changes =
                        enrich::find_changes(client, wallet, (before.block, old), (now.block, new));
                    details.changes.insert(movement.wallet, changes);
                }
                Kind::Unknown { transfer, .. } => {
                    let token = transfer.token;
                    if !self.tokens.contains_key(&token)
                        && let Ok(info) = enrich::token_info(client, token)
                    {
                        if self.tokens.len() >= MAX_CACHED_TOKENS {
                            self.tokens.clear();
                        }
                        self.tokens.insert(token, info);
                    }
                    if let Some(info) = self.tokens.get(&token) {
                        details.tokens.insert(token, info.clone());
                    }
                }
                Kind::Token { .. } | Kind::TokenBalance { .. } => {}
            }
        }
        details
    }

    fn notice(&mut self, text: String) {
        log!("warning: {}", text.replace('\n', ", "));
        self.queue(Message {
            text,
            silent: false,
        });
    }

    fn queue(&mut self, message: Message) {
        let silent = message.silent;
        let parts = split(&message.text).into_iter();
        self.outbox
            .extend(parts.map(|text| Message { text, silent }));
    }

    /// Sends what is queued. A part leaves the queue once it is accepted, so a retry never
    /// repeats it.
    pub fn deliver(&mut self, notifier: &dyn Notifier) -> Result<(), String> {
        while let Some(message) = self.outbox.front() {
            notifier.send(message)?;
            self.outbox.pop_front();
        }
        if let Some(next) = self.next.take() {
            self.state = Some(next);
        }
        Ok(())
    }

    /// Whether a movement worth waking somebody for was found since the last call. It does not wait
    /// for the message about it to be delivered.
    pub fn take_alarm(&mut self) -> bool {
        std::mem::take(&mut self.alarm)
    }

    pub fn delivered(&self) -> bool {
        self.outbox.is_empty() && self.next.is_none()
    }

    pub fn queued(&self) -> impl Iterator<Item = &Message> {
        self.outbox.iter()
    }

    fn latest(&self) -> Option<&Snapshot> {
        let state = self.next.as_ref().or(self.state.as_ref());
        let first = self.start.as_ref().map(|start| &start.first);
        state.map(|state| &state.snapshot).or(first)
    }

    /// Whether the balances of this network have been read at least once.
    pub fn has_state(&self) -> bool {
        self.latest().is_some()
    }

    pub fn balances(&self) -> String {
        report::balances(&self.watched, self.latest())
    }

    pub fn describe_endpoints(&self) -> String {
        self.pool.describe()
    }
}

/// A token that gave no balance this round keeps its last known one, so the next good read is
/// compared with that and nothing slips through the gap.
fn keep_known_balances(before: &Snapshot, mut now: Snapshot) -> Snapshot {
    for (old, new) in before.accounts.iter().zip(&mut now.accounts) {
        for (old, new) in old.tokens.iter().zip(&mut new.tokens) {
            *new = new.or(*old);
        }
    }
    now
}
