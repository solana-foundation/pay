//! The one way pay builds a Solana RPC client.

use pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient;
use solana_commitment_config::CommitmentConfig;

/// A blocking client that reads, simulates and awaits transactions at
/// `confirmed`.
///
/// `RpcClient::new` defaults to `finalized`. Since Alpenglow the two are all
/// but simultaneous on Solana's clusters, but Surfpool still finalizes 31
/// slots later, which on a slow sandbox is a wait of over a minute. Clippy
/// refuses the bare constructor (`clippy.toml`); code that needs `finalized`
/// says so with `new_with_commitment`.
pub fn confirmed_client(url: impl ToString) -> RpcClient {
    RpcClient::new_with_commitment(url, CommitmentConfig::confirmed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_never_waits_for_finalized() {
        let client = confirmed_client("http://127.0.0.1:9");
        assert_eq!(client.commitment(), CommitmentConfig::confirmed());
    }
}
