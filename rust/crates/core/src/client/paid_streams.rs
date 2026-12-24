//! What pay remembers of the metered streams it paid for, so the wallet can
//! have the paid part again, free, while the seller still replays it.
//!
//! One small file per stream in `~/.config/pay/streams`, rewritten at every
//! receipt: a player may be killed at any moment. Nothing in it is secret (a
//! replay takes a signature from the paying wallet), but it is a listening
//! history, so only the owner can read it.

use std::io::Write as _;
use std::path::PathBuf;

use pay_kit::x402::batch_settlement::BatchChannelConfig;
use pay_kit::x402::protocol::stream::ReplayGrant;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::Result;

const STREAMS_DIR: &str = "~/.config/pay/streams";

/// Most files looked at when searching. Expired ones are deleted on the way,
/// so more than this means someone else writes there.
const STREAMS_MAX: usize = 1_000;

/// The payment channel a stream was paid from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidChannel {
    pub id: String,
    pub config: BatchChannelConfig,
    /// Charged so far, in base units.
    pub charged: u64,
    /// Escrowed, in base units.
    pub deposit: u64,
}

/// A stream paid for, in part or in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidStream {
    pub url: String,
    /// The paying wallet's address.
    pub payer: String,
    pub network: String,
    pub replay: ReplayGrant,
    pub channel: PaidChannel,
}

/// The paid streams on disk.
#[derive(Debug, Clone)]
pub struct PaidStreams {
    directory: PathBuf,
}

impl PaidStreams {
    /// The current user's.
    pub fn default_path() -> Self {
        Self::at(PathBuf::from(shellexpand::tilde(STREAMS_DIR).into_owned()))
    }

    pub fn at(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// The paid stream of `url` with the most to replay, if the seller still
    /// does. A file that cannot be read costs a free replay, not the play.
    pub fn find(&self, url: &str) -> Option<PaidStream> {
        self.find_at(url, unix_now())
    }

    fn find_at(&self, url: &str, now: u64) -> Option<PaidStream> {
        // No directory: nothing was ever paid for.
        let entries = std::fs::read_dir(&self.directory).ok()?;
        entries
            .take(STREAMS_MAX)
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|path| {
                let json = std::fs::read(&path).ok()?;
                let paid: PaidStream = serde_json::from_slice(&json)
                    .inspect_err(
                        |error| warn!(path = %path.display(), %error, "unreadable paid stream"),
                    )
                    .ok()?;
                if paid.replay.expires_at <= now {
                    self.forget(&paid);
                    return None;
                }
                Some(paid)
            })
            .filter(|paid| paid.url == url)
            .max_by_key(|paid| paid.replay.units)
    }

    /// Write `paid`, replacing what was known of the same stream.
    pub fn remember(&self, paid: &PaidStream) -> Result<()> {
        std::fs::create_dir_all(&self.directory)?;
        // Written aside (readable by the owner only) and moved into place: a
        // kill midway leaves the previous receipt.
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        file.write_all(&serde_json::to_vec(paid)?)?;
        file.persist(self.path(paid))
            .map_err(|error| crate::Error::Io(error.error))?;
        Ok(())
    }

    /// Drop a stream the seller no longer replays.
    pub fn forget(&self, paid: &PaidStream) {
        if let Err(error) = std::fs::remove_file(self.path(paid)) {
            // Another pay may have done it first; it expires in any case.
            tracing::debug!(%error, "paid stream not removed");
        }
    }

    /// Stream ids are letters, digits, `_` and `-`, so they are file names.
    fn path(&self, paid: &PaidStream) -> PathBuf {
        self.directory.join(format!("{}.json", paid.replay.id))
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pay_kit::x402::protocol::stream::StreamId;

    fn paid(url: &str, units: u64) -> PaidStream {
        let config = serde_json::json!({
            "payer": "p", "payerAuthorizer": "p", "receiver": "r", "receiverAuthorizer": "r",
            "token": "t", "withdrawDelay": 900, "salt": "1", "openSlot": 1,
        });
        PaidStream {
            url: url.into(),
            payer: "p".into(),
            network: "solana:devnet".into(),
            replay: ReplayGrant {
                id: StreamId::mint().unwrap(),
                units,
                expires_at: 1_000,
            },
            channel: PaidChannel {
                id: "c".into(),
                config: serde_json::from_value(config).unwrap(),
                charged: 1_000,
                deposit: 5_000,
            },
        }
    }

    #[test]
    fn the_longest_paid_stream_of_a_url_is_found_until_it_expires() {
        let directory = tempfile::tempdir().unwrap();
        let streams = PaidStreams::at(directory.path().join("streams"));
        assert_eq!(streams.find_at("a", 0), None, "nothing was ever paid");
        let (short, mut long) = (paid("a", 2), paid("a", 4));
        for stream in [&short, &long, &paid("b", 9)] {
            streams.remember(stream).unwrap();
        }
        assert_eq!(streams.find_at("a", 999), Some(long.clone()));
        long.replay.units = 6;
        streams.remember(&long).unwrap();
        assert_eq!(streams.find_at("a", 999), Some(long.clone()), "replaced");
        streams.forget(&long);
        assert_eq!(streams.find_at("a", 999), Some(short));
        assert_eq!(streams.find_at("a", 1_000), None);
        let left = std::fs::read_dir(directory.path().join("streams")).unwrap();
        assert_eq!(left.count(), 0, "expired streams are deleted");
    }

    #[test]
    fn a_damaged_file_hides_no_other_stream() {
        let directory = tempfile::tempdir().unwrap();
        let streams = PaidStreams::at(directory.path().into());
        std::fs::write(directory.path().join("ms_bad.json"), b"{").unwrap();
        let stream = paid("a", 2);
        streams.remember(&stream).unwrap();
        assert_eq!(streams.find_at("a", 999), Some(stream));
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_the_history() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let streams = PaidStreams::at(directory.path().into());
        let stream = paid("a", 2);
        streams.remember(&stream).unwrap();
        let metadata = std::fs::metadata(streams.path(&stream)).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
}
