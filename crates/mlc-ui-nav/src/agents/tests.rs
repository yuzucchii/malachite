use super::model::*;
use crate::tree::tests::fixture;
use mlc_protocol::*;
use serde_json::Value;
use std::path::PathBuf;

#[test]
fn ordering_and_scope() {
    let mut f = fixture();
    let base = f.state.agents[&f.agent].clone();
    let mk = |name: &str, state: AgentState, created: u64, category: CategoryId| {
        let mut a = base.clone();
        a.id = AgentId::new();
        a.spec.name = name.into();
        a.state = state;
        a.created_ms = created;
        a.category = category;
        a
    };
    let stopped = mk("Stopped", AgentState::Stopped, 1, f.cat_a);
    let failed = mk("Failed", AgentState::Failed { error: "x".into() }, 2, f.cat_a);
    let idle = mk("Idle", AgentState::Idle, 3, f.cat_a);
    let other = mk("Other", AgentState::Idle, 4, f.cat_b);
    for a in [&stopped, &failed, &idle, &other] {
        f.state.upsert_agent(a.clone());
    }
    let names = |v: Vec<&AgentInfo>| v.into_iter().map(|a| a.spec.name.clone()).collect::<Vec<_>>();
    // Nothing selected → project scope shows everything.
    f.state.select_category(None);
    assert_eq!(
        names(agents_for_panel(&f.state, AgentScope::Project)),
        vec!["Failed", "Atlas", "Idle", "Other", "Stopped"]
    );
    f.state.select_category(Some(f.cat_a));
    assert_eq!(
        names(agents_for_panel(&f.state, AgentScope::Project)),
        vec!["Failed", "Atlas", "Idle", "Stopped"]
    );
    assert_eq!(agents_for_panel(&f.state, AgentScope::All).len(), 5);
    assert_eq!(names(agents_for_panel(&f.state, AgentScope::Pinned(f.cat_b))), vec!["Other"]);

    // A pending permission puts its agent first.
    let perm = PermissionRequest {
        id: PermissionId::new(),
        agent: idle.id,
        category: f.cat_a,
        subject: PermissionSubject::Command {
            command: "cargo publish".into(),
            cwd: PathBuf::from("/w"),
        },
        reason: "unknown".into(),
        signature: "cargo publish".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 9,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    };
    f.state.set_permissions(None, vec![perm]);
    assert_eq!(names(agents_for_panel(&f.state, AgentScope::Project))[0], "Idle");
}

#[test]
fn cross_project_search_and_filters() {
    let mut f = fixture();
    let mut other = f.state.agents[&f.agent].clone();
    other.id = AgentId::new();
    other.spec.name = "Beryl".into();
    other.state = AgentState::Stopped;
    other.created_ms += 1;
    f.state.upsert_agent(other.clone());
    f.state.models.insert(
        0,
        ModelInfo {
            provider: other.spec.provider.clone(),
            id: other.spec.model.clone(),
            display_name: "Deep Orbit".into(),
            context_window: 100_000,
            supports_reasoning: true,
            caps: Default::default(),
        },
    );
    let pending = requests(&f.state);
    let search = |query: &str, filter, sort| {
        panel_agents(&f.state, AgentScope::All, query, filter, sort, &pending)
            .into_iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        search("GPT alpha #general", AgentFilter::Live, AgentSort::Name),
        vec![f.agent]
    );
    assert_eq!(search("deep orbit", AgentFilter::Live, AgentSort::Name), vec![f.agent]);
    assert_eq!(search("@Atlas #general", AgentFilter::All, AgentSort::Name), vec![f.agent]);
    assert_eq!(search("#general @ber", AgentFilter::All, AgentSort::Name), vec![other.id]);
    assert_eq!(
        search("agent/atlas", AgentFilter::All, AgentSort::Name),
        vec![f.agent, other.id]
    );
    assert_eq!(search("", AgentFilter::Stopped, AgentSort::Activity), vec![other.id]);
    assert_eq!(search("", AgentFilter::All, AgentSort::Newest), vec![other.id, f.agent]);
    assert!(search("", AgentFilter::Review, AgentSort::Name).is_empty());
}

#[test]
fn summaries() {
    assert_eq!(
        permission_summary(&PermissionSubject::Command {
            command: "ls".into(),
            cwd: PathBuf::new()
        }),
        "$ ls"
    );
    assert_eq!(
        permission_summary(&PermissionSubject::Network { host: "x.ai".into() }),
        "network access to x.ai"
    );
    assert_eq!(
        permission_summary(&PermissionSubject::Tool {
            name: "t".into(),
            input: Value::Null
        }),
        "use tool t"
    );
    assert_eq!(
        permission_summary(&PermissionSubject::WriteOutside {
            path: PathBuf::from("/etc/x")
        }),
        "write /etc/x"
    );
}

#[test]
fn group_headings_follow_sort_without_consuming_keyboard_positions() {
    let mut f = fixture();
    f.state.agents.get_mut(&f.agent).unwrap().state = AgentState::Idle;
    let mut a = f.state.agents[&f.agent].clone();
    a.id = AgentId::new();
    a.state = AgentState::Idle;
    f.state.upsert_agent(a);
    let sorted = agents_for_panel(&f.state, AgentScope::All);
    let pending = requests(&f.state);
    let rows = PanelRow::collect(&sorted, &pending, AgentSort::Activity);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].section, Some(("Available", 2)));
    assert_eq!(rows[1].section, None);
    for sort in [AgentSort::Name, AgentSort::Newest] {
        let flat = PanelRow::collect(&sorted, &pending, sort);
        assert_eq!(flat[0].section, Some(("Agents", 2)));
        assert_eq!(flat[1].section, None);
    }
}

#[test]
fn offscreen_agents_can_be_selected_without_a_page_boundary() {
    assert_eq!(next_index("down", false, false, 15, 284), Some(16));
    assert_eq!(next_index("up", false, false, 0, 284), Some(283));
    assert_eq!(next_index("pagedown", false, false, 280, 284), Some(283));
    assert_eq!(next_index("end", true, false, 1, 284), Some(283));
    assert_eq!(next_index("down", false, false, 0, 0), None);
    assert_eq!(next_index("left", false, false, 2, 284), None);
}

#[test]
fn home_and_end_respect_the_search_caret() {
    for (key, boundary) in [("home", 0), ("end", 19)] {
        assert_eq!(next_index(key, false, false, 7, 20), Some(boundary));
        assert_eq!(next_index(key, false, true, 7, 20), None);
        assert_eq!(next_index(key, true, true, 7, 20), Some(boundary));
    }
}
