//! Long tool calls as tasks: the `io.modelcontextprotocol/tasks` extension of protocol
//! revision 2026-07-28.
//!
//! A call that outlasts `verify.task_after_ms` is handed back to its client as a task while it
//! goes on running on a thread of its own. [`TaskStore`] holds every such call: its status,
//! what it ended with, and the flag that cancels it.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The extension's name, as clients and servers declare it in their capabilities.
pub(crate) const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";

/// The JSON-RPC code a tool call ends with when it stopped because its task was cancelled.
pub(crate) const REQUEST_CANCELLED: i32 = -32800;

/// How long a task, and what it ended with, is kept after it was created.
const TASK_TTL: Duration = Duration::from_secs(60 * 60);
/// How often a client is asked to poll a task.
const POLL_INTERVAL_MS: u64 = 1_000;

/// How a tool call ended: its result, or the JSON-RPC error it failed with.
pub(crate) type CallOutcome = Result<Value, (i32, String)>;

struct Task {
    created: SystemTime,
    updated: SystemTime,
    /// `None` while the call is running.
    outcome: Option<CallOutcome>,
    cancel: Arc<AtomicBool>,
}

impl Task {
    fn status(&self) -> &'static str {
        match &self.outcome {
            None => "working",
            Some(Ok(_)) => "completed",
            Some(Err((REQUEST_CANCELLED, _))) => "cancelled",
            Some(Err(_)) => "failed",
        }
    }

    /// The task as `tasks/get` reports it: where it stands, and once it has ended the result
    /// or the error of the call.
    fn report(&self, task_id: &str) -> Value {
        let mut report = json!({
            "taskId": task_id,
            "status": self.status(),
            "createdAt": rfc3339(self.created),
            "lastUpdatedAt": rfc3339(self.updated),
            "ttlMs": TASK_TTL.as_millis() as u64,
            "pollIntervalMs": POLL_INTERVAL_MS
        });
        match &self.outcome {
            None => {}
            Some(Ok(result)) => {
                // The result is the one the call would have been answered with directly, and like
                // any result of the revision it says that it is complete.
                let mut result = result.clone();
                if let Some(fields) = result.as_object_mut() {
                    fields
                        .entry("resultType")
                        .or_insert_with(|| json!("complete"));
                }
                report["result"] = result;
            }
            Some(Err((REQUEST_CANCELLED, _))) => {
                report["statusMessage"] = json!("The task was cancelled by request.");
            }
            Some(Err((code, message))) => {
                report["statusMessage"] = json!(message);
                report["error"] = json!({ "code": code, "message": message });
            }
        }
        report
    }
}

/// Every tool call that was handed back to its client as a task and is not yet forgotten.
#[derive(Default)]
pub(crate) struct TaskStore {
    tasks: Mutex<BTreeMap<String, Task>>,
}

impl TaskStore {
    /// Runs `read` on the tasks that have not outlived their time to live.
    fn with_tasks<T>(&self, read: impl FnOnce(&mut BTreeMap<String, Task>) -> T) -> T {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = SystemTime::now();
        tasks.retain(|_, task| now.duration_since(task.created).unwrap_or_default() < TASK_TTL);
        read(&mut tasks)
    }

    /// Registers a call that has just started, and returns the id of its task with the flag
    /// that cancels it. The id is the only key to the task, so it is made hard to guess.
    pub(crate) fn create(&self) -> (String, Arc<AtomicBool>) {
        let task_id = format!("task_{}{}", ulid::Ulid::new(), ulid::Ulid::new()).to_lowercase();
        let cancel = Arc::new(AtomicBool::new(false));
        let now = SystemTime::now();
        let task = Task {
            created: now,
            updated: now,
            outcome: None,
            cancel: Arc::clone(&cancel),
        };
        self.with_tasks(|tasks| tasks.insert(task_id.clone(), task));
        (task_id, cancel)
    }

    /// Records how the call behind `task_id` ended.
    pub(crate) fn finish(&self, task_id: &str, outcome: CallOutcome) {
        self.with_tasks(|tasks| {
            if let Some(task) = tasks.get_mut(task_id) {
                task.outcome = Some(outcome);
                task.updated = SystemTime::now();
            }
        });
    }

    /// Forgets a task whose call ended before its client was told there was one, and returns
    /// how the call ended. `None` while the call is still running.
    pub(crate) fn take_if_finished(&self, task_id: &str) -> Option<CallOutcome> {
        self.with_tasks(|tasks| {
            tasks.get(task_id)?.outcome.as_ref()?;
            tasks.remove(task_id)?.outcome
        })
    }

    /// The task as `tasks/get` reports it, or `None` when there is no such task.
    pub(crate) fn report(&self, task_id: &str) -> Option<Value> {
        self.with_tasks(|tasks| tasks.get(task_id).map(|task| task.report(task_id)))
    }

    /// What a client is told in place of a result when its call became a task.
    pub(crate) fn created(&self, task_id: &str) -> Option<Value> {
        let mut created = self.report(task_id)?;
        created["resultType"] = json!("task");
        Some(created)
    }

    pub(crate) fn exists(&self, task_id: &str) -> bool {
        self.with_tasks(|tasks| tasks.contains_key(task_id))
    }

    /// Asks the call behind the task to stop. Returns whether there is such a task; a call
    /// that has already ended is left as it ended.
    pub(crate) fn cancel(&self, task_id: &str) -> bool {
        self.with_tasks(|tasks| {
            tasks
                .get(task_id)
                .map(|task| task.cancel.store(true, Ordering::Relaxed))
                .is_some()
        })
    }
}

/// `time` as an RFC 3339 timestamp in UTC, to the second: `2026-12-04T09:15:02Z`.
fn rfc3339(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, in_day) = ((seconds / 86_400) as i64, seconds % 86_400);
    // The civil date of a day count from 1970-01-01, by eras of 400 years that start in March.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        in_day / 3_600,
        in_day % 3_600 / 60,
        in_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::{rfc3339, TaskStore, REQUEST_CANCELLED};
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn a_timestamp_is_written_as_an_rfc_3339_utc_time() {
        let at = |seconds: u64| rfc3339(UNIX_EPOCH + Duration::from_secs(seconds));

        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(951_868_800), "2000-03-01T00:00:00Z");
        assert_eq!(at(1_735_689_599), "2024-12-31T23:59:59Z");
    }

    #[test]
    fn a_task_reports_what_its_call_ended_with() {
        let store = TaskStore::default();
        let (done, _) = store.create();
        let (failed, _) = store.create();
        let (stopped, _) = store.create();
        let (running, _) = store.create();

        store.finish(&done, Ok(json!({ "isError": false })));
        store.finish(&failed, Err((-32602, "missing `tx_id`".to_owned())));
        store.finish(
            &stopped,
            Err((REQUEST_CANCELLED, "the call was cancelled".to_owned())),
        );

        let status = |task_id: &str| store.report(task_id).expect("task")["status"].clone();
        assert_eq!(status(&running), "working");
        assert_eq!(status(&done), "completed");
        assert_eq!(status(&failed), "failed");
        assert_eq!(status(&stopped), "cancelled");
        assert_eq!(
            store.report(&done).expect("task")["result"]["isError"],
            false
        );
        assert_eq!(
            store.report(&failed).expect("task")["error"]["code"],
            -32602
        );
        assert!(store.report(&stopped).expect("task").get("error").is_none());
    }

    #[test]
    fn cancelling_raises_the_flag_the_call_was_given() {
        let store = TaskStore::default();
        let (task_id, flag) = store.create();

        assert!(store.cancel(&task_id));
        assert!(flag.load(Ordering::Relaxed));
        assert!(!store.cancel("task_unknown"));
    }

    #[test]
    fn a_call_that_ended_before_it_was_announced_is_taken_out_with_its_outcome() {
        let store = TaskStore::default();
        let (task_id, _) = store.create();
        assert!(store.take_if_finished(&task_id).is_none());
        assert!(store.exists(&task_id), "a running call stays registered");

        store.finish(&task_id, Ok(json!({ "ok": true })));

        assert_eq!(
            store.take_if_finished(&task_id),
            Some(Ok(json!({ "ok": true })))
        );
        assert!(!store.exists(&task_id));
    }
}
