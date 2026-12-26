//! The HTTP side of RPC, Telegram and Bark, against a local server with canned answers.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wallet_watch::address::Address;
use wallet_watch::alarm::Phone;
use wallet_watch::bark::Bark;
use wallet_watch::config::{BarkSettings, Env, TelegramSettings};
use wallet_watch::rpc::{Call, Client, Error, Http, Result, Transport};
use wallet_watch::telegram::{Message, Notifier, Telegram};

const TIMEOUT: Duration = Duration::from_secs(5);
/// Not a real token, and not shaped like one.
const TOKEN: &str = "1:not-a-real-token";
/// Not a real key either.
const KEY: &str = "not-a-real-key";

/// Answers one request per canned (status, body), then closes. Yields the requests it got as
/// (path, body).
fn serve(answers: Vec<(u16, String)>) -> (String, Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, requests) = channel();
    thread::spawn(move || {
        for (status, body) in answers {
            let (mut stream, _) = listener.accept().unwrap();
            sender.send(read_request(&mut stream)).unwrap();
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    (url, requests)
}

fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = stream.read(&mut buffer).unwrap();
        bytes.extend(&buffer[..read]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            if body.len() >= length || read == 0 {
                let path = head.split(' ').nth(1).unwrap().to_owned();
                return (path, serde_json::from_str(body).unwrap_or_default());
            }
        }
    }
}

fn call(method: &'static str) -> Call {
    Call {
        method,
        params: json!([]),
    }
}

/// The result of a batch of two calls that the server answers with `body`.
fn batch(status: u16, body: &str) -> Result<Vec<Result<Value>>> {
    let (url, _requests) = serve(vec![(status, body.to_owned())]);
    Http::new().send(
        &url,
        &[call("eth_chainId"), call("eth_blockNumber")],
        TIMEOUT,
    )
}

#[test]
fn a_batch_is_matched_by_id_not_by_order() {
    let body =
        r#"[{"jsonrpc":"2.0","id":1,"result":"0x2"},{"jsonrpc":"2.0","id":0,"result":"0x1"}]"#;
    let (url, requests) = serve(vec![(200, body.to_owned())]);
    let replies = Http::new().send(
        &url,
        &[call("eth_chainId"), call("eth_blockNumber")],
        TIMEOUT,
    );
    assert_eq!(replies.unwrap(), [Ok(json!("0x1")), Ok(json!("0x2"))]);

    let (_, request) = requests.recv().unwrap();
    assert_eq!(
        request[1],
        json!({"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []})
    );
}

#[test]
fn one_failed_call_leaves_the_rest_of_the_batch_usable() {
    let body =
        r#"[{"id":0,"result":"0x1"},{"id":1,"error":{"code":3,"message":"execution reverted"}}]"#;
    let replies = batch(200, body).unwrap();
    assert_eq!(replies[0], Ok(json!("0x1")));
    assert!(matches!(&replies[1], Err(Error::Rpc { code: 3, .. })));
}

#[test]
fn incomplete_or_foreign_answers_are_errors() {
    for body in [
        "",
        "null",
        "[]",
        "<html>busy</html>",
        r#"{"id":0,"result":"0x1"}"#,
        r#"[{"id":0,"result":"0x1"}]"#,
        r#"[{"id":0,"result":"0x1"},{"id":0,"result":"0x1"}]"#,
        r#"[{"id":0,"result":"0x1"},{"id":7,"result":"0x1"}]"#,
        r#"[{"id":0,"result":"0x1"},{"id":null,"result":"0x1"}]"#,
    ] {
        assert!(
            matches!(batch(200, body), Err(Error::Malformed(_))),
            "{body}"
        );
    }
}

#[test]
fn the_reason_is_read_from_an_error_status() {
    let error = batch(
        400,
        r#"{"id":1,"error":{"code":-32602,"message":"range\nlimit"}}"#,
    );
    let expected = Error::Rpc {
        code: -32602,
        message: "rangelimit".to_owned(),
    };
    assert_eq!(error, Err(expected));
    assert_eq!(batch(403, "forbidden"), Err(Error::Http(403)));
    assert_eq!(batch(502, "{}"), Err(Error::Http(502)));
}

#[test]
fn throttling_fails_the_whole_batch_however_it_is_worded() {
    assert_eq!(batch(429, "{}"), Err(Error::Http(429)));
    let inside = r#"[{"id":0,"result":"0x1"},{"id":1,"error":{"code":429,"message":"slow down"}}]"#;
    assert_eq!(batch(200, inside), Err(Error::Http(429)));
}

#[test]
fn only_a_refusal_that_names_the_reason_means_missing_history() {
    let rpc = |message: &str| Error::Rpc {
        code: -32000,
        message: message.to_owned(),
    };
    for refusal in [
        "missing trie node 12ab (path ) state 0x12ab is not available, not found",
        "historical state 12ab is not available",
        "requested height 100 has been pruned; earliest available is 200",
        "height 100 is not available, lowest height is 200",
        "insufficient changesets to revert to block #100. Available changeset range: 200..=300",
        "Archive requests require a personal token.",
    ] {
        assert!(rpc(refusal).is_missing_history(), "{refusal}");
    }
    for other in [
        rpc("rate limit exceeded"),
        rpc("header not found"),
        rpc("service is not available"),
        Error::Http(429),
        Error::Transport("timeout: historical state".to_owned()),
        Error::Malformed("balance"),
    ] {
        assert!(!other.is_missing_history(), "{other}");
    }
}

#[test]
fn a_missing_balance_is_never_read_as_zero() {
    for balance in ["null", "\"0x\"", "\"\"", "0", "\"0xzz\""] {
        let body = format!(r#"[{{"id":0,"result":{balance}}},{{"id":1,"result":"0x1"}}]"#);
        let (url, _requests) = serve(vec![(200, body)]);
        let client = Client {
            transport: &Http::new(),
            url: &url,
            deadline: Instant::now() + TIMEOUT,
        };
        let result = client.native(Address([0x11; 20]), 1);
        assert_eq!(result, Err(Error::Malformed("balance")), "{balance}");
    }
}

#[test]
fn a_silent_endpoint_times_out_and_its_url_stays_private() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v2/secret-key", listener.local_addr().unwrap());
    let started = Instant::now();
    let error = Http::new()
        .send(&url, &[call("eth_chainId")], Duration::from_millis(200))
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(matches!(error, Error::Transport(_)));
    drop(listener);
    let refused = Http::new()
        .send(&url, &[call("eth_chainId")], TIMEOUT)
        .unwrap_err();
    let no_scheme = Http::new()
        .send("/secret-key", &[call("x")], TIMEOUT)
        .unwrap_err();
    for error in [error, refused, no_scheme] {
        assert!(
            !format!("{error} {error:?}").contains("secret-key"),
            "{error:?}"
        );
    }
}

fn telegram(url: &str) -> Telegram {
    let env = Env::new([
        ("TELEGRAM_TOKEN".to_owned(), TOKEN.to_owned()),
        ("TELEGRAM_CHAT_ID".to_owned(), "42".to_owned()),
    ]);
    Telegram::new(url, TelegramSettings::from_env(&env).unwrap())
}

fn message(silent: bool) -> Message {
    Message {
        text: "hello <b>".to_owned(),
        silent,
    }
}

#[test]
fn telegram_gets_plain_text_without_previews() {
    let ok = (200, r#"{"ok":true,"result":{}}"#.to_owned());
    let (url, requests) = serve(vec![ok.clone(), ok]);
    let telegram = telegram(&url);
    for silent in [false, true] {
        telegram.send(&message(silent)).unwrap();
        let (path, body) = requests.recv().unwrap();
        assert_eq!(path, format!("/bot{TOKEN}/sendMessage"));
        let expected = json!({
            "chat_id": "42",
            "text": "hello <b>",
            "disable_notification": silent,
            "link_preview_options": {"is_disabled": true},
        });
        assert_eq!(body, expected);
    }
}

#[test]
fn telegram_is_left_alone_for_as_long_as_it_asks() {
    let throttled =
        r#"{"ok":false,"description":"Too Many Requests","parameters":{"retry_after":1}}"#;
    let ok = r#"{"ok":true}"#;
    let (url, requests) = serve(vec![(429, throttled.to_owned()), (200, ok.to_owned())]);
    let telegram = telegram(&url);
    assert!(telegram.send(&message(false)).unwrap_err().contains("429"));
    requests.recv().unwrap();

    assert!(!telegram.quiet_for().is_zero());
    assert!(telegram.send(&message(false)).unwrap_err().contains("wait"));
    assert!(
        requests.try_recv().is_err(),
        "nothing may be sent while waiting"
    );

    thread::sleep(telegram.quiet_for() + Duration::from_millis(20));
    telegram.send(&message(false)).unwrap();
}

#[test]
fn only_an_ok_from_telegram_counts_as_delivered() {
    for (status, body) in [
        (200, r#"{"ok":false,"description":"no"}"#),
        (200, "<html>login</html>"),
        (401, r#"{"ok":false,"description":"Unauthorized"}"#),
        (502, ""),
    ] {
        let (url, _requests) = serve(vec![(status, body.to_owned())]);
        assert!(
            telegram(&url).send(&message(false)).is_err(),
            "{status} {body}"
        );
    }
}

#[test]
fn telegram_errors_never_show_the_token() {
    let echo = json!({"ok": false, "description": format!("no such path /bot{TOKEN}/")});
    let (url, _requests) = serve(vec![(404, echo.to_string())]);
    for url in [
        url.as_str(),
        "http://127.0.0.1:1",
        "http://bad host",
        "nonsense",
    ] {
        let error = telegram(url).send(&message(false)).unwrap_err();
        assert!(!error.contains("not-a-real-token"), "{error}");
    }
}

fn bark(url: &str) -> Bark {
    let env = Env::new([("BARK_TOKEN".to_owned(), KEY.to_owned())]);
    Bark::new(url, BarkSettings::from_env(&env).unwrap())
}

fn accepted() -> (u16, String) {
    (200, r#"{"code":200,"message":"success"}"#.to_owned())
}

/// What the server says to a key it does not know, if it quoted the key.
fn unknown_key() -> (u16, String) {
    let message = format!("failed to get device token:\n[{KEY}] not found");
    (400, json!({"code": 400, "message": message}).to_string())
}

#[test]
fn a_ring_is_loud_and_says_nothing_about_the_wallet() {
    let (url, requests) = serve(vec![accepted()]);
    bark(&url).ring().unwrap();
    let expected = json!({
        "device_key": KEY,
        "title": "wallet-watch",
        "body": "A watched wallet moved. Details are in Telegram.",
        "level": "critical",
        "volume": 5,
        "call": "1",
        "sound": "alarm",
    });
    assert_eq!(requests.recv().unwrap(), ("/push".to_owned(), expected));
}

#[test]
fn the_check_of_the_key_is_quiet() {
    let (url, requests) = serve(vec![accepted()]);
    bark(&url).check().unwrap();
    let expected = json!({
        "device_key": KEY,
        "title": "wallet-watch",
        "body": "Phone alarm is connected.",
        "level": "passive",
    });
    assert_eq!(requests.recv().unwrap(), ("/push".to_owned(), expected));
}

#[test]
fn only_code_200_from_bark_counts_as_accepted() {
    for (status, body) in [
        (200, r#"{"code":400,"message":"no"}"#),
        (200, r#"{"message":"success"}"#),
        (200, "<html>login</html>"),
        (500, r#"{"code":200,"message":"success"}"#),
        (502, ""),
    ] {
        let (url, _requests) = serve(vec![(status, body.to_owned())]);
        assert!(bark(&url).ring().is_err(), "{status} {body}");
    }
}

#[test]
fn bark_errors_are_one_line_and_never_show_the_key() {
    let (url, _requests) = serve(vec![unknown_key()]);
    let error = bark(&url).ring().unwrap_err();
    assert_eq!(
        error,
        "Bark refused the push: 400 failed to get device token:[<key>] not found"
    );
    for url in ["http://127.0.0.1:1", "http://bad host", "nonsense"] {
        let error = bark(url).ring().unwrap_err();
        assert!(error.starts_with("Bark is unreachable: "), "{error}");
        assert!(!error.contains(KEY), "{error}");
    }
}

#[test]
fn the_start_line_tells_whether_the_key_was_accepted() {
    let (url, _requests) = serve(vec![accepted()]);
    assert_eq!(Phone::new(bark(&url)).check(), "phone alarm: connected");
    let (url, _requests) = serve(vec![unknown_key()]);
    assert_eq!(
        Phone::new(bark(&url)).check(),
        "phone alarm: NOT working, \
         Bark refused the push: 400 failed to get device token:[<key>] not found"
    );
}

#[test]
fn the_phone_rings_during_a_rest_only_if_the_round_has_room_for_it() {
    let (url, requests) = serve(vec![accepted(), accepted()]);
    let mut phone = Phone::new(bark(&url));
    let rest = Duration::from_millis(50);
    phone.rest(rest, Duration::from_secs(60));
    phone.raise();
    phone.rest(rest, Duration::from_secs(5));
    assert!(requests.try_recv().is_err());

    let started = Instant::now();
    phone.rest(rest, Duration::from_secs(60));
    assert!(started.elapsed() >= rest);
    phone.ring_if_due();
    assert_eq!(requests.try_iter().count(), 1);
}

#[test]
fn a_failed_ring_is_not_repeated_at_once() {
    let (url, requests) = serve(vec![(502, String::new()), accepted()]);
    let mut phone = Phone::new(bark(&url));
    phone.raise();
    for _ in 0..3 {
        phone.ring_if_due();
        phone.raise();
        phone.rest(Duration::from_millis(5), Duration::from_secs(60));
    }
    assert_eq!(requests.try_iter().count(), 1);
}
