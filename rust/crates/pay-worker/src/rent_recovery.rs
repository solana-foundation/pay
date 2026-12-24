//! Reclaim-only recovery of a `Distributed` channel's rent, for channels no
//! session snapshot covers: atomic V2 charges, and V1 channels whose session
//! record is missing or bound (x402 `upto` settles one channel per request
//! and leaves nothing for settle-sessions to reclaim).
//!
//! `reclaim` is permissionless and returns rent only to the rent payer
//! recorded on chain, so no ownership proof is needed to send it. This module
//! must never advance a channel through settlement or distribution.

use pay_api_core::rpc::RpcClient;
use pay_kit::core::{payment_channels, payment_channels_v2};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

use pay_kit::generated::payment_channels::generated::accounts::Channel;

use crate::{channel::STATUS_DISTRIBUTED, error::JobError};

pub const PROGRAM_ID: Pubkey =
    Pubkey::from_str_const(payment_channels_v2::PAYMENT_CHANNELS_PROGRAM_ID);

/// The V1 program, which every mainnet session and x402 `upto` channel uses.
pub const V1_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const(payment_channels::PAYMENT_CHANNELS_PROGRAM_ID);

/// Account discriminator of a live V1 `Channel`.
const V1_CHANNEL_DISCRIMINATOR: u8 = 1;
/// Layout version byte of a V1 `Channel`; V2 accounts carry 2.
const V1_LAYOUT_VERSION: u8 = 1;

pub fn enabled(network: &str) -> bool {
    matches!(network, "devnet" | "localnet")
}

/// V1 and V2 share the fixed base layout: rent payer occupies bytes 216..248.
const RENT_PAYER_OFFSET: usize = 216;

/// Scope discovery to this operator, not every merchant's terminal channels.
/// The RPC wrapper supports one memcmp; status is checked locally and on fetch.
pub async fn discover(
    rpc: &RpcClient,
    rpc_url: &str,
    rent_payer: &Pubkey,
) -> Result<Vec<Pubkey>, JobError> {
    discover_on(
        rpc,
        rpc_url,
        &PROGRAM_ID,
        payment_channels_v2::CHANNEL_ACCOUNT_SIZE,
        rent_payer,
    )
    .await
}

/// This operator's `Distributed` V1 channels, on every network.
pub async fn discover_v1(
    rpc: &RpcClient,
    rpc_url: &str,
    rent_payer: &Pubkey,
) -> Result<Vec<Pubkey>, JobError> {
    discover_on(
        rpc,
        rpc_url,
        &V1_PROGRAM_ID,
        payment_channels::CHANNEL_ACCOUNT_SIZE,
        rent_payer,
    )
    .await
}

async fn discover_on(
    rpc: &RpcClient,
    rpc_url: &str,
    program: &Pubkey,
    account_size: usize,
    rent_payer: &Pubkey,
) -> Result<Vec<Pubkey>, JobError> {
    let accounts = rpc
        .get_program_accounts_filtered(
            rpc_url,
            &program.to_string(),
            account_size,
            RENT_PAYER_OFFSET,
            rent_payer.as_ref(),
        )
        .await?;
    let mut addresses = Vec::new();
    for account in accounts {
        // Discovery is only a hint: owner is verified by a fresh account fetch
        // under the reclaim lease before any instruction is built.
        let terminal = if *program == PROGRAM_ID {
            v2_terminal(program, &account.data)
        } else {
            v1_terminal(&account.data)
        };
        if let Ok(terminal) = terminal
            && terminal.status == STATUS_DISTRIBUTED
            && terminal.rent_payer == rent_payer.to_bytes()
        {
            addresses.push(
                account
                    .pubkey
                    .parse()
                    .map_err(|_| JobError::InvalidAddress(account.pubkey))?,
            );
        }
    }
    Ok(addresses)
}

fn deployment() -> payment_channels_v2::Deployment {
    payment_channels_v2::Deployment {
        program_id: PROGRAM_ID,
        version: 2,
    }
}

/// Absence is an idempotent success; any live account must pass every check.
/// The account's owner selects the layout: the V2 program or the V1 program.
pub fn plan(
    address: &Pubkey,
    account: Option<(&Pubkey, &[u8])>,
    rent_payer: &Pubkey,
    current_slot: u64,
) -> Result<Option<Instruction>, JobError> {
    let Some((owner, data)) = account else {
        return Ok(None);
    };
    let terminal = if *owner == PROGRAM_ID {
        v2_terminal(owner, data)?
    } else if *owner == V1_PROGRAM_ID {
        v1_terminal(data)?
    } else {
        return Err(JobError::Config(format!(
            "rent recovery: {address} is owned by {owner}, not a payment-channels program"
        )));
    };
    if terminal.status != STATUS_DISTRIBUTED || terminal.rent_payer != rent_payer.to_bytes() {
        return Err(JobError::Config(
            "rent recovery eligibility mismatch".into(),
        ));
    }
    let end = terminal
        .open_slot
        .checked_add(payment_channels::OPEN_SLOT_WINDOW)
        .ok_or_else(|| JobError::Config("reclaim window overflow".into()))?;
    if current_slot <= end {
        return Ok(None);
    }
    // Reclaim invokes no hooks and returns rent only to the immutable rent payer.
    Ok(Some(payment_channels::build_reclaim_instruction(
        address, rent_payer, owner,
    )))
}

/// The fields every reclaim decision reads, whatever the layout.
struct Terminal {
    status: u8,
    rent_payer: [u8; 32],
    open_slot: u64,
}

fn v2_terminal(owner: &Pubkey, data: &[u8]) -> Result<Terminal, JobError> {
    let decoded = deployment()
        .decode_account(owner, data)
        .map_err(|error| JobError::Config(format!("V2 rent recovery: {error}")))?;
    if decoded.guard != 0 {
        return Err(JobError::Config(
            "V2 rent recovery: channel is guarded".into(),
        ));
    }
    Ok(Terminal {
        status: decoded.channel.status,
        rent_payer: decoded.channel.rent_payer.to_bytes(),
        open_slot: decoded.channel.open_slot,
    })
}

/// Codama's V1 decoder also accepts a V2 prefix, so the exact size,
/// discriminator and version are checked before decoding.
fn v1_terminal(data: &[u8]) -> Result<Terminal, JobError> {
    if data.len() != payment_channels::CHANNEL_ACCOUNT_SIZE
        || data.first() != Some(&V1_CHANNEL_DISCRIMINATOR)
        || data.get(1) != Some(&V1_LAYOUT_VERSION)
    {
        return Err(JobError::Config(
            "V1 rent recovery: not a live V1 channel".into(),
        ));
    }
    let channel = Channel::from_bytes(data)
        .map_err(|error| JobError::Config(format!("V1 rent recovery: {error}")))?;
    Ok(Terminal {
        status: channel.status,
        rent_payer: channel.rent_payer.to_bytes(),
        open_slot: channel.open_slot,
    })
}

pub async fn fetch_plan(
    rpc: &RpcClient,
    rpc_url: &str,
    address: &Pubkey,
    rent_payer: &Pubkey,
    current_slot: u64,
) -> Result<Option<Instruction>, JobError> {
    let accounts = rpc
        .get_multiple_accounts_with_owner(rpc_url, &[address.to_string()])
        .await?;
    let Some(account) = accounts.into_iter().next().flatten() else {
        return plan(address, None, rent_payer, current_slot);
    };
    let owner = account
        .owner
        .parse()
        .map_err(|_| JobError::InvalidAddress(account.owner))?;
    plan(
        address,
        Some((&owner, &account.data)),
        rent_payer,
        current_slot,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(rent_payer: &Pubkey) -> Vec<u8> {
        let hooks = payment_channels_v2::ChannelHooks::default();
        let mut data = vec![0; payment_channels_v2::CHANNEL_ACCOUNT_SIZE];
        data[0] = 1;
        data[1] = 2;
        data[3] = STATUS_DISTRIBUTED;
        data[RENT_PAYER_OFFSET..RENT_PAYER_OFFSET + 32].copy_from_slice(rent_payer.as_ref());
        data[248..256].copy_from_slice(&100u64.to_le_bytes());
        data[265..297].copy_from_slice(&hooks.config_hash().unwrap());
        data[297..].copy_from_slice(&hooks.encode_fixed().unwrap());
        data
    }

    #[test]
    fn distributed_without_session_can_only_reclaim_after_window() {
        let payer = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let data = fixture(&payer);
        for slot in [0, 100, 1599, 1600] {
            assert!(
                plan(&address, Some((&PROGRAM_ID, &data)), &payer, slot)
                    .unwrap()
                    .is_none()
            );
        }
        let ix = plan(&address, Some((&PROGRAM_ID, &data)), &payer, 1601)
            .unwrap()
            .unwrap();
        assert_eq!(
            ix,
            payment_channels::build_reclaim_instruction(&address, &payer, &PROGRAM_ID)
        );
        assert!(plan(&address, None, &payer, 1601).unwrap().is_none());
    }

    #[test]
    fn rejects_nonterminal_wrong_owner_payer_layout_version_and_guard() {
        let payer = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let data = fixture(&payer);
        let other = Pubkey::new_unique();
        assert!(plan(&address, Some((&other, &data)), &payer, 1601).is_err());
        assert!(plan(&address, Some((&PROGRAM_ID, &data)), &other, 1601).is_err());
        for (offset, value) in [(3, 0), (3, 1), (3, 2), (3, 4), (0, 0), (1, 1), (256, 1)] {
            let mut bad = data.clone();
            bad[offset] = value;
            assert!(plan(&address, Some((&PROGRAM_ID, &bad)), &payer, 1601).is_err());
        }
        assert!(plan(&address, Some((&PROGRAM_ID, &data[..256])), &payer, 1601).is_err());
        let mut overflow = data;
        overflow[248..256].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(plan(&address, Some((&PROGRAM_ID, &overflow)), &payer, u64::MAX).is_err());
    }

    /// A `Distributed` V1 channel, as the deployed program lays it out.
    fn v1_fixture(rent_payer: &Pubkey, open_slot: u64) -> Vec<u8> {
        let mut data = vec![0; payment_channels::CHANNEL_ACCOUNT_SIZE];
        data[0] = V1_CHANNEL_DISCRIMINATOR;
        data[1] = V1_LAYOUT_VERSION;
        data[3] = STATUS_DISTRIBUTED;
        data[RENT_PAYER_OFFSET..RENT_PAYER_OFFSET + 32].copy_from_slice(rent_payer.as_ref());
        data[248..256].copy_from_slice(&open_slot.to_le_bytes());
        data
    }

    #[test]
    fn distributed_v1_channel_reclaims_its_rent_after_the_window() {
        let operator = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let open_slot = 100;
        let data = v1_fixture(&operator, open_slot);
        let window_end = open_slot + payment_channels::OPEN_SLOT_WINDOW;
        for slot in [0, open_slot, window_end] {
            assert!(
                plan(&address, Some((&V1_PROGRAM_ID, &data)), &operator, slot)
                    .unwrap()
                    .is_none(),
                "slot {slot}"
            );
        }
        let ix = plan(
            &address,
            Some((&V1_PROGRAM_ID, &data)),
            &operator,
            window_end + 1,
        )
        .unwrap()
        .unwrap();
        // The instruction targets the V1 program and pays the recorded rent payer.
        assert_eq!(
            ix,
            payment_channels::build_reclaim_instruction(&address, &operator, &V1_PROGRAM_ID)
        );
        assert_eq!(ix.program_id, V1_PROGRAM_ID);
    }

    #[test]
    fn v1_rejects_another_operators_rent_and_anything_but_a_live_distributed_channel() {
        let operator = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let slot = 100 + payment_channels::OPEN_SLOT_WINDOW + 1;
        let data = v1_fixture(&operator, 100);
        let other = Pubkey::new_unique();
        // Rent recorded for another operator is never reclaimed here.
        assert!(plan(&address, Some((&V1_PROGRAM_ID, &data)), &other, slot).is_err());
        // An account owned by some other program is not a channel.
        assert!(plan(&address, Some((&other, &data)), &operator, slot).is_err());
        // Open, sealed and closing channels still owe a settlement.
        for status in [0, 1, 2] {
            let mut live = data.clone();
            live[3] = status;
            assert!(plan(&address, Some((&V1_PROGRAM_ID, &live)), &operator, slot).is_err());
        }
        // A V2 prefix, a closed tombstone and a truncated account are refused
        // before the permissive V1 decoder can read them.
        for (offset, value) in [(1, 2), (0, 2), (0, 0)] {
            let mut bad = data.clone();
            bad[offset] = value;
            assert!(plan(&address, Some((&V1_PROGRAM_ID, &bad)), &operator, slot).is_err());
        }
        assert!(
            plan(
                &address,
                Some((&V1_PROGRAM_ID, &data[..248])),
                &operator,
                slot
            )
            .is_err()
        );
        let mut overflow = data;
        overflow[248..256].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(
            plan(
                &address,
                Some((&V1_PROGRAM_ID, &overflow)),
                &operator,
                u64::MAX
            )
            .is_err()
        );
        // A channel already reclaimed is done.
        assert!(plan(&address, None, &operator, slot).unwrap().is_none());
    }

    #[test]
    fn network_gate_is_explicit() {
        assert!(enabled("devnet"));
        assert!(enabled("localnet"));
        for network in ["mainnet", "mainnet-beta", "sandbox", "testnet", ""] {
            assert!(!enabled(network));
        }
    }

    /// Discovery asks the RPC for exactly one program's accounts of one size
    /// whose rent payer is this operator, and keeps only `Distributed` ones.
    async fn assert_discovery_is_scoped(
        program: Pubkey,
        account_size: usize,
        fixture: fn(&Pubkey) -> Vec<u8>,
    ) {
        use axum::{Json, Router, routing::post};
        use base64::Engine;
        use serde_json::{Value, json};
        use std::{sync::Arc, time::Duration};
        use tokio::sync::Mutex;

        let payer = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let mut entries = Vec::new();
        for status in [0, 1, 2, STATUS_DISTRIBUTED] {
            let mut data = fixture(&payer);
            data[3] = status;
            entries.push(json!({
                "pubkey": address.to_string(),
                "account": { "data": [base64::engine::general_purpose::STANDARD.encode(data), "base64"] }
            }));
        }
        let request = Arc::new(Mutex::new(None));
        let captured = request.clone();
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                let entries = entries.clone();
                async move {
                    *captured.lock().await = Some(body);
                    Json(json!({"jsonrpc": "2.0", "id": 1, "result": entries}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let rpc = RpcClient::new(Duration::from_secs(5)).unwrap();
        let result = if program == PROGRAM_ID {
            discover(&rpc, &url, &payer).await
        } else {
            discover_v1(&rpc, &url, &payer).await
        };
        server.abort();
        let _ = server.await;
        assert_eq!(result.unwrap(), vec![address]);
        let request = request.lock().await.take().unwrap();
        assert_eq!(request["method"], "getProgramAccounts");
        assert_eq!(request["params"][0], program.to_string());
        assert_eq!(
            request["params"][1]["filters"],
            json!([
                {"dataSize": account_size},
                {"memcmp": {"offset": RENT_PAYER_OFFSET, "bytes": payer.to_string()}}
            ])
        );
    }

    #[tokio::test]
    async fn discovery_scopes_rpc_to_rent_payer_and_excludes_open_and_sealed() {
        assert_discovery_is_scoped(
            PROGRAM_ID,
            payment_channels_v2::CHANNEL_ACCOUNT_SIZE,
            fixture,
        )
        .await;
        assert_discovery_is_scoped(
            V1_PROGRAM_ID,
            payment_channels::CHANNEL_ACCOUNT_SIZE,
            |payer| v1_fixture(payer, 100),
        )
        .await;
    }
}
