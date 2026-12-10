//! An automation job as the settings form edits it: the fields a job is
//! made from, and what each shape of schedule and task starts at, as the
//! web's job form starts them.

use darkwire_protocol::{AutomationJob, CreateAutomationJob};
use serde_json::{Value, json};

const MINUTE_MS: i64 = 60_000;

/// A new job: on a cron expression, sending a message still to be typed.
pub fn new_job() -> Value {
    json!({
        "name": "",
        "schedule": {"kind": "cron", "expr": "0 9 * * *"},
        "payload": {"kind": "scheduled", "message": ""},
        "enabled": true,
        "deleteAfterRun": false,
    })
}

/// The fields of `job` a form edits, as a new one would send them.
pub fn editable(job: &AutomationJob) -> Value {
    let made = CreateAutomationJob {
        name: job.name.clone(),
        schedule: job.schedule.clone(),
        payload: job.payload.clone(),
        enabled: job.enabled,
        delete_after_run: job.delete_after_run,
    };
    serde_json::to_value(made).unwrap_or(Value::Null)
}

/// What a schedule or a task of the shape `tag` starts at when chosen. A
/// time starts an hour from `now_ms`, never at zero, which is long past
/// and would run at once.
pub fn start(tag: &str, now_ms: i64) -> Option<Value> {
    let at = (now_ms / MINUTE_MS + 60) * MINUTE_MS;
    Some(match tag {
        "at" => json!({"kind": "at", "atMs": at}),
        "every" => json!({"kind": "every", "everyMs": 60 * MINUTE_MS}),
        "cron" => json!({"kind": "cron", "expr": "0 9 * * *"}),
        "scheduled" => json!({"kind": "scheduled", "message": ""}),
        "heartbeat" => json!({"kind": "heartbeat", "file": "TASK.md"}),
        _ => return None,
    })
}
