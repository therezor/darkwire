//! A job made, edited and duplicated from Automation, in the settings form
//! built from the server's schema of a job.

use std::sync::{Arc, Mutex};

use darkwire_cardputer::schema;
use darkwire_protocol::{CreateAutomationJob, UpdateAutomationJob};
use gh0st_app::testing::Driver;
use serde_json::{Value, json};

use crate::fake::{Fake, Reply};
use darkwire_cardputer::app::Shared;

use crate::flows::signed_in_at;
use crate::pages_notifications::{answered, heard, lint, shown, toasted};

const SETTINGS: &str = "GET /api/settings";
const SCHEMA: &str = "GET /api/settings/schema?of=automationJob";
const LIST: &str = "GET /api/automation/jobs";
const POST: &str = "POST /api/automation/jobs";
const PATCH: &str = "PATCH /api/automation/jobs/j1";
/// Nine hours ahead of UTC, all year.
const ZONE: &str = "Asia/Tokyo";

fn job_schema() -> Value {
    darkwire_protocol::registered("CreateAutomationJob")
        .unwrap()
        .generate()
        .to_value()
}

/// The job the server starts with. Its message is longer than the list
/// keeps.
fn nightly() -> Value {
    json!({
        "id": "j1", "name": "Nightly",
        "schedule": {"kind": "cron", "expr": "0 3 * * *"},
        "payload": {"kind": "scheduled", "message": "m".repeat(5000), "agentId": "default"},
        "enabled": true, "createdAtMs": 1, "updatedAtMs": 1, "deleteAfterRun": false,
    })
}

fn refusal(status: u16, message: &str, pointer: &str) -> Reply {
    Reply::Http(
        status,
        json!({"error": {"code": "invalid", "message": message, "details": {pointer: message}}})
            .to_string(),
    )
}

/// A server that keeps its jobs, starting with Nightly. A job named "bad
/// cron" is refused as the scheduler refuses one, and one named "gone" as
/// a workspace no longer listed is. Job j9 cannot be read. Job "held"
/// and a copy are answered after 300 ms, so a test can press keys while
/// they are out.
fn server() -> Fake {
    server_with(vec![nightly()])
}

fn server_with(jobs: Vec<Value>) -> Fake {
    let jobs = Arc::new(Mutex::new(jobs));
    let mut config = serde_json::to_value(darkwire_protocol::config::Config::default()).unwrap();
    config["ui"]["timezone"] = json!(ZONE);
    let schema = job_schema();
    Fake::start_with_body(move |method, path, body| {
        let ok = |status: u16, value: Value| Reply::Http(status, value.to_string());
        let named = |body: &[u8]| {
            serde_json::from_slice::<Value>(body).unwrap()["name"]
                .as_str()
                .map(str::to_owned)
        };
        match (method, path) {
            ("GET", p) if p.starts_with("/ws") => Reply::Socket,
            ("GET", p) if p.starts_with("/api/sessions?") => ok(
                200,
                json!({"sessions": [{"key": "s1", "title": "First", "messageCount": 2, "createdAtMs": 1, "updatedAtMs": 2}], "total": 1}),
            ),
            ("GET", "/api/settings") => ok(
                200,
                json!({"config": config, "credentialsPresent": {}, "channels": []}),
            ),
            ("GET", "/api/settings/schema?of=automationJob") => ok(
                200,
                json!({"of": "automationJob", "path": "", "schema": schema}),
            ),
            ("GET", "/api/automation/jobs") => ok(200, json!({"jobs": *jobs.lock().unwrap()})),
            ("GET", "/api/models") => ok(
                200,
                json!({"models": [{"id": "qwen3", "providerId": "local"}], "errors": {}}),
            ),
            ("GET", "/api/workspaces") => ok(
                200,
                json!({"workspaces": [
                    {"id": "default", "name": "Default", "isDefault": true, "createdAtMs": 1, "updatedAtMs": 2, "sessionCount": 1},
                    {"id": "notes", "name": "Notes", "isDefault": false, "createdAtMs": 1, "updatedAtMs": 2, "sessionCount": 0},
                ]}),
            ),
            ("POST", "/api/automation/jobs") if named(body).as_deref() == Some("bad cron") => {
                refusal(422, "Invalid cron expression", "/schedule")
            }
            ("POST", "/api/automation/jobs") if named(body).as_deref() == Some("gone") => {
                refusal(404, "No such workspace: gone", "/payload/workspaceId")
            }
            ("POST", "/api/automation/jobs") => {
                if named(body).is_some_and(|n| n.ends_with(" copy")) {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                // Read as the server reads it: a stray field is refused.
                let made: CreateAutomationJob = serde_json::from_slice(body).unwrap();
                let mut jobs = jobs.lock().unwrap();
                let mut job = serde_json::to_value(made).unwrap();
                job["id"] = json!(format!("j{}", jobs.len() + 1));
                job["createdAtMs"] = json!(1);
                job["updatedAtMs"] = json!(1);
                jobs.push(job.clone());
                ok(201, job)
            }
            ("PATCH", p) if p.starts_with("/api/automation/jobs/") => {
                let id = p.rsplit('/').next().unwrap();
                let change: UpdateAutomationJob = serde_json::from_slice(body).unwrap();
                let change = serde_json::to_value(change).unwrap();
                let mut jobs = jobs.lock().unwrap();
                let Some(job) = jobs.iter_mut().find(|j| j["id"] == id) else {
                    return Reply::Http(404, "{}".to_owned());
                };
                for (key, value) in change.as_object().unwrap() {
                    job[key] = value.clone();
                }
                ok(200, job.clone())
            }
            ("GET", "/api/automation/jobs/j9") => Reply::Http(
                500,
                json!({"error": {"code": "internal", "message": "Disk on fire"}}).to_string(),
            ),
            ("GET", p) if p.starts_with("/api/automation/jobs/") => {
                let id = p.rsplit('/').next().unwrap();
                if id == "held" {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                match jobs.lock().unwrap().iter().find(|j| j["id"] == id) {
                    Some(job) => ok(200, job.clone()),
                    None => Reply::Http(404, "{}".to_owned()),
                }
            }
            _ => Reply::Http(404, "{}".to_owned()),
        }
    })
}

/// Signed in on a screen `h` high, on Automation with its jobs read.
fn automation_at(fake: &Fake, h: i32) -> (Driver, Shared) {
    let (mut d, app) = signed_in_at(fake, h);
    shown(&mut d, "a");
    answered(fake, &mut d, LIST);
    (d, app)
}

fn automation(fake: &Fake) -> (Driver, Shared) {
    automation_at(fake, 170)
}

/// Opens the form with `keys` and waits for what it reads.
fn form(fake: &Fake, d: &mut Driver, keys: &str, reads: &[&str]) {
    let asked = |line: &str| fake.requests().iter().filter(|r| *r == line).count();
    let before: Vec<usize> = reads.iter().map(|r| asked(r)).collect();
    d.keys(keys);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while reads.iter().zip(&before).any(|(r, n)| asked(r) == *n) {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    for read in reads {
        answered(fake, d, read);
    }
}

/// How many rows down `field` is on the page of a union at `pointer`
/// holding `tag`: the tag first, then the rest in the schema's order.
fn row(pointer: &str, tag: &str, field: &str) -> usize {
    let whole = job_schema();
    let node = schema::at(&whole, pointer).unwrap();
    let mut names: Vec<&str> = schema::fields(schema::member(node, tag).unwrap())
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    names.sort_by_key(|name| *name != "kind");
    names.iter().position(|name| *name == field).unwrap()
}

fn down(d: &mut Driver, n: usize) {
    for _ in 0..n {
        d.keys("down");
    }
}

/// Saves, and the body of the request `line` the save sent.
fn saved(fake: &Fake, d: &mut Driver, line: &str) -> Value {
    let sent = || fake.requests().iter().filter(|r| *r == line).count();
    let before = sent();
    d.keys("ctrl+s");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while sent() == before {
        assert!(std::time::Instant::now() < until, "{:?}", fake.requests());
        d.pump(10);
    }
    answered(fake, d, line);
    fake.last_body(line).unwrap()
}

#[test]
fn a_new_job_is_made_once_then_edited() {
    let fake = server();
    let (mut d, app) = automation(&fake);
    // Left untouched, it closes without asking.
    form(&fake, &mut d, "n", &[SETTINGS, SCHEMA]);
    d.keys("esc");
    assert!(d.dialog().is_none());
    assert_eq!(d.depth(), 2, "the list and Automation");
    form(&fake, &mut d, "n", &[SETTINGS, SCHEMA]);
    d.keys("enter\ntype Daily\nenter");
    // The task's message, in the editor.
    d.keys("down\ndown\nenter");
    down(&mut d, row("/payload", "scheduled", "message"));
    d.keys("enter\ntype Check the build.\nesc\nesc\nesc");
    let body = saved(&fake, &mut d, POST);
    assert_eq!(
        body,
        json!({
            "name": "Daily",
            "schedule": {"kind": "cron", "expr": "0 9 * * *"},
            "payload": {"kind": "scheduled", "message": "Check the build."},
            "enabled": true, "deleteAfterRun": false,
        })
    );
    toasted(&mut d, &app.borrow().tr("settings.saved"));
    // Made, it is the job the server named: the next save edits it.
    d.keys("up\nup\ndown\ndown\ndown\ndown\nenter");
    let body = saved(&fake, &mut d, "PATCH /api/automation/jobs/j2");
    assert_eq!(body, json!({"deleteAfterRun": true}));
    let posts = fake.requests().iter().filter(|r| *r == POST).count();
    assert_eq!(posts, 1);
    // Edited, Esc asks before dropping it.
    d.keys("up\nenter\nesc");
    assert!(d.dialog().is_some());
}

#[test]
fn a_schedule_and_a_task_change_shape_and_keep_what_they_share() {
    let fake = server();
    let (mut d, _app) = automation(&fake);
    form(
        &fake,
        &mut d,
        "i",
        &[SETTINGS, SCHEMA, "GET /api/automation/jobs/j1"],
    );
    // Cron, then once: an hour from now, typed in the install's zone.
    d.keys("down\nenter\nright");
    d.keys("down\nenter");
    let (_, why) = d.dialog().unwrap();
    assert!(why.is_none());
    d.keys(&"backspace\n".repeat(20));
    d.keys("type 2027-01-02 09:30\nenter\nesc");
    // The task reads a file now, for the same agent; the message goes.
    d.keys("down\nenter\nright");
    answered(&fake, &mut d, "GET /api/workspaces");
    let body = saved(&fake, &mut d, PATCH);
    assert_eq!(
        body,
        json!({
            "schedule": {"kind": "at", "atMs": 1_798_849_800_000_i64},
            "payload": {
                "kind": "heartbeat", "file": "TASK.md", "deliver": false,
                "targets": {}, "agentId": "default",
            },
        })
    );
    // A field it may leave out goes back to its default; a workspace is
    // one the server lists.
    down(&mut d, row("/payload", "heartbeat", "agentId"));
    d.keys("left");
    for _ in 0..row("/payload", "heartbeat", "agentId") {
        d.keys("up");
    }
    down(&mut d, row("/payload", "heartbeat", "workspaceId"));
    d.keys("right\nright");
    let body = saved(&fake, &mut d, PATCH);
    assert_eq!(
        body,
        json!({
            "payload": {
                "kind": "heartbeat", "file": "TASK.md", "deliver": false,
                "targets": {}, "workspaceId": "notes",
            },
        })
    );
    // Back to a message: it starts empty, and the workspace stays.
    for _ in 0..row("/payload", "heartbeat", "workspaceId") {
        d.keys("up");
    }
    d.keys("left");
    let body = saved(&fake, &mut d, PATCH);
    assert_eq!(
        body["payload"],
        json!({
            "kind": "scheduled", "message": "", "deliver": false,
            "targets": {}, "workspaceId": "notes",
        })
    );
}

#[test]
fn a_schedule_changed_starts_where_the_web_starts_it() {
    let fake = server();
    let (mut d, app) = automation(&fake);
    form(
        &fake,
        &mut d,
        "i",
        &[SETTINGS, SCHEMA, "GET /api/automation/jobs/j1"],
    );
    // On the server's clock, which schedules it.
    let before = app.borrow().server_ms();
    d.keys("down\nenter\nright");
    let body = saved(&fake, &mut d, PATCH);
    let at = body["schedule"]["atMs"].as_u64().unwrap();
    assert!(at > before + 59 * 60_000, "an hour on, not long past: {at}");
    assert_eq!(at % 60_000, 0, "on the minute");
    d.keys("left");
    let body = saved(&fake, &mut d, PATCH);
    assert_eq!(
        body["schedule"],
        json!({"kind": "cron", "expr": "0 9 * * *"})
    );
    d.keys("left");
    let body = saved(&fake, &mut d, PATCH);
    assert_eq!(
        body["schedule"],
        json!({"kind": "every", "everyMs": 3_600_000})
    );
}

#[test]
fn a_time_that_is_not_one_is_refused_in_its_dialog() {
    let fake = server();
    let (mut d, _app) = automation(&fake);
    form(
        &fake,
        &mut d,
        "i",
        &[SETTINGS, SCHEMA, "GET /api/automation/jobs/j1"],
    );
    d.keys("down\nenter\nright\ndown\nenter");
    d.keys(&"backspace\n".repeat(20));
    d.keys("type tomorrow\nenter");
    let (_, why) = d.dialog().unwrap();
    let why = why.unwrap().to_owned();
    assert!(why.starts_with("Type a date and time, such as "), "{why}");
}

#[test]
fn a_job_is_read_whole_before_it_is_edited_or_duplicated() {
    let mut job = nightly();
    job["id"] = json!("held");
    let fake = server_with(vec![job]);
    let (mut d, _app) = automation(&fake);
    // A second press while the job is read, or while its copy is sent,
    // makes no second copy.
    d.keys("y");
    heard(&fake, &mut d, "GET /api/automation/jobs/held");
    d.keys("y");
    heard(&fake, &mut d, POST);
    d.keys("y");
    answered(&fake, &mut d, POST);
    d.pump(200);
    let count = |line: &str| fake.requests().iter().filter(|r| *r == line).count();
    assert_eq!(count("GET /api/automation/jobs/held"), 1);
    assert_eq!(count(POST), 1);
    let copy = fake.last_body(POST).unwrap();
    assert_eq!(copy["name"], "Nightly copy");
    assert_eq!(copy["enabled"], false, "a copy starts switched off");
    assert_eq!(copy["payload"]["message"], json!("m".repeat(5000)));
    toasted(&mut d, "Made Nightly copy, switched off.");
    answered(&fake, &mut d, LIST);
}

#[test]
fn a_refused_job_says_why_and_marks_its_field() {
    let fake = server();
    let (mut d, _app) = automation(&fake);
    form(&fake, &mut d, "n", &[SETTINGS, SCHEMA]);
    d.keys("enter\ntype bad cron\nenter");
    let before = d.frame().pixels().to_vec();
    saved(&fake, &mut d, POST);
    toasted(&mut d, "Not saved: Invalid cron expression");
    d.pump(2500);
    assert_ne!(
        d.frame().pixels(),
        before.as_slice(),
        "the schedule is marked"
    );
    // A workspace gone is the server's word too, not a sign-out.
    d.keys("enter");
    d.keys(&"backspace\n".repeat(10));
    d.keys("type gone\nenter");
    saved(&fake, &mut d, POST);
    toasted(&mut d, "Not saved: No such workspace: gone");
    assert_eq!(d.depth(), 3);
}

#[test]
fn the_job_form_fits_both_screens() {
    for h in [170, 240] {
        let fake = server();
        let (mut d, _app) = automation_at(&fake, h);
        form(
            &fake,
            &mut d,
            "i",
            &[SETTINGS, SCHEMA, "GET /api/automation/jobs/j1"],
        );
        lint(&mut d, "a job");
        d.keys("down\nenter");
        lint(&mut d, "its schedule");
        d.keys("right");
        lint(&mut d, "once");
        d.keys("esc\ndown\nenter");
        lint(&mut d, "its task");
    }
}

#[test]
fn a_job_is_made_with_none_yet() {
    let fake = server_with(Vec::new());
    let (mut d, _app) = automation(&fake);
    form(&fake, &mut d, "n", &[SETTINGS, SCHEMA]);
    assert_eq!(d.depth(), 3);
}

#[test]
fn a_job_that_cannot_be_read_says_so_on_its_page() {
    let mut broken = nightly();
    broken["id"] = json!("j9");
    let fake = server_with(vec![broken]);
    let (mut d, _app) = automation(&fake);
    form(
        &fake,
        &mut d,
        "i",
        &[SETTINGS, SCHEMA, "GET /api/automation/jobs/j9"],
    );
    d.pump(100);
    assert_ne!(
        d.toast(),
        Some("Disk on fire"),
        "on the page, not in passing"
    );
    assert_eq!(d.depth(), 3);
    // Nothing to edit or save until it is read.
    d.keys("enter\nctrl+s");
    assert!(d.dialog().is_none());
    assert!(!fake.requests().iter().any(|r| r.starts_with("PATCH")));
}

#[test]
fn picking_the_shape_a_schedule_has_keeps_it() {
    let fake = server();
    let (mut d, _app) = automation(&fake);
    form(
        &fake,
        &mut d,
        "i",
        &[SETTINGS, SCHEMA, "GET /api/automation/jobs/j1"],
    );
    // The pick opens on the shape it has.
    d.keys("down\nenter\nenter\nenter\nesc");
    d.keys("ctrl+s");
    d.pump(200);
    assert!(!fake.requests().iter().any(|r| r.starts_with("PATCH")));
    assert!(d.dialog().is_none(), "nothing to drop");
}
