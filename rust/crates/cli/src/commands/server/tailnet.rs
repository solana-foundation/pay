//! `pay gate ... --tailnet`: make a gate reachable from the owner's tailnet.
//!
//! pay runs the installed Tailscale's own `tailscale serve` in the
//! foreground. The gate keeps listening on loopback only; Tailscale
//! terminates HTTPS under the machine's MagicDNS name and forwards to it. A
//! foreground share lives exactly as long as its process, so nothing stays
//! exposed after pay exits.
//!
//! This is never `tailscale funnel`: a port that is, or was, open to the
//! public internet is refused.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// The Tailscale CLI inside the macOS app, for installs that do not link it.
const MACOS_APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

/// Longest a share may take to appear in Tailscale's config.
const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Pause between checks for it.
const READY_POLL: Duration = Duration::from_millis(200);

/// Most of `tailscale serve`'s own output quoted in an error.
const OUTPUT_BYTES_MAX: u64 = 4 * 1024;

/// Runs `tailscale serve` and stops it when this pipe's other end closes,
/// which happens however pay ends: a normal exit, `process::exit`, or a kill.
#[cfg(unix)]
const LEASH: &str = r#"exec 3<&0
"$@" </dev/null & serve=$!
{ cat <&3 >/dev/null; kill "$serve"; } 2>/dev/null &
exec 3<&-
wait "$serve" 2>/dev/null"#;

/// What a gate shares, and how its URLs are announced.
pub(crate) struct Tailnet {
    cli: PathBuf,
    /// This machine's MagicDNS name, without the trailing dot.
    host: String,
    shares: Vec<Child>,
}

impl Tailnet {
    /// Check that Tailscale is installed, logged in, and can serve HTTPS.
    pub(crate) fn connect() -> pay_core::Result<Self> {
        Self::connect_with(find_cli().ok_or_else(|| {
            config("--tailnet needs Tailscale: install it from https://tailscale.com/download and log in")
        })?)
    }

    fn connect_with(cli: PathBuf) -> pay_core::Result<Self> {
        let status = run_json(&cli, &["status", "--json"])?;
        Ok(Self {
            host: https_host(&status)?,
            cli,
            shares: Vec::new(),
        })
    }

    /// Share the loopback `bind` on the same port of the tailnet name, and
    /// return its URL. Blocks until Tailscale has it.
    pub(crate) fn share(&mut self, bind: &str) -> pay_core::Result<String> {
        let port = loopback_port(bind)?;
        let before = run_json(&self.cli, &["serve", "status", "--json"])?;
        if is_funneled(&before, port) {
            return Err(config(format!(
                "port {port} is open to the public internet (Tailscale Funnel); pass --bind with another port"
            )));
        }
        if is_shared(&before, port) {
            return Err(config(format!(
                "port {port} is already shared on your tailnet; stop that share or pass --bind with another port"
            )));
        }
        let mut child = spawn_serve(&self.cli, port)?;
        let ready = self.await_share(&mut child, port);
        self.shares.push(child);
        ready?;
        Ok(format!("https://{}:{port}", self.host))
    }

    fn await_share(&self, child: &mut Child, port: u16) -> pay_core::Result<()> {
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if child.try_wait()?.is_some() {
                break;
            }
            if is_shared(&run_json(&self.cli, &["serve", "status", "--json"])?, port) {
                return Ok(());
            }
            std::thread::sleep(READY_POLL);
        }
        // Tailscale explains itself on its output: a consent URL to open, a
        // missing permission. Stopping it first closes that output.
        stop(child);
        let mut output = String::new();
        if let Some(stdout) = child.stdout.take() {
            stdout.take(OUTPUT_BYTES_MAX).read_to_string(&mut output)?;
        }
        Err(config(format!(
            "Tailscale did not share port {port}. It said:\n{}",
            output.trim()
        )))
    }
}

impl Drop for Tailnet {
    fn drop(&mut self) {
        for child in &mut self.shares {
            stop(child);
        }
    }
}

/// Share a gate, and in sandbox mode the local Solana RPC it settles on: a
/// buyer on another machine has to pay on the same chain, and cannot reach
/// this machine's loopback.
pub(crate) struct GateShare {
    /// Held for its shares; they stop when it drops.
    _tailnet: Tailnet,
    /// The gate's tailnet URL, without a trailing slash.
    pub(crate) url: String,
    /// The `PAY_RPC_URL` a buyer needs when the gate is not on the hosted
    /// sandbox: this machine's shared RPC, or the custom one it uses.
    rpc_url: Option<String>,
}

impl GateShare {
    pub(crate) fn start(bind: &str, sandbox_rpc: Option<&str>) -> pay_core::Result<Self> {
        let mut tailnet = Tailnet::connect()?;
        let url = tailnet.share(bind)?;
        let rpc_url = match sandbox_rpc {
            // Where every `pay --sandbox` already goes.
            None | Some(pay_core::config::SANDBOX_RPC_URL) => None,
            Some(url) => match loopback_http_bind(url) {
                Some(rpc_bind) => Some(tailnet.share(&rpc_bind)?),
                None => Some(url.to_string()),
            },
        };
        Ok(Self {
            _tailnet: tailnet,
            url,
            rpc_url,
        })
    }

    /// The command prefix that puts another machine's pay on this gate's
    /// chain.
    pub(crate) fn buyer_env(&self) -> String {
        self.rpc_url
            .as_ref()
            .map(|url| format!("PAY_RPC_URL={url} "))
            .unwrap_or_default()
    }

    pub(crate) fn announce(&self) {
        eprintln!("⏺ on your tailnet, until pay exits: {}", self.url);
        if let Some(rpc_url) = &self.rpc_url {
            eprintln!("⏺ buyers on other machines need PAY_RPC_URL={rpc_url}");
        }
    }
}

/// The RPC a sandbox gate settles on.
pub(crate) fn sandbox_rpc_url() -> String {
    pay_core::config::payment_rpc_url()
        .unwrap_or_else(|| pay_core::config::SANDBOX_RPC_URL.to_string())
}

/// `--tailnet` promises the tailnet and nothing wider, so a wildcard bind
/// (the default of `pay gate api`) becomes loopback.
pub(crate) fn tailnet_bind(bind: &str) -> pay_core::Result<String> {
    let port = bind
        .strip_prefix("0.0.0.0:")
        .or_else(|| bind.strip_prefix("[::]:"));
    let bind = port.map_or_else(|| bind.to_string(), |port| format!("127.0.0.1:{port}"));
    loopback_port(&bind)?;
    Ok(bind)
}

/// `host:port` of a plain-HTTP loopback URL; `None` for any other URL, which
/// other machines reach on their own.
fn loopback_http_bind(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let is_loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    if url.scheme() != "http" || !is_loopback {
        return None;
    }
    Some(format!("127.0.0.1:{}", url.port_or_known_default()?))
}

fn loopback_port(bind: &str) -> pay_core::Result<u16> {
    let address: std::net::SocketAddr = bind
        .replace("localhost:", "127.0.0.1:")
        .parse()
        .map_err(|e| config(format!("--tailnet cannot share {bind}: {e}")))?;
    // Tailscale proxies to 127.0.0.1.
    if address.ip() != std::net::Ipv4Addr::LOCALHOST || address.port() == 0 {
        return Err(config(format!(
            "--tailnet needs a fixed port on 127.0.0.1, not {bind}: other addresses reach beyond your tailnet"
        )));
    }
    Ok(address.port())
}

fn find_cli() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .chain(cfg!(target_os = "macos").then(|| PathBuf::from(MACOS_APP_CLI)))
        .find(|candidate| candidate.is_file())
}

fn run_json(cli: &Path, args: &[&str]) -> pay_core::Result<Value> {
    let output = Command::new(cli).args(args).output()?;
    if !output.status.success() {
        return Err(config(format!(
            "`tailscale {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// This machine's MagicDNS name, once Tailscale is up and may use HTTPS.
fn https_host(status: &Value) -> pay_core::Result<String> {
    let state = status["BackendState"].as_str().unwrap_or("unknown");
    if state != "Running" {
        return Err(config(format!(
            "Tailscale is not connected (state: {state}); run `tailscale up`"
        )));
    }
    let host = status["Self"]["DNSName"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('.');
    let may_use_https = status["CertDomains"]
        .as_array()
        .is_some_and(|domains| domains.iter().any(|domain| domain == host));
    if host.is_empty() || !may_use_https {
        return Err(config(
            "your tailnet has HTTPS certificates off; turn on MagicDNS and HTTPS at https://login.tailscale.com/admin/dns",
        ));
    }
    Ok(host.to_string())
}

/// Tailscale's serve config, and that of every foreground session.
fn serve_configs(status: &Value) -> impl Iterator<Item = &Value> {
    let foreground = status["Foreground"].as_object();
    std::iter::once(status).chain(foreground.into_iter().flat_map(|all| all.values()))
}

fn is_shared(status: &Value, port: u16) -> bool {
    serve_configs(status).any(|config| config["TCP"].get(port.to_string()).is_some())
}

fn is_funneled(status: &Value, port: u16) -> bool {
    let suffix = format!(":{port}");
    serve_configs(status)
        .filter_map(|config| config["AllowFunnel"].as_object())
        .flatten()
        .any(|(host, allowed)| host.ends_with(&suffix) && allowed == &Value::Bool(true))
}

/// `tailscale serve` in the foreground, tied to this process's life.
fn spawn_serve(cli: &Path, port: u16) -> pay_core::Result<Child> {
    let flag = format!("--https={port}");
    let target = format!("http://127.0.0.1:{port}");
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", LEASH, "pay-tailnet"]).arg(cli);
        command
    };
    #[cfg(not(unix))]
    let mut command = Command::new(cli);
    let child = command
        .args(["serve", &flag, &target])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    Ok(child)
}

/// End a share. Closing the leash is what stops `tailscale serve`; the kill
/// covers platforms without one.
fn stop(child: &mut Child) {
    drop(child.stdin.take());
    if cfg!(not(unix)) {
        let _already_gone = child.kill();
    }
    let _reaped = child.wait();
}

fn config(message: impl Into<String>) -> pay_core::Error {
    pay_core::Error::Config(message.into())
}

#[cfg(test)]
#[path = "tailnet_tests.rs"]
mod tests;
