//! Pushes to one phone through the Bark app, loud enough to wake its owner.
//!
//! The device key is all it takes to ring the phone, and the server may quote it, so it is cut out
//! of every error. What moved is left to Telegram: a push never says it.

use std::time::Duration;

use serde_json::{Value, json};

use crate::config::BarkSettings;
use crate::rpc::{clean, http_agent};

pub const API: &str = "https://api.day.app";
/// The longest that one push may hold up the watch.
pub const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Bark {
    agent: ureq::Agent,
    api: String,
    settings: BarkSettings,
}

impl Bark {
    pub fn new(api: &str, settings: BarkSettings) -> Self {
        Self {
            agent: http_agent(),
            api: api.to_owned(),
            settings,
        }
    }

    /// Rings for 30 seconds, also when the phone is muted.
    pub fn ring(&self) -> Result<(), String> {
        self.push(json!({
            "device_key": self.settings.token,
            "title": "wallet-watch",
            "body": "A watched wallet moved. Details are in Telegram.",
            "level": "critical",
            "volume": 5,
            "call": "1",
            "sound": "alarm",
        }))
    }

    /// Finds out whether the key is accepted, without a sound. It cannot prove that a ring is heard.
    pub fn check(&self) -> Result<(), String> {
        self.push(json!({
            "device_key": self.settings.token,
            "title": "wallet-watch",
            "body": "Phone alarm is connected.",
            "level": "passive",
        }))
    }

    /// Returns `Ok` only once the push has been accepted.
    fn push(&self, body: Value) -> Result<(), String> {
        let (status, reply) = self.post(&body).map_err(|error| {
            let reason = self.redact(&error.to_string());
            format!("Bark is unreachable: {reason}")
        })?;
        if status == 200 && reply["code"] == 200 {
            return Ok(());
        }
        let reason = reply["message"].as_str().unwrap_or("no reason given");
        let reason = self.redact(reason);
        Err(format!("Bark refused the push: {status} {reason}"))
    }

    fn post(&self, body: &Value) -> Result<(u16, Value), ureq::Error> {
        let mut response = self
            .agent
            .post(format!("{}/push", self.api))
            .config()
            .timeout_global(Some(TIMEOUT))
            .build()
            .header("content-type", "application/json")
            .send(body.to_string())?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_vec()?;
        Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
    }

    fn redact(&self, text: &str) -> String {
        clean(&text.replace(&self.settings.token, "<key>"))
    }
}
