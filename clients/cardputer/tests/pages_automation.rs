//! Automation from the list: its jobs, what each command asks the server,
//! a job's runs, and the chat a run names.

use darkwire_cardputer::app::{KEPT, Status};
use darkwire_cardputer::pages::runs::{CLIP, keep};
use darkwire_protocol::AutomationRun;
use serde_json::json;

use crate::flows::{at_login, signed_in, signed_in_at, wait};
use crate::pages_notifications::{
    closed_to_login, heard, hold_yes, lint, opened_s1, server, shown, toasted,
};

#[test]
fn run_now_starts_a_job_and_a_busy_one_says_why() {
    let fake = server("");
    let (mut d, app) = signed_in(&fake);
    shown(&mut d, "a");
    d.keys("r");
    heard(&fake, &mut d, "POST /api/automation/jobs/j1/run");
    // A second press while the first is out sends nothing more.
    d.keys("r");
    crate::pages_notifications::answered(&fake, &mut d, "POST /api/automation/jobs/j1/run");
    let runs = |fake: &crate::fake::Fake| {
        fake.requests()
            .iter()
            .filter(|r| r.starts_with("POST /api/automation/jobs/j1/run"))
            .count()
    };
    assert_eq!(runs(&fake), 1);
    let started = app.borrow().tr_with(
        "automation.started",
        darkwire_i18n::args!["name" => "Nightly"],
    );
    toasted(&mut d, &started);
    d.pump(1600);
    d.keys("down\ndown\nr");
    heard(&fake, &mut d, "POST /api/automation/jobs/j3/run");
    toasted(&mut d, "\"Busy\" is already running.");
    assert_eq!(d.depth(), 2, "the page stays");
}

#[test]
fn a_job_pauses_and_deletes_through_the_server() {
    let fake = server("");
    let (mut d, _app) = signed_in(&fake);
    shown(&mut d, "a");
    d.keys("e");
    heard(&fake, &mut d, "PATCH /api/automation/jobs/j1");
    assert_eq!(
        fake.body("PATCH /api/automation/jobs/j1"),
        Some(json!({"enabled": false}))
    );
    d.keys("down\nd");
    assert!(d.dialog().is_some());
    hold_yes(&mut d);
    heard(&fake, &mut d, "DELETE /api/automation/jobs/j2");
}

#[test]
fn a_run_reads_whole_pages_on_and_opens_its_chat() {
    let fake = server("");
    let (mut d, app) = signed_in_at(&fake, 240);
    shown(&mut d, "a");
    shown(&mut d, "enter");
    assert_eq!(d.title(), "Nightly");
    d.keys("enter");
    assert_eq!(d.title(), app.borrow().tr("runs.status.ok"));
    d.keys("esc");
    shown(&mut d, "down");
    heard(
        &fake,
        &mut d,
        "GET /api/automation/jobs/j1/runs?limit=10&clip=3968&cursor=rc2",
    );
    d.keys("down\nenter");
    assert_eq!(d.title(), app.borrow().tr("runs.status.skipped"));
    d.keys("esc\nup\nup\no");
    opened_s1(&mut d, &app);
}

#[test]
fn automation_its_runs_a_run_and_delete_fit_both_screens() {
    for h in [170, 240] {
        let fake = server("");
        let (mut d, _app) = signed_in_at(&fake, h);
        shown(&mut d, "a");
        lint(&mut d, "automation");
        d.keys("d");
        assert!(d.dialog().is_some());
        lint(&mut d, "delete a job");
        d.keys("esc");
        shown(&mut d, "enter");
        lint(&mut d, "runs");
        d.keys("enter");
        lint(&mut d, "a run");
    }
}

#[test]
fn a_refusal_on_the_jobs_or_the_runs_lands_on_login() {
    for refused in [
        "GET /api/automation/jobs",
        "GET /api/automation/jobs/j1/runs",
    ] {
        let fake = server(refused);
        let (mut d, app) = signed_in(&fake);
        if refused.ends_with("runs") {
            shown(&mut d, "a");
            d.keys("enter");
        } else {
            d.keys("a");
        }
        wait(&mut d, &app, "the refusal", |a| {
            a.status == Status::SignedOut
        });
        at_login(&mut d, &app);
    }
}

/// Keys to press, each with whether it reads rows.
type Steps = &'static [(&'static str, bool)];

#[test]
fn a_sign_out_close_over_automation_its_runs_a_run_or_delete_lands_on_login() {
    // Keys after Automation's rows are drawn; true when they read rows.
    let ways: [(Steps, usize, bool); 4] = [
        (&[], 2, false),
        (&[("d", false)], 2, true),
        (&[("enter", true)], 3, false),
        (&[("enter", true), ("enter", false)], 4, false),
    ];
    for (steps, depth, dialog) in ways {
        let fake = server("");
        let (mut d, app) = signed_in(&fake);
        shown(&mut d, "a");
        for (keys, reads) in steps {
            if *reads {
                shown(&mut d, keys);
            } else {
                d.keys(keys);
            }
        }
        assert_eq!(
            (d.depth(), d.dialog().is_some()),
            (depth, dialog),
            "{steps:?}"
        );
        closed_to_login(&fake, &mut d, &app);
    }
}

fn short_run(clipped: serde_json::Value) -> AutomationRun {
    serde_json::from_value(json!({
        "id": "r1", "jobId": "j1", "startedAtMs": 1, "status": "ok",
        "output": "All good.", "clipped": clipped,
    }))
    .unwrap()
}

#[test]
fn a_run_the_server_clipped_says_the_rest_is_in_the_chat() {
    let mut whole = short_run(json!([]));
    assert!(!keep(&mut whole));
    let mut clipped = short_run(json!([{"path": "/warnings/0", "chars": 9000}]));
    assert!(
        keep(&mut clipped),
        "a short answer can still have lost a warning"
    );
    assert_eq!(clipped.output.as_deref(), Some("All good."));
}

#[test]
fn an_answer_clipped_in_ascii_keeps_its_end() {
    // The server's marker, as `clip_text` writes it, with the most digits a
    // run's length can have.
    let half = CLIP / 2;
    let answer = format!(
        "{}\n\n\u{2026} [{} characters truncated] \u{2026}\n\n{}",
        "a".repeat(half),
        u64::MAX,
        "z".repeat(CLIP - half),
    );
    let mut run = short_run(json!([{"path": "/output", "chars": 1_000_000}]));
    run.output = Some(answer.clone());
    assert!(keep(&mut run));
    assert_eq!(
        run.output.as_deref(),
        Some(answer.as_str()),
        "{} of {KEPT}",
        answer.len()
    );

    // Past what the list keeps, the end is cut here.
    let mut long = short_run(json!([]));
    long.output = Some("b".repeat(KEPT + 1));
    assert!(keep(&mut long));
    assert_eq!(long.output.map(|o| o.len()), Some(KEPT));
}
