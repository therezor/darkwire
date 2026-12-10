use darkwire_cardputer::app::{App, Memory};
use darkwire_cardputer::pages::jobs::Jobs;
use darkwire_protocol::ws::RunningJob;
use gh0st_app::testing::Driver;
use serde_json::json;

#[test]
fn jobs_and_none_fit_both_screens() {
    let running = json!([
        {"id": "a", "label": "npm test -- --watch=false --reporter=dot", "startedAtMs": 1},
        {"id": "b", "label": "cargo build", "startedAtMs": App::wall_ms() - 125_000},
    ]);
    for jobs in [running, json!([])] {
        for h in [170, 240] {
            let app = App::new(Box::new(Memory::default())).shared();
            app.borrow_mut().store.open("s1");
            app.borrow_mut().store.jobs =
                serde_json::from_value::<Vec<RunningJob>>(jobs.clone()).unwrap();
            let mut d = Driver::sized(Jobs::new(app), 320, h);
            d.frame();
            assert_eq!(d.lint(), Vec::<String>::new(), "at 320x{h}: {jobs}");
        }
    }
}
