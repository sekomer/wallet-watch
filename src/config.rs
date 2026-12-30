//! Settings from environment variables.
//!
//! Error texts never quote a value: an RPC URL may hold an API key, and the Telegram token may have
//! been pasted into the wrong setting. They name the setting and the position of the entry.

use std::path::PathBuf;
use std::time::Duration;

use crate::address::Address;
use crate::networks::{self, DEFAULT_LOOKBACK, Network};

const DEFAULT_POLL_SECONDS: u64 = 60;
const MIN_POLL_SECONDS: u64 = 10;
const NETWORK_PREFIX: &str = "NETWORK_";
/// The shortest word that may be a pasted key and not part of a name.
const KEY_LENGTH: usize = 20;

pub struct Config {
    pub poll: Duration,
    /// Where the last seen values are kept between runs. `None` keeps them in memory only.
    pub state_dir: Option<PathBuf>,
    /// Whether the addresses that get money from a watched wallet are watched too.
    pub follow: bool,
    pub watched: Vec<Watched>,
}

/// One network with everything watched on it.
#[derive(Clone, Debug)]
pub struct Watched {
    pub network: Network,
    pub wallets: Vec<Wallet>,
    pub tokens: Vec<Token>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wallet {
    pub address: Address,
    pub label: String,
}

/// A token the user trusts: its balance is read directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub address: Address,
    pub symbol: String,
    pub decimals: u8,
}

/// Deliberately not `Debug`: the token is a secret.
pub struct TelegramSettings {
    pub token: String,
    pub chat_id: String,
}

/// One phone. Deliberately not `Debug`: whoever has the key can ring it.
pub struct BarkSettings {
    pub token: String,
    /// Tells the phones apart in messages. A single phone needs none.
    pub name: Option<String>,
}

/// The process environment, or a list of pairs in tests.
pub struct Env(Vec<(String, String)>);

impl Env {
    pub fn new(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(vars.into_iter().collect())
    }

    pub fn from_process() -> Self {
        Self::new(
            std::env::vars_os().filter_map(|(key, value)| {
                Some((key.into_string().ok()?, value.into_string().ok()?))
            }),
        )
    }

    /// A trimmed value; an empty one counts as unset.
    fn get(&self, name: &str) -> Option<&str> {
        let (_, value) = self.0.iter().find(|(key, _)| key == name)?;
        Some(value.trim()).filter(|value| !value.is_empty())
    }

    fn require(&self, name: &str) -> Result<&str, String> {
        self.get(name).ok_or_else(|| format!("{name} is not set"))
    }
}

impl TelegramSettings {
    pub fn from_env(env: &Env) -> Result<Self, String> {
        let token = env.require("TELEGRAM_TOKEN")?;
        let is_token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-');
        if !token.contains(':') || !token.chars().all(is_token_char) {
            return Err("TELEGRAM_TOKEN does not look like a bot token".to_owned());
        }
        let chat_id = env.require("TELEGRAM_CHAT_ID")?;
        if chat_id.parse::<i64>().is_err() && !chat_id.starts_with('@') {
            return Err("TELEGRAM_CHAT_ID must be a number or an @channel name".to_owned());
        }
        Ok(Self {
            token: token.to_owned(),
            chat_id: chat_id.to_owned(),
        })
    }
}

impl BarkSettings {
    /// The phones to ring; none turns the phone alarm off. The keys are not judged here: a wrong
    /// one must not stop the watch.
    pub fn from_env(env: &Env) -> Vec<Self> {
        let mut phones: Vec<Self> = Vec::new();
        for entry in entries(env.get("BARK_TOKEN").unwrap_or_default()) {
            let (token, label) = split_label(entry);
            if token.is_empty() || phones.iter().any(|phone| phone.token == token) {
                continue;
            }
            // `Label=key` and a forgotten comma are easy mistakes, and names are shown
            let is_name = |label: &&str| {
                let mut words = label.split_whitespace();
                !label.contains('=') && words.all(|word| word.chars().count() < KEY_LENGTH)
            };
            phones.push(Self {
                token: token.to_owned(),
                name: label.filter(is_name).map(str::to_owned),
            });
        }
        if phones.len() > 1 {
            for (index, phone) in phones.iter_mut().enumerate() {
                let name = &mut phone.name;
                name.get_or_insert_with(|| format!("phone {}", index + 1));
            }
        }
        phones
    }
}

impl Config {
    pub fn from_env(env: &Env) -> Result<Self, String> {
        let mut watched: Vec<Watched> = networks(env)?
            .into_iter()
            .map(|network| Watched {
                network,
                wallets: Vec::new(),
                tokens: Vec::new(),
            })
            .collect();

        for (place, entry) in places("WATCH", env.require("WATCH")?) {
            let (network, address, label) = parse_entry(&place, entry, &mut watched)?;
            if network
                .wallets
                .iter()
                .any(|wallet| wallet.address == address)
            {
                return Err(format!("{place} lists an address twice"));
            }
            let label = label.map_or_else(|| address.short(), str::to_owned);
            network.wallets.push(Wallet { address, label });
        }

        for (place, entry) in places("TOKENS", env.get("TOKENS").unwrap_or_default()) {
            let (network, address, details) = parse_entry(&place, entry, &mut watched)?;
            if network.tokens.iter().any(|token| token.address == address) {
                return Err(format!("{place} lists a contract twice"));
            }
            let (symbol, decimals) = details
                .and_then(|details| details.rsplit_once(':'))
                .and_then(|(symbol, decimals)| Some((symbol.trim(), decimals.trim().parse().ok()?)))
                .filter(|(symbol, _)| !symbol.is_empty())
                .ok_or_else(|| format!("{place} must end with =SYMBOL:decimals"))?;
            network.tokens.push(Token {
                address,
                symbol: symbol.to_owned(),
                decimals,
            });
        }

        watched.retain(|network| !network.wallets.is_empty());
        if watched.is_empty() {
            return Err("WATCH has no entries".to_owned());
        }
        Ok(Self {
            poll: poll_interval(env)?,
            state_dir: env.get("STATE_DIR").map(PathBuf::from),
            follow: match env.get("FOLLOW") {
                None | Some("off") => false,
                Some("on") => true,
                Some(_) => return Err("FOLLOW must be on or off".to_owned()),
            },
            watched,
        })
    }
}

fn poll_interval(env: &Env) -> Result<Duration, String> {
    let seconds = match env.get("POLL_SECONDS") {
        None => DEFAULT_POLL_SECONDS,
        Some(text) => text
            .parse()
            .ok()
            .filter(|&seconds| (MIN_POLL_SECONDS..=86_400).contains(&seconds))
            .ok_or_else(|| {
                format!("POLL_SECONDS must be a whole number from {MIN_POLL_SECONDS} to 86400")
            })?,
    };
    Ok(Duration::from_secs(seconds))
}

/// The built-in networks with `NETWORK_<NAME>` settings applied on top.
fn networks(env: &Env) -> Result<Vec<Network>, String> {
    let mut networks = networks::built_in();
    for (key, _) in &env.0 {
        let Some(name) = key.strip_prefix(NETWORK_PREFIX) else {
            continue;
        };
        let Some(value) = env.get(key) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        let known = networks.iter().position(|network| network.name == name);
        let network =
            parse_network(name, value, known.map(|index| &networks[index])).ok_or_else(|| {
                format!("{key} must be COIN|https://explorer|https://rpc1,https://rpc2")
            })?;
        match known {
            Some(index) => networks[index] = network,
            None => networks.push(network),
        }
    }
    Ok(networks)
}

fn parse_network(name: String, value: &str, replaces: Option<&Network>) -> Option<Network> {
    let mut parts = value.split('|').map(str::trim);
    let (coin, explorer, rpcs) = (parts.next()?, parts.next()?, parts.next()?);
    let rpcs: Vec<String> = entries(rpcs).map(str::to_owned).collect();
    let is_url = |url: &str| {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"));
        rest.is_some_and(|rest| !rest.is_empty() && !rest.contains(char::is_whitespace))
    };
    let valid = !name.is_empty()
        && !coin.is_empty()
        && is_url(explorer)
        && !rpcs.is_empty()
        && rpcs.iter().all(|rpc| is_url(rpc))
        && parts.next().is_none();
    valid.then(|| Network {
        name,
        coin: coin.to_owned(),
        explorer: explorer.trim_end_matches('/').to_owned(),
        chain_id: replaces.and_then(|network| network.chain_id),
        lookback: replaces.map_or(DEFAULT_LOOKBACK, |network| network.lookback),
        rpcs,
    })
}

fn entries(list: &str) -> impl Iterator<Item = &str> {
    list.split([',', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
}

/// The entries of a setting, each with the words that point to it in an error.
fn places<'a>(setting: &str, list: &'a str) -> impl Iterator<Item = (String, &'a str)> {
    entries(list)
        .enumerate()
        .map(move |(index, entry)| (format!("{setting} entry {}", index + 1), entry))
}

/// Splits `target[=label]`. An empty label counts as none.
fn split_label(entry: &str) -> (&str, Option<&str>) {
    match entry.split_once('=') {
        Some((target, label)) => (
            target.trim(),
            Some(label.trim()).filter(|label| !label.is_empty()),
        ),
        None => (entry, None),
    }
}

/// Splits `network:0xaddress[=rest]` and finds its network.
fn parse_entry<'a, 'w>(
    place: &str,
    entry: &'a str,
    watched: &'w mut [Watched],
) -> Result<(&'w mut Watched, Address, Option<&'a str>), String> {
    let (target, rest) = split_label(entry);
    let (name, address) = target
        .split_once(':')
        .ok_or_else(|| format!("{place} must start with network:0xaddress"))?;
    let name = name.trim();
    let network = watched
        .iter_mut()
        .find(|watched| watched.network.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("{place} names an unknown network; add it with NETWORK_<NAME>"))?;
    let address = Address::parse(address.trim())
        .ok_or_else(|| format!("{place} has a bad address, expected 0x and 40 hex digits"))?;
    Ok((network, address, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "0x1111111111111111111111111111111111111111";
    const TWO: &str = "0x2222222222222222222222222222222222222222";
    const USDT: &str = "0xdac17f958d2ee523a2206206994597c13d831ec7";

    fn env(vars: &[(&str, &str)]) -> Env {
        Env::new(
            vars.iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
        )
    }

    fn config(vars: &[(&str, &str)]) -> Result<Config, String> {
        Config::from_env(&env(vars))
    }

    fn error(vars: &[(&str, &str)]) -> String {
        match config(vars) {
            Ok(_) => panic!("accepted {vars:?}"),
            Err(error) => {
                assert!(!error.contains('\n'), "{error:?}");
                error
            }
        }
    }

    #[test]
    fn reads_wallets_tokens_and_defaults() {
        let watch = format!("ethereum:{ONE}=Main wallet, Ethereum:{TWO}\n\nsei:{ONE},");
        let tokens = format!("ethereum:{USDT}=USDT:6\nmegaeth:{USDT}=X:18");
        let config = config(&[
            ("WATCH", &watch),
            ("TOKENS", &tokens),
            ("POLL_SECONDS", " "),
        ])
        .unwrap();

        assert_eq!(config.poll, Duration::from_secs(60));
        let names: Vec<_> = config
            .watched
            .iter()
            .map(|w| w.network.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["ethereum", "sei"],
            "networks without wallets are not polled"
        );
        let ethereum = &config.watched[0];
        assert_eq!(ethereum.wallets[0].label, "Main wallet");
        assert_eq!(ethereum.wallets[1].label, "0x2222…2222");
        assert_eq!(ethereum.tokens[0].symbol, "USDT");
        assert_eq!(ethereum.tokens[0].decimals, 6);
    }

    #[test]
    fn accepts_an_explicit_poll_interval_in_seconds() {
        let watch = format!("ethereum:{ONE}");
        for (value, seconds) in [("10", 10), ("30", 30), ("60", 60)] {
            let config = config(&[("WATCH", &watch), ("POLL_SECONDS", value)]).unwrap();
            assert_eq!(config.poll, Duration::from_secs(seconds));
        }
    }

    #[test]
    fn following_is_off_unless_it_is_turned_on() {
        let watch = format!("ethereum:{ONE}");
        let follow = |value| config(&[("WATCH", &watch), ("FOLLOW", value)]).map(|it| it.follow);
        assert!(!config(&[("WATCH", &watch)]).unwrap().follow);
        for (value, on) in [("", false), ("off", false), ("on", true), (" on\n", true)] {
            assert_eq!(follow(value), Ok(on), "{value:?}");
        }
        for bad in ["yes", "1", "true", "secret"] {
            assert_eq!(follow(bad), Err("FOLLOW must be on or off".to_owned()));
        }
    }

    #[test]
    fn adds_and_replaces_networks() {
        let config = config(&[
            (
                "NETWORK_EXAMPLE",
                "GAS|https://scan.example/|https://a.example, https://b.example",
            ),
            ("NETWORK_SEI", "SEI|https://scan.example|https://c.example"),
            ("NETWORK_UNUSED", ""),
            ("WATCH", &format!("example:{ONE},sei:{ONE}")),
        ])
        .unwrap();
        let find = |name: &str| {
            let found = config.watched.iter().find(|w| w.network.name == name);
            found.unwrap().network.clone()
        };
        let example = find("example");
        assert_eq!(example.explorer, "https://scan.example");
        assert_eq!(example.rpcs, ["https://a.example", "https://b.example"]);
        assert_eq!(example.chain_id, None);
        let sei = find("sei");
        assert_eq!(sei.rpcs, ["https://c.example"]);
        assert_eq!(
            sei.chain_id,
            Some(1329),
            "a replaced network keeps its identity"
        );
    }

    #[test]
    fn rejects_bad_settings_with_one_clear_line() {
        let good = format!("ethereum:{ONE}");
        assert_eq!(error(&[]), "WATCH is not set");
        assert_eq!(
            error(&[("WATCH", " , \n")]),
            "WATCH is not set".replace("is not set", "has no entries")
        );
        assert!(error(&[("WATCH", ONE)]).contains("network:0xaddress"));
        assert!(error(&[("WATCH", "ethereum:0x12")]).contains("bad address"));
        assert!(error(&[("WATCH", &format!("nowhere:{ONE}"))]).contains("unknown network"));
        assert!(error(&[("WATCH", &format!("{good},{good}=again"))]).contains("twice"));
        for bad in ["9", "0", "-1", "1.5", "soon", "99999999"] {
            assert!(error(&[("WATCH", &good), ("POLL_SECONDS", bad)]).contains("POLL_SECONDS"));
        }
        for bad in ["", "=USDT", "=:6", "=USDT:x", "=USDT:256"] {
            let tokens = format!("ethereum:{USDT}{bad}");
            assert!(error(&[("WATCH", &good), ("TOKENS", &tokens)]).contains("SYMBOL:decimals"));
        }
    }

    #[test]
    fn a_bot_token_pasted_into_the_wrong_setting_is_not_echoed() {
        let good = format!("ethereum:{ONE}");
        let secret = "1:not-a-real-token";
        for bad in [
            secret.to_owned(),
            format!("ethereum:{secret}"),
            format!("{good}={secret},{good}={secret}"),
        ] {
            let error = error(&[("WATCH", &bad)]);
            assert!(error.starts_with("WATCH entry "), "{error}");
            assert!(!error.contains("not-a-real-token"), "{error}");
        }
        for bad in [
            secret.to_owned(),
            format!("ethereum:{secret}"),
            format!("ethereum:{USDT}={secret}"),
            format!("ethereum:{USDT}={secret}:6,ethereum:{USDT}={secret}:6"),
        ] {
            let error = error(&[("WATCH", &good), ("TOKENS", &bad)]);
            assert!(error.starts_with("TOKENS entry "), "{error}");
            assert!(!error.contains("not-a-real-token"), "{error}");
        }
        assert!(error(&[("WATCH", &format!("{good},{secret}"))]).starts_with("WATCH entry 2 "));
    }

    #[test]
    fn a_bad_network_error_does_not_leak_the_rpc_url() {
        for bad in [
            "ETH",
            "ETH|https://scan.example|",
            "ETH|https://scan.example|rpc.example/secret-key",
            "ETH|scan.example|https://rpc.example/secret-key",
            "ETH|https://scan.example|https://rpc.example/secret-key|extra",
        ] {
            let error = error(&[("NETWORK_X", bad), ("WATCH", &format!("x:{ONE}"))]);
            assert!(error.starts_with("NETWORK_X must be"), "{error}");
            assert!(!error.contains("secret-key"));
        }
    }

    #[test]
    fn validates_telegram_settings_without_echoing_the_token() {
        let error = |token: &str, chat: &str| {
            let env = env(&[("TELEGRAM_TOKEN", token), ("TELEGRAM_CHAT_ID", chat)]);
            TelegramSettings::from_env(&env).err()
        };
        assert_eq!(error("1:fake", "-100123"), None);
        assert_eq!(error("1:fake", "@channel"), None);
        assert_eq!(error("", "1").unwrap(), "TELEGRAM_TOKEN is not set");
        assert!(!error("not a/token", "1").unwrap().contains("not a/token"));
        assert!(
            error("1:fake", "someone")
                .unwrap()
                .contains("TELEGRAM_CHAT_ID")
        );
    }

    /// The (key, name) of each phone.
    fn phones(value: &str) -> Vec<(String, Option<String>)> {
        BarkSettings::from_env(&env(&[("BARK_TOKEN", value)]))
            .into_iter()
            .map(|phone| (phone.token, phone.name))
            .collect()
    }

    fn named(key: &str, name: &str) -> (String, Option<String>) {
        (key.to_owned(), Some(name.to_owned()))
    }

    #[test]
    fn the_phone_alarm_is_off_without_a_key() {
        assert!(BarkSettings::from_env(&env(&[])).is_empty());
        for value in ["", " \n", " , \n,", "=Alice", " = "] {
            assert_eq!(phones(value), [], "{value:?}");
        }
    }

    #[test]
    fn a_single_phone_needs_no_name() {
        for value in ["key", " key\n", "key,", "key=", "key,key", "=Alice,key"] {
            assert_eq!(phones(value), [("key".to_owned(), None)], "{value:?}");
        }
        assert_eq!(phones("key=Alice"), [named("key", "Alice")]);
    }

    #[test]
    fn several_phones_are_told_apart_by_label_or_place() {
        assert_eq!(
            phones("one = Alice , two\nthree=Bob's phone,\none=Again"),
            [
                named("one", "Alice"),
                named("two", "phone 2"),
                named("three", "Bob's phone"),
            ]
        );
    }

    #[test]
    fn a_key_in_the_place_of_a_label_is_not_shown() {
        let secret = "not-a-real-key-of-a-phone";
        assert_eq!(
            phones(&format!("Alice={secret},Bob={secret}")),
            [named("Alice", "phone 1"), named("Bob", "phone 2")]
        );
        assert_eq!(phones(&format!("Alice={secret}"))[0].1, None);
        for value in [
            format!("key=Alice {secret}=Bob"),
            format!("key=Alice {secret}"),
            "key=Alice short=Bob".to_owned(),
        ] {
            assert_eq!(phones(&value), [("key".to_owned(), None)], "{value}");
        }
    }
}
