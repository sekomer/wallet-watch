//! The built-in networks.

/// How far back the first round looks on a network whose block time is unknown.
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
    /// Blocks the first round looks back, so moves during a restart are still reported. About five
    /// minutes: enough for a redeploy, with few repeats.
    pub lookback: u64,
    pub rpcs: Vec<String>,
}

impl Network {
    /// Blocks whose logs are asked again in the next rounds: about two and a half minutes. The log
    /// index of an endpoint can be behind its head without saying so, and a small reorg can move
    /// logs. An index that is further behind than this loses transfers of unknown tokens.
    /// So can a shorter delay where an endpoint takes only narrow log queries: new blocks go first,
    /// and the few queries left for this start at its oldest block.
    pub fn log_overlap(&self) -> u64 {
        self.lookback / 2
    }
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
            25,
            &[
                "https://rpc.fullsend.to",
                "https://public-eth.nownodes.io",
                "https://gateway.tenderly.co/public/mainnet",
                "https://eth-mainnet.public.blastapi.io",
                // no eth_call, so it cannot read TOKENS balances; good for the coin and for logs
                "https://rpc.flashbots.net",
                "https://rpc.mevblocker.io",
                // refuses log queries without a contract address; good for balances
                "https://ethereum-rpc.publicnode.com",
                // has no log queries at all; good for balances
                "https://ethereum-json-rpc.stakely.io",
            ],
        ),
        network(
            "sei",
            1329,
            "SEI",
            "https://seiscan.io",
            650,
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
            60,
            &[
                "https://evm-rpc.dymension.node75.org",
                "https://rollapp.jrpc.cumulo.com.es",
            ],
        ),
    ]
}
