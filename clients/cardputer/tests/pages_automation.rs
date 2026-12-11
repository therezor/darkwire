//! Automation from the list: its jobs, what each command asks the server,
//! a job's runs, and the chat a run names.

use darkwire_cardputer::app::Status;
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
        "GET /api/automation/jobs/j1/runs?limit=10&clip=4096&cursor=rc2",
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
