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
use crate::log;

const FORMAT: u64 = 1;
/// How often a file is written only because the chain moved on.
const QUIET_GAP: Duration = Duration::from_secs(300);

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

impl Saved {
    fn to_json(&self) -> Value {
        let accounts = self.accounts.iter().map(|(address, account)| {
            let tokens = account.tokens.iter();
            let tokens: Map<String, Value> = tokens
                .map(|(token, balance)| (token.to_string(), json!(format!("{balance:#x}"))))
                .collect();
            let account = json!({
                "balance": format!("{:#x}", account.balance),
                "nonce": account.nonce,
                "tokens": tokens,
            });
            (address.to_string(), account)
        });
        let reported = self.reported.iter();
        let reported = reported.map(|((tx, index), block)| json!([tx, index, block]));
        json!({
            "format": FORMAT,
            "chain_id": self.chain_id,
            "block": self.block,
            "scanned": self.scanned,
            "accounts": accounts.collect::<Map<String, Value>>(),
            "reported": reported.collect::<Vec<Value>>(),
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let number = |name: &str| value.get(name)?.as_u64();
        let amount = |value: &Value| parse_quantity(value.as_str()?);
        let block = number("block")?;
        let account = |(address, account): (&String, &Value)| {
            let tokens = account.get("tokens")?.as_object()?.iter();
            let tokens = tokens
                .map(|(token, balance)| Some((Address::parse(token)?, amount(balance)?)))
                .collect::<Option<_>>()?;
            let account = SavedAccount {
                balance: amount(account.get("balance")?)?,
                nonce: account.get("nonce")?.as_u64()?,
                tokens,
            };
            Some((Address::parse(address)?, account))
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
            dir: self.path.clone(),
            network: network.to_owned(),
            last: None,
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

/// The state file of one network.
pub struct StateFile {
    dir: PathBuf,
    network: String,
    /// What was written last, and when.
    last: Option<(Saved, Instant)>,
    /// The file is known to be wrong, so a higher block in it means nothing.
    replace: bool,
    failing: bool,
}

impl StateFile {
    fn path(&self, extension: &str) -> PathBuf {
        self.dir.join(format!("{}.{extension}", self.network))
    }

    /// `Ok(None)` means that nothing has been saved yet.
    pub fn load(&self) -> Result<Option<Saved>, String> {
        let text = match fs::read(self.path("json")) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let value: Value = serde_json::from_slice(&text).map_err(|_| "it is damaged")?;
        match value.get("format").and_then(Value::as_u64) {
            Some(FORMAT) => {}
            Some(_) => return Err("it has another format".to_owned()),
            None => return Err("it is damaged".to_owned()),
        }
        let saved = Saved::from_json(&value).ok_or("it is damaged")?;
        Ok(Some(saved))
    }

    /// Lets the next save replace the file even if that has a higher block.
    pub fn replace(&mut self) {
        self.replace = true;
    }

    /// Writes the state if it says something new, or if the file is a few minutes old. A failure
    /// is logged once and tried again with the next state.
    pub fn save(&mut self, saved: Saved, now: Instant) {
        let is_known = |(last, at): &(Saved, Instant)| {
            now.saturating_duration_since(*at) < QUIET_GAP
                && last.accounts == saved.accounts
                && last.reported == saved.reported
        };
        if self.last.as_ref().is_some_and(is_known) {
            return;
        }
        match self.write(&saved) {
            Ok(true) => {
                self.last = Some((saved, now));
                self.replace = false;
                self.failing = false;
            }
            Ok(false) => {}
            Err(error) => {
                if !std::mem::replace(&mut self.failing, true) {
                    log!("warning: {}: cannot save the state: {error}", self.network);
                }
            }
        }
    }

    /// Returns `false` when another instance is writing, or has written a newer state. During a
    /// deploy the old and the new one can run at the same time.
    fn write(&self, saved: &Saved) -> io::Result<bool> {
        let lock = File::create(self.dir.join("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if !self.replace
            && let Ok(Some(other)) = self.load()
            && other.chain_id == saved.chain_id
            && other.block > saved.block
        {
            return Ok(false);
        }
        // a crash leaves the old file or the new one, never half of one
        let new = self.path("new");
        let mut file = File::create(&new)?;
        file.write_all(saved.to_json().to_string().as_bytes())?;
        file.sync_all()?;
        fs::rename(new, self.path("json"))?;
        Ok(true)
    }
}
