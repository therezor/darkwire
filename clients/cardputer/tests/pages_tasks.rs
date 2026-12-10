use darkwire_cardputer::app::{App, Memory, Shared};
use darkwire_cardputer::pages::chat::Chat;
use darkwire_cardputer::pages::tasks::Tasks;
use darkwire_protocol::tasks::TaskItem;
use gh0st_app::testing::Driver;
use serde_json::json;

fn app(tasks: &serde_json::Value) -> Shared {
    let app = App::new(Box::new(Memory::default())).shared();
    let mut a = app.borrow_mut();
    a.store.open("s1");
    a.store.tasks = serde_json::from_value::<Vec<TaskItem>>(tasks.clone()).unwrap();
    drop(a);
    app
}

#[test]
fn a_plan_and_no_plan_fit_both_screens() {
    let plan = json!([
        {"text": "Read the failing test", "status": "done"},
        {"text": "Find where the clip is lost", "status": "doing"},
        {"text": "Write the fix and a test that pins it", "status": "todo"},
    ]);
    for tasks in [plan, json!([])] {
        for h in [170, 240] {
            let mut d = Driver::sized(Tasks::new(app(&tasks)), 320, h);
            d.frame();
            assert_eq!(d.lint(), Vec::<String>::new(), "at 320x{h}: {tasks}");
        }
    }
}

#[test]
fn the_chat_opens_the_plan_only_when_there_is_one() {
    for (tasks, depth) in [
        (json!([{"text": "Read", "status": "todo"}]), 2),
        (json!([]), 1),
    ] {
        let app = app(&tasks);
        let mut d = Driver::sized(Chat::new(app.clone(), "First"), 320, 170);
        d.frame();
        assert_eq!(d.lint(), Vec::<String>::new());
        d.keys("t");
        assert_eq!(d.depth(), depth, "{tasks}");
    }
}
