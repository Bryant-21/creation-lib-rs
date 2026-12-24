mod common;
mod runtime_support;
mod controller_support;
mod agent_support;

use mod_manager::agent::Step;
use controller_support::message;
use agent_support::library_fixture;

fn steps(text: &str) -> Vec<Step> {
    Step::parse_all(text).unwrap()
}

#[test]
fn mutations_need_apply_and_nothing_runs_before_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, root) = library_fixture(dir.path());
    let plan = steps(r#"[{"action":"profiles"},{"action":"create_profile","args":["Second"]}]"#);
    let error = message(agent.workflow(&root, "Default", "", &plan, false));
    assert!(error.contains("--apply"), "{error}");
    let created = agent.workflow(&root, "Default", "", &plan, true).unwrap();
    assert_eq!(created["results"].as_array().unwrap().len(), 2);
    let profiles = agent.workflow(&root, "Default", "", &steps(r#"[{"action":"profiles"}]"#), false).unwrap();
    assert!(profiles.to_string().contains("Second"));
}

#[test]
fn bad_requests_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, root) = library_fixture(dir.path());
    assert!(message(agent.workflow(&root, "Default", "", &[], true)).contains("1 to 64"));
    let unknown = message(agent.workflow(&root, "Default", "", &steps(r#"[{"action":"nope"}]"#), true));
    assert!(unknown.contains("nope"), "{unknown}");
    assert!(Step::parse_all(r#"{"action":"mods"}"#).is_err());
    assert!(Step::parse_all(r#"[{"action":"mods","args":"x"}]"#).is_err());
}
