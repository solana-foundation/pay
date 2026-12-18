//! Who a tool call acts for.
//!
//! The tools used to read the accounts file and `PAY_*` variables straight
//! from the process. That is right for `pay mcp` on a laptop and wrong for
//! a hosted server where every call belongs to a different tenant. A
//! [`PayContext`] turns a request into a [`CallScope`]: the accounts to
//! use, the overrides, and how approval works. [`LocalContext`] reproduces
//! the laptop behaviour; pay-connect supplies a tenant context.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pay_core::accounts::{AccountsStore, FileAccountsStore};
use pay_core::signer::AuthOverride;
use rmcp::service::{Peer, RequestContext, RoleServer};

/// Resolves the caller of a tool.
pub trait PayContext: Send + Sync {
    /// Everything this call needs to act for its caller. Errors when the
    /// call carries no usable identity.
    fn scope(&self, call: &RequestContext<RoleServer>) -> Result<CallScope, rmcp::ErrorData>;

    /// Which URLs `curl` may request for the caller of `call`: the same
    /// answer [`Self::scope`] puts in [`CallScope::curl_reach`], also asked
    /// for a `tools/list`, so the tool is described as it behaves.
    fn curl_reach(&self, call: &RequestContext<RoleServer>) -> CurlReach;

    /// Which tools `call`'s caller is listed and may call. Asked for every
    /// `initialize`, `tools/list` and `tools/call`.
    fn tool_surface(&self, call: &RequestContext<RoleServer>) -> ToolSurface;
}

/// The tools a caller is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSurface {
    /// The router's tools, `curl` reaching what [`CurlReach`] admits.
    Router,
    /// For hosts whose connector directory wants each operation exposed
    /// upfront as its own tool (ChatGPT's): a named tool per curated paid
    /// API (`named_apis.rs`) in place of `curl` and the catalog tools, plus
    /// the balance, top-up and payment-result tools. Such a caller's
    /// [`CurlReach`] is [`CurlReach::PayCatalogOnly`], which the named tools'
    /// requests pass through as well.
    NamedApis,
}

/// Which URLs `curl` may request for a caller, within its
/// [`CallScope::outbound_policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurlReach {
    /// Any URL the outbound policy admits.
    AnyUrl,
    /// Only URLs on the origin of an API in Pay's catalog (see
    /// `catalog_reach.rs`). For hosts whose connector directory does
    /// not accept a general-purpose fetch tool in a scoped product: Claude's.
    /// Relies on the hosted transport following only same-origin redirects,
    /// so it requires [`OutboundPolicy::PublicInternetOnly`].
    ///
    /// [`OutboundPolicy::PublicInternetOnly`]: pay_core::client::fetch::OutboundPolicy::PublicInternetOnly
    PayCatalogOnly,
}

/// One call's view of the world.
pub struct CallScope {
    /// Accounts the tools operate on, and where remote credentials live.
    pub accounts: Arc<dyn AccountsStore>,
    /// Force this network, as `--sandbox` does.
    pub network_override: Option<String>,
    /// Use this account rather than the network's default.
    pub account_override: Option<String>,
    /// RPC endpoint for networks other than mainnet, when configured.
    pub rpc_url_override: Option<String>,
    /// How a signature gets approved for this caller.
    pub approval: Arc<dyn ApprovalPolicy>,
    /// Optional fail-closed payment permissions configured for local MCP.
    pub payment_permissions: Option<Arc<crate::McpPermissions>>,
    /// The user's own filesystem, present only when the server runs on the
    /// user's machine. Without it no tool reads or writes files.
    pub local_files: Option<LocalFiles>,
    /// Network destinations `curl` may reach. Hosted contexts must use the
    /// public-only policy; local contexts retain localhost/dev access.
    pub outbound_policy: pay_core::client::fetch::OutboundPolicy,
    /// Which URLs `curl` may request within `outbound_policy`.
    pub curl_reach: CurlReach,
}

impl CallScope {
    /// The gate to place in front of this call's signatures.
    pub fn auth_override(&self, peer: Option<&Peer<RoleServer>>) -> AuthOverride {
        self.approval.gate(peer)
    }

    /// Run one signing operation under this caller's approval. Whatever the
    /// approval reserved is kept only when `sign` returns its signed result;
    /// a refusal or a later build/sign failure releases it.
    pub fn with_approval<T>(
        &self,
        peer: Option<&Peer<RoleServer>>,
        sign: impl FnOnce(AuthOverride) -> pay_core::Result<T>,
    ) -> pay_core::Result<T> {
        let (gate, hold) = self.approval.gate_with_hold(peer);
        let signed = sign(gate).map_err(|error| {
            // A signer's own error type carries no detail by design. When
            // the approval knows why the signature did not happen (the
            // owner declined, or has not approved yet), say that instead.
            match self.approval.failure_note() {
                Some(note) => pay_core::Error::Config(note),
                None => error,
            }
        })?;
        hold.commit();
        Ok(signed)
    }

    /// RPC endpoint for `network`.
    pub fn rpc_url(&self, network: &str) -> String {
        if network == pay_core::accounts::MAINNET_NETWORK {
            return pay_core::balance::mainnet_rpc_url();
        }
        self.rpc_url_override
            .clone()
            .unwrap_or_else(pay_core::balance::mainnet_rpc_url)
    }
}

/// Access to the filesystem of the machine the user sits at. Tools read
/// request bodies and leave response artefacts only through this, so a
/// hosted context, which has none, cannot touch the server's disk.
#[derive(Debug, Clone)]
pub struct LocalFiles {
    _private: (),
}

impl LocalFiles {
    /// Only for a server running on the user's own machine.
    pub fn on_user_machine() -> Self {
        Self { _private: () }
    }

    /// Write `bytes` to a new file in the temp directory and return its path.
    pub(crate) fn write_temp(
        &self,
        prefix: &str,
        extension: &str,
        bytes: &[u8],
    ) -> std::io::Result<PathBuf> {
        use std::io::Write;
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{nanos}-{sequence}{extension}"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(bytes)?;
        Ok(path)
    }

    /// Write `bytes` to `path`, creating parent directories.
    pub(crate) fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        std::fs::write(path, bytes)
    }
}

/// How signatures are approved for a caller.
pub trait ApprovalPolicy: Send + Sync {
    /// A fresh gate for one signing operation, or `None` to let the
    /// account's own policy (the platform prompt) decide.
    fn gate(&self, peer: Option<&Peer<RoleServer>>) -> AuthOverride;

    /// [`Self::gate`] plus a hold on anything the gate reserves while it
    /// authorizes. Dropping the hold uncommitted releases the reservation.
    fn gate_with_hold(&self, peer: Option<&Peer<RoleServer>>) -> (AuthOverride, ApprovalHold) {
        (self.gate(peer), ApprovalHold::default())
    }

    /// Why the last signing operation under this approval failed, in words
    /// meant for the user, when the approval itself knows. Read once.
    fn failure_note(&self) -> Option<String> {
        None
    }

    /// For approvals made outside the client (a hosted wallet's owner, on a
    /// web page): a channel that fires once if the call ends up waiting on an
    /// approval the client cannot show. The tool then answers the agent with
    /// the link at once and the call finishes in the background. `None`: the
    /// call always runs to its end before answering.
    fn early_answer(&self) -> Option<EarlyAnswer> {
        None
    }

    /// Who this caller pays as, so a call that answered early is collected
    /// only by the same payer. `None` where calls never answer early.
    fn payer(&self) -> Option<String> {
        None
    }
}

/// What a tool call tells the agent while its approval is still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// The approval's id: what `get_payment_result` collects the call by.
    pub id: String,
    /// For the agent to show the user, with the link to approve at.
    pub message: String,
}

/// See [`ApprovalPolicy::early_answer`].
pub struct EarlyAnswer {
    /// The payer, as [`ApprovalPolicy::payer`] names it.
    pub payer: String,
    /// Sent at most once; dropped unsent when the call never waits on an
    /// approval the client cannot show.
    pub pending: tokio::sync::oneshot::Receiver<PendingApproval>,
}

/// Reservations made for one signing operation, released on drop unless
/// [`ApprovalHold::commit`] is called.
#[derive(Default)]
pub struct ApprovalHold {
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl ApprovalHold {
    pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
        }
    }

    /// Keep the reservations: a signature was produced.
    pub fn commit(mut self) {
        self.release = None;
    }
}

impl Drop for ApprovalHold {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Whether the connected client can show an approval prompt of its own.
pub fn peer_supports_elicitation(peer: &Peer<RoleServer>) -> bool {
    peer.peer_info()
        .is_some_and(|info| info.capabilities.elicitation.is_some())
}

/// The laptop policy: the platform prompt (Touch ID, Windows Hello,
/// polkit) when the machine has one, else the MCP client's elicitation.
/// `PAY_FORCE_ELICITATION=1` picks elicitation even with a prompt available,
/// for remote sessions and demos.
pub struct LocalApproval;

impl ApprovalPolicy for LocalApproval {
    fn gate(&self, peer: Option<&Peer<RoleServer>>) -> AuthOverride {
        let peer = peer?;
        let force = std::env::var("PAY_FORCE_ELICITATION")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        if !force && pay_keystore::Keystore::any_biometric_available() {
            return None;
        }
        Some(Box::new(crate::ElicitationAuth::new(peer.clone())))
    }
}

/// `pay mcp` on the user's machine: the accounts file, the `PAY_*`
/// overrides the CLI sets, the platform prompt.
pub struct LocalContext {
    accounts: Arc<FileAccountsStore>,
    permissions: Option<Arc<crate::McpPermissions>>,
}

impl Default for LocalContext {
    fn default() -> Self {
        Self {
            accounts: Arc::new(FileAccountsStore::default_path()),
            permissions: None,
        }
    }
}

impl LocalContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_permissions(mut self, permissions: Option<crate::McpPermissions>) -> Self {
        self.permissions = permissions.map(Arc::new);
        self
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl PayContext for LocalContext {
    fn scope(&self, _call: &RequestContext<RoleServer>) -> Result<CallScope, rmcp::ErrorData> {
        // Read per call: `pay claude` and friends set these for the child
        // process, and tests set them on the fly.
        Ok(CallScope {
            accounts: self.accounts.clone(),
            network_override: env_non_empty("PAY_NETWORK_ENFORCED"),
            account_override: env_non_empty("PAY_ACTIVE_ACCOUNT"),
            rpc_url_override: env_non_empty("PAY_RPC_URL"),
            approval: Arc::new(LocalApproval),
            payment_permissions: self.permissions.clone(),
            local_files: Some(LocalFiles::on_user_machine()),
            outbound_policy: pay_core::client::fetch::OutboundPolicy::Unrestricted,
            curl_reach: CurlReach::AnyUrl,
        })
    }

    fn curl_reach(&self, _call: &RequestContext<RoleServer>) -> CurlReach {
        // The user's own machine, outside any host's connector directory.
        CurlReach::AnyUrl
    }

    fn tool_surface(&self, _call: &RequestContext<RoleServer>) -> ToolSurface {
        ToolSurface::Router
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_url_is_mainnet_unless_overridden_off_mainnet() {
        let scope = CallScope {
            accounts: Arc::new(pay_core::accounts::MemoryAccountsStore::new()),
            network_override: None,
            account_override: None,
            rpc_url_override: Some("http://127.0.0.1:8899".to_string()),
            approval: Arc::new(LocalApproval),
            payment_permissions: None,
            local_files: Some(LocalFiles::on_user_machine()),
            outbound_policy: pay_core::client::fetch::OutboundPolicy::Unrestricted,
            curl_reach: CurlReach::AnyUrl,
        };
        assert_eq!(
            scope.rpc_url("mainnet"),
            pay_core::balance::mainnet_rpc_url()
        );
        assert_eq!(scope.rpc_url("localnet"), "http://127.0.0.1:8899");
    }

    #[test]
    fn empty_env_values_do_not_count_as_overrides() {
        assert_eq!(env_non_empty("PAY_TEST_UNSET_VARIABLE_XYZ"), None);
    }
}
