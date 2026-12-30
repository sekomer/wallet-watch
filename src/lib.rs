//! Watches EVM wallets over public RPC endpoints and reports every movement to Telegram.

pub mod address;
pub mod alarm;
pub mod amount;
pub mod bark;
pub mod config;
pub mod enrich;
pub mod follow;
pub mod monitor;
pub mod networks;
pub mod pool;
pub mod report;
pub mod rpc;
pub mod saved;
pub mod telegram;
pub mod trail;
pub mod watch;

/// Writes one log line. Unlike `eprintln!` it does not panic when stderr is closed.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}
