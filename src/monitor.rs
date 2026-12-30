//! One network's watch: reads a round, turns it into messages, and moves on only when those
//! messages have been accepted.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::address::Address;
use crate::config::Watched;
use crate::enrich::{self, TokenInfo};
use crate::log;
use crate::pool::{Coverage, Pool, Round};
use crate::report::{self, Details, Since};
use crate::rpc::{Client, Transport};
use crate::saved::{Saved, SavedAccount, StateDir, StateFile};
use crate::telegram::{Message, Notifier, split};
use crate::watch::{Kind, Movement, Snapshot, Transfer, diff};

/// No round may hold up the other networks for longer than this.
const ROUND_BUDGET: Duration = Duration::from_secs(45);
/// How long an alert may wait for its transaction links.
pub(crate) const ENRICH_BUDGET: Duration = Duration::from_secs(5);
pub(crate) const OUTAGE: Duration = Duration::from_secs(600);
const MAX_CACHED_TOKENS: usize = 256;
/// How far back transfers are read after a stop, in look-backs: about six hours. It takes a few
/// rounds. Coins and TOKENS have no such limit, since their balances are compared.
const MAX_CATCH_UP: u64 = 72;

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

/// What a round found, between two blocks.
pub struct Moves {
    pub movements: Vec<Movement>,
    pub after: u64,
    pub to: u64,
    pub at: Instant,
}

pub struct Monitor {
    watched: Watched,
    pool: Pool,
    start: Option<Start>,
    state: Option<State>,
    /// Where the state is kept between runs, if it is.
    file: Option<StateFile>,
    /// The state came from the file, and no round has been compared with it yet.
    resumed: bool,
    /// Since when the transfers of a longer stop are being read.
    catching_up: Option<Instant>,
    /// Wallets, by index, that the last run did not watch. Transfers up to the block are older than
    /// their watch and not reported.
    joined: HashMap<usize, u64>,
    /// The time of the last round.
    now: Instant,
    /// The state to adopt once `outbox` is empty.
    next: Option<State>,
    outbox: VecDeque<Message>,
    /// A known balance moved and nobody has asked about it yet.
    alarm: bool,
    /// What the last message about movements was made from.
    moves: Option<Moves>,
    tokens: HashMap<Address, TokenInfo>,
    rpc_health: Health,
    logs_health: Health,
}

pub(crate) struct Health {
    last_good: Instant,
    warned: bool,
}

impl Health {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            last_good: now,
            warned: false,
        }
    }

    /// Returns whether an earlier warning is over.
    pub(crate) fn good(&mut self, now: Instant) -> bool {
        self.last_good = now;
        std::mem::take(&mut self.warned)
    }

    /// Nothing was asked for, so the time must not run.
    pub(crate) fn idle(&mut self, now: Instant) {
        self.last_good = now;
    }

    /// Returns whether it is time for the one warning.
    pub(crate) fn bad(&mut self, now: Instant) -> bool {
        let due = !self.warned && now.saturating_duration_since(self.last_good) >= OUTAGE;
        self.warned |= due;
        due
    }
}

impl Monitor {
    pub fn new(watched: Watched, now: Instant) -> Self {
        let pool = Pool::new(&watched.network, now);
        Self {
            watched,
            pool,
            start: None,
            state: None,
            file: None,
            resumed: false,
            catching_up: None,
            joined: HashMap::new(),
            now,
            next: None,
            outbox: VecDeque::new(),
            alarm: false,
            moves: None,
            tokens: HashMap::new(),
            rpc_health: Health::new(now),
            logs_health: Health::new(now),
        }
    }

    /// Goes on from the state in this directory, and keeps it up to date.
    pub fn keep_in(mut self, dir: &StateDir) -> Self {
        self.file = Some(dir.file(&self.watched.network.name));
        self
    }

    /// Reads what happened since the last delivered round and queues messages about it. Does
    /// nothing while messages wait: the next read then starts from the last delivered state.
    pub fn poll(&mut self, transport: &dyn Transport, now: Instant) {
        if !self.delivered() {
            return;
        }
        self.now = now;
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
        self.logs_health.idle(now);
        if self.rpc_health.bad(now) {
            self.notice(format!(
                "{name}: not watching, no working endpoint for {} minutes\nlast problem: {problem}",
                OUTAGE.as_secs() / 60
            ));
        }
    }

    /// Takes over the state an earlier run saved, if there is one that fits. However old it is, a
    /// balance that differs from it has moved. `now` becomes a newer read if the first one came
    /// from an endpoint that is stuck.
    fn resume(&mut self, round: Round, now: &mut Snapshot) {
        let Some(file) = &self.file else {
            return;
        };
        let saved = match file.load() {
            Ok(Some(saved)) => saved,
            Ok(None) => return,
            Err(problem) => return self.start_afresh(&problem),
        };
        if self.pool.chain_id() != Some(saved.chain_id) {
            return self.start_afresh("it is of another chain");
        }
        let name = self.watched.network.name.clone();
        let lookback = self.watched.network.lookback;
        if now.block + lookback < saved.block {
            let newer = self
                .pool
                .read_state(round, &self.watched, Some(saved.block));
            let Ok(Some(newer)) = newer else {
                return self.start_afresh("it is ahead of the chain");
            };
            *now = newer;
        }

        let mut new = self.watched.clone();
        new.wallets
            .retain(|wallet| !saved.accounts.contains_key(&wallet.address));
        if new.wallets.len() == self.watched.wallets.len() {
            return;
        }
        let mut scanned = saved.scanned;
        let from = now.block.saturating_sub(lookback);
        let mut earlier = None;
        if !new.wallets.is_empty() {
            scanned = scanned.min(from);
            // tried once: the wallets that were watched before must not wait for this
            earlier = self
                .pool
                .read_history(round, &new, from)
                .unwrap_or_else(|problem| {
                    self.notice(format!(
                        "{name}: balances of new wallets from before the start unreadable, their \
                         moves before block {} may be missing (last problem: {problem})",
                        now.block
                    ));
                    None
                });
        }
        let mut earlier = earlier.map(|snapshot| snapshot.accounts.into_iter());
        let mut accounts = Vec::new();
        for (index, wallet) in self.watched.wallets.iter().enumerate() {
            accounts.push(match saved.accounts.get(&wallet.address) {
                // a new token has nothing to compare with, but its transfers are read
                Some(known) => known.at(saved.block, &self.watched.tokens),
                None => {
                    self.joined.insert(index, from);
                    let earlier = earlier.as_mut().and_then(Iterator::next);
                    earlier.unwrap_or_else(|| now.accounts[index].clone())
                }
            });
        }

        let oldest = now.block.saturating_sub(MAX_CATCH_UP * lookback);
        if scanned < oldest {
            self.not_checked(scanned, oldest, "the service was stopped for too long");
            scanned = oldest;
        }
        self.catching_up = (scanned + lookback < now.block).then_some(round.now);
        self.resumed = true;
        self.state = Some(State {
            snapshot: Snapshot {
                block: saved.block,
                accounts,
            },
            coverage: Coverage::starting_after(scanned),
            reported: saved.reported,
        });
    }

    /// Does without the saved state, as if none had been kept.
    fn start_afresh(&mut self, problem: &str) {
        if let Some(file) = &mut self.file {
            file.replace();
        }
        self.notice(format!(
            "{}: cannot use the saved state, {problem}. Moves made while the service was stopped \
             may be missing",
            self.watched.network.name
        ));
    }

    /// Says which blocks are left out: those after `scanned`, up to `end`.
    fn not_checked(&mut self, scanned: u64, end: u64, reason: &str) {
        self.notice(format!(
            "{}: token transfers in blocks {} to {end} were not checked, {reason}. Coin and TOKENS \
             balances were",
            self.watched.network.name,
            scanned + 1
        ));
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

    fn process(&mut self, round: Round, mut now: Snapshot) {
        let name = self.watched.network.name.clone();
        if self.state.is_none() && self.start.is_none() {
            self.resume(round, &mut now);
        }
        // a quick restart can meet an endpoint that is a few blocks behind the saved state
        if (self.state.as_ref()).is_some_and(|state| now.block <= state.snapshot.block) {
            self.logs_health.idle(round.now);
            return;
        }
        let (before, coverage, mut reported) = match &self.state {
            Some(state) => (
                state.snapshot.clone(),
                state.coverage.clone(),
                state.reported.clone(),
            ),
            None => {
                let Some((before, from)) = self.look_back(round, &now) else {
                    // no log query in this round, so its clock must not run
                    self.logs_health.idle(round.now);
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
        let mut logs =
            self.pool
                .read_logs(round, &self.watched.wallets, (from, now.block), coverage);
        match &logs.error {
            None => {
                if self.logs_health.good(round.now) {
                    self.notice(format!("{name}: token transfers are readable again"));
                }
            }
            // the old blocks may be the reason, and giving up on them has its own line
            Some(_) if self.catching_up.is_some() => self.logs_health.idle(round.now),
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

        let mut movements = diff(&self.watched, &before, &now, &transfers);
        movements.retain(|movement| {
            let joined = self.joined.get(&movement.wallet);
            let block = movement.transfer().map(|transfer| transfer.block);
            block.is_none_or(|block| joined.is_none_or(|joined| block > *joined))
        });
        if !movements.is_empty() {
            let client = self.pool.client(round).with_budget(ENRICH_BUDGET);
            let details = look_up(
                client,
                &self.watched,
                &movements,
                self.resumed,
                &mut self.tokens,
            );
            let since = match self.state {
                None => Since::LookBack,
                Some(_) if self.resumed => Since::SavedState(before.block),
                Some(_) => Since::LastRound,
            };
            let message = report::movements(&self.watched, &now, &movements, &details, since);
            log!(
                "{name}: {} movements up to block {}",
                movements.len(),
                now.block
            );
            self.alarm |= !message.silent;
            self.queue(message);
            self.moves = Some(Moves {
                movements,
                after: before.block,
                to: now.block,
                at: round.now,
            });
        }

        if let Some(since) = self.catching_up {
            let recent = now.block.saturating_sub(lookback);
            let scanned = logs.coverage.scanned;
            if scanned >= recent {
                self.catching_up = None;
            } else if let Some(error) = &logs.error
                && round.now.saturating_duration_since(since) >= OUTAGE
            {
                // endpoints may no longer have logs that old, and new ones must not wait for them
                self.not_checked(scanned, recent, &format!("no endpoint has them ({error})"));
                logs.coverage = Coverage::starting_after(recent);
                self.pool.forget_log_failures();
                self.catching_up = None;
            }
        }

        self.resumed = false;
        self.next = Some(State {
            snapshot: keep_known_balances(&before, now),
            coverage: logs.coverage,
            reported,
        });
        self.start = None;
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
            self.save(&next);
            self.state = Some(next);
        }
        Ok(())
    }

    /// Only a delivered state is saved, so a crash repeats a message and its alarm instead of
    /// losing them.
    fn save(&mut self, state: &State) {
        let (Some(file), Some(chain_id)) = (&mut self.file, self.pool.chain_id()) else {
            return;
        };
        let wallets = self.watched.wallets.iter().zip(&state.snapshot.accounts);
        let accounts = wallets.map(|(wallet, account)| {
            let account = SavedAccount::new(account, &self.watched.tokens);
            (wallet.address, account)
        });
        let saved = Saved {
            chain_id,
            block: state.snapshot.block,
            scanned: state.coverage.oldest_open().saturating_sub(1),
            accounts: accounts.collect(),
            reported: state.reported.clone(),
        };
        file.save(saved, self.now);
    }

    /// Whether a movement worth waking somebody for was found since the last call. It does not wait
    /// for the message about it to be delivered.
    pub fn take_alarm(&mut self) -> bool {
        std::mem::take(&mut self.alarm)
    }

    /// What was found since the last call, for whoever wants to know where it went.
    pub fn take_moves(&mut self) -> Option<Moves> {
        self.moves.take()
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

/// Finds what goes with the movements, as far as `client` gets. `resumed` says that the state from
/// before them is of an earlier run.
pub(crate) fn look_up(
    client: Client,
    watched: &Watched,
    movements: &[Movement],
    resumed: bool,
    tokens: &mut HashMap<Address, TokenInfo>,
) -> Details {
    let mut details = Details::default();
    for movement in movements {
        match &movement.kind {
            Kind::Native {
                before: old,
                after: new,
            } => {
                let wallet = watched.wallets[movement.wallet].address;
                let first = (old.block, (old.balance, old.nonce));
                let last = (new.block, (new.balance, new.nonce));
                let mut changes = enrich::find_changes(client, wallet, first, last);
                // after a stop the endpoint may have only the newer part of the blocks
                let recent = new.block.saturating_sub(watched.network.lookback);
                if changes.is_empty()
                    && resumed
                    && old.block < recent
                    && let Ok(state) = client.native(wallet, recent)
                {
                    changes = enrich::find_changes(client, wallet, (recent, state), last);
                }
                details.changes.insert(movement.wallet, changes);
            }
            Kind::Unknown { transfer, .. } => {
                let token = transfer.token;
                if !tokens.contains_key(&token)
                    && let Ok(info) = enrich::token_info(client, token)
                {
                    if tokens.len() >= MAX_CACHED_TOKENS {
                        tokens.clear();
                    }
                    tokens.insert(token, info);
                }
                if let Some(info) = tokens.get(&token) {
                    details.tokens.insert(token, info.clone());
                }
            }
            Kind::Token { .. } | Kind::TokenBalance { .. } => {}
        }
    }
    details
}

/// A token that gave no balance this round keeps its last known one, so the next good read is
/// compared with that and nothing slips through the gap.
pub(crate) fn keep_known_balances(before: &Snapshot, mut now: Snapshot) -> Snapshot {
    for (old, new) in before.accounts.iter().zip(&mut now.accounts) {
        for (old, new) in old.tokens.iter().zip(&mut new.tokens) {
            *new = new.or(*old);
        }
    }
    now
}
