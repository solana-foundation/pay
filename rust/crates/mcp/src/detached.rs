//! Paid calls that answered the agent before their approval was decided.
//!
//! A hosted wallet's owner approves each payment on a web page. A client
//! with MCP URL elicitation is sent the link while the call waits; a client
//! without it would only learn the link once the approval had expired. For
//! those, the `curl` tool answers at once with the link
//! ([`crate::ApprovalPolicy::early_answer`]), the call keeps running in a
//! task held here, and `get_payment_result` hands its result to the same
//! payer once the owner has decided.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rmcp::ErrorData;
use rmcp::model::{CallToolResult, ContentBlock as Content};
use tokio::task::JoinHandle;

use crate::context::{EarlyAnswer, PendingApproval};

/// Calls held at once. Each is one payment waiting for its owner, and a
/// wallet has at most 32 pending approvals; this is far above what one
/// instance serves, and past it a call simply runs to its end in place.
pub const DETACHED_MAX: usize = 256;
/// How long a result waits to be collected: the 50-second approval, then
/// time for the agent to come back for it. Matches how long pay-connect
/// keeps a decided approval readable.
pub const RESULT_RETENTION: Duration = Duration::from_secs(10 * 60);
/// How long one `get_payment_result` waits for an undecided call: past the
/// 50-second approval window, so one call usually returns the answer, and
/// under the minute most clients allow a tool.
pub const COLLECT_WAIT: Duration = Duration::from_secs(55);

type Outcome = Result<CallToolResult, ErrorData>;

struct Entry {
    payer: String,
    kept_at: Instant,
    /// `None` while a `get_payment_result` call is waiting on it.
    task: Option<JoinHandle<Outcome>>,
}

/// The calls that answered early, by approval id.
#[derive(Default)]
pub struct Detached {
    entries: Mutex<HashMap<String, Entry>>,
}

impl Detached {
    /// Run `task` to its end, unless `early` fires first: then keep the task
    /// and answer with the approval link.
    pub async fn run(&self, mut task: JoinHandle<Outcome>, early: EarlyAnswer) -> Outcome {
        let EarlyAnswer { payer, pending } = early;
        tokio::select! {
            // A call that finishes before announcing anything answers as usual.
            biased;
            joined = &mut task => joined_outcome(joined),
            notice = pending => match notice {
                Ok(notice) => match self.keep(&notice, payer, task, Instant::now()) {
                    Ok(()) => Ok(pending_answer(&notice)),
                    // Full: the agent waits for the call as it would without this.
                    Err(task) => joined_outcome(task.await),
                },
                // Nothing to announce (the client was shown the link itself).
                Err(_) => joined_outcome(task.await),
            },
        }
    }

    /// The result of the call kept as `id`, for `payer` only. Waits up to
    /// [`COLLECT_WAIT`] for a call still waiting on its approval.
    pub async fn collect(&self, id: &str, payer: &str) -> Outcome {
        self.collect_within(id, payer, COLLECT_WAIT).await
    }

    async fn collect_within(&self, id: &str, payer: &str, wait: Duration) -> Outcome {
        let mut task = match self.take(id, payer) {
            Taken::Task(task) => task,
            Taken::Unknown => return Ok(unknown(id)),
            Taken::Busy => return Ok(busy()),
        };
        match tokio::time::timeout(wait, &mut task).await {
            Ok(joined) => {
                self.lock().remove(id);
                joined_outcome(joined)
            }
            Err(_) => {
                if let Some(entry) = self.lock().get_mut(id) {
                    entry.task = Some(task);
                }
                Ok(still_waiting(id))
            }
        }
    }

    fn keep(
        &self,
        notice: &PendingApproval,
        payer: String,
        task: JoinHandle<Outcome>,
        now: Instant,
    ) -> Result<(), JoinHandle<Outcome>> {
        let mut entries = self.lock();
        prune(&mut entries, now);
        // An approval id is fresh and random; one already held is a bug upstream.
        assert!(
            !entries.contains_key(&notice.id),
            "approval {} announced twice",
            notice.id
        );
        if entries.len() >= DETACHED_MAX {
            return Err(task);
        }
        entries.insert(
            notice.id.clone(),
            Entry {
                payer,
                kept_at: now,
                task: Some(task),
            },
        );
        Ok(())
    }

    fn take(&self, id: &str, payer: &str) -> Taken {
        let mut entries = self.lock();
        prune(&mut entries, Instant::now());
        match entries.get_mut(id) {
            // Another payer's call reads as unknown: ids are not to be probed.
            Some(entry) if entry.payer == payer => match entry.task.take() {
                Some(task) => Taken::Task(task),
                None => Taken::Busy,
            },
            _ => Taken::Unknown,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        // A panic while this was held leaves a map of whole entries.
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

enum Taken {
    Task(JoinHandle<Outcome>),
    Unknown,
    Busy,
}

/// Drop results nobody came for. A task still running past the retention
/// is aborted: its approval expired long before.
fn prune(entries: &mut HashMap<String, Entry>, now: Instant) {
    entries.retain(|_, entry| {
        let fresh = now.saturating_duration_since(entry.kept_at) < RESULT_RETENTION;
        if !fresh && let Some(task) = &entry.task {
            task.abort();
        }
        fresh
    });
}

fn joined_outcome(joined: Result<Outcome, tokio::task::JoinError>) -> Outcome {
    joined.unwrap_or_else(|error| {
        tracing::error!(%error, "a paid call stopped before it finished");
        Err(ErrorData::internal_error(
            "The payment stopped before it finished. Nothing more will happen to it; ask again.",
            None,
        ))
    })
}

fn pending_answer(notice: &PendingApproval) -> CallToolResult {
    CallToolResult::success(vec![Content::text(format!(
        "{}\n\nOnce the user has approved, call `get_payment_result` with id `{}` to get the \
         response. It waits for the decision, so call it right after showing the link.",
        notice.message, notice.id
    ))])
}

fn unknown(id: &str) -> CallToolResult {
    CallToolResult::error(vec![Content::text(format!(
        "No payment {id} is waiting here. Its result may already have been collected, or it \
         expired; make the request again."
    ))])
}

fn busy() -> CallToolResult {
    CallToolResult::error(vec![Content::text(
        "This payment's result is already being collected by another call.".to_string(),
    )])
}

fn still_waiting(id: &str) -> CallToolResult {
    CallToolResult::success(vec![Content::text(format!(
        "Payment {id} is still waiting for the user's approval. Call `get_payment_result` again \
         to keep waiting."
    ))])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    fn text(outcome: &Outcome) -> String {
        let result = outcome.as_ref().expect("a tool result");
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn done(message: &str) -> Outcome {
        Ok(CallToolResult::success(vec![Content::text(message)]))
    }

    fn notice(id: &str) -> PendingApproval {
        PendingApproval {
            id: id.to_string(),
            message: format!("Approve at https://connect.pay.sh/a/{id}"),
        }
    }

    #[tokio::test]
    async fn a_call_that_finishes_first_answers_as_usual() {
        let detached = Detached::default();
        let (_send, pending) = oneshot::channel();
        let task = tokio::spawn(async { done("200 OK") });
        let early = EarlyAnswer {
            payer: "w1".into(),
            pending,
        };
        assert_eq!(text(&detached.run(task, early).await), "200 OK");
        assert_eq!(detached.len(), 0);
    }

    #[tokio::test]
    async fn nothing_announced_waits_for_the_call() {
        let detached = Detached::default();
        let (send, pending) = oneshot::channel::<PendingApproval>();
        drop(send);
        let task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            done("paid")
        });
        let early = EarlyAnswer {
            payer: "w1".into(),
            pending,
        };
        assert_eq!(text(&detached.run(task, early).await), "paid");
        assert_eq!(detached.len(), 0);
    }

    #[tokio::test]
    async fn an_announced_approval_answers_with_its_link_and_is_collected_once() {
        let detached = Detached::default();
        let (send, pending) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            send.send(notice("abc")).expect("receiver alive");
            released.await.expect("released");
            done("200 OK: the search results")
        });
        let early = EarlyAnswer {
            payer: "w1".into(),
            pending,
        };
        let answer = text(&detached.run(task, early).await);
        assert!(answer.contains("https://connect.pay.sh/a/abc"), "{answer}");
        assert!(
            answer.contains("get_payment_result") && answer.contains("`abc`"),
            "{answer}"
        );
        assert_eq!(detached.len(), 1);

        // Another payer cannot read it, nor learn that it exists.
        let other = detached.collect("abc", "w2").await;
        assert!(other.as_ref().unwrap().is_error.unwrap_or(false));
        assert!(text(&other).contains("No payment abc"));

        release.send(()).expect("task alive");
        assert_eq!(
            text(&detached.collect("abc", "w1").await),
            "200 OK: the search results"
        );
        // Collected once: a second collect finds nothing.
        assert!(text(&detached.collect("abc", "w1").await).contains("No payment abc"));
        assert_eq!(detached.len(), 0);
    }

    #[tokio::test]
    async fn an_undecided_call_is_kept_after_a_collect_times_out() {
        let detached = Detached::default();
        let (send, pending) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            send.send(notice("slow")).expect("receiver alive");
            released.await.expect("released");
            done("paid late")
        });
        let early = EarlyAnswer {
            payer: "w1".into(),
            pending,
        };
        detached.run(task, early).await.expect("early answer");
        let waited = detached
            .collect_within("slow", "w1", Duration::from_millis(20))
            .await;
        assert!(text(&waited).contains("still waiting"), "{}", text(&waited));
        release.send(()).expect("task alive");
        assert_eq!(text(&detached.collect("slow", "w1").await), "paid late");
    }

    #[tokio::test]
    async fn the_store_is_bounded_and_forgets_old_results() {
        let detached = Detached::default();
        let start = Instant::now();
        for index in 0..DETACHED_MAX {
            let task = tokio::spawn(async { done("x") });
            assert!(
                detached
                    .keep(&notice(&format!("id{index}")), "w".into(), task, start)
                    .is_ok()
            );
        }
        let task = tokio::spawn(async { done("y") });
        assert!(
            detached
                .keep(&notice("one-too-many"), "w".into(), task, start)
                .is_err()
        );
        // Past the retention everything old is dropped and room comes back.
        let later = start + RESULT_RETENTION + Duration::from_secs(1);
        let task = tokio::spawn(async { done("z") });
        assert!(
            detached
                .keep(&notice("fresh"), "w".into(), task, later)
                .is_ok()
        );
        assert_eq!(detached.len(), 1);
    }

    #[tokio::test]
    async fn a_full_store_lets_the_call_finish_in_place() {
        let detached = Detached::default();
        let start = Instant::now();
        for index in 0..DETACHED_MAX {
            let task = tokio::spawn(async { done("x") });
            detached
                .keep(&notice(&format!("id{index}")), "w".into(), task, start)
                .expect("room");
        }
        let (send, pending) = oneshot::channel();
        let task = tokio::spawn(async move {
            send.send(notice("late")).expect("receiver alive");
            done("finished in place")
        });
        let early = EarlyAnswer {
            payer: "w".into(),
            pending,
        };
        assert_eq!(text(&detached.run(task, early).await), "finished in place");
    }
}
