//! The binary itself. No test here reaches the point where it would contact Telegram.

use std::io::Read;
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const WATCH: &str = "test:0x1111111111111111111111111111111111111111";

fn binary(args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wallet-watch"));
    command.args(args).env_clear().envs(env.iter().copied());
    command
}

fn assert_one_line_error(output: &Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.starts_with("error: ") && stderr.contains(expected),
        "{stderr}"
    );
}

#[test]
fn bad_settings_end_with_one_line_and_status_1() {
    let run = |args: &[&str], env: &[(&str, &str)]| binary(args, env).output().unwrap();
    assert_one_line_error(&run(&[], &[]), "WATCH is not set");
    assert_one_line_error(&run(&["--chek"], &[]), "usage");

    let watch = WATCH.replace("test", "ethereum");
    let token = "secret token";
    let output = run(&[], &[("WATCH", &watch), ("TELEGRAM_TOKEN", token)]);
    assert_one_line_error(&output, "TELEGRAM_TOKEN");
    assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
    let output = run(&["--check"], &[("WATCH", &watch), ("FOLLOW", token)]);
    assert_one_line_error(&output, "FOLLOW must be on or off");
    assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
}

#[test]
fn a_check_without_a_working_endpoint_fails() {
    let network = "ETH|https://scan.example|http://127.0.0.1:1/secret-key";
    for follow in ["off", "on"] {
        let env = [
            ("NETWORK_TEST", network),
            ("WATCH", WATCH),
            ("FOLLOW", follow),
        ];
        let output = binary(&["--check"], &env).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stdout).contains("no working endpoint"));
        let all = [output.stdout, output.stderr].concat();
        assert!(!String::from_utf8_lossy(&all).contains("secret-key"));
    }
}

#[test]
fn sigterm_ends_the_service_at_once_with_status_0() {
    // the first endpoint accepts the connection and never answers, so the service is mid-request
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let network = format!(
        "ETH|https://scan.example|http://{}",
        silent.local_addr().unwrap()
    );
    let env = [
        ("NETWORK_TEST", network.as_str()),
        ("WATCH", WATCH),
        ("TELEGRAM_TOKEN", "1:not-a-real-token"),
        ("TELEGRAM_CHAT_ID", "1"),
    ];
    let mut child = binary(&[], &env).stderr(Stdio::piped()).spawn().unwrap();
    let (_connection, _) = silent.accept().unwrap();
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );

    let sent = Instant::now();
    let status = child.wait().unwrap();
    assert!(sent.elapsed() < Duration::from_secs(2));
    assert_eq!(status.code(), Some(0));
    let mut log = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
}

#[test]
fn a_state_directory_that_is_missing_is_warned_about_and_does_not_stop_the_start() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let network = format!(
        "ETH|https://scan.example|http://{}",
        silent.local_addr().unwrap()
    );
    let env = [
        ("NETWORK_TEST", network.as_str()),
        ("WATCH", WATCH),
        ("TELEGRAM_TOKEN", "1:not-a-real-token"),
        ("TELEGRAM_CHAT_ID", "1"),
        ("STATE_DIR", "/nowhere/secret-path"),
    ];
    let mut child = binary(&[], &env).stderr(Stdio::piped()).spawn().unwrap();
    let (_connection, _) = silent.accept().unwrap();
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.starts_with("warning: saved state: NOT working, No such file"),
        "{log}"
    );
    assert!(!log.contains("secret-path"));
}
