//! The built-in networks.

/// How far back the first round looks when nothing better is known.
pub const DEFAULT_LOOKBACK: u64 = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    pub name: String,
    /// Symbol of the native coin, which always has 18 decimals on an EVM network.
    pub coin: String,
    /// Block explorer base URL without a trailing slash.
    pub explorer: String,
    /// `None` for a network added through settings: the first endpoint that answers sets it.
    pub chain_id: Option<u64>,
    /// Blocks the first round looks back, so moves during a restart are still reported.
    pub lookback: u64,
    pub rpcs: Vec<String>,
}

pub fn built_in() -> Vec<Network> {
    let network =
        |name: &str, chain_id, coin: &str, explorer: &str, lookback, rpcs: &[&str]| Network {
            name: name.to_owned(),
            coin: coin.to_owned(),
            explorer: explorer.to_owned(),
            chain_id: Some(chain_id),
            lookback,
            rpcs: rpcs.iter().map(|&rpc| rpc.to_owned()).collect(),
        };
    vec![
        network(
            "ethereum",
            1,
            "ETH",
            "https://etherscan.io",
            DEFAULT_LOOKBACK,
            &[
                "https://gateway.tenderly.co/public/mainnet",
                "https://eth-mainnet.public.blastapi.io",
                "https://rpc.mevblocker.io",
                // no eth_call, so it cannot read TOKENS balances; good for the coin and for logs
                "https://rpc.flashbots.net",
                // refuses log queries without a contract address; good for balances
                "https://ethereum-rpc.publicnode.com",
            ],
        ),
        // sub-second to one-second blocks: 100 of them would not cover a redeploy
        network(
            "sei",
            1329,
            "SEI",
            "https://seiscan.io",
            600,
            &["https://evm-rpc.sei-apis.com"],
        ),
        network(
            "megaeth",
            4326,
            "ETH",
            "https://megaeth.blockscout.com",
            300,
            &["https://mainnet.megaeth.com/rpc"],
        ),
        network(
            "dymension",
            1100,
            "DYM",
            "https://dym.fyi",
            DEFAULT_LOOKBACK,
            &[
                "https://evm-rpc.dymension.node75.org",
                "https://rollapp.jrpc.cumulo.com.es",
            ],
        ),
    ]
}
