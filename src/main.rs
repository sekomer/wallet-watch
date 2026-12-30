use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use wallet_watch::alarm::Phones;
use wallet_watch::bark::{self, Bark};
use wallet_watch::config::{BarkSettings, Config, Env, TelegramSettings};
use wallet_watch::follow::{self, Follower};
use wallet_watch::log;
use wallet_watch::monitor::Monitor;
use wallet_watch::rpc::Http;
use wallet_watch::saved::StateDir;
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
    // State files are replaced in one step, so leaving at once with status 0 is a clean exit.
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
    let barks = BarkSettings::from_env(&env).into_iter();
    let mut phones = Phones::new(barks.map(|phone| Bark::new(bark::API, phone)).collect());
    let transport = Http::new();
    let state_dir = config.state_dir.clone().map(StateDir::open);
    if let Some(dir) = state_dir.as_ref().filter(|dir| !dir.is_working()) {
        log!("warning: {}", dir.describe());
    }
    let mut monitors = monitors(&config);
    if let Some(dir) = &state_dir {
        let keep = |monitor: Monitor| monitor.keep_in(dir);
        monitors = monitors.into_iter().map(keep).collect();
    }
    let mut followers = followers(&config, state_dir.as_ref());
    let mut start: Option<Vec<String>> = None;
    log!(
        "started: {} networks, a round every {:?}",
        monitors.len(),
        config.poll
    );

    loop {
        let round = Instant::now();
        for (index, monitor) in monitors.iter_mut().enumerate() {
            monitor.poll(&transport, Instant::now());
            if monitor.take_alarm() {
                phones.raise(Instant::now());
            }
            phones.ring_if_due(Instant::now());
            if let Some(follower) = followers.get_mut(index) {
                follower.note(monitor);
            }
            // the first messages wait for the start message, which needs every network's balances
            if start.is_some() {
                deliver(monitor, &telegram);
            }
        }
        let start = start.get_or_insert_with(|| {
            let mut status = phones.check();
            status.extend(state_dir.as_ref().map(StateDir::describe));
            status.extend(following(&followers));
            start_message(&monitors, &status)
        });
        let mut pause = RESEND_PAUSE;
        let mut unread = true;
        loop {
            send_start(start, &telegram);
            for monitor in &mut monitors {
                deliver(monitor, &telegram);
            }
            let mut delivered = start.is_empty() && monitors.iter().all(Monitor::delivered);
            let sent_at = Instant::now();
            let resend_in = telegram.quiet_for().max(pause);
            if !followers.is_empty() {
                let left = config.poll.saturating_sub(round.elapsed());
                if std::mem::take(&mut unread) {
                    // only the time in which the service would rest
                    let time = if delivered { left } else { resend_in.min(left) };
                    follow::poll_all(&mut followers, &transport, &mut phones, time, left);
                }
                // what they have to say comes after what it is about
                delivered = delivered
                    && followers
                        .iter_mut()
                        .all(|follower| deliver_followed(follower, &telegram));
            }
            let left = config.poll.saturating_sub(round.elapsed());
            if delivered {
                phones.rest(left, left);
                break;
            }
            let wait = resend_in.saturating_sub(sent_at.elapsed());
            phones.rest(telegram.quiet_for().max(wait).min(left), left);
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

/// One for each monitor, or none when following is off.
fn followers(config: &Config, dir: Option<&StateDir>) -> Vec<Follower> {
    let now = Instant::now();
    let watched = config.watched.iter().filter(|_| config.follow);
    watched
        .map(|watched| {
            let follower = Follower::new(watched, now);
            match dir {
                Some(dir) => follower.keep_in(dir),
                None => follower,
            }
        })
        .collect()
}

/// One line for the start message, if following is on.
fn following(followers: &[Follower]) -> Option<String> {
    let count: usize = followers.iter().map(Follower::count).sum();
    (!followers.is_empty()).then(|| format!("following the money: on, {count} wallets followed"))
}

fn deliver(monitor: &mut Monitor, telegram: &Telegram) {
    if let Err(error) = monitor.deliver(telegram) {
        log!("warning: {error}");
    }
}

/// Returns whether everything is accepted.
fn deliver_followed(follower: &mut Follower, telegram: &Telegram) -> bool {
    let result = follower.deliver(telegram);
    if let Err(error) = &result {
        log!("warning: {error}");
    }
    result.is_ok()
}

fn start_message(monitors: &[Monitor], status: &[String]) -> Vec<String> {
    let balances: Vec<String> = monitors.iter().map(Monitor::balances).collect();
    let status: String = status.iter().map(|line| format!("\n{line}")).collect();
    split(&format!(
        "wallet-watch started{status}\n\n{}",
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
    let mut followers = followers(&config, None).into_iter();
    for mut monitor in monitors(&config) {
        monitor.poll(&transport, Instant::now());
        println!("{}\n{}", monitor.balances(), monitor.describe_endpoints());
        let mut follower = followers.next();
        if let Some(follower) = &mut follower {
            follower.note(&mut monitor);
            let now = Instant::now();
            follower.poll(&transport, now, now + follow::BUDGET, &mut || {});
        }
        let followed = follower.iter().flat_map(Follower::queued);
        for message in monitor.queued().chain(followed) {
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
    fn following_is_told_at_the_start_only_when_it_is_on() {
        let status = |follow: &str| {
            let watch = "sei:0x1111111111111111111111111111111111111111,base:\
                         0x1111111111111111111111111111111111111111";
            let env = [("WATCH", watch), ("FOLLOW", follow)];
            let env = env.map(|(key, value)| (key.to_owned(), value.to_owned()));
            let config = Config::from_env(&Env::new(env)).unwrap();
            let followers = followers(&config, None);
            (followers.len(), following(&followers))
        };
        assert_eq!(status("off"), (0, None));
        let line = "following the money: on, 0 wallets followed".to_owned();
        assert_eq!(status("on"), (2, Some(line)));
    }

    #[test]
    fn the_start_message_has_a_line_for_each_phone_and_for_saved_state() {
        let watch = "sei:0x1111111111111111111111111111111111111111".to_owned();
        let config = Config::from_env(&Env::new([("WATCH".to_owned(), watch)])).unwrap();
        let monitors = monitors(&config);
        let balances = monitors[0].balances();
        assert_eq!(
            start_message(&monitors, &[]),
            [format!("wallet-watch started\n\n{balances}")]
        );
        let status = ["phone one", "saved state: on"].map(str::to_owned);
        assert_eq!(
            start_message(&monitors, &status),
            [format!(
                "wallet-watch started\nphone one\nsaved state: on\n\n{balances}"
            )]
        );
    }
}
