//! Ledger Agent Intent top-ups. Pay runs the user's own `wallet-cli` to
//! propose a stablecoin transfer to a Pay account; the user approves it on
//! their Ledger. `wallet-cli agent-intent send` only proposes: it never signs
//! or broadcasts, and Pay never installs `wallet-cli`.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// The Agent Intent review app, for a proposal whose link `send` did not return.
pub const REVIEW_APP_URL: &str = "https://app.agents.ledger.com/";

const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_CHARS: usize = 500;

#[cfg(not(windows))]
const PROGRAM_NAMES: &[&str] = &["wallet-cli"];
#[cfg(windows)]
const PROGRAM_NAMES: &[&str] = &["wallet-cli.cmd", "wallet-cli.exe"];

/// A `wallet-cli` executable found on this machine.
#[derive(Clone, Debug)]
pub struct WalletCli {
    program: PathBuf,
    dry_run: bool,
}

/// A stablecoin transfer to propose for review.
pub struct TransferProposal<'a> {
    pub profile: &'a str,
    /// Sender, as a `wallet-cli` session label such as `solana-1`.
    pub account: &'a str,
    pub recipient: &'a str,
    /// Decimal amount, such as `5` or `2.5`.
    pub amount: &'a str,
    pub ticker: &'a str,
    pub mint: &'a str,
    pub description: &'a str,
}

/// What `agent-intent send` reported.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProposedTransfer {
    /// Absent on a dry run, and `null` when the service did not return it.
    #[serde(default)]
    pub intent_id: Option<String>,
    /// The review link to hand the user; absent or `null` like `intent_id`.
    #[serde(default)]
    pub deeplink: Option<String>,
    #[serde(default)]
    pub sender: Option<String>,
    pub recipient: String,
    #[serde(default)]
    pub display_amount: Option<String>,
    #[serde(default)]
    pub submitted: bool,
}

#[derive(Deserialize)]
struct ProfileList {
    profiles: Vec<Profile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    profile_id: String,
    #[serde(default)]
    profile_status: String,
    #[serde(default)]
    environment: String,
}

#[derive(Deserialize)]
struct Session {
    accounts: Vec<SessionAccount>,
}

#[derive(Deserialize)]
struct SessionAccount {
    label: String,
    descriptor: String,
}

#[derive(Deserialize)]
struct Failure {
    error: FailureDetail,
}

#[derive(Deserialize)]
struct FailureDetail {
    message: String,
}

impl WalletCli {
    /// The `wallet-cli` in a `PATH`-style directory list, if any.
    pub fn find_in(path: &OsStr) -> Option<Self> {
        std::env::split_paths(path)
            .flat_map(|dir| PROGRAM_NAMES.iter().map(move |name| dir.join(name)))
            .find(|candidate| is_executable(candidate))
            .map(Self::at)
    }

    pub fn at(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            dry_run: false,
        }
    }

    /// Validate proposals without submitting them (`send --dry-run`), for
    /// checking the integration against a real `wallet-cli`.
    pub fn dry_run(mut self) -> Self {
        self.dry_run = true;
        self
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Ids of the enrolled production Agent Intent profiles.
    pub fn enrolled_profiles(&self) -> Result<Vec<String>, String> {
        let list: ProfileList =
            self.run_json(&["agent-intent", "list", "--output", "json"], LIST_TIMEOUT)?;
        Ok(list
            .profiles
            .into_iter()
            .filter(|p| p.profile_status == "enrolled" && p.environment == "production")
            .map(|p| p.profile_id)
            .collect())
    }

    /// Labels of the Solana accounts in the `wallet-cli` session.
    pub fn solana_accounts(&self) -> Result<Vec<String>, String> {
        let session: Session =
            self.run_json(&["session", "view", "--output", "json"], LIST_TIMEOUT)?;
        Ok(session
            .accounts
            .into_iter()
            .filter(|a| a.descriptor.contains(":solana:"))
            .map(|a| a.label)
            .collect())
    }

    /// Propose `transfer` for review on the user's Ledger.
    pub fn propose(&self, transfer: &TransferProposal<'_>) -> Result<ProposedTransfer, String> {
        let amount = format!("{} {}", transfer.amount, transfer.ticker);
        let mut args = vec![
            "agent-intent",
            "send",
            "--profile",
            transfer.profile,
            "--account",
            transfer.account,
            "--to",
            transfer.recipient,
            "--amount",
            &amount,
            "--token",
            transfer.mint,
            "--description",
            transfer.description,
            "--output",
            "json",
        ];
        if self.dry_run {
            args.push("--dry-run");
        }
        let proposed: ProposedTransfer = self.run_json(&args, SEND_TIMEOUT)?;
        // The recipient is the one thing an agent could get wrong; refuse a
        // proposal that does not pay the account we asked for.
        if proposed.recipient != transfer.recipient {
            return Err(format!(
                "wallet-cli proposed a transfer to {} instead of {}; reject it in the Agent Intent app",
                proposed.recipient, transfer.recipient
            ));
        }
        Ok(proposed)
    }

    fn run_json<T: serde::de::DeserializeOwned>(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<T, String> {
        let output = self.run(args, timeout)?;
        if !output.success {
            let message = serde_json::from_slice::<Failure>(&output.stdout)
                .map(|f| f.error.message)
                .unwrap_or_else(|_| {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let text = if stderr.trim().is_empty() {
                        stdout
                    } else {
                        stderr
                    };
                    text.trim().chars().take(MAX_ERROR_CHARS).collect()
                });
            return Err(format!(
                "wallet-cli {} failed: {message}",
                args[..2].join(" ")
            ));
        }
        serde_json::from_slice(&output.stdout).map_err(|err| {
            format!(
                "wallet-cli {} printed unexpected output: {err}",
                args[..2].join(" ")
            )
        })
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<RunOutput, String> {
        let mut child = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Failed to run {}: {err}", self.program.display()))?;
        // Drain both pipes while waiting, so a chatty child cannot block.
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "wallet-cli {} timed out after {}s",
                        args[..2].join(" "),
                        timeout.as_secs()
                    ));
                }
                Err(err) => return Err(format!("Failed to wait for wallet-cli: {err}")),
            }
        };
        Ok(RunOutput {
            success: status.success(),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }
}

struct RunOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Install `script` as an executable `program` from a child process. Writing
/// it from a multi-threaded test process would let a concurrent fork inherit
/// the write descriptor, and executing a file open for writing fails with
/// "Text file busy".
#[cfg(all(unix, any(test, feature = "test-support")))]
pub fn install_fake_program(program: &Path, script: &str) {
    let source = program.with_extension("src");
    std::fs::write(&source, script).expect("write fake program source");
    let status = Command::new("install")
        .arg("-m")
        .arg("755")
        .arg(&source)
        .arg(program)
        .status()
        .expect("run install");
    assert!(status.success(), "install {} failed", program.display());
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const RECIPIENT: &str = "11111111111111111111111111111111";
    const MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

    /// A fake `wallet-cli` that records its arguments and prints `stdout`.
    fn fake(dir: &tempfile::TempDir, stdout: &str, exit: i32) -> WalletCli {
        let program = dir.path().join("wallet-cli");
        let args = dir.path().join("args");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat <<'JSON'\n{stdout}\nJSON\nexit {exit}\n",
            args.display()
        );
        install_fake_program(&program, &script);
        WalletCli::at(program)
    }

    fn recorded_args(dir: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(dir.path().join("args"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn transfer() -> TransferProposal<'static> {
        TransferProposal {
            profile: "agent-1",
            account: "solana-1",
            recipient: RECIPIENT,
            amount: "5",
            ticker: "USDC",
            mint: MINT,
            description: "Top up Pay",
        }
    }

    #[test]
    fn finds_only_an_executable_wallet_cli_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert!(WalletCli::find_in(&path).is_none());

        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("wallet-cli"), "#!/bin/sh\n").unwrap();
        let plain_path = std::env::join_paths([plain.path()]).unwrap();
        assert!(WalletCli::find_in(&plain_path).is_none(), "not executable");

        fake(&dir, "{}", 0);
        let found = WalletCli::find_in(&path).expect("executable wallet-cli");
        assert_eq!(found.program(), dir.path().join("wallet-cli"));
    }

    #[test]
    fn lists_only_enrolled_production_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            r#"{"status":"success","profiles":[
                {"profileId":"a","profileStatus":"enrolled","environment":"production"},
                {"profileId":"b","profileStatus":"expired","environment":"production"},
                {"profileId":"c","profileStatus":"enrolled","environment":"staging"},
                {"profileId":"d","profileStatus":"pending","environment":"production"}]}"#,
            0,
        );
        assert_eq!(cli.enrolled_profiles().unwrap(), vec!["a".to_string()]);
        assert_eq!(
            recorded_args(&dir),
            ["agent-intent", "list", "--output", "json"]
        );
    }

    #[test]
    fn lists_only_solana_session_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            r#"{"status":"success","accounts":[
                {"label":"ethereum-1","descriptor":"account:2:address:ethereum:0xf39F:m/44h/60h/0h/0/0"},
                {"label":"solana-1","descriptor":"account:2:address:solana:4pKF:m/44h/501h/0h/0h"}]}"#,
            0,
        );
        assert_eq!(cli.solana_accounts().unwrap(), vec!["solana-1".to_string()]);
    }

    #[test]
    fn proposes_the_transfer_and_reads_the_review_link() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            &format!(
                r#"{{"status":"success","intentId":"int-1","deeplink":"https://app.agents.ledger.com/i/int-1",
                "sender":"4pKF","recipient":"{RECIPIENT}","displayAmount":"5","submitted":true}}"#
            ),
            0,
        );
        let proposed = cli.propose(&transfer()).unwrap();
        assert_eq!(proposed.intent_id.as_deref(), Some("int-1"));
        assert_eq!(
            proposed.deeplink.as_deref(),
            Some("https://app.agents.ledger.com/i/int-1")
        );
        assert!(proposed.submitted);
        let args = recorded_args(&dir);
        assert_eq!(
            args,
            [
                "agent-intent",
                "send",
                "--profile",
                "agent-1",
                "--account",
                "solana-1",
                "--to",
                RECIPIENT,
                "--amount",
                "5 USDC",
                "--token",
                MINT,
                "--description",
                "Top up Pay",
                "--output",
                "json",
            ]
        );
    }

    #[test]
    fn accepts_a_proposal_without_id_or_link() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            &format!(
                r#"{{"status":"success","intentId":null,"deeplink":null,"recipient":"{RECIPIENT}","submitted":true}}"#
            ),
            0,
        );
        let proposed = cli.propose(&transfer()).unwrap();
        assert_eq!(proposed.intent_id, None);
        assert_eq!(proposed.deeplink, None);
    }

    #[test]
    fn dry_run_adds_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            &format!(r#"{{"status":"success","recipient":"{RECIPIENT}","submitted":false,"dryRun":true}}"#),
            0,
        )
        .dry_run();
        let proposed = cli.propose(&transfer()).unwrap();
        assert!(!proposed.submitted);
        assert_eq!(
            recorded_args(&dir).last().map(String::as_str),
            Some("--dry-run")
        );
    }

    #[test]
    fn refuses_a_proposal_to_another_recipient() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            r#"{"status":"success","intentId":"int-1","recipient":"So11111111111111111111111111111111111111112","submitted":true}"#,
            0,
        );
        let err = cli.propose(&transfer()).unwrap_err();
        assert!(err.contains("instead of"), "{err}");
    }

    #[test]
    fn reports_wallet_cli_error_message() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            r#"{"ok":false,"error":{"command":"agent-intent send","message":"No account labeled \"x\" in session."}}"#,
            1,
        );
        let err = cli.propose(&transfer()).unwrap_err();
        assert_eq!(
            err,
            "wallet-cli agent-intent send failed: No account labeled \"x\" in session."
        );
    }

    #[test]
    fn reports_unparseable_output() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(&dir, "not json", 0);
        let err = cli.enrolled_profiles().unwrap_err();
        assert!(err.contains("unexpected output"), "{err}");
    }

    #[test]
    fn reports_a_missing_program() {
        let cli = WalletCli::at("/nonexistent/wallet-cli");
        let err = cli.enrolled_profiles().unwrap_err();
        assert!(err.starts_with("Failed to run"), "{err}");
    }

    /// Tracer bullet against the real `wallet-cli` on `PATH`, without
    /// submitting anything: `PAY_LEDGER_E2E_PROFILE` and
    /// `PAY_LEDGER_E2E_ACCOUNT` name an enrolled profile and a Solana session
    /// label. Run with `cargo test -p pay-core real_wallet_cli -- --ignored`.
    #[test]
    #[ignore = "needs a local wallet-cli with an enrolled Agent Intent profile"]
    fn real_wallet_cli_dry_run() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let cli = WalletCli::find_in(&path)
            .expect("wallet-cli on PATH")
            .dry_run();
        let profile = std::env::var("PAY_LEDGER_E2E_PROFILE").expect("PAY_LEDGER_E2E_PROFILE");
        let account = std::env::var("PAY_LEDGER_E2E_ACCOUNT").expect("PAY_LEDGER_E2E_ACCOUNT");
        assert!(cli.enrolled_profiles().unwrap().contains(&profile));
        assert!(cli.solana_accounts().unwrap().contains(&account));
        let proposed = cli
            .propose(&TransferProposal {
                profile: &profile,
                account: &account,
                ..transfer()
            })
            .unwrap();
        assert!(!proposed.submitted);
        assert_eq!(proposed.recipient, RECIPIENT);
    }
}
