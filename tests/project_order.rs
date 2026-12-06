//! Owner ordering is shared presentation; IDs, sessions and unrelated state survive.
use pctl::{
    Core, Registry,
    action::{Action, Actor, do_action},
    bridge,
};
use serde_json::{Value, json};

fn world() -> (tempfile::TempDir, Core, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().join("s"), "/no-tmux".into()).unwrap();
    let ids = ["alpha", "beta", "Environment"]
        .iter()
        .map(|name| core.register_project(name, dir.path()).unwrap().id)
        .collect();
    (dir, core, ids)
}
fn names(core: &Core) -> Vec<String> {
    core.registry()
        .unwrap()
        .projects
        .into_iter()
        .map(|p| p.name)
        .collect()
}
fn seed(core: &Core, names: &[&str]) -> Value {
    bridge::act(core, &json!({"action":"project_order","legacy":names})).unwrap()
}

#[test]
fn empty_and_stale_defaults_do_not_claim_order_but_a_later_viewer_seeds_once() {
    let (_dir, core, ids) = world();
    seed(&core, &[]);
    seed(&core, &["deleted"]);
    assert!(!core.registry().unwrap().project_ordered);
    assert!(
        serde_json::to_value(core.registry().unwrap())
            .unwrap()
            .get("project_ordered")
            .is_none(),
        "default snapshot bytes keep the old field set"
    );
    seed(&core, &["deleted", "Environment", "beta", "Environment"]);
    assert_eq!(names(&core), ["Environment", "beta", "alpha"]);
    seed(&core, &["alpha", "beta", "Environment"]);
    assert_eq!(names(&core), ["Environment", "beta", "alpha"]);
    core.order_project(Some(&ids[0]), true, &["alpha".into()])
        .unwrap();
    assert_eq!(
        names(&core),
        ["Environment", "alpha", "beta"],
        "an explicit new move wins, applied to fresh owner state"
    );
}

#[test]
fn relative_moves_keep_identity_new_projects_and_unrelated_registry_bytes() {
    let (_dir, core, ids) = world();
    let before = serde_json::to_value(core.registry().unwrap()).unwrap();
    bridge::act(
        &core,
        &json!({"action":"project_order","project_id":ids[2],"up":true}),
    )
    .unwrap();
    bridge::act(
        &core,
        &json!({"action":"project_order","project_id":ids[2],"up":true}),
    )
    .unwrap();
    let mut after = serde_json::to_value(core.registry().unwrap()).unwrap();
    after["projects"] = before["projects"].clone();
    after.as_object_mut().unwrap().remove("project_ordered");
    assert_eq!(before, after);
    core.rename_project(&ids[2], "renamed").unwrap();
    let new = core.register_project("new", &core.state).unwrap();
    core.remove_project(&ids[1]).unwrap();
    assert_eq!(names(&core), ["renamed", "alpha", "new"]);
    assert_eq!(core.registry().unwrap().projects[0].id, ids[2]);
    assert_eq!(core.registry().unwrap().projects[2].id, new.id);
    let bytes = std::fs::read(core.state.join("registry.json")).unwrap();
    assert!(core.order_project(Some("deleted-id"), true, &[]).is_err());
    assert_eq!(
        bytes,
        std::fs::read(core.state.join("registry.json")).unwrap()
    );
}

#[test]
fn duplicate_names_are_not_migrated_and_owner_names_do_not_cross() {
    let (_dir, core, _) = world();
    core.register_project("alpha", &core.state).unwrap();
    let before = std::fs::read(core.state.join("registry.json")).unwrap();
    assert!(
        bridge::act(
            &core,
            &json!({"action":"project_order","legacy":["Environment","alpha","deleted"]})
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read(core.state.join("registry.json")).unwrap(),
        before
    );
    assert!(
        !core.registry().unwrap().project_ordered,
        "ambiguous names cannot seed rank"
    );
    let (_other, owner, _) = world();
    seed(&owner, &["Environment", "beta"]);
    assert_eq!(names(&core), ["alpha", "beta", "Environment", "alpha"]);
    assert_eq!(names(&owner), ["Environment", "beta", "alpha"]);
}

#[test]
fn concurrent_relative_moves_use_the_fresh_locked_vector() {
    let (_dir, core, ids) = world();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                core.order_project(Some(&ids[2]), true, &[]).unwrap();
            });
        }
    });
    assert_eq!(names(&core), ["Environment", "alpha", "beta"]);
}

#[test]
fn bridge_validates_external_types_and_current_callers_can_order_projects() {
    let (_dir, core, ids) = world();
    for req in [
        json!({"action":"project_order","project_id":12}),
        json!({"action":"project_order","legacy":"bad"}),
        json!({"action":"project_order","up":"true"}),
    ] {
        assert!(bridge::act(&core, &req).is_err());
    }
    let agent = core
        .register_agent(
            &ids[0],
            "worker",
            &core.state,
            vec!["bash".into()],
            "generic",
        )
        .unwrap();
    let before = core.registry().unwrap();
    for actor in [
        Actor::Shell,
        Actor::Agent { id: agent.id },
        Actor::Auto { rule: "test" },
    ] {
        do_action(
            &core,
            &actor,
            Action::ProjectOrder {
                project: Some(ids[2].clone()),
                up: true,
                legacy: vec![],
            },
        )
        .into_result()
        .unwrap();
    }
    let after = core.registry().unwrap();
    assert_eq!(names(&core), ["Environment", "alpha", "beta"]);
    assert_eq!(before.agents, after.agents);
    assert_eq!(before.runs, after.runs);
}

#[test]
fn old_registry_roundtrips_without_a_new_default_field() {
    let old = json!({"schema_version":1,"server_instance":"old","projects":[],"agents":[],"runs":[],"future":{"kept":true}});
    let registry: Registry = serde_json::from_value(old.clone()).unwrap();
    assert!(!registry.project_ordered);
    assert_eq!(serde_json::to_value(registry).unwrap(), old);
}
