use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::sleep;
use std::time::{Duration, Instant};

use wallet_watch::alarm::Phone;
use wallet_watch::bark::{self, Bark};
use wallet_watch::config::{BarkSettings, Config, Env, TelegramSettings};
use wallet_watch::log;
use wallet_watch::monitor::Monitor;
use wallet_watch::rpc::Http;
use wallet_watch::telegram::{API, Message, Notifier, Telegram, split};

/// The first wait before unsent messages are tried again. It doubles within a round.
const RESEND_PAUSE: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        None => run(),
        Some("--check") => check(),
        Some(_) => Err("usage: wallet-watch [--check]".to_owned()),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            log!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs until a signal ends it. Only bad settings make it return.
fn run() -> Result<ExitCode, String> {
    // Nothing is kept on disk, so leaving at once with status 0 is a clean exit.
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register_conditional_shutdown(
            signal,
            0,
            Arc::new(AtomicBool::new(true)),
        )
        .map_err(|error| format!("cannot handle signals: {error}"))?;
    }
    let env = Env::from_process();
    let config = Config::from_env(&env)?;
    let telegram = Telegram::new(API, TelegramSettings::from_env(&env)?);
    let mut phone =
        BarkSettings::from_env(&env).map(|settings| Phone::new(Bark::new(bark::API, settings)));
    let transport = Http::new();
    let mut monitors = monitors(&config);
    let mut start: Option<Vec<String>> = None;
    log!(
        "started: {} networks, a round every {:?}",
        monitors.len(),
        config.poll
    );

    loop {
        let round = Instant::now();
        for monitor in &mut monitors {
            monitor.poll(&transport, Instant::now());
            if let Some(phone) = &mut phone {
                if monitor.take_alarm() {
                    phone.raise();
                }
                phone.ring_if_due();
            }
            // the first messages wait for the start message, which needs every network's balances
            if start.is_some() {
                deliver(monitor, &telegram);
            }
        }
        let start = start.get_or_insert_with(|| {
            let phone = phone.as_ref().map(Phone::check);
            start_message(&monitors, phone.as_deref())
        });
        let mut pause = RESEND_PAUSE;
        loop {
            send_start(start, &telegram);
            for monitor in &mut monitors {
                deliver(monitor, &telegram);
            }
            let left = config.poll.saturating_sub(round.elapsed());
            if start.is_empty() && monitors.iter().all(Monitor::delivered) {
                rest(&mut phone, left, left);
                break;
            }
            let wait = telegram.quiet_for().max(pause).min(left);
            rest(&mut phone, wait, left);
            pause *= 2;
            if round.elapsed() >= config.poll {
                break;
            }
        }
    }
}

fn monitors(config: &Config) -> Vec<Monitor> {
    let now = Instant::now();
    config
        .watched
        .iter()
        .map(|watched| Monitor::new(watched.clone(), now))
        .collect()
}

fn deliver(monitor: &mut Monitor, telegram: &Telegram) {
    if let Err(error) = monitor.deliver(telegram) {
        log!("warning: {error}");
    }
}

/// Sleeps for `time` of the `left` time of a round, and rings the phone when it is due.
fn rest(phone: &mut Option<Phone>, time: Duration, left: Duration) {
    match phone {
        Some(phone) => phone.rest(time, left),
        None => sleep(time),
    }
}

fn start_message(monitors: &[Monitor], phone: Option<&str>) -> Vec<String> {
    let balances: Vec<String> = monitors.iter().map(Monitor::balances).collect();
    let phone = phone.map_or_else(String::new, |line| format!("\n{line}"));
    split(&format!(
        "wallet-watch started{phone}\n\n{}",
        balances.join("\n\n")
    ))
}

fn send_start(parts: &mut Vec<String>, telegram: &Telegram) {
    while let Some(text) = parts.first().cloned() {
        let message = Message {
            text,
            silent: false,
        };
        if let Err(error) = telegram.send(&message) {
            log!("warning: {error}");
            return;
        }
        parts.remove(0);
    }
}

/// One round without Telegram: prints balances and the messages that would have been sent.
fn check() -> Result<ExitCode, String> {
    let config = Config::from_env(&Env::from_process())?;
    let transport = Http::new();
    let mut code = ExitCode::SUCCESS;
    for mut monitor in monitors(&config) {
        monitor.poll(&transport, Instant::now());
        println!("{}\n{}", monitor.balances(), monitor.describe_endpoints());
        for message in monitor.queued() {
            let kind = if message.silent { "silent" } else { "loud" };
            println!("\n[{kind} message]\n{}", message.text);
        }
        println!();
        if !monitor.has_state() {
            code = ExitCode::FAILURE;
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_message_mentions_the_phone_only_when_there_is_one() {
        let watch = "sei:0x1111111111111111111111111111111111111111".to_owned();
        let config = Config::from_env(&Env::new([("WATCH".to_owned(), watch)])).unwrap();
        let monitors = monitors(&config);
        let balances = monitors[0].balances();
        assert_eq!(
            start_message(&monitors, None),
            [format!("wallet-watch started\n\n{balances}")]
        );
        assert_eq!(
            start_message(&monitors, Some("phone alarm: connected")),
            [format!(
                "wallet-watch started\nphone alarm: connected\n\n{balances}"
            )]
        );
    }
}
