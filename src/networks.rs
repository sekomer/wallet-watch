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

/// In alphabetical order. The first endpoints of each have wide log queries and older balances.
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
            "arbitrum",
            42161,
            "ETH",
            "https://arbiscan.io",
            1000,
            &[
                "https://arb1.arbitrum.io/rpc",
                "https://rpc-arbitrum.blockmachine.io",
                // log queries over 100 blocks at most, the next one 50
                "https://arbitrum-one.rpc.sentio.xyz",
                "https://arbitrum-one-public.nodies.app",
                // refuses log queries without a contract address; good for balances
                "https://arbitrum-one-rpc.publicnode.com",
            ],
        ),
        network(
            "avalanche",
            43114,
            "AVAX",
            "https://snowtrace.io",
            280,
            &[
                "https://avalanche-mainnet.gateway.tenderly.co",
                "https://avax.api.pocket.network",
                // log queries over 100 blocks at most, the next one 10
                "https://avalanche.rpc.sentio.xyz",
                "https://api.avax.network/ext/bc/C/rpc",
                // refuses log queries without a contract address; good for balances
                "https://avalanche-c-chain-rpc.publicnode.com",
            ],
        ),
        network(
            "base",
            8453,
            "ETH",
            "https://basescan.org",
            1500,
            &[
                "https://base.public.blockpi.network/v1/rpc/public",
                "https://base.gateway.tenderly.co",
                "https://base.api.pocket.network",
                "https://base.rpc.blxrbdn.com",
                // these two refuse the log queries; good for balances
                "https://mainnet.base.org",
                "https://base-rpc.publicnode.com",
            ],
        ),
        network(
            "bnb",
            56,
            "BNB",
            "https://bscscan.com",
            670,
            &[
                "https://rpc-bsc.blockmachine.io",
                "https://56.rpc.thirdweb.com",
                // log queries over 100 blocks at most
                "https://bsc.rpc.sentio.xyz",
                // only the newest 250 blocks
                "https://rpc-bsc.48.club",
                // these two refuse the log queries; good for balances
                "https://bsc-rpc.publicnode.com",
                "https://bsc-dataseed.bnbchain.org",
            ],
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
            "megaeth",
            4326,
            "ETH",
            "https://megaeth.blockscout.com",
            300,
            &[
                "https://mainnet.megaeth.com/rpc",
                "https://rpc-megaeth-mainnet.globalstake.io",
            ],
        ),
        network(
            "optimism",
            10,
            "ETH",
            "https://optimistic.etherscan.io",
            150,
            &[
                "https://mainnet.optimism.io",
                "https://optimism.gateway.tenderly.co",
                "https://op.api.pocket.network",
                "https://optimism.public.blockpi.network/v1/rpc/public",
                // refuses log queries without a contract address; good for balances
                "https://optimism-rpc.publicnode.com",
            ],
        ),
        network(
            "polygon",
            137,
            "POL",
            "https://polygonscan.com",
            200,
            &[
                "https://rpc-mainnet.matic.quiknode.pro",
                "https://polygon.gateway.tenderly.co",
                // log queries over 100 blocks at most
                "https://polygon.drpc.org",
                // these two may refuse log queries without a contract address; good for balances
                "https://poly.api.pocket.network",
                "https://polygon-bor-rpc.publicnode.com",
            ],
        ),
        network(
            "sei",
            1329,
            "SEI",
            "https://seiscan.io",
            650,
            &[
                "https://evm-rpc.sei-apis.com",
                "https://sei-evm-rpc.stakeme.pro",
                "https://evm-rpc-sei.stingray.plus",
                // log queries over 100 blocks at most
                "https://rpc.sentio.xyz/sei",
                // refuses log queries without a contract address; good for balances
                "https://sei-evm-rpc.publicnode.com",
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::rpc::host;

    #[test]
    fn every_network_has_a_spare_endpoint_on_another_host() {
        for network in built_in() {
            let hosts: HashSet<&str> = network.rpcs.iter().map(|url| host(url)).collect();
            assert!(hosts.len() >= 2, "{} has no spare", network.name);
            assert_eq!(hosts.len(), network.rpcs.len(), "{}", network.name);
            for url in &network.rpcs {
                assert!(url.starts_with("https://"), "{url}");
            }
        }
    }
}
