//! The user's own `wallet-cli`, which proposes Ledger Agent Intent transfers
//! for `topup` with `method: "ledger_agent_intent"`. `agent-intent send` only proposes:
//! the user approves on their Ledger. Pay never installs `wallet-cli`.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{TopupEffect, TopupFlow, TopupLink, TopupMethod, TopupRequest, USDC_MINT};
use serde::Deserialize;

/// The Agent Intent review app, for a proposal whose link `send` did not return.
const REVIEW_APP_URL: &str = "https://app.agents.ledger.com/";

const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_CHARS: usize = 500;
/// The most `wallet-cli` may print on one stream. Its replies are a few
/// kilobytes of JSON; this leaves ample room for many profiles and accounts.
const OUTPUT_BYTES_MAX: usize = 1024 * 1024;
const POLL: Duration = Duration::from_millis(20);
/// How long to keep reading after the child exits, for output a process it
/// left behind still holds open.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

#[cfg(not(windows))]
const PROGRAM_NAMES: &[&str] = &["wallet-cli"];
#[cfg(windows)]
const PROGRAM_NAMES: &[&str] = &["wallet-cli.cmd", "wallet-cli.exe"];

/// What the user reads on the review screen.
const DESCRIPTION: &str = "Top up Pay";
/// Ends a refusal the user can act on, without pushing the setup on them.
const SETUP: &str = "Setup: https://developers.ledger.com/docs/ai-tools/agent-intent. \
     `mobile_wallet` and `onramp` work without it.";

const INSTRUCTIONS: &str = "Send the user target_url to approve the transfer on their Ledger; \
     when they reply, call get_balance before retrying the paid call. If they rejected it, do not \
     propose another unless they ask.";

/// Tops up from the user's Ledger through their `wallet-cli`, looked up on
/// each call: `pay mcp` runs nothing until the user picks this method.
pub struct LedgerAgentIntent;

impl TopupFlow for LedgerAgentIntent {
    fn method(&self) -> TopupMethod {
        TopupMethod::LedgerAgentIntent
    }

    fn effect(&self) -> TopupEffect {
        TopupEffect::Proposal
    }

    fn summary(&self) -> &'static str {
        "a USDC transfer proposed to their Ledger"
    }

    fn start(
        &self,
        request: &TopupRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TopupLink, String> {
        let wallet_cli = WalletCli::on_path().ok_or_else(|| {
            format!(
                "`ledger_agent_intent` needs Ledger's `wallet-cli` on the `PATH` of `pay mcp`, \
                 and none was found. {SETUP}"
            )
        })?;
        wallet_cli.start_topup(request, is_cancelled)
    }
}

#[derive(Clone, Debug)]
struct WalletCli {
    program: PathBuf,
    dry_run: bool,
    /// `PAY_LEDGER_PROFILE`: the profile to propose with when the call names none.
    default_profile: Option<String>,
    /// `PAY_LEDGER_ACCOUNT`: the Ledger account to send from when the call names none.
    default_account: Option<String>,
}

struct TransferProposal<'a> {
    profile: &'a str,
    /// Sender, as a `wallet-cli` session label such as `solana-1`.
    account: &'a str,
    recipient: &'a str,
    /// Decimal amount, such as `5` or `2.5`.
    amount: &'a str,
    ticker: &'a str,
    mint: &'a str,
    description: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProposedTransfer {
    /// Absent on a dry run, and `null` when the service did not return it.
    #[serde(default)]
    intent_id: Option<String>,
    #[serde(default)]
    deeplink: Option<String>,
    #[serde(default)]
    sender: Option<String>,
    recipient: String,
}

#[derive(Deserialize)]
struct ProfileList {
    profiles: Vec<Profile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    #[serde(rename = "profileId")]
    id: String,
    display_name: Option<String>,
    source: Option<String>,
    created_at: Option<String>,
    profile_status: Option<String>,
    environment: Option<String>,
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
    /// The user's `wallet-cli`, with their `PAY_LEDGER_*` defaults.
    fn on_path() -> Option<Self> {
        let wallet_cli = Self::find_in(&std::env::var_os("PATH")?)?;
        Some(wallet_cli.with_defaults(
            env_non_empty("PAY_LEDGER_PROFILE"),
            env_non_empty("PAY_LEDGER_ACCOUNT"),
        ))
    }

    /// The `wallet-cli` in a `PATH`-style list. Relative entries are skipped:
    /// they resolve against whatever directory the server runs in.
    fn find_in(path: &OsStr) -> Option<Self> {
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .flat_map(|dir| PROGRAM_NAMES.iter().map(move |name| dir.join(name)))
            .find(|candidate| is_executable(candidate))
            .map(Self::at)
    }

    fn at(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            dry_run: false,
            default_profile: None,
            default_account: None,
        }
    }

    fn with_defaults(mut self, profile: Option<String>, account: Option<String>) -> Self {
        self.default_profile = profile;
        self.default_account = account;
        self
    }

    /// Validate proposals without submitting them (`send --dry-run`).
    #[cfg(test)]
    fn with_dry_run(mut self) -> Self {
        self.dry_run = true;
        self
    }

    /// The enrolled production Agent Intent profiles, newest first.
    fn enrolled_profiles(&self) -> Result<Vec<Profile>, String> {
        let list: ProfileList = self.run_json(
            &args(&["agent-intent", "list", "--output=json"]),
            LIST_TIMEOUT,
            "",
        )?;
        let mut enrolled: Vec<Profile> = list
            .profiles
            .into_iter()
            .filter(|p| {
                p.profile_status.as_deref() == Some("enrolled")
                    && p.environment.as_deref() == Some("production")
            })
            .collect();
        // RFC 3339 UTC timestamps sort as text; undated profiles go last.
        enrolled.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(enrolled)
    }

    /// Labels of the Solana accounts in the `wallet-cli` session.
    fn solana_accounts(&self) -> Result<Vec<String>, String> {
        let session: Session = self.run_json(
            &args(&["session", "view", "--output=json"]),
            LIST_TIMEOUT,
            "",
        )?;
        Ok(session
            .accounts
            .into_iter()
            .filter(|a| a.descriptor.contains(":solana:"))
            .map(|a| a.label)
            .collect())
    }

    /// Propose `request`, once its profile and sender are known.
    fn start_topup(
        &self,
        request: &TopupRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TopupLink, String> {
        let requested = request.ledger_profile.clone();
        let profile = choose_profile(
            requested.or_else(|| self.default_profile.clone()),
            self.enrolled_profiles()?,
        )?;
        let requested = request.ledger_account.clone();
        let sender = match requested.or_else(|| self.default_account.clone()) {
            Some(sender) => sender,
            None => only_solana_account(self.solana_accounts()?, &profile)?,
        };
        // A proposal nobody receives the link for invites a duplicate.
        if is_cancelled() {
            return Err("The call was cancelled; nothing was proposed.".to_string());
        }
        let proposed = self.propose(&TransferProposal {
            profile: &profile,
            account: &sender,
            recipient: &request.address,
            amount: &request.amount_text(),
            ticker: "USDC",
            mint: USDC_MINT,
            description: DESCRIPTION,
        });
        // Cancelled mid-send: an intent may exist that nobody will see.
        if is_cancelled() {
            tracing::warn!(
                %profile,
                outcome = ?proposed.as_ref().map(|proposed| &proposed.intent_id),
                "Ledger top-up proposed for a cancelled call; reject it in the Agent Intent \
                 app or with `wallet-cli agent-intent cancel`"
            );
        }
        let proposed = proposed?;
        Ok(TopupLink {
            url: proposed
                .deeplink
                .unwrap_or_else(|| REVIEW_APP_URL.to_string()),
            instructions: INSTRUCTIONS,
            amount_usdc: Some(request.amount_usdc),
            provider: None,
            intent_id: proposed.intent_id,
            sender: proposed.sender,
        })
    }

    fn propose(&self, transfer: &TransferProposal<'_>) -> Result<ProposedTransfer, String> {
        // `--flag=value`: a value starting with `-` must not parse as a flag.
        let mut send = vec![
            "agent-intent".to_string(),
            "send".to_string(),
            format!("--profile={}", transfer.profile),
            format!("--account={}", transfer.account),
            format!("--to={}", transfer.recipient),
            format!("--amount={} {}", transfer.amount, transfer.ticker),
            format!("--token={}", transfer.mint),
            format!("--description={}", transfer.description),
            "--output=json".to_string(),
        ];
        if self.dry_run {
            send.push("--dry-run".to_string());
        }
        let proposed: ProposedTransfer = self.run_json(
            &send,
            SEND_TIMEOUT,
            " Its result is unknown: check the Agent Intent app before proposing again.",
        )?;
        // Funds go to the recipient wallet-cli echoes; refuse anything but ours.
        if proposed.recipient != transfer.recipient {
            return Err(format!(
                "wallet-cli proposed a transfer to {} instead of {}; reject it in the Agent Intent app.",
                proposed.recipient, transfer.recipient
            ));
        }
        Ok(proposed)
    }

    fn run_json<T: serde::de::DeserializeOwned>(
        &self,
        args: &[String],
        timeout: Duration,
        unknown_result_note: &str,
    ) -> Result<T, String> {
        let command = args[..2].join(" ");
        let output = self.run(args, timeout).map_err(|error| match error {
            RunError::TimedOut => format!(
                "`wallet-cli {command}` timed out after {}s.{unknown_result_note}",
                timeout.as_secs()
            ),
            RunError::TooMuchOutput => format!(
                "`wallet-cli {command}` printed more than {OUTPUT_BYTES_MAX} bytes.{unknown_result_note}"
            ),
            RunError::Io(error) => format!("Failed to run {}: {error}", self.program.display()),
        })?;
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
            return Err(format!("`wallet-cli {command}` failed: {message}"));
        }
        serde_json::from_slice(&output.stdout).map_err(|error| {
            format!(
                "`wallet-cli {command}` printed unexpected output: {error}.{unknown_result_note}"
            )
        })
    }

    fn run(&self, args: &[String], timeout: Duration) -> Result<RunOutput, RunError> {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // `wallet-cli` is a Node shim that runs a native binary: its own
        // process group lets a timeout stop both.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(RunError::Io)?;
        // Drain both pipes while waiting, so a chatty child cannot block.
        let stdout = Drain::start(child.stdout.take());
        let stderr = Drain::start(child.stderr.take());
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
                Ok(None) => {
                    kill(&mut child);
                    return Err(RunError::TimedOut);
                }
                Err(error) => {
                    kill(&mut child);
                    return Err(RunError::Io(error));
                }
            }
        };
        // A process the child left behind can hold the pipes open: take what
        // arrived once the grace period or the deadline runs out.
        // TODO: that process keeps both readers blocked until it exits.
        let stop = deadline.min(Instant::now() + OUTPUT_GRACE);
        while !(stdout.is_finished() && stderr.is_finished()) && Instant::now() < stop {
            std::thread::sleep(POLL);
        }
        let (stdout, stderr) = (stdout.take(), stderr.take());
        if stdout.len().max(stderr.len()) > OUTPUT_BYTES_MAX {
            return Err(RunError::TooMuchOutput);
        }
        Ok(RunOutput {
            success: status.success(),
            stdout,
            stderr,
        })
    }
}

/// The requested profile when it is enrolled, or the only enrolled one.
fn choose_profile(requested: Option<String>, mut enrolled: Vec<Profile>) -> Result<String, String> {
    if enrolled.is_empty() {
        return Err(format!(
            "No Agent Intent profile is enrolled in `wallet-cli`. {SETUP}"
        ));
    }
    let choices = describe_profiles(&enrolled);
    match requested {
        Some(profile) if enrolled.iter().any(|p| p.id == profile) => Ok(profile),
        None if enrolled.len() == 1 => Ok(enrolled.remove(0).id),
        Some(profile) => Err(format!(
            "`{profile}` is not an enrolled Agent Intent profile. Ask the user which one to use: \
             {choices}. Pass its id as `ledger_profile`, or set `PAY_LEDGER_PROFILE` for `pay mcp`."
        )),
        None => Err(format!(
            "Several Agent Intent profiles are enrolled. Ask the user which one to use: \
             {choices}. Pass its id as `ledger_profile`, or set `PAY_LEDGER_PROFILE` for `pay mcp`."
        )),
    }
}

/// `id (name, source, date)` for each profile, as `wallet-cli` lists them.
fn describe_profiles(profiles: &[Profile]) -> String {
    let described: Vec<String> = profiles
        .iter()
        .map(|profile| {
            let date = profile
                .created_at
                .as_deref()
                .map(|at| at.get(..10).unwrap_or(at));
            let details: Vec<&str> = [
                profile.display_name.as_deref(),
                profile.source.as_deref(),
                date,
            ]
            .into_iter()
            .flatten()
            .filter(|detail| !detail.is_empty())
            .collect();
            if details.is_empty() {
                profile.id.clone()
            } else {
                format!("{} ({})", profile.id, details.join(", "))
            }
        })
        .collect();
    described.join("; ")
}

/// The only Solana account in the `wallet-cli` session.
fn only_solana_account(mut accounts: Vec<String>, profile: &str) -> Result<String, String> {
    match accounts.len() {
        1 => Ok(accounts.remove(0)),
        0 => Err(format!(
            "No Solana account is in the `wallet-cli` session. Run `wallet-cli agent-intent sync \
             --profile {profile}`, then call `topup` again."
        )),
        _ => Err(format!(
            "Ask the user which Ledger account sends the USDC: {}. Pass it as `ledger_account` \
             with `ledger_profile` `{profile}`, or set `PAY_LEDGER_ACCOUNT` for `pay mcp`.",
            accounts.join(", ")
        )),
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

enum RunError {
    TimedOut,
    TooMuchOutput,
    Io(std::io::Error),
}

struct RunOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// Stop the child and what it started: `wallet-cli` is a shim that runs a
/// native binary, which could otherwise still submit after a timeout.
fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `pid` leads the process group `run` created for this child,
        // and is not reaped yet, so the group id cannot belong to anyone else.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    #[cfg(windows)]
    kill_tree(child.id());
    // Both fail only when the child is already gone, which is the goal.
    let _ = child.kill();
    let _ = child.wait();
}

/// Stop `pid` and its descendants. The child is not reaped yet, so its id
/// cannot belong to another process. By full path, never through `PATH`.
#[cfg(windows)]
fn kill_tree(pid: u32) {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let taskkill = PathBuf::from(root).join("System32").join("taskkill.exe");
    let stopped = Command::new(taskkill)
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !stopped.as_ref().is_ok_and(|status| status.success()) {
        tracing::warn!(pid, ?stopped, "could not stop every wallet-cli process");
    }
}

/// A child's pipe, read on its own thread so a chatty child cannot block.
struct Drain {
    bytes: Arc<Mutex<Vec<u8>>>,
    reader: std::thread::JoinHandle<()>,
}

impl Drain {
    fn start(pipe: Option<impl Read + Send + 'static>) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let sink = bytes.clone();
        let reader = std::thread::spawn(move || {
            let Some(pipe) = pipe else { return };
            // One byte past the limit tells a full reply from a cut one.
            // Reading stops there and closes the pipe, which ends the child.
            let mut pipe = pipe.take(OUTPUT_BYTES_MAX as u64 + 1);
            let mut chunk = [0; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut bytes) = sink.lock() {
                            bytes.extend_from_slice(&chunk[..n]);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self { bytes, reader }
    }

    fn is_finished(&self) -> bool {
        self.reader.is_finished()
    }

    /// What was read so far.
    fn take(&self) -> Vec<u8> {
        self.bytes
            .lock()
            .map(|mut bytes| std::mem::take(&mut *bytes))
            .unwrap_or_default()
    }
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
/// it from the multi-threaded test process would let a concurrent fork inherit
/// the write descriptor, and executing a file open for writing fails with
/// "Text file busy".
#[cfg(all(test, unix))]
fn install_fake_program(program: &Path, script: &str) {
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
        assert_eq!(found.program, dir.path().join("wallet-cli"));
    }

    #[test]
    fn skips_relative_path_entries() {
        let dir = tempfile::tempdir().unwrap();
        fake(&dir, "{}", 0);
        let cwd = std::env::current_dir().unwrap();
        let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        let relative = up.join(dir.path().strip_prefix("/").unwrap());
        // Control: the relative entry does reach the executable.
        assert!(relative.is_relative() && is_executable(&relative.join("wallet-cli")));

        let path = std::env::join_paths([relative]).unwrap();
        assert!(WalletCli::find_in(&path).is_none());
    }

    #[test]
    fn lists_enrolled_production_profiles_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            r#"{"status":"success","profiles":[
                {"profileId":"a","createdAt":"2026-10-01T00:00:00Z","profileStatus":"enrolled","environment":"production"},
                {"profileId":"b","displayName":null,"profileStatus":"expired","environment":null},
                {"profileId":"c","profileStatus":"enrolled","environment":"staging"},
                {"profileId":"d","profileStatus":"pending","environment":"production"},
                {"profileId":"e","displayName":"VPS agent","source":"openclaw","createdAt":"2026-11-01T00:00:00Z","profileStatus":"enrolled","environment":"production"}]}"#,
            0,
        );
        let profiles = cli.enrolled_profiles().unwrap();
        let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["e", "a"]);
        assert_eq!(profiles[0].display_name.as_deref(), Some("VPS agent"));
        assert_eq!(profiles[0].source.as_deref(), Some("openclaw"));
        assert_eq!(
            recorded_args(&dir),
            ["agent-intent", "list", "--output=json"]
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
        assert_eq!(
            recorded_args(&dir),
            [
                "agent-intent",
                "send",
                "--profile=agent-1",
                "--account=solana-1",
                &format!("--to={RECIPIENT}"),
                "--amount=5 USDC",
                &format!("--token={MINT}"),
                "--description=Top up Pay",
                "--output=json",
            ]
        );
    }

    #[test]
    fn keeps_a_flag_like_value_as_a_value() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            &dir,
            &format!(r#"{{"status":"success","recipient":"{RECIPIENT}"}}"#),
            0,
        );
        let injected = TransferProposal {
            account: "--from=So11111111111111111111111111111111111111112",
            ..transfer()
        };
        cli.propose(&injected).unwrap();
        let args = recorded_args(&dir);
        assert!(
            args.contains(
                &"--account=--from=So11111111111111111111111111111111111111112".to_string()
            )
        );
        assert!(
            !args.iter().any(|arg| arg.starts_with("--from")),
            "{args:?}"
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
            &format!(r#"{{"status":"success","recipient":"{RECIPIENT}","dryRun":true}}"#),
            0,
        )
        .with_dry_run();
        cli.propose(&transfer()).unwrap();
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
            r#"{"status":"success","intentId":"int-1","recipient":"So11111111111111111111111111111111111111112"}"#,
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
            "`wallet-cli agent-intent send` failed: No account labeled \"x\" in session."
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
    fn refuses_output_past_the_limit() {
        let printing = |bytes: usize| {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join("wallet-cli");
            let script = format!("#!/bin/sh\nprintf '{{}}'\nyes '' | head -c {}\n", bytes - 2);
            install_fake_program(&program, &script);
            WalletCli::at(program).run_json::<serde_json::Value>(
                &args(&["agent-intent", "send"]),
                Duration::from_secs(20),
                " Check the app.",
            )
        };
        let err = printing(OUTPUT_BYTES_MAX + 1).unwrap_err();
        assert!(err.contains("printed more than"), "{err}");
        assert!(err.ends_with(" Check the app."), "{err}");

        // Control: a reply of exactly the limit is read whole.
        assert_eq!(printing(OUTPUT_BYTES_MAX).unwrap(), serde_json::json!({}));
    }

    #[test]
    fn reports_a_missing_program() {
        let cli = WalletCli::at("/nonexistent/wallet-cli");
        let err = cli.enrolled_profiles().unwrap_err();
        assert!(err.starts_with("Failed to run"), "{err}");
    }

    /// Alive and not a zombie: in a container, an orphan's new parent may
    /// never reap it.
    fn is_running(pid: i32) -> bool {
        // SAFETY: signal 0 only checks whether `pid` exists.
        let exists = unsafe { libc::kill(pid, 0) } == 0;
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit(") ")
                .next()
                .is_some_and(|rest| rest.starts_with('Z'))
        });
        exists && !zombie
    }

    /// A program that prints `{"ok":1}` and exits, leaving a `sleep` that
    /// holds stdout open unless `redirect` sends it elsewhere.
    fn exits_leaving_a_process(dir: &tempfile::TempDir, redirect: &str) -> (WalletCli, PathBuf) {
        let program = dir.path().join("wallet-cli");
        let leftover = dir.path().join("leftover");
        install_fake_program(
            &program,
            &format!(
                "#!/bin/sh\nsleep 5 {redirect} &\necho $! > '{}'\necho '{{\"ok\":1}}'\n",
                leftover.display()
            ),
        );
        (WalletCli::at(program), leftover)
    }

    fn stop_leftover(pid_file: &Path) {
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: `pid` is the test's own leftover `sleep`.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    #[test]
    fn reads_output_a_leftover_process_holds_open_within_the_deadline() {
        let list = args(&["agent-intent", "list"]);
        for (timeout, at_most) in [
            (Duration::from_millis(300), Duration::from_millis(900)),
            (
                Duration::from_secs(10),
                OUTPUT_GRACE + Duration::from_millis(600),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (cli, leftover) = exits_leaving_a_process(&dir, "");
            let started = Instant::now();
            let output = cli
                .run_json::<serde_json::Value>(&list, timeout, "")
                .unwrap();
            let elapsed = started.elapsed();
            stop_leftover(&leftover);
            assert_eq!(output["ok"], 1);
            assert!(elapsed < at_most, "{timeout:?}: took {elapsed:?}");
        }

        // Control: a leftover that holds no pipe does not wait out the grace period.
        let dir = tempfile::tempdir().unwrap();
        let (cli, leftover) = exits_leaving_a_process(&dir, ">/dev/null 2>&1");
        let started = Instant::now();
        let output = cli
            .run_json::<serde_json::Value>(&list, Duration::from_secs(10), "")
            .unwrap();
        let elapsed = started.elapsed();
        stop_leftover(&leftover);
        assert_eq!(output["ok"], 1);
        assert!(elapsed < OUTPUT_GRACE / 2, "took {elapsed:?}");
    }

    #[test]
    fn timeout_stops_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("wallet-cli");
        let grandchild = dir.path().join("grandchild");
        // Like the Node shim, the program runs another process and waits.
        install_fake_program(
            &program,
            &format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                grandchild.display()
            ),
        );
        let cli = WalletCli::at(program);

        let err = cli
            .run_json::<serde_json::Value>(
                &args(&["agent-intent", "send"]),
                Duration::from_secs(1),
                " Check the app.",
            )
            .unwrap_err();
        assert_eq!(
            err,
            "`wallet-cli agent-intent send` timed out after 1s. Check the app."
        );

        let pid: i32 = std::fs::read_to_string(&grandchild)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while is_running(pid) {
            assert!(
                Instant::now() < deadline,
                "grandchild {pid} outlived the timeout"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    mod topups {
        use super::*;

        const PAY_ADDRESS: &str = "So11111111111111111111111111111111111111112";
        const ONE_PROFILE: &str = r#"{"status":"success","profiles":[
            {"profileId":"p1","profileStatus":"enrolled","environment":"production"},
            {"profileId":"old","profileStatus":"expired","environment":"production"}]}"#;
        const TWO_PROFILES: &str = r#"{"status":"success","profiles":[
            {"profileId":"p1","displayName":"Laptop agent","source":"claude-code",
             "createdAt":"2026-10-26T09:00:00Z","profileStatus":"enrolled","environment":"production"},
            {"profileId":"p2","displayName":"VPS agent","source":"openclaw",
             "createdAt":"2026-11-26T09:00:00Z","profileStatus":"enrolled","environment":"production"}]}"#;
        const ONE_SOLANA_ACCOUNT: &str = r#"{"status":"success","accounts":[
            {"label":"ethereum-1","descriptor":"account:2:address:ethereum:0xabc:m/44h/60h/0h/0/0"},
            {"label":"solana-1","descriptor":"account:2:address:solana:Sender1:m/44h/501h/0h/0h"}]}"#;
        const SESSION: &str = r#"{"status":"success","accounts":[
            {"label":"ethereum-1","descriptor":"account:2:address:ethereum:0xabc:m/44h/60h/0h/0/0"},
            {"label":"solana-1","descriptor":"account:2:address:solana:Sender1:m/44h/501h/0h/0h"},
            {"label":"solana-2","descriptor":"account:2:address:solana:Sender2:m/44h/501h/1h/0h"}]}"#;

        /// A fake `wallet-cli` answering `list`, `session view` and `send`,
        /// recording every call's arguments.
        struct FakeWalletCli {
            dir: tempfile::TempDir,
        }

        impl FakeWalletCli {
            fn new(profiles: &str, send: &str, send_exit: i32) -> Self {
                Self::with_session(profiles, SESSION, send, send_exit)
            }

            fn with_session(profiles: &str, session: &str, send: &str, send_exit: i32) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let calls = dir.path().join("calls");
                let script = format!(
                    "#!/bin/sh\necho \"$*\" >> '{calls}'\ncase \"$1 $2\" in\n\
                     'agent-intent list') cat <<'JSON'\n{profiles}\nJSON\n;;\n\
                     'session view') cat <<'JSON'\n{session}\nJSON\n;;\n\
                     'agent-intent send') cat <<'JSON'\n{send}\nJSON\nexit {send_exit};;\n\
                     esac\n",
                    calls = calls.display()
                );
                install_fake_program(&dir.path().join("wallet-cli"), &script);
                Self { dir }
            }

            fn proposing(send: &str) -> Self {
                Self::new(ONE_PROFILE, send, 0)
            }

            fn cli(&self) -> WalletCli {
                WalletCli::at(self.dir.path().join("wallet-cli"))
            }

            fn calls(&self) -> Vec<String> {
                std::fs::read_to_string(self.dir.path().join("calls"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect()
            }

            fn sends(&self) -> Vec<String> {
                self.calls()
                    .into_iter()
                    .filter(|call| call.starts_with("agent-intent send"))
                    .collect()
            }
        }

        fn proposed(intent_id: &str, deeplink: &str) -> String {
            format!(
                r#"{{"status":"success","intentId":{intent_id},"deeplink":{deeplink},
                "sender":"Sender1","recipient":"{PAY_ADDRESS}","displayAmount":"5","submitted":true}}"#
            )
        }

        fn request() -> TopupRequest {
            TopupRequest {
                address: PAY_ADDRESS.to_string(),
                amount_usdc: 5.0,
                onramp: None,
                ledger_profile: None,
                ledger_account: Some("solana-1".to_string()),
            }
        }

        #[test]
        fn proposes_a_transfer_to_the_pay_account() {
            let fake = FakeWalletCli::proposing(&proposed(
                r#""int-1""#,
                r#""https://app.agents.ledger.com/i/int-1""#,
            ));
            let proposal = fake.cli().start_topup(&request(), &|| false).unwrap();

            assert_eq!(proposal.url, "https://app.agents.ledger.com/i/int-1");
            assert_eq!(proposal.intent_id.as_deref(), Some("int-1"));
            assert_eq!(proposal.sender.as_deref(), Some("Sender1"));
            assert_eq!(proposal.amount_usdc, Some(5.0));
            assert!(proposal.instructions.contains("get_balance"));
            assert!(
                proposal
                    .instructions
                    .contains("If they rejected it, do not")
            );
            assert_eq!(
                fake.sends(),
                [format!(
                    "agent-intent send --profile=p1 --account=solana-1 --to={PAY_ADDRESS} \
                     --amount=5 USDC --token={MINT} --description={DESCRIPTION} \
                     --output=json"
                )]
            );
        }

        #[test]
        fn falls_back_to_the_review_app_without_id_or_link() {
            let fake = FakeWalletCli::proposing(&proposed("null", "null"));
            let proposal = fake.cli().start_topup(&request(), &|| false).unwrap();

            assert_eq!(proposal.url, REVIEW_APP_URL);
            assert_eq!(proposal.intent_id, None);
        }

        #[test]
        fn without_an_enrolled_profile_points_to_the_other_methods() {
            let fake = FakeWalletCli::new(r#"{"status":"success","profiles":[]}"#, "{}", 0);
            let err = fake.cli().start_topup(&request(), &|| false).unwrap_err();
            assert!(err.contains("No Agent Intent profile"), "{err}");
            assert!(err.contains("`mobile_wallet` and `onramp` work"), "{err}");
            assert!(fake.sends().is_empty());
        }

        #[test]
        fn asks_for_a_profile_when_several_are_enrolled() {
            let fake = FakeWalletCli::new(TWO_PROFILES, "{}", 0);
            let err = fake.cli().start_topup(&request(), &|| false).unwrap_err();
            assert!(
                err.contains(
                    "p2 (VPS agent, openclaw, 2026-11-26); p1 (Laptop agent, claude-code, \
                     2026-10-26)"
                ) && err.contains("`ledger_profile`")
                    && err.contains("PAY_LEDGER_PROFILE"),
                "{err}"
            );
            assert!(fake.sends().is_empty());

            // Control: naming an enrolled one proposes with it.
            let fake = FakeWalletCli::new(TWO_PROFILES, &proposed("null", "null"), 0);
            let chosen = TopupRequest {
                ledger_profile: Some("p2".to_string()),
                ..request()
            };
            fake.cli().start_topup(&chosen, &|| false).unwrap();
            assert!(fake.sends()[0].contains("--profile=p2"));
        }

        #[test]
        fn refuses_a_profile_that_is_not_enrolled() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let expired = TopupRequest {
                ledger_profile: Some("old".to_string()),
                ..request()
            };
            let err = fake.cli().start_topup(&expired, &|| false).unwrap_err();
            assert!(err.contains("`old` is not an enrolled"), "{err}");
            assert!(fake.sends().is_empty());
        }

        #[test]
        fn asks_for_the_sender_account() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let no_sender = TopupRequest {
                ledger_account: None,
                ..request()
            };
            let err = fake.cli().start_topup(&no_sender, &|| false).unwrap_err();
            assert!(
                err.contains(": solana-1, solana-2.") && err.contains("`ledger_account`"),
                "{err}"
            );
            assert!(!err.contains("ethereum-1"), "{err}");
            assert!(fake.sends().is_empty());
        }

        #[test]
        fn proposes_nothing_once_the_call_is_cancelled() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let err = fake.cli().start_topup(&request(), &|| true).unwrap_err();
            assert!(err.contains("nothing was proposed"), "{err}");
            // The check runs after listing profiles, right before `send`.
            assert!(
                fake.calls()
                    .iter()
                    .any(|call| call.starts_with("agent-intent list")),
                "{:?}",
                fake.calls()
            );
            assert!(fake.sends().is_empty(), "{:?}", fake.calls());
        }

        #[test]
        fn sends_from_the_only_solana_account() {
            let fake = FakeWalletCli::with_session(
                ONE_PROFILE,
                ONE_SOLANA_ACCOUNT,
                &proposed(r#""int-1""#, r#""https://x""#),
                0,
            );
            let unnamed = TopupRequest {
                ledger_account: None,
                ..request()
            };
            fake.cli().start_topup(&unnamed, &|| false).unwrap();
            assert!(
                fake.sends()[0].contains("--account=solana-1"),
                "{:?}",
                fake.sends()
            );
        }

        #[test]
        fn uses_the_pay_ledger_defaults_unless_the_call_names_others() {
            let fake =
                FakeWalletCli::new(TWO_PROFILES, &proposed(r#""int-1""#, r#""https://x""#), 0);
            let cli = fake
                .cli()
                .with_defaults(Some("p2".to_string()), Some("solana-2".to_string()));
            let unnamed = TopupRequest {
                ledger_account: None,
                ..request()
            };
            cli.start_topup(&unnamed, &|| false).unwrap();
            assert!(
                fake.sends()[0].contains("--profile=p2 --account=solana-2"),
                "{:?}",
                fake.sends()
            );

            // Control: the call's own choice wins over the defaults.
            let named = TopupRequest {
                ledger_profile: Some("p1".to_string()),
                ledger_account: Some("solana-1".to_string()),
                ..request()
            };
            cli.start_topup(&named, &|| false).unwrap();
            assert!(
                fake.sends()[1].contains("--profile=p1 --account=solana-1"),
                "{:?}",
                fake.sends()
            );
        }

        #[test]
        fn reports_a_wallet_cli_failure() {
            let fake = FakeWalletCli::new(
                ONE_PROFILE,
                r#"{"ok":false,"error":{"message":"No account labeled \"solana-1\" in session."}}"#,
                1,
            );
            let err = fake.cli().start_topup(&request(), &|| false).unwrap_err();
            assert!(err.contains("No account labeled"), "{err}");
        }

        /// Through the real `wallet-cli` with `send --dry-run`, so nothing is
        /// submitted. Set `PAY_LEDGER_E2E_PROFILE` and `PAY_LEDGER_E2E_ACCOUNT`.
        #[test]
        #[ignore = "requires a local wallet-cli with an enrolled Agent Intent profile"]
        fn real_wallet_cli_dry_run() {
            let cli = WalletCli::on_path()
                .expect("wallet-cli on PATH")
                .with_dry_run();
            let real = TopupRequest {
                amount_usdc: 1.0,
                ledger_profile: std::env::var("PAY_LEDGER_E2E_PROFILE").ok(),
                ledger_account: std::env::var("PAY_LEDGER_E2E_ACCOUNT").ok(),
                ..request()
            };
            let proposal = cli.start_topup(&real, &|| false).unwrap();
            assert_eq!(proposal.intent_id, None, "a dry run submits nothing");
        }
    }
}
