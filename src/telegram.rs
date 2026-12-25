//! Delivery to one Telegram chat.
//!
//! The bot token is part of every request URL, so no error from the HTTP client is passed on
//! before the token is cut out of it.

use std::cell::Cell;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::TelegramSettings;
use crate::rpc::http_agent;

pub const API: &str = "https://api.telegram.org";
/// Telegram's limit for one message, in UTF-16 code units.
pub const MAX_UNITS: usize = 4096;

const TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub text: String,
    /// Delivered without a sound.
    pub silent: bool,
}

pub trait Notifier {
    /// Returns `Ok` only once the message has been accepted.
    fn send(&self, message: &Message) -> Result<(), String>;

    /// How long the receiving side asked us to stay quiet.
    fn quiet_for(&self) -> Duration {
        Duration::ZERO
    }
}

pub struct Telegram {
    agent: ureq::Agent,
    api: String,
    settings: TelegramSettings,
    quiet_until: Cell<Option<Instant>>,
}

impl Telegram {
    pub fn new(api: &str, settings: TelegramSettings) -> Self {
        Self {
            agent: http_agent(),
            api: api.to_owned(),
            settings,
            quiet_until: Cell::new(None),
        }
    }

    fn post(&self, message: &Message) -> Result<(u16, Value), ureq::Error> {
        let url = format!("{}/bot{}/sendMessage", self.api, self.settings.token);
        let body = json!({
            "chat_id": self.settings.chat_id,
            "text": message.text,
            "disable_notification": message.silent,
            "link_preview_options": {"is_disabled": true},
        });
        let mut response = self
            .agent
            .post(url)
            .config()
            .timeout_global(Some(TIMEOUT))
            .build()
            .header("content-type", "application/json")
            .send(body.to_string())?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_vec()?;
        Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
    }
}

impl Notifier for Telegram {
    fn send(&self, message: &Message) -> Result<(), String> {
        let quiet = self.quiet_for();
        if !quiet.is_zero() {
            return Err(format!(
                "Telegram asked to wait {} more seconds",
                quiet.as_secs()
            ));
        }
        let (status, reply) = self.post(message).map_err(|error| {
            let reason = error.to_string().replace(&self.settings.token, "<token>");
            format!("Telegram is unreachable: {reason}")
        })?;
        if status == 200 && reply["ok"] == true {
            return Ok(());
        }
        if status == 429 {
            let seconds = reply["parameters"]["retry_after"].as_u64();
            let wait = seconds.map_or(DEFAULT_RETRY, Duration::from_secs);
            self.quiet_until.set(Instant::now().checked_add(wait));
        }
        let reason = reply["description"].as_str().unwrap_or("no description");
        let reason = reason.replace(&self.settings.token, "<token>");
        Err(format!("Telegram refused the message: {status} {reason}"))
    }

    fn quiet_for(&self) -> Duration {
        let until = self.quiet_until.get();
        until.map_or(Duration::ZERO, |until| {
            until.saturating_duration_since(Instant::now())
        })
    }
}

/// Splits a text at line ends into parts that Telegram accepts.
pub fn split(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut units = 0;
    for line in text.split_inclusive('\n') {
        if units + utf16_len(line) > MAX_UNITS && units > 0 {
            parts.push(String::new());
            units = 0;
        }
        for c in line.chars() {
            // only a single line longer than a whole message gets here
            if units + c.len_utf16() > MAX_UNITS {
                parts.push(String::new());
                units = 0;
            }
            units += c.len_utf16();
            if let Some(part) = parts.last_mut() {
                part.push(c);
            }
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_one_part() {
        assert_eq!(split("a\n\nb"), ["a\n\nb"]);
        assert!(split("\n").is_empty());
    }

    #[test]
    fn long_text_splits_at_line_ends_without_losing_anything() {
        let line = format!("{}\n", "x".repeat(99));
        let text = line.repeat(100);
        let parts = split(&text);
        assert_eq!(parts.len(), 3);
        assert!(
            parts
                .iter()
                .all(|part| utf16_len(part) <= MAX_UNITS && part.ends_with('\n'))
        );
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn length_counts_utf16_units_and_an_endless_line_is_cut() {
        let text = "🚀".repeat(5000);
        let parts = split(&text);
        assert!(parts.iter().all(|part| utf16_len(part) <= MAX_UNITS));
        assert_eq!(parts.concat(), text);
    }
}
