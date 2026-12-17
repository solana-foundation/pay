//! The user's own `wallet-cli`, which proposes Ledger Agent Intent transfers
//! for `topup` with `method: "ledger"`. `agent-intent send` only proposes:
//! the user approves on their Ledger. Pay never installs `wallet-cli`: without
//! it, the agent gets the install steps to run with the user's OK.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// The Agent Intent review app, for a proposal whose link `send` did not return.
pub(crate) const REVIEW_APP_URL: &str = "https://app.agents.ledger.com/";

const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_CHARS: usize = 500;
const POLL: Duration = Duration::from_millis(20);
/// How long to keep reading after the child exits, for output a process it
/// left behind still holds open.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

#[cfg(not(windows))]
const PROGRAM_NAMES: &[&str] = &["wallet-cli"];
#[cfg(windows)]
const PROGRAM_NAMES: &[&str] = &["wallet-cli.cmd", "wallet-cli.exe"];

/// What `pay mcp` found at start-up.
#[derive(Clone, Debug)]
pub(crate) enum LedgerTopup {
    /// `wallet-cli` with an enrolled Agent Intent profile.
    Ready(WalletCli),
    /// `wallet-cli` with no enrolled profile yet: one enrollment away.
    NeedsEnrollment(WalletCli),
    /// No `wallet-cli` on `PATH`: an install and an enrollment away.
    Missing,
}

/// Ledger top-ups on this machine, or `None` when its `wallet-cli` fails.
// TODO: runs wallet-cli synchronously (~1s, up to the 15s list timeout);
// move it off `pay mcp` startup if it delays MCP handshakes.
pub(crate) fn detect() -> Option<LedgerTopup> {
    detect_in(&std::env::var_os("PATH").unwrap_or_default())
}

fn detect_in(path: &OsStr) -> Option<LedgerTopup> {
    let Some(wallet_cli) = WalletCli::find_in(path) else {
        tracing::info!("no wallet-cli on PATH; suggesting its install");
        return Some(LedgerTopup::Missing);
    };
    wallet_cli
        .with_defaults(
            crate::context::env_non_empty("PAY_LEDGER_PROFILE"),
            crate::context::env_non_empty("PAY_LEDGER_ACCOUNT"),
        )
        .setup()
}

/// The Ledger top-up state of one `pay mcp` process: found at start-up, and
/// checked again while `wallet-cli` is missing or has no enrolled profile.
#[derive(Debug, Default)]
pub(crate) struct LedgerState {
    state: std::sync::RwLock<Option<LedgerTopup>>,
    /// When profiles were last listed again, so that runs at most once a minute.
    rechecked: std::sync::Mutex<Option<Instant>>,
}

const ENROLLMENT_RECHECK: Duration = Duration::from_secs(60);

impl LedgerState {
    pub(crate) fn new(found: Option<LedgerTopup>) -> Self {
        Self {
            state: std::sync::RwLock::new(found),
            rechecked: std::sync::Mutex::new(None),
        }
    }

    /// The state as last seen, without running `wallet-cli`.
    pub(crate) fn snapshot(&self) -> Option<LedgerTopup> {
        self.state.read().map(|state| state.clone()).unwrap_or(None)
    }

    /// The state now: while not set up, look again (at most once a minute),
    /// so a `wallet-cli` installed or a profile enrolled since start-up counts.
    pub(crate) async fn current(&self) -> Option<LedgerTopup> {
        self.look_again(true).await
    }

    /// The same without the once-a-minute limit, for an explicit Ledger
    /// top-up: setup the user just finished must count.
    pub(crate) async fn recheck(&self) -> Option<LedgerTopup> {
        self.look_again(false).await
    }

    async fn look_again(&self, throttled: bool) -> Option<LedgerTopup> {
        let state = self.snapshot();
        let enrolling = match &state {
            Some(LedgerTopup::NeedsEnrollment(wallet_cli)) => Some(wallet_cli.clone()),
            Some(LedgerTopup::Missing) => None,
            _ => return state,
        };
        if let Ok(mut rechecked) = self.rechecked.lock() {
            if throttled && rechecked.is_some_and(|at| at.elapsed() < ENROLLMENT_RECHECK) {
                return state;
            }
            *rechecked = Some(Instant::now());
        }
        let refreshed = tokio::task::spawn_blocking(move || match enrolling {
            Some(wallet_cli) => wallet_cli.setup(),
            None => detect(),
        })
        .await
        .ok()
        .flatten();
        match refreshed {
            Some(now) => {
                if let Ok(mut slot) = self.state.write() {
                    *slot = Some(now.clone());
                }
                Some(now)
            }
            // `wallet-cli` failed this time: keep what was found.
            None => state,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WalletCli {
    program: PathBuf,
    dry_run: bool,
    /// `PAY_LEDGER_PROFILE`: the profile to propose with when the call names none.
    default_profile: Option<String>,
    /// `PAY_LEDGER_ACCOUNT`: the Ledger account to send from when the call names none.
    default_account: Option<String>,
}

pub(crate) struct TransferProposal<'a> {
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProposedTransfer {
    /// Absent on a dry run, and `null` when the service did not return it.
    #[serde(default)]
    pub intent_id: Option<String>,
    #[serde(default)]
    pub deeplink: Option<String>,
    #[serde(default)]
    pub sender: Option<String>,
    pub recipient: String,
}

#[derive(Deserialize)]
struct ProfileList {
    profiles: Vec<Profile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    #[serde(rename = "profileId")]
    pub id: String,
    pub display_name: Option<String>,
    pub source: Option<String>,
    pub created_at: Option<String>,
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
    /// Whether this `wallet-cli` can propose top-ups now, or after enrolling.
    pub(crate) fn setup(self) -> Option<LedgerTopup> {
        match self.enrolled_profiles() {
            Ok(profiles) if !profiles.is_empty() => {
                tracing::info!(program = %self.program.display(), "Ledger top-ups enabled");
                Some(LedgerTopup::Ready(self))
            }
            Ok(_) => {
                tracing::info!(
                    "wallet-cli has no enrolled Agent Intent profile; suggesting enrollment"
                );
                Some(LedgerTopup::NeedsEnrollment(self))
            }
            Err(error) => {
                tracing::info!(%error, "wallet-cli unusable; Ledger top-ups off");
                None
            }
        }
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

    pub(crate) fn at(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            dry_run: false,
            default_profile: None,
            default_account: None,
        }
    }

    pub(crate) fn with_defaults(
        mut self,
        profile: Option<String>,
        account: Option<String>,
    ) -> Self {
        self.default_profile = profile;
        self.default_account = account;
        self
    }

    pub(crate) fn default_profile(&self) -> Option<&str> {
        self.default_profile.as_deref()
    }

    pub(crate) fn default_account(&self) -> Option<&str> {
        self.default_account.as_deref()
    }

    /// Validate proposals without submitting them (`send --dry-run`).
    #[cfg(test)]
    pub(crate) fn with_dry_run(mut self) -> Self {
        self.dry_run = true;
        self
    }

    /// The enrolled production Agent Intent profiles, newest first.
    pub(crate) fn enrolled_profiles(&self) -> Result<Vec<Profile>, String> {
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
    pub(crate) fn solana_accounts(&self) -> Result<Vec<String>, String> {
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

    pub(crate) fn propose(
        &self,
        transfer: &TransferProposal<'_>,
    ) -> Result<ProposedTransfer, String> {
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
        timeout_note: &str,
    ) -> Result<T, String> {
        let command = args[..2].join(" ");
        let output = self.run(args, timeout).map_err(|error| match error {
            RunError::TimedOut => format!(
                "`wallet-cli {command}` timed out after {}s.{timeout_note}",
                timeout.as_secs()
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
        serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("`wallet-cli {command}` printed unexpected output: {error}"))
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
        Ok(RunOutput {
            success: status.success(),
            stdout: stdout.take(),
            stderr: stderr.take(),
        })
    }
}

enum RunError {
    TimedOut,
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

fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `pid` leads the process group `run` created for this child,
        // and is not reaped yet, so the group id cannot belong to anyone else.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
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
            let Some(mut pipe) = pipe else { return };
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
pub(crate) fn install_fake_program(program: &Path, script: &str) {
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
    fn setup_tells_ready_from_one_enrollment_away() {
        let dir = tempfile::tempdir().unwrap();
        let enrolled = r#"{"status":"success","profiles":[
            {"profileId":"a","profileStatus":"enrolled","environment":"production"}]}"#;
        assert!(matches!(
            fake(&dir, enrolled, 0).setup(),
            Some(LedgerTopup::Ready(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        let expired = r#"{"status":"success","profiles":[
            {"profileId":"a","profileStatus":"expired","environment":"production"}]}"#;
        assert!(matches!(
            fake(&dir, expired, 0).setup(),
            Some(LedgerTopup::NeedsEnrollment(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        assert!(fake(&dir, "not json", 0).setup().is_none());
    }

    #[test]
    fn detect_suggests_installing_only_without_wallet_cli() {
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            detect_in(empty.path().as_os_str()),
            Some(LedgerTopup::Missing)
        ));

        let dir = tempfile::tempdir().unwrap();
        let enrolled = r#"{"status":"success","profiles":[
            {"profileId":"a","profileStatus":"enrolled","environment":"production"}]}"#;
        fake(&dir, enrolled, 0);
        assert!(matches!(
            detect_in(dir.path().as_os_str()),
            Some(LedgerTopup::Ready(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        fake(&dir, "not json", 0);
        assert!(
            detect_in(dir.path().as_os_str()).is_none(),
            "broken, not missing"
        );
    }

    #[tokio::test]
    async fn ledger_state_counts_a_profile_enrolled_since_start_up() {
        let enrolled = r#"{"status":"success","profiles":[
            {"profileId":"a","profileStatus":"enrolled","environment":"production"}]}"#;
        let dir = tempfile::tempdir().unwrap();
        let state = LedgerState::new(Some(LedgerTopup::NeedsEnrollment(fake(&dir, enrolled, 0))));
        assert!(matches!(state.current().await, Some(LedgerTopup::Ready(_))));
        assert!(matches!(state.snapshot(), Some(LedgerTopup::Ready(_))));

        // Control: still none enrolled, so still one enrollment away, and the
        // next minute does not list profiles again.
        let none = r#"{"status":"success","profiles":[]}"#;
        let dir = tempfile::tempdir().unwrap();
        let state = LedgerState::new(Some(LedgerTopup::NeedsEnrollment(fake(&dir, none, 0))));
        assert!(matches!(
            state.current().await,
            Some(LedgerTopup::NeedsEnrollment(_))
        ));
        std::fs::remove_file(dir.path().join("args")).unwrap();
        assert!(matches!(
            state.current().await,
            Some(LedgerTopup::NeedsEnrollment(_))
        ));
        assert!(
            !dir.path().join("args").exists(),
            "listed again within a minute"
        );
        // An explicit Ledger top-up looks again within that minute.
        state.recheck().await;
        assert!(dir.path().join("args").exists(), "recheck skipped");

        // Ready needs no check: `wallet-cli` does not run.
        let dir = tempfile::tempdir().unwrap();
        let state = LedgerState::new(Some(LedgerTopup::Ready(fake(&dir, enrolled, 0))));
        assert!(matches!(state.current().await, Some(LedgerTopup::Ready(_))));
        assert!(!dir.path().join("args").exists());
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
}
