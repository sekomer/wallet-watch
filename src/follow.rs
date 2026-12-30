//! Follows the money of the watched wallets of a network: the wallets that got some are watched
//! too, and the wallets that get it from them.
//!
//! This is a watch of its own next to the `Monitor`, with its own endpoints' state, messages and
//! file, so that nothing that goes wrong here can touch the wallets of the settings.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::address::Address;
use crate::alarm::Phones;
use crate::amount::U256;
use crate::config::{Wallet, Watched};
use crate::log;
use crate::monitor::{ENRICH_BUDGET, Health, Monitor, OUTAGE, keep_known_balances, look_up};
use crate::pool::{Pool, Round};
use crate::report::{self, Since};
use crate::rpc::{Sent, Transport};
use crate::saved::{QUIET_GAP, SavedAccount, StateDir, Store};
use crate::telegram::{Message, Notifier, split};
use crate::trail::{Lead, Place, What, find_signed, is_wallet, named_addresses};
use crate::watch::{Account, Direction, Kind, Movement, Quantity, Snapshot, Transfer, diff};

/// How long the followed wallets of one network may take in a round.
pub const BUDGET: Duration = Duration::from_secs(30);
/// Less time than this before a ring is not worth starting with.
const LEAST_TIME: Duration = Duration::from_secs(10);
const MAX_FOLLOWED: usize = 50;
const MAX_STEPS: u32 = 5;
/// An address that sent this many transactions is likely an exchange or a service: its payments
/// are those of other people.
const BUSY: u64 = 1000;
/// How many addresses in the data of one call are looked at.
const MAX_NAMED: usize = 16;
/// Less than this, 0.001 of the coin, is not worth a place in the list.
const DUST: u64 = 1_000_000_000_000_000;
/// How far back transfers of TOKENS are read. Their balances are compared in any case.
const MAX_LOG_BLOCKS: u64 = 1000;
const MAX_TRACED: usize = 1000;

/// A wallet that got money.
struct Followed {
    place: Place,
    /// What it had when it was last looked at. At first that is right after it got the money.
    account: Account,
    /// Transfers up to this block are known or older than the money.
    scanned: u64,
    /// It is not compared yet, so an earlier payment to it can still change where that starts.
    is_new: bool,
    /// What a new one has now. It is read at once, and compared when all payments are known.
    latest: Option<Account>,
    /// The phone has rung for what the next comparison will tell.
    has_rung: bool,
}

impl Followed {
    /// Whether it has less than before, and the phone has not rung for that. From then on it has.
    fn is_ring_due(&mut self, now: &Account) -> bool {
        let tokens = self.account.tokens.iter().zip(&now.tokens);
        let mut tokens = tokens.filter_map(|(old, new)| Some(((*old)?, (*new)?)));
        let has_less = now.nonce > self.account.nonce
            || now.balance < self.account.balance
            || tokens.any(|(old, new)| new < old);
        has_less && !std::mem::replace(&mut self.has_rung, true)
    }
}

/// A transaction whose money has been followed.
struct Traced {
    block: u64,
    /// The TOKENS that left the wallet in it.
    tokens: Vec<Address>,
}

pub struct Follower {
    /// The wallets of the settings, and TOKENS.
    watched: Watched,
    pool: Pool,
    wallets: Vec<Followed>,
    leads: Vec<Lead>,
    /// By wallet and transaction hash. The same transaction can be seen by its nonce and by each of
    /// its transfers.
    traced: HashMap<(Address, String), Traced>,
    /// The limit has been told.
    full: bool,
    started: Instant,
    now: Instant,
    /// The newest block anything here is about.
    block: u64,
    file: Option<Store>,
    /// The file has not been looked at yet.
    is_unread: bool,
    /// The chain of a list that was loaded and not used yet.
    resumed: Option<u64>,
    saved_at: Option<Instant>,
    /// There is something the file does not have.
    changed: bool,
    outbox: VecDeque<Message>,
    /// The last run may have ended before the phone rang.
    alarm: bool,
    /// A message in the outbox is worth waking somebody for.
    ringing: bool,
    health: Health,
    logs_health: Health,
}

impl Follower {
    pub fn new(watched: &Watched, now: Instant) -> Self {
        let mut network = watched.network.clone();
        network.name += " (followed wallets)";
        // not the endpoint that the watch itself leans on, if there is another
        network.rpcs.rotate_left(1);
        Self {
            watched: watched.clone(),
            pool: Pool::new(&network, now),
            wallets: Vec::new(),
            leads: Vec::new(),
            traced: HashMap::new(),
            full: false,
            started: now,
            now,
            block: 0,
            file: None,
            is_unread: false,
            resumed: None,
            saved_at: None,
            changed: false,
            outbox: VecDeque::new(),
            alarm: false,
            ringing: false,
            health: Health::new(now),
            logs_health: Health::new(now),
        }
    }

    /// Goes on with the list in this directory, and keeps it up to date. It is apart from the state
    /// of the watched wallets, which does not depend on it in any way.
    pub fn keep_in(mut self, dir: &StateDir) -> Self {
        self.file = Some(dir.store(&self.watched.network.name, "follow"));
        self.is_unread = true;
        self
    }

    fn read_file(&mut self) {
        self.is_unread = false;
        match self.file.as_ref().map(Store::load) {
            None | Some(Ok(None)) => {}
            Some(Ok(Some(value))) if self.load(&value).is_some() => {
                // from here on it gets old, also when nothing happens
                self.saved_at = Some(self.now);
            }
            Some(Ok(Some(_))) => self.start_again("it is damaged"),
            Some(Err(problem)) => self.start_again(&problem),
        }
    }

    /// How many wallets are followed.
    pub fn count(&self) -> usize {
        self.wallets.len()
    }

    /// Takes over what the monitor saw leaving the watched wallets. This must come before the
    /// monitor delivers its messages: from then on it does not see the same again.
    ///
    /// The list is read once the monitor has its state. During a deploy another instance may still
    /// add to both, the list first, and what is in the one must be in the other.
    pub fn note(&mut self, monitor: &mut Monitor) {
        if self.is_unread && monitor.has_state() {
            self.read_file();
        }
        let Some(moves) = monitor.take_moves() else {
            return;
        };
        for movement in &moves.movements {
            let Wallet { address, label } = self.watched.wallets[movement.wallet].clone();
            let from = Place {
                address,
                label,
                step: 0,
            };
            self.add_lead(from, movement, (moves.after, moves.to), moves.at);
        }
        self.save();
    }

    fn add_lead(
        &mut self,
        from: Place,
        movement: &Movement,
        (after, to): (u64, u64),
        since: Instant,
    ) {
        let tokens: Vec<Address> = (self.watched.tokens.iter())
            .map(|token| token.address)
            .collect();
        if let Some(what) = What::of(movement, after, &tokens) {
            self.block = self.block.max(to);
            self.changed = true;
            self.leads.push(Lead {
                from,
                what,
                to,
                since,
            });
        }
    }

    /// Looks at the followed wallets and for new ones, until `deadline`. What it does not get to
    /// waits for the next round.
    ///
    /// `ring` is called as soon as it shows that money has left a followed wallet. All that is looked
    /// up about it comes later.
    pub fn poll(
        &mut self,
        transport: &dyn Transport,
        now: Instant,
        deadline: Instant,
        ring: &mut dyn FnMut(),
    ) {
        self.now = now;
        if std::mem::take(&mut self.alarm) {
            ring();
        }
        if !self.delivered() {
            return;
        }
        if !self.has_work() {
            self.health.idle(now);
            self.logs_health.idle(now);
            return;
        }
        let round = Round {
            transport,
            now,
            deadline,
        };
        let seen = self.wallets.iter().map(|wallet| wallet.account.block);
        // a block that shows what the monitor saw
        let needed = self.leads.iter().map(|lead| lead.to.saturating_sub(1));
        let known = seen.chain(needed).max();
        let everyone = self.wallets_before(u64::MAX);
        match self.pool.read_state(round, &everyone, known) {
            Ok(Some(snapshot)) => {
                let resumed = self.resumed.take();
                if resumed.is_some_and(|chain| self.pool.chain_id() != Some(chain)) {
                    self.start_again("it is of another chain");
                } else {
                    if self.health.good(now) {
                        self.notice("watching the followed wallets again");
                    }
                    self.go_on(round, snapshot, resumed.is_some(), ring);
                }
            }
            Ok(None) if self.resumed.is_some() && self.is_ahead(round, known) => {
                self.start_again("it is ahead of the chain");
            }
            Ok(None) => self.unreadable("endpoints answer but have no new block"),
            Err(problem) => self.unreadable(&problem),
        }
        self.save();
    }

    /// Whether a round has anything to ask for. While messages wait, it has not.
    fn has_work(&self) -> bool {
        self.delivered() && !(self.wallets.is_empty() && self.leads.is_empty())
    }

    fn unreadable(&mut self, problem: &str) {
        self.logs_health.idle(self.now);
        if self.health.bad(self.now) {
            self.notice(&format!(
                "not watching the followed wallets, no working endpoint for {} minutes\nlast \
                 problem: {problem}",
                OUTAGE.as_secs() / 60
            ));
        }
    }

    /// Whether the chain is far from having the block `known`.
    fn is_ahead(&mut self, round: Round, known: Option<u64>) -> bool {
        let lookback = self.watched.network.lookback;
        let nobody = self.watched_as(Vec::new());
        let head = self.pool.read_state(round, &nobody, None);
        matches!(head, Ok(Some(head)) if Some(head.block + lookback) < known)
    }

    /// Compares and follows in turn, until no new wallet turns up: money can go through several of
    /// them in one round.
    fn go_on(
        &mut self,
        round: Round,
        mut now: Snapshot,
        mut resumed: bool,
        ring: &mut dyn FnMut(),
    ) {
        let block = now.block;
        self.block = self.block.max(block);
        loop {
            self.compare(round, now, std::mem::take(&mut resumed), ring);
            self.resolve_leads(round, block, ring);
            let new = self.wallets.iter().filter(|it| it.account.block < block);
            let accounts: Option<Vec<Account>> = new.map(|it| it.latest.clone()).collect();
            match accounts {
                Some(accounts) if !accounts.is_empty() => now = Snapshot { block, accounts },
                // the next round compares what could not be read
                _ => break,
            }
        }
        // only here, where no comparison counts on the order of the list
        let busy = |wallet: &Followed| wallet.account.nonce >= BUSY;
        let dropped = self.wallets.extract_if(.., |wallet| busy(wallet));
        let dropped: Vec<Address> = dropped.map(|wallet| wallet.place.address).collect();
        for address in dropped {
            self.changed = true;
            self.notice(&format!(
                "no longer following {address}: it has sent {BUSY} transactions and may be an \
                 exchange or a service"
            ));
        }
        self.full &= self.wallets.len() >= MAX_FOLLOWED;
    }

    fn watched_as(&self, wallets: Vec<Wallet>) -> Watched {
        Watched {
            network: self.watched.network.clone(),
            wallets,
            tokens: self.watched.tokens.clone(),
        }
    }

    /// The followed wallets that were last looked at before `block`.
    fn wallets_before(&self, block: u64) -> Watched {
        let wallets = (self.wallets.iter())
            .filter(|wallet| wallet.account.block < block)
            .map(|wallet| Wallet {
                address: wallet.place.address,
                label: wallet.place.name(),
            });
        self.watched_as(wallets.collect())
    }

    /// Reports what happened to the wallets that were last looked at before the block of `now`,
    /// which are the ones it is about.
    fn compare(&mut self, round: Round, now: Snapshot, resumed: bool, ring: &mut dyn FnMut()) {
        let block = now.block;
        let group = self.wallets_before(block);
        if group.wallets.is_empty() {
            return;
        }
        let members: Vec<usize> = (0..self.wallets.len())
            .filter(|&index| self.wallets[index].account.block < block)
            .collect();
        let accounts = members.iter().map(|&index| &self.wallets[index].account);
        let before = Snapshot {
            block: accounts.clone().map(|it| it.block).max().unwrap_or(block),
            accounts: accounts.cloned().collect(),
        };
        // the balances alone tell nearly always, and a slow endpoint must not hold up the ring
        let mut is_due = false;
        for (&index, now) in members.iter().zip(&now.accounts) {
            is_due |= self.wallets[index].is_ring_due(now);
        }
        if is_due {
            ring();
        }
        let scanned = members.iter().map(|&index| self.wallets[index].scanned);
        let transfers = self.read_transfers(round, &group, scanned.min().unwrap_or(block), block);

        let known = transfers.as_deref().unwrap_or_default();
        let mut movements = diff(&group, &before, &now, known);
        movements.retain(|movement| {
            let scanned = self.wallets[members[movement.wallet]].scanned;
            (movement.transfer()).is_none_or(|transfer| transfer.block > scanned)
        });
        for movement in &mut movements {
            if let Kind::Native { before, .. } = &mut movement.kind {
                // a new wallet may have sent it on in the block it got it in, see `Around::start`
                before.block = before.block.saturating_sub(1);
            }
        }
        let loud = movements.iter().any(leaves);
        let has_rung = |it: &Movement| self.wallets[members[it.wallet]].has_rung;
        if movements.iter().any(|it| leaves(it) && !has_rung(it)) {
            ring();
        }
        if !movements.is_empty() {
            let client = self.pool.client(round).with_budget(ENRICH_BUDGET);
            let details = look_up(client, &group, &movements, resumed, &mut HashMap::new());
            let since = if resumed {
                Since::SavedState(before.block)
            } else {
                Since::LastRound
            };
            let mut message = report::movements(&group, &now, &movements, &details, since);
            message.silent = !loud;
            self.ringing |= loud;
            log!(
                "{}: {} movements of followed wallets up to block {block}",
                group.network.name,
                movements.len()
            );
            self.queue(&message.text, message.silent);
            for movement in &movements {
                let wallet = &self.wallets[members[movement.wallet]];
                let (from, after) = (wallet.place.clone(), wallet.account.block);
                self.add_lead(from, movement, (after, block), round.now);
            }
        }

        let now = keep_known_balances(&before, now);
        for (index, account) in members.into_iter().zip(now.accounts) {
            let wallet = &mut self.wallets[index];
            wallet.account = account;
            wallet.is_new = false;
            wallet.latest = None;
            wallet.has_rung = false;
            if transfers.is_some() {
                wallet.scanned = block;
            }
        }
    }

    /// The transfers of TOKENS after the block `scanned`. Without them a move still shows in the
    /// balance, unless the same amount came in and left in one round.
    fn read_transfers(
        &mut self,
        round: Round,
        group: &Watched,
        scanned: u64,
        block: u64,
    ) -> Option<Vec<Transfer>> {
        if group.tokens.is_empty() {
            return Some(Vec::new());
        }
        let start = (scanned + 1).max((block + 1).saturating_sub(MAX_LOG_BLOCKS));
        let transfers = self.pool.ask(round, |client| {
            let found = client.token_transfers(&group.tokens, &group.wallets, start, block);
            found.map(Some)
        });
        match transfers {
            Ok(transfers) => {
                if self.logs_health.good(round.now) {
                    self.notice("token transfers of followed wallets are readable again");
                }
                if scanned + 1 < start {
                    self.notice(&format!(
                        "token transfers of followed wallets in blocks {} to {} were not checked. \
                         Coin and TOKENS balances were",
                        scanned + 1,
                        start - 1
                    ));
                }
                transfers
            }
            Err(problem) => {
                if self.logs_health.bad(round.now) {
                    self.notice(&format!(
                        "token transfers of followed wallets unreadable for {} minutes, their coin \
                         and TOKENS balances are still watched\nlast problem: {problem}",
                        OUTAGE.as_secs() / 60
                    ));
                }
                None
            }
        }
    }

    /// Finds out where the money went, as far as the time goes. What stays open is tried again for
    /// a while.
    fn resolve_leads(&mut self, round: Round, block: u64, ring: &mut dyn FnMut()) {
        let mut leads = std::mem::take(&mut self.leads);
        if leads.is_empty() {
            return;
        }
        self.changed = true;
        // the old ones may never be found, and must not take the time of the new ones
        leads.sort_by_key(|lead| Reverse(lead.since));
        let mut leads = VecDeque::from(leads);
        let mut told = Vec::new();
        let mut lost = Vec::new();
        while let Some(lead) = leads.pop_front() {
            let waited = round.now.saturating_duration_since(lead.since);
            // one that there is never any time for must be told too, in the end
            if Instant::now() >= round.deadline && waited < OUTAGE * 2 {
                self.leads.push(lead);
                continue;
            }
            let last_try = waited >= OUTAGE;
            let known = self.wallets.len();
            let (found, open) = self.resolve(round, block, &lead, last_try, &mut told);
            self.look_at_new(round, block, known, ring);
            for what in found.into_iter().rev() {
                leads.push_front(Lead {
                    what,
                    ..lead.clone()
                });
            }
            for what in open {
                if last_try {
                    lost.push(format!(
                        "{}: {}",
                        lead.from.name(),
                        self.name(&what, lead.to)
                    ));
                } else {
                    self.leads.push(Lead {
                        what,
                        ..lead.clone()
                    });
                }
            }
        }
        if !told.is_empty() {
            let name = &self.watched.network.name;
            let text = format!("{name}: where the money went\n\n{}", told.join("\n\n"));
            // the message about the movement was the loud one
            self.queue(&text, true);
        }
        if !lost.is_empty() {
            self.notice(&format!(
                "the destination of these could not be found for {} minutes, it is not followed\n{}",
                OUTAGE.as_secs() / 60,
                lost.join("\n")
            ));
        }
    }

    /// Reads the wallets from `first` on, which have just been found, and rings if a new one has sent
    /// the money on. The other payments of the round must not hold that up. The comparison itself
    /// waits for them, as an earlier one can go to the same wallet.
    fn look_at_new(&mut self, round: Round, block: u64, first: usize, ring: &mut dyn FnMut()) {
        let new = self.wallets[first..].iter();
        let new: Vec<Address> = new.map(|wallet| wallet.place.address).collect();
        if !new.is_empty()
            && let Ok(Some(accounts)) = self.read(round, &new, block)
        {
            for (wallet, account) in self.wallets[first..].iter_mut().zip(accounts) {
                wallet.latest = Some(account);
            }
        }
        let mut is_due = false;
        for wallet in self.wallets.iter_mut().filter(|wallet| wallet.is_new) {
            if let Some(latest) = wallet.latest.take() {
                is_due |= wallet.is_ring_due(&latest);
                wallet.latest = Some(latest);
            }
        }
        if is_due {
            ring();
        }
    }

    /// Names what could not be found.
    fn name(&self, what: &What, to: u64) -> String {
        match what {
            What::Signed { nonces, .. } => match nonces.end - nonces.start {
                1 => format!("1 transaction up to block {to}"),
                count => format!("{count} transactions up to block {to}"),
            },
            What::Transaction(hash) => format!("{}/tx/{hash}", self.watched.network.explorer),
            What::Token { token, .. } => {
                format!("a transfer of the token {token} up to block {to}")
            }
            What::Unsigned => format!("a transfer up to block {to}"),
        }
    }

    /// Returns what to look at next, and what could not be found out.
    fn resolve(
        &mut self,
        round: Round,
        block: u64,
        lead: &Lead,
        last_try: bool,
        told: &mut Vec<String>,
    ) -> (Vec<What>, Vec<What>) {
        let wallet = lead.from.address;
        let open = || (Vec::new(), vec![lead.what.clone()]);
        match &lead.what {
            What::Signed { nonces, after } => {
                let mut open: Vec<What> = Vec::new();
                let mut found = Vec::new();
                let (mut nonces, mut after) = (nonces.clone(), *after);
                while !nonces.is_empty() {
                    let blocks = (after, lead.to);
                    let answer = (self.pool)
                        .ask(round, |client| find_signed(client, wallet, &nonces, blocks));
                    let missing = match answer {
                        Ok(Some((block, hashes))) => {
                            nonces.start += hashes.len() as u64;
                            after = block - 1;
                            found.extend(hashes.into_iter().map(What::Transaction));
                            continue;
                        }
                        // There may be none: a nonce also goes up when somebody else brings in an
                        // authorization that the wallet signed.
                        Ok(None) => nonces.start..nonces.start + 1,
                        Err(_) => nonces.clone(),
                    };
                    nonces.start = missing.end;
                    match open.last_mut() {
                        Some(What::Signed { nonces, .. }) if nonces.end == missing.start => {
                            nonces.end = missing.end;
                        }
                        _ => open.push(What::Signed {
                            nonces: missing,
                            after,
                        }),
                    }
                }
                (found, open)
            }
            What::Transaction(hash) => {
                let key = (wallet, hash.clone());
                if !self.traced.contains_key(&key) {
                    match self.follow(round, block, &lead.from, hash, last_try) {
                        Ok((traced, lines)) => {
                            if self.traced.len() >= MAX_TRACED {
                                self.traced.clear();
                            }
                            self.traced.insert(key, traced);
                            if !lines.is_empty() {
                                let explorer = &self.watched.network.explorer;
                                let name = lead.from.name();
                                let lines = lines.join("\n");
                                told.push(format!("{name}\n{explorer}/tx/{hash}\n{lines}"));
                            }
                        }
                        Err(_) => return open(),
                    }
                }
                (Vec::new(), Vec::new())
            }
            What::Token { token, after } => {
                let blocks = after + 1..=lead.to;
                let is_explained = self.traced.iter().any(|((from, _), traced)| {
                    *from == wallet
                        && blocks.contains(&traced.block)
                        && traced.tokens.contains(token)
                });
                let tokens = self.watched.tokens.iter();
                let token: Vec<_> = tokens.filter(|it| it.address == *token).cloned().collect();
                if is_explained || token.is_empty() {
                    return (Vec::new(), Vec::new());
                }
                let group = [Wallet {
                    address: wallet,
                    label: String::new(),
                }];
                let start = (after + 1).max((lead.to + 1).saturating_sub(MAX_LOG_BLOCKS));
                let found = self.pool.ask(round, |client| {
                    let mut found = client.token_transfers(&token, &group, start, lead.to)?;
                    found.retain(|transfer| moves_from(wallet, transfer));
                    let hashes: HashSet<String> = found.into_iter().map(|it| it.tx).collect();
                    Ok((!hashes.is_empty()).then_some(hashes))
                });
                match found {
                    Ok(Some(hashes)) => {
                        let found = hashes.into_iter().map(What::Transaction);
                        (found.collect(), Vec::new())
                    }
                    _ => open(),
                }
            }
            What::Unsigned => {
                told.push(format!(
                    "{}\ncoin left without a transaction of this wallet, its destination is not \
                     followed",
                    lead.from.name()
                ));
                (Vec::new(), Vec::new())
            }
        }
    }

    /// Follows the money that left `from` in a transaction. Returns lines about each
    /// destination. An error means that not everything could be read; then nothing has been done.
    fn follow(
        &mut self,
        round: Round,
        block: u64,
        from: &Place,
        hash: &str,
        last_try: bool,
    ) -> Result<(Traced, Vec<String>), String> {
        let sent = (self.pool)
            .ask(round, |client| client.sent(hash))?
            .ok_or("no endpoint knows the transaction")?;
        let (paid, tokens) = self.payments(&sent, from.address);
        let traced = Traced {
            block: sent.block,
            tokens,
        };
        if !sent.succeeded {
            return Ok((traced, Vec::new()));
        }

        // who got it, and which contract was called
        let called = sent.to.filter(|_| sent.from == from.address);
        let mut unknown: Vec<Address> = paid.iter().map(|(address, _)| *address).collect();
        unknown.extend(called.filter(|to| !unknown.contains(to) && !self.is_nothing(*to)));
        unknown
            .retain(|address| *address != from.address && !self.is_settled(*address, sent.block));
        let mut kinds = self.classify(round, &unknown, block)?;
        let is_called = called.is_some_and(|to| {
            let is_token = self.watched.tokens.iter().any(|token| token.address == to);
            is_token || to == from.address || kinds.get(&to) == Some(&Destination::Contract)
        });

        // who may have got it from the contract, named by the wallet itself
        let mut named = Vec::new();
        if is_called {
            named = named_addresses(&sent.input);
            named.retain(|address| {
                *address != from.address
                    && called != Some(*address)
                    && !self.is_nothing(*address)
                    && paid.iter().all(|(paid, _)| paid != address)
            });
        }
        let is_cut = named.len() > MAX_NAMED;
        named.truncate(MAX_NAMED);
        let unknown: Vec<Address> = (named.iter().copied())
            .filter(|address| !self.is_settled(*address, sent.block))
            .collect();
        kinds.extend(self.classify(round, &unknown, block)?);
        named.retain(|address| kinds.get(address) != Some(&Destination::Contract));

        let direct = paid.iter().filter(|(address, too_little)| {
            kinds.get(address) == Some(&Destination::Wallet) && too_little.is_none()
        });
        let direct: Vec<Address> = direct.map(|(address, _)| *address).collect();
        let read = [&direct[..], &named].concat();
        let around = self.around(round, &read, sent.block, last_try)?;
        let starts = match &around {
            Some(around) => around.iter().map(Around::start).collect(),
            None => self.balances(round, &direct, block)?,
        };

        // everything is known
        let mut lines = Vec::new();
        for (address, too_little) in &paid {
            match (kinds.get(address), too_little) {
                (Some(Destination::Busy), _) => lines.push(busy_line(*address)),
                (Some(Destination::Wallet), Some(least)) if !self.is_known(*address) => {
                    lines.push(dust_line(*address, least));
                }
                _ => {}
            }
        }
        let mut starts = starts.into_iter();
        for (address, start) in direct.into_iter().zip(starts.by_ref()) {
            self.add(from, address, start, around.is_none(), &mut lines);
        }
        let mut goes_on = false;
        if let Some(around) = &around {
            let gains = around[around.len() - named.len()..].iter();
            let gains: Vec<_> = gains.map(|around| self.gain(around)).collect();
            for ((address, start), gain) in named.iter().zip(starts).zip(gains) {
                let Some(too_little) = gain else {
                    continue;
                };
                match (kinds.get(address), too_little) {
                    // watched or followed already
                    (None, _) => goes_on = true,
                    (_, Some(_)) if self.is_known(*address) => goes_on = true,
                    (Some(Destination::Busy), _) => lines.push(busy_line(*address)),
                    (_, Some(least)) => lines.push(dust_line(*address, &least)),
                    (_, None) => {
                        goes_on = true;
                        self.add(from, *address, start, false, &mut lines);
                    }
                }
            }
        } else if !named.is_empty() {
            lines.push(
                "the addresses in the call were not checked, no endpoint has their balances from \
                 then"
                    .to_owned(),
            );
        }
        if is_cut {
            lines.push(format!(
                "only the first {MAX_NAMED} addresses in the call were checked"
            ));
        }
        if !goes_on {
            const END: &str = "went into a contract, the trail ends here";
            let into = paid.iter().map(|(address, _)| address);
            let into = into.filter(|it| kinds.get(it) == Some(&Destination::Contract));
            lines.extend(into.map(|address| format!("{address}: {END}")));
            if sent.from == from.address && sent.to.is_none() && !sent.value.is_zero() {
                lines.push(format!("a new contract: {END}"));
            }
        }
        Ok((traced, lines))
    }

    /// The addresses that a transaction paid out of `wallet`, each with the least worth following
    /// if it got less, and the TOKENS that left.
    fn payments(
        &self,
        sent: &Sent,
        wallet: Address,
    ) -> (Vec<(Address, Option<String>)>, Vec<Address>) {
        let mut paid: Vec<(Address, Option<String>)> = Vec::new();
        let mut spent = Vec::new();
        let mut pay = |to: Address, too_little: Option<String>| {
            if to == wallet || self.is_nothing(to) {
                return;
            }
            match paid.iter_mut().find(|(address, _)| *address == to) {
                Some((_, least)) => *least = least.take().and(too_little),
                None => paid.push((to, too_little)),
            }
        };
        if sent.from == wallet
            && !sent.value.is_zero()
            && let Some(to) = sent.to
        {
            pay(to, self.too_little(None, sent.value));
        }
        for transfer in &sent.transfers {
            let mut tokens = self.watched.tokens.iter();
            // any contract can claim a transfer, only TOKENS are believed
            let token = tokens.position(|token| token.address == transfer.token);
            if let Some(token) = token.filter(|_| moves_from(wallet, transfer)) {
                spent.push(transfer.token);
                let too_little = match transfer.quantity {
                    Quantity::Amount(amount) => self.too_little(Some(token), amount),
                    Quantity::Nft(_) | Quantity::Unreadable => None,
                };
                pay(transfer.to, too_little);
            }
        }
        (paid, spent)
    }

    /// The least worth following, if `amount` of the coin or of a token is less than that.
    fn too_little(&self, token: Option<usize>, amount: U256) -> Option<String> {
        let Some(token) = token.map(|index| &self.watched.tokens[index]) else {
            let coin = &self.watched.network.coin;
            return (amount < U256::from(DUST)).then(|| format!("0.001 {coin}"));
        };
        // there is no price to compare with
        let one = U256::from(10).checked_pow(U256::from(token.decimals));
        (amount < one.unwrap_or(U256::MAX)).then(|| format!("1 {}", token.symbol))
    }

    /// `None` if nothing came in, and otherwise what `too_little` says about it.
    fn gain(&self, around: &Around) -> Option<Option<String>> {
        let Around { before, after } = around;
        let tokens = before.tokens.iter().zip(&after.tokens).enumerate();
        let tokens = tokens.filter_map(|(index, (old, new))| {
            let gain = (*new)?.saturating_sub((*old)?);
            Some((Some(index), gain))
        });
        let coin = (None, after.balance.saturating_sub(before.balance));
        std::iter::once(coin)
            .chain(tokens)
            .filter(|(_, gain)| !gain.is_zero())
            .map(|(token, gain)| self.too_little(token, gain))
            .reduce(|one, other| one.and(other))
    }

    /// Addresses that hold no money of anybody, or that are contracts of tokens.
    fn is_nothing(&self, address: Address) -> bool {
        let mut tokens = self.watched.tokens.iter();
        address == Address([0; 20]) || tokens.any(|token| token.address == address)
    }

    fn is_known(&self, address: Address) -> bool {
        let mut watched = self.watched.wallets.iter();
        let mut followed = self.wallets.iter();
        watched.any(|wallet| wallet.address == address)
            || followed.any(|wallet| wallet.place.address == address)
    }

    /// Whether a payment to the address in this block changes nothing: it is known, and not because
    /// of a later payment that was found first.
    fn is_settled(&self, address: Address, block: u64) -> bool {
        let mut followed = self.wallets.iter();
        let is_later = |it: &Followed| it.is_new && it.account.block > block;
        self.is_known(address) && !followed.any(|it| it.place.address == address && is_later(it))
    }

    fn classify(
        &mut self,
        round: Round,
        addresses: &[Address],
        block: u64,
    ) -> Result<HashMap<Address, Destination>, String> {
        if addresses.is_empty() {
            return Ok(HashMap::new());
        }
        let codes = (self.pool).ask(round, |client| client.codes(addresses, block).map(Some))?;
        let codes = addresses.iter().zip(codes.unwrap_or_default());
        let kinds = codes.map(|(&address, (code, nonce))| {
            let kind = if !is_wallet(address, &code) {
                Destination::Contract
            } else if nonce >= BUSY {
                Destination::Busy
            } else {
                Destination::Wallet
            };
            (address, kind)
        });
        Ok(kinds.collect())
    }

    fn read(
        &mut self,
        round: Round,
        addresses: &[Address],
        block: u64,
    ) -> Result<Option<Vec<Account>>, String> {
        let wallets = addresses.iter().map(|&address| Wallet {
            address,
            label: String::new(),
        });
        let watched = self.watched_as(wallets.collect());
        let snapshot = self.pool.read_history(round, &watched, block)?;
        Ok(snapshot.map(|snapshot| snapshot.accounts))
    }

    /// The accounts right before and after the block that brought the money. `None` when no endpoint
    /// has them, or when the last try fails.
    fn around(
        &mut self,
        round: Round,
        addresses: &[Address],
        block: u64,
        last_try: bool,
    ) -> Result<Option<Vec<Around>>, String> {
        if addresses.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut read = |block| match self.read(round, addresses, block) {
            Err(_) if last_try => Ok(None),
            result => result,
        };
        let (Some(before), Some(after)) = (read(block.saturating_sub(1))?, read(block)?) else {
            return Ok(None);
        };
        let both = before.into_iter().zip(after);
        Ok(Some(
            both.map(|(before, after)| Around { before, after })
                .collect(),
        ))
    }

    fn balances(
        &mut self,
        round: Round,
        addresses: &[Address],
        block: u64,
    ) -> Result<Vec<Account>, String> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let accounts = self.read(round, addresses, block)?;
        accounts.ok_or_else(|| "no endpoint has the balances".to_owned())
    }

    /// Puts a wallet on the list, unless a limit is reached. One that is there for a later payment
    /// is compared from this one on.
    fn add(
        &mut self,
        from: &Place,
        address: Address,
        start: Account,
        is_late: bool,
        lines: &mut Vec<String>,
    ) {
        let mut wallets = self.wallets.iter_mut();
        if let Some(wallet) = wallets.find(|wallet| wallet.place.address == address) {
            if start.block < wallet.account.block {
                wallet.scanned = start.block;
                wallet.account = start;
            }
            return;
        }
        let step = from.step + 1;
        if step > MAX_STEPS {
            lines.push(format!(
                "{address}: {step} steps from a watched wallet, only {MAX_STEPS} are followed"
            ));
            return;
        }
        if self.wallets.len() >= MAX_FOLLOWED {
            if !std::mem::replace(&mut self.full, true) {
                self.notice(&format!(
                    "{MAX_FOLLOWED} wallets are followed, which is the most. {address} and others \
                     after it are not"
                ));
            }
            return;
        }
        let explorer = &self.watched.network.explorer;
        lines.push(format!("now following {address}, step {step}"));
        lines.push(format!("{explorer}/address/{address}"));
        if is_late {
            lines.push(format!(
                "no endpoint has its older balances, its moves before block {} are not known",
                start.block
            ));
        }
        self.wallets.push(Followed {
            place: Place {
                address,
                label: from.label.clone(),
                step,
            },
            scanned: start.block,
            account: start,
            is_new: true,
            latest: None,
            has_rung: false,
        });
    }

    fn notice(&mut self, text: &str) {
        let text = format!("{}: {text}", self.watched.network.name);
        log!("warning: {}", text.replace('\n', ", "));
        self.queue(&text, false);
    }

    fn queue(&mut self, text: &str, silent: bool) {
        self.changed = true;
        let parts = split(text).into_iter();
        self.outbox
            .extend(parts.map(|text| Message { text, silent }));
    }

    /// Sends what is queued. A part leaves the queue once it is accepted.
    pub fn deliver(&mut self, notifier: &dyn Notifier) -> Result<(), String> {
        let mut result = Ok(());
        while let Some(message) = self.outbox.front() {
            result = notifier.send(message);
            if result.is_err() {
                break;
            }
            self.outbox.pop_front();
            self.changed = true;
        }
        self.ringing &= !self.outbox.is_empty();
        self.save();
        result
    }

    pub fn delivered(&self) -> bool {
        self.outbox.is_empty()
    }

    pub fn queued(&self) -> impl Iterator<Item = &Message> {
        self.outbox.iter()
    }

    /// Does without the list of an earlier run. What the monitor found since then stays.
    fn start_again(&mut self, problem: &str) {
        if let Some(file) = &mut self.file {
            file.replace();
        }
        self.wallets.clear();
        self.leads.retain(|lead| lead.since > self.started);
        self.resumed = None;
        self.block = 0;
        self.notice(&format!(
            "cannot use the list of followed wallets, {problem}. It starts again empty"
        ));
    }

    /// Writes the file when it lacks something, or when it is a few minutes old. Messages that wait
    /// are part of it, so a restart neither loses nor repeats them.
    fn save(&mut self) {
        let is_old = |at: Instant| self.now.saturating_duration_since(at) >= QUIET_GAP;
        if !self.changed && !self.saved_at.is_some_and(is_old) {
            return;
        }
        let value = self.to_json();
        let Some(file) = &mut self.file else {
            self.changed = false;
            return;
        };
        let (chain, block) = (value["chain_id"].clone(), self.block);
        let is_newer = |other: &Value| {
            other["chain_id"] == chain && other["block"].as_u64().is_some_and(|it| it > block)
        };
        if file.save(value, is_newer) {
            self.changed = false;
            self.saved_at = Some(self.now);
        }
    }

    fn to_json(&self) -> Value {
        let wallets = self.wallets.iter().map(|wallet| {
            json!({
                "place": wallet.place.to_json(),
                "block": wallet.account.block,
                "scanned": wallet.scanned,
                "account": SavedAccount::new(&wallet.account, &self.watched.tokens).to_json(),
            })
        });
        let outbox = self.outbox.iter();
        json!({
            "chain_id": self.pool.chain_id().or(self.resumed),
            "block": self.block,
            "wallets": wallets.collect::<Vec<Value>>(),
            "leads": self.leads.iter().map(Lead::to_json).collect::<Vec<Value>>(),
            "full": self.full,
            "outbox": outbox.map(|it| json!([it.text, it.silent])).collect::<Vec<Value>>(),
            "ringing": self.ringing,
        })
    }

    /// Changes nothing unless all of it can be read.
    fn load(&mut self, value: &Value) -> Option<()> {
        let list = |name: &str| Some(value.get(name)?.as_array()?.iter());
        let wallet = |value: &Value| {
            let block = value.get("block")?.as_u64()?;
            let account = SavedAccount::from_json(value.get("account")?)?;
            Some(Followed {
                place: Place::from_json(value.get("place")?)?,
                account: account.at(block, &self.watched.tokens),
                scanned: value.get("scanned")?.as_u64()?.min(block),
                is_new: false,
                latest: None,
                has_rung: false,
            })
        };
        let message = |value: &Value| {
            Some(Message {
                text: value.get(0)?.as_str()?.to_owned(),
                silent: value.get(1)?.as_bool()?,
            })
        };
        let lead = |value: &Value| Lead::from_json(value, self.started);
        let mut wallets: Vec<Followed> = list("wallets")?.map(wallet).collect::<Option<_>>()?;
        let leads = list("leads")?.map(lead).collect::<Option<_>>()?;
        let outbox = list("outbox")?.map(message).collect::<Option<_>>()?;
        let ringing = value.get("ringing")?.as_bool()?;
        let full = value.get("full")?.as_bool()?;
        let block = value.get("block")?.as_u64()?;
        // without one nothing has been read from an endpoint yet
        let chain = value.get("chain_id")?.as_u64();

        // the settings may have taken over some of them
        let own = &self.watched.wallets;
        wallets.retain(|it| own.iter().all(|own| own.address != it.place.address));
        self.changed = wallets.len() < list("wallets")?.len();
        self.wallets = wallets;
        self.leads = leads;
        self.outbox = outbox;
        // the phone may not have rung for what was not even told
        (self.alarm, self.ringing) = (ringing, ringing);
        self.full = full;
        self.block = block;
        self.resumed = chain;
        Some(())
    }
}

/// Looks at the followed wallets of all networks within `time`, and rings for them. Each network
/// that has some gets a fair share of what is left, and none runs into the next ring: the alarm of a watched
/// wallet must not be late.
pub fn poll_all(
    followers: &mut [Follower],
    transport: &dyn Transport,
    phones: &mut Phones,
    time: Duration,
    round_left: Duration,
) {
    let start = Instant::now();
    let mut waiting = followers.iter().filter(|it| it.has_work()).count();
    for follower in followers {
        let left = time.saturating_sub(start.elapsed());
        if let Some(ring) = phones.due_in(Instant::now()).filter(|it| *it < LEAST_TIME) {
            phones.rest(ring.min(left), round_left.saturating_sub(start.elapsed()));
        }
        let now = Instant::now();
        let left = time.saturating_sub(start.elapsed());
        let share = share(left, waiting, phones.due_in(now));
        waiting -= usize::from(follower.has_work());
        follower.poll(transport, now, now + share, &mut || {
            phones.raise(Instant::now());
            phones.rest(Duration::ZERO, round_left.saturating_sub(start.elapsed()));
        });
    }
}

fn share(left: Duration, networks: usize, ring: Option<Duration>) -> Duration {
    // a ring that is due and has not been made was put off to the next round
    let ring = ring.filter(|ring| !ring.is_zero()).unwrap_or(BUDGET);
    (left / networks.max(1) as u32).min(ring).min(BUDGET)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Wallet,
    Busy,
    Contract,
}

/// A wallet right before and after the block that brought the money.
struct Around {
    before: Account,
    after: Account,
}

impl Around {
    /// What to compare with from now on, so that the money itself is no news. The older nonce shows
    /// what the wallet sent in that very block.
    fn start(&self) -> Account {
        Account {
            nonce: self.before.nonce,
            ..self.after.clone()
        }
    }
}

/// Whether anything went out. What only comes in is no reason to wake somebody: anyone can send
/// something to a followed wallet.
fn leaves(movement: &Movement) -> bool {
    match &movement.kind {
        Kind::Native { before, after } => {
            after.nonce > before.nonce || after.balance < before.balance
        }
        Kind::Token { direction, .. } | Kind::TokenBalance { direction, .. } => {
            *direction == Direction::Out
        }
        Kind::Unknown { .. } => false,
    }
}

fn moves_from(wallet: Address, transfer: &Transfer) -> bool {
    transfer.from == wallet
        && transfer.to != wallet
        && transfer.quantity != Quantity::Amount(U256::ZERO)
}

fn busy_line(address: Address) -> String {
    format!("{address}: busy address, may be an exchange or a service, not followed")
}

fn dust_line(address: Address, least: &str) -> String {
    format!("{address}: got less than {least}, not followed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_is_shared_and_ends_before_the_next_ring() {
        let seconds = Duration::from_secs;
        assert_eq!(share(seconds(20), 4, None), seconds(5));
        assert_eq!(share(seconds(20), 1, None), seconds(20));
        assert_eq!(share(seconds(20), 0, None), seconds(20));
        assert_eq!(share(seconds(59), 1, None), BUDGET);
        assert_eq!(share(seconds(59), 1, Some(seconds(12))), seconds(12));
        assert_eq!(share(seconds(9), 1, Some(Duration::ZERO)), seconds(9));
        assert_eq!(share(Duration::ZERO, 2, Some(seconds(12))), Duration::ZERO);
    }
}
