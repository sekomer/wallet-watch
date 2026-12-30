//! The optional files that let a watch go on where the last run ended, one for each network.
//!
//! They are a help and never a condition: whatever is wrong with them, the watch works as it does
//! without them.

use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::address::Address;
use crate::amount::{U256, parse_quantity};
use crate::config::Token;
use crate::log;
use crate::watch::Account;

const FORMAT: u64 = 1;
/// How often a file is written only because the chain moved on.
pub(crate) const QUIET_GAP: Duration = Duration::from_secs(300);

/// What a network's watch had read and reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub chain_id: u64,
    pub block: u64,
    /// Transfers up to this block have been read, by an endpoint that can be trusted with them.
    pub scanned: u64,
    pub accounts: HashMap<Address, SavedAccount>,
    /// Transfers already reported from blocks that are asked again, with their block.
    pub reported: HashMap<(String, u64), u64>,
}

/// By address and not by place, since the settings may change between two runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAccount {
    pub balance: U256,
    pub nonce: u64,
    pub tokens: HashMap<Address, U256>,
}

impl SavedAccount {
    /// `account` with its balances of `tokens`, which are in the order of the settings.
    pub fn new(account: &Account, tokens: &[Token]) -> Self {
        let tokens = tokens.iter().zip(&account.tokens);
        let tokens = tokens.filter_map(|(token, balance)| Some((token.address, (*balance)?)));
        Self {
            balance: account.balance,
            nonce: account.nonce,
            tokens: tokens.collect(),
        }
    }

    /// The account at `block`. A new token has nothing to compare with.
    pub fn at(&self, block: u64, tokens: &[Token]) -> Account {
        let tokens = tokens.iter();
        Account {
            block,
            balance: self.balance,
            nonce: self.nonce,
            tokens: tokens
                .map(|token| self.tokens.get(&token.address).copied())
                .collect(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let tokens = self.tokens.iter();
        let tokens: Map<String, Value> = tokens
            .map(|(token, balance)| (token.to_string(), json!(format!("{balance:#x}"))))
            .collect();
        json!({
            "balance": format!("{:#x}", self.balance),
            "nonce": self.nonce,
            "tokens": tokens,
        })
    }

    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        let amount = |value: &Value| parse_quantity(value.as_str()?);
        let tokens = value.get("tokens")?.as_object()?.iter();
        Some(Self {
            balance: amount(value.get("balance")?)?,
            nonce: value.get("nonce")?.as_u64()?,
            tokens: tokens
                .map(|(token, balance)| Some((Address::parse(token)?, amount(balance)?)))
                .collect::<Option<_>>()?,
        })
    }
}

impl Saved {
    fn to_json(&self) -> Value {
        let accounts = self.accounts.iter();
        let accounts = accounts.map(|(address, account)| (address.to_string(), account.to_json()));
        let reported = self.reported.iter();
        let reported = reported.map(|((tx, index), block)| json!([tx, index, block]));
        json!({
            "chain_id": self.chain_id,
            "block": self.block,
            "scanned": self.scanned,
            "accounts": accounts.collect::<Map<String, Value>>(),
            "reported": reported.collect::<Vec<Value>>(),
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let number = |name: &str| value.get(name)?.as_u64();
        let block = number("block")?;
        let account = |(address, account): (&String, &Value)| {
            Some((Address::parse(address)?, SavedAccount::from_json(account)?))
        };
        let reported = |entry: &Value| {
            let id = (entry.get(0)?.as_str()?.to_owned(), entry.get(1)?.as_u64()?);
            Some((id, entry.get(2)?.as_u64()?))
        };
        let accounts = value.get("accounts")?.as_object()?.iter();
        let entries = value.get("reported")?.as_array()?.iter();
        let mut saved = Self {
            chain_id: number("chain_id")?,
            block,
            scanned: number("scanned")?,
            accounts: accounts.map(account).collect::<Option<_>>()?,
            reported: entries.map(reported).collect::<Option<_>>()?,
        };
        // an endpoint chose these numbers
        saved.reported.retain(|_, in_block| *in_block <= block);
        (saved.scanned <= block).then_some(saved)
    }
}

/// The directory of the state files.
pub struct StateDir {
    path: PathBuf,
    /// Whether an earlier run left something, or why nothing can be written.
    status: Result<bool, String>,
}

impl StateDir {
    pub fn open(path: PathBuf) -> Self {
        // not created when missing: a volume that is not mounted should be noticed
        let status = check(&path).map_err(|error| error.to_string());
        Self { path, status }
    }

    /// One line for the start message.
    pub fn describe(&self) -> String {
        match &self.status {
            Ok(true) => "saved state: on".to_owned(),
            Ok(false) => "saved state: on, nothing saved yet".to_owned(),
            Err(error) => format!("saved state: NOT working, {error}"),
        }
    }

    pub fn is_working(&self) -> bool {
        self.status.is_ok()
    }

    pub fn file(&self, network: &str) -> StateFile {
        StateFile {
            store: self.store(network, "json"),
            last: None,
        }
    }

    /// A file of a network, for one kind of state.
    pub(crate) fn store(&self, network: &str, extension: &'static str) -> Store {
        Store {
            dir: self.path.clone(),
            network: network.to_owned(),
            extension,
            replace: false,
            failing: !self.is_working(),
        }
    }
}

fn check(dir: &PathBuf) -> io::Result<bool> {
    let mut used = false;
    for entry in fs::read_dir(dir)? {
        used |= entry?.path().extension().is_some_and(|end| end == "json");
    }
    let test = dir.join("write-test");
    fs::write(&test, "test")?;
    // another instance may have removed it
    let _ = fs::remove_file(test);
    Ok(used)
}

/// One file, replaced in one step. All files of the directory share a lock.
pub(crate) struct Store {
    dir: PathBuf,
    network: String,
    extension: &'static str,
    /// The file is known to be wrong, so a higher block in it means nothing.
    replace: bool,
    failing: bool,
}

impl Store {
    fn path(&self, extension: &str) -> PathBuf {
        self.dir.join(format!("{}.{extension}", self.network))
    }

    /// `Ok(None)` means that nothing has been saved yet.
    pub(crate) fn load(&self) -> Result<Option<Value>, String> {
        let text = match fs::read(self.path(self.extension)) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let value: Value = serde_json::from_slice(&text).map_err(|_| "it is damaged")?;
        match value.get("format").and_then(Value::as_u64) {
            Some(FORMAT) => Ok(Some(value)),
            Some(_) => Err("it has another format".to_owned()),
            None => Err("it is damaged".to_owned()),
        }
    }

    /// Lets the next save replace the file even if that has a higher block.
    pub(crate) fn replace(&mut self) {
        self.replace = true;
    }

    /// Returns whether `value` is in the file now. A failure is logged once. `is_newer` tells
    /// whether what another instance wrote is newer.
    pub(crate) fn save(&mut self, value: Value, is_newer: impl Fn(&Value) -> bool) -> bool {
        match self.write(value, is_newer) {
            Ok(true) => {
                self.replace = false;
                self.failing = false;
                true
            }
            Ok(false) => false,
            Err(error) => {
                if !std::mem::replace(&mut self.failing, true) {
                    log!("warning: {}: cannot save the state: {error}", self.network);
                }
                false
            }
        }
    }

    /// Returns `false` when another instance is writing, or has written a newer state. During a
    /// deploy the old and the new one can run at the same time.
    fn write(&self, mut value: Value, is_newer: impl Fn(&Value) -> bool) -> io::Result<bool> {
        let lock = File::create(self.dir.join("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if !self.replace
            && let Ok(Some(other)) = self.load()
            && is_newer(&other)
        {
            return Ok(false);
        }
        value["format"] = json!(FORMAT);
        // a crash leaves the old file or the new one, never half of one
        let new = self.path("new");
        let mut file = File::create(&new)?;
        file.write_all(value.to_string().as_bytes())?;
        file.sync_all()?;
        fs::rename(new, self.path(self.extension))?;
        Ok(true)
    }
}

/// The state file of one network.
pub struct StateFile {
    store: Store,
    /// What was written last, and when.
    last: Option<(Saved, Instant)>,
}

impl StateFile {
    /// `Ok(None)` means that nothing has been saved yet.
    pub fn load(&self) -> Result<Option<Saved>, String> {
        let Some(value) = self.store.load()? else {
            return Ok(None);
        };
        let saved = Saved::from_json(&value).ok_or("it is damaged")?;
        Ok(Some(saved))
    }

    /// Lets the next save replace the file even if that has a higher block.
    pub fn replace(&mut self) {
        self.store.replace();
    }

    /// Writes the state if it says something new, or if the file is a few minutes old. After a
    /// failure it is tried again with the next state.
    pub fn save(&mut self, saved: Saved, now: Instant) {
        let is_known = |(last, at): &(Saved, Instant)| {
            now.saturating_duration_since(*at) < QUIET_GAP
                && last.accounts == saved.accounts
                && last.reported == saved.reported
        };
        if self.last.as_ref().is_some_and(is_known) {
            return;
        }
        let is_newer = |other: &Value| {
            Saved::from_json(other)
                .is_some_and(|other| other.chain_id == saved.chain_id && other.block > saved.block)
        };
        if self.store.save(saved.to_json(), is_newer) {
            self.last = Some((saved, now));
        }
    }
}
