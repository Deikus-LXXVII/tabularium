use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::PathBuf;
use tabularium::config::DbSource;
use tabularium::delegation::{
    self, classify_parent_delegations, DelegationFacts, DelegationOutcome, ParentFacts, ParentMessage,
};
use tabularium::mirror::{self, RunOptions};
use tabularium::catalog;

const NOW_ISO: &str = "2026-12-16T12:00:00Z";

fn route(letter: char) -> String {
    format!("rt_{}", letter.to_string().repeat(26))
}

struct SourceFixture {
    _tmp: tempfile::TempDir,
    db: PathBuf,
    root: PathBuf,
}

fn source_fixture() -> SourceFixture {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("statev2.sqlite");
    let con = Connection::open(&db).unwrap();
    con.execute_batch(
        "create table projection_projects(project_id text primary key, title text, workspace_root text, created_at text, updated_at text, deleted_at text);
         create table orchestration_v2_projection_threads(thread_id text primary key, project_id text, title text, default_provider text, provider_instance_id text, runtime_mode text, interaction_mode text, branch text, worktree_path text, payload_json text, created_at text, updated_at text, archived_at text, deleted_at text);
         create table orchestration_v2_projection_runs(run_id text primary key, thread_id text, provider_instance_id text, status text, payload_json text, requested_at text, completed_at text, ordinal int);
         create table orchestration_v2_projection_messages(message_id text primary key, thread_id text, run_id text, role text, payload_json text, created_at text, updated_at text);
         create table orchestration_v2_projection_turn_items(turn_item_id text primary key, thread_id text, run_id text, type text, status text, payload_json text, updated_at text);
         create table orchestration_v2_projection_subagents(subagent_id text primary key, thread_id text, child_thread_id text, run_id text, provider text, status text, started_at text, completed_at text, payload_json text);
         insert into projection_projects values('p1','DemoProject','/workspace/demo','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z',null);
         insert into orchestration_v2_projection_threads values('parent','p1','Parent','demo','pi1','auto','default','main',null,'{}','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z',null,null);",
    )
    .unwrap();
    let prompt = format!(
        "Route: {} role=reviewer task_kind=review\nAct as the implementer sub-agent for this task.\nUse the change-review skill.",
        route('a')
    );
    con.execute(
        "insert into orchestration_v2_projection_subagents values('sub1','parent','child1','run1','cursor','completed','2026-12-01T10:00:00Z','2026-12-01T10:10:00Z',?)",
        [json!({"prompt": prompt, "title": "Review the collector", "model": "grok-4.7"}).to_string()],
    )
    .unwrap();
    con.execute(
        "insert into orchestration_v2_projection_subagents values('sub2','parent','child2','run2','cursor','completed','2026-12-01T11:00:00Z','2026-12-01T11:10:00Z',?)",
        [json!({"prompt": "Act as the explorer sub-agent. no route here", "title": "Explore", "model": "grok-4.7"}).to_string()],
    )
    .unwrap();
    con.execute(
        "insert into orchestration_v2_projection_turn_items values('item1','parent','run0','subagent','completed',?,'2026-12-01T10:00:01Z')",
        [json!({"prompt": format!("Brief for {}", route('a')), "title": "Review the collector", "childThreadId": "child1"}).to_string()],
    )
    .unwrap();
    con.execute(
        "insert into orchestration_v2_projection_turn_items values('item2','parent','run0','dynamic_tool','completed',?,'2026-12-01T10:00:02Z')",
        [json!({"toolName": "t3-code.delegate_task", "input": {"task": format!("Use {} for routing", route('b'))}}).to_string()],
    )
    .unwrap();
    con.execute(
        "insert into orchestration_v2_projection_turn_items values('item3','parent','run0','dynamic_tool','completed',?,'2026-12-01T10:00:03Z')",
        [json!({"toolName": "Bash", "input": {"command": format!("echo {}", route('c'))}}).to_string()],
    )
    .unwrap();
    drop(con);
    SourceFixture { root: tmp.path().join("archive"), db, _tmp: tmp }
}

fn archive_run(fixture: &SourceFixture) -> Value {
    let opts = RunOptions {
        file_sources: Vec::new(),
        db_sources: vec![DbSource::new("t3code", &fixture.db, &["projection_*", "orchestration_v2_projection_*"])],
        update_catalog: true,
        redact_ingest: true,
    };
    mirror::run(&fixture.root, &opts).unwrap_or_else(|err| panic!("run failed: {err}"))
}

#[test]
fn route_record_gives_route_id_and_role_before_prompt_heuristic() {
    let record = delegation::parse_route_record(&format!("Route: {} role=Reviewer task_kind=review\nrest", route('a'))).unwrap();
    assert_eq!(record.route_id, route('a'));
    assert_eq!(record.role.as_deref(), Some("reviewer"));
    assert_eq!(record.task_kind.as_deref(), Some("review"));

    let json_record = delegation::parse_route_record(&format!("{{\"route_id\":\"{}\",\"role\":\"implementer\"}}", route('d'))).unwrap();
    assert_eq!(json_record.role.as_deref(), Some("implementer"));

    let bare = delegation::parse_route_record(&format!("please track {} carefully", route('e'))).unwrap();
    assert_eq!(bare.role, None);
    assert_eq!(delegation::role_for_prompt("Act as the explorer sub-agent."), "explorer");
    assert_eq!(delegation::role_for_prompt(&format!("{} role=judge\nAct as the explorer sub-agent.", route('f'))), "judge");
}

#[test]
fn route_id_pattern_rejects_near_misses() {
    assert_eq!(delegation::extract_route_id(&format!("x {} y", route('g'))), Some(route('g')));
    assert_eq!(delegation::extract_route_id("rt_short"), None);
    assert_eq!(delegation::extract_route_id(&format!("{}x", route('h'))), None);
    assert_eq!(delegation::extract_route_id(&format!("xrt_{}", "i".repeat(26))), None);
    assert_eq!(delegation::extract_route_id(&format!("RT_{}", "j".repeat(26))), None);
}

#[test]
fn archive_sync_stores_route_id_on_subagents_and_delegation_actions() {
    let fixture = source_fixture();
    let stats = archive_run(&fixture);
    assert!(stats["catalog"]["delegations"].as_i64().unwrap() >= 2);
    let cat = Connection::open(fixture.root.join("catalog.sqlite")).unwrap();
    let route_of_subagent = |id: &str| -> Option<String> {
        cat.query_row("select route_id from subagents where subagent_id=?", [id], |row| row.get(0)).unwrap()
    };
    let role_of_subagent = |id: &str| -> String {
        cat.query_row("select role from subagents where subagent_id=?", [id], |row| row.get(0)).unwrap()
    };
    assert_eq!(route_of_subagent("sub1"), Some(route('a')));
    assert_eq!(role_of_subagent("sub1"), "reviewer");
    assert_eq!(route_of_subagent("sub2"), None);
    assert_eq!(role_of_subagent("sub2"), "explorer");
    let route_of_action = |id: &str| -> Option<String> {
        cat.query_row("select route_id from actions where item_id=?", [id], |row| row.get(0)).unwrap()
    };
    assert_eq!(route_of_action("item1"), Some(route('a')));
    assert_eq!(route_of_action("item2"), Some(route('b')));
    assert_eq!(route_of_action("item3"), None);
}

struct CatalogFixture {
    _tmp: tempfile::TempDir,
    cat: Connection,
}

fn catalog_fixture() -> CatalogFixture {
    let tmp = tempfile::tempdir().unwrap();
    let cat = catalog::open_catalog(tmp.path()).unwrap();
    cat.execute("insert into projects(project_id, title) values('proj1', 'SecretProjectName')", []).unwrap();
    cat.execute(
        "insert into threads(thread_id, project_id, title, default_provider, model, branch, worktree_path, created_at, updated_at)
         values('parent', 'proj1', 'Parent', 'claudeAgent', 'claude-opus-5-5', 'main', null, '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z')",
        [],
    )
    .unwrap();
    CatalogFixture { _tmp: tmp, cat }
}

struct ChildSpec<'a> {
    id: &'a str,
    title: &'a str,
    role: &'a str,
    route: Option<String>,
    status: &'a str,
    started: &'a str,
    completed: &'a str,
    worktree: Option<&'a str>,
    assistant_reply: bool,
    error_text: Option<&'a str>,
    brief_extra: &'a str,
}

impl CatalogFixture {
    fn add_child(&self, spec: &ChildSpec) {
        let child_thread = format!("thread:delegated-task:{}", spec.id);
        self.cat
            .execute(
                "insert into threads(thread_id, project_id, title, default_provider, model, branch, worktree_path, parent_thread_id, created_at, updated_at)
                 values(?, 'proj1', ?, 'cursor', 'grok-4.7', null, ?, 'parent', ?, ?)",
                rusqlite::params![child_thread, spec.title, spec.worktree, spec.started, spec.completed],
            )
            .unwrap();
        self.cat
            .execute(
                "insert into subagents(subagent_id, parent_thread_id, child_thread_id, provider, model, role, route_id, status, started_at, completed_at, duration_sec, title)
                 values(?, 'parent', ?, 'cursor', 'grok-4.7', ?, ?, ?, ?, ?, 120.0, ?)",
                rusqlite::params![spec.id, child_thread, spec.role, spec.route, spec.status, spec.started, spec.completed, spec.title],
            )
            .unwrap();
        self.cat
            .execute(
                "insert into messages(message_id, thread_id, role, created_at, text_len, text) values(?, ?, 'user', ?, 10, ?)",
                rusqlite::params![format!("{}-brief", spec.id), child_thread, spec.started, format!("brief {}", spec.brief_extra)],
            )
            .unwrap();
        if spec.assistant_reply {
            self.cat
                .execute(
                    "insert into messages(message_id, thread_id, role, created_at, text_len, text) values(?, ?, 'assistant', ?, 10, 'done')",
                    rusqlite::params![format!("{}-reply", spec.id), child_thread, spec.completed],
                )
                .unwrap();
        }
        if let Some(error_text) = spec.error_text {
            self.cat
                .execute(
                    "insert into actions(item_id, thread_id, type, output_preview, summary) values(?, ?, 'error', ?, ?)",
                    rusqlite::params![format!("{}-error", spec.id), child_thread, error_text, error_text],
                )
                .unwrap();
        }
    }

    fn parent_message(&self, id: &str, role: &str, created_at: &str, text: &str) {
        self.cat
            .execute(
                "insert into messages(message_id, thread_id, role, created_at, text_len, text) values(?, 'parent', ?, ?, ?, ?)",
                rusqlite::params![id, role, created_at, text.len() as i64, text],
            )
            .unwrap();
    }

    fn outcome_of(&self, id: &str) -> (String, i64) {
        self.cat
            .query_row("select outcome, retry_count from delegations where delegation_id=?", [id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
    }
}

fn plain_child<'a>(id: &'a str, title: &'a str, started: &'a str, completed: &'a str) -> ChildSpec<'a> {
    ChildSpec {
        id,
        title,
        role: "implementer",
        route: None,
        status: "completed",
        started,
        completed,
        worktree: None,
        assistant_reply: true,
        error_text: None,
        brief_extra: "",
    }
}

#[test]
fn fixture_threads_produce_every_outcome_class() {
    let fixture = catalog_fixture();
    fixture.add_child(&ChildSpec { route: Some(route('a')), ..plain_child("accepted", "Add collector", "2026-12-01T10:00:00Z", "2026-12-01T10:20:00Z") });
    fixture.add_child(&ChildSpec {
        worktree: Some("/wt/feature"),
        route: Some(route('b')),
        ..plain_child("reworked", "Add outcome endpoint", "2026-12-02T10:00:00Z", "2026-12-02T10:20:00Z")
    });
    fixture.add_child(&ChildSpec {
        worktree: Some("/wt/feature"),
        route: Some(route('c')),
        ..plain_child("fixer", "Fix outcome endpoint review findings", "2026-12-02T12:00:00Z", "2026-12-02T12:20:00Z")
    });
    fixture.add_child(&ChildSpec { route: Some(route('d')), ..plain_child("rejected", "Rewrite parser", "2026-12-03T10:00:00Z", "2026-12-03T10:20:00Z") });
    fixture.add_child(&ChildSpec {
        status: "failed",
        assistant_reply: false,
        error_text: Some("401 Unauthorized: token expired"),
        route: Some(route('e')),
        ..plain_child("infra", "Tune ranking", "2026-12-04T10:00:00Z", "2026-12-04T10:00:05Z")
    });
    fixture.add_child(&ChildSpec {
        status: "running",
        assistant_reply: false,
        route: Some(route('f')),
        ..plain_child("running", "Long job", "2026-12-05T10:00:00Z", "2026-12-05T10:00:00Z")
    });
    fixture.add_child(&ChildSpec {
        status: "failed",
        error_text: Some("assertion failed in tool call"),
        route: Some(route('g')),
        ..plain_child("crashed", "Odd crash", "2026-12-06T10:00:00Z", "2026-12-06T10:20:00Z")
    });
    fixture.parent_message("pm1", "assistant", "2026-12-03T11:00:00Z", &format!("Discarding the output of {}: it rewrote the wrong module.", route('d')));

    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();

    assert_eq!(fixture.outcome_of("accepted"), ("accepted".to_string(), 0));
    assert_eq!(fixture.outcome_of("reworked").0, "rework_required");
    assert_eq!(fixture.outcome_of("fixer"), ("accepted".to_string(), 1));
    assert_eq!(fixture.outcome_of("rejected").0, "rejected");
    assert_eq!(fixture.outcome_of("infra").0, "infrastructure_failure");
    assert_eq!(fixture.outcome_of("running").0, "unknown");
    assert_eq!(fixture.outcome_of("crashed").0, "unknown");

    let route_id: Option<String> = fixture
        .cat
        .query_row("select route_id from delegations where delegation_id='accepted'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(route_id, Some(route('a')));
}

#[test]
fn delegated_task_thread_without_subagent_row_is_classified_with_route_record_from_its_brief() {
    let fixture = catalog_fixture();
    let child_thread = "thread:delegated-task:orphan";
    fixture
        .cat
        .execute(
            "insert into threads(thread_id, project_id, title, default_provider, model, parent_thread_id, created_at, updated_at)
             values(?, 'proj1', 'Review diff', 'cursor', 'grok-4.7', 'parent', '2026-12-01T10:00:00Z', '2026-12-01T10:05:00Z')",
            [child_thread],
        )
        .unwrap();
    fixture
        .cat
        .execute(
            "insert into messages(message_id, thread_id, role, created_at, text_len, text) values('o1', ?, 'user', '2026-12-01T10:00:00Z', 5, ?)",
            rusqlite::params![child_thread, format!("Route: {} role=reviewer task_kind=review\nUse the change-review skill.", route('k'))],
        )
        .unwrap();
    fixture
        .cat
        .execute(
            "insert into messages(message_id, thread_id, role, created_at, text_len, text) values('o2', ?, 'assistant', '2026-12-01T10:05:00Z', 5, 'findings')",
            [child_thread],
        )
        .unwrap();
    fixture
        .cat
        .execute("insert into runs(run_id, thread_id, ordinal, status, duration_sec) values('orun', ?, 1, 'completed', 300.0)", [child_thread])
        .unwrap();
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    let (route_id, role, task_kind, outcome, duration): (String, String, String, String, f64) = fixture
        .cat
        .query_row(
            "select route_id, role, task_kind, outcome, duration_sec from delegations where delegation_id=?",
            [child_thread],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .unwrap();
    assert_eq!(route_id, route('k'));
    assert_eq!(role, "reviewer");
    assert_eq!(task_kind, "review");
    assert_eq!(outcome, "accepted");
    assert_eq!(duration, 300.0);
}

fn facts(id: &str, role: &str, title: &str, started: &str) -> DelegationFacts {
    DelegationFacts {
        delegation_id: id.to_string(),
        parent_thread_id: "parent".to_string(),
        role: role.to_string(),
        provider: "cursor".to_string(),
        model: "grok-4.7".to_string(),
        title: title.to_string(),
        status: "completed".to_string(),
        started_at: started.to_string(),
        completed_at: started.to_string(),
        has_assistant_output: true,
        ..Default::default()
    }
}

fn epoch(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso).unwrap().timestamp()
}

fn outcome_map(records: Vec<delegation::DelegationRecord>) -> std::collections::HashMap<String, DelegationOutcome> {
    records.into_iter().map(|record| (record.facts.delegation_id, record.outcome)).collect()
}

#[test]
fn fresh_completion_stays_unknown_until_the_parent_moves_on_or_time_passes() {
    let fresh = facts("fresh", "implementer", "Add thing", "2026-12-16T11:50:00Z");
    let now = epoch(NOW_ISO);
    let quiet = classify_parent_delegations(vec![fresh.clone()], &ParentFacts::default(), now);
    assert_eq!(quiet[0].outcome, DelegationOutcome::Unknown);

    let moved_on = ParentFacts {
        messages: vec![ParentMessage { created_at: "2026-12-16T11:55:00Z".into(), text: "thanks, next step".into() }],
        ..Default::default()
    };
    let after_message = classify_parent_delegations(vec![fresh.clone()], &moved_on, now);
    assert_eq!(after_message[0].outcome, DelegationOutcome::Accepted);

    let later = classify_parent_delegations(vec![fresh], &ParentFacts::default(), now + 7200);
    assert_eq!(later[0].outcome, DelegationOutcome::Accepted);
}

#[test]
fn reviewing_work_is_not_rework_but_redoing_it_is() {
    let now = epoch(NOW_ISO);
    let mut implementer = facts("impl", "implementer", "Build exporter", "2026-12-01T10:00:00Z");
    implementer.route_id = Some(route('a'));
    implementer.worktree_path = Some("/wt/exporter".into());
    let mut reviewer = facts("review", "reviewer", "Review exporter", "2026-12-01T11:00:00Z");
    reviewer.worktree_path = Some("/wt/exporter".into());
    reviewer.brief_references = vec![route('a')];
    let reviewed = outcome_map(classify_parent_delegations(vec![implementer.clone(), reviewer.clone()], &ParentFacts::default(), now));
    assert_eq!(reviewed["impl"], DelegationOutcome::Accepted);
    assert_eq!(reviewed["review"], DelegationOutcome::Accepted);

    let mut redo = facts("redo", "implementer", "Build exporter again", "2026-12-01T12:00:00Z");
    redo.worktree_path = Some("/wt/exporter".into());
    let redone = classify_parent_delegations(vec![implementer, reviewer, redo], &ParentFacts::default(), now);
    let by_id = outcome_map(redone.clone());
    assert_eq!(by_id["impl"], DelegationOutcome::ReworkRequired);
    assert_eq!(by_id["review"], DelegationOutcome::Accepted);
    assert_eq!(redone.iter().find(|record| record.facts.delegation_id == "redo").unwrap().retry_count, 1);
}

#[test]
fn shared_default_branch_or_parent_checkout_is_not_rework() {
    let now = epoch(NOW_ISO);
    let mut first = facts("one", "implementer", "Part one", "2026-12-01T10:00:00Z");
    first.branch = Some("main".into());
    let mut second = facts("two", "implementer", "Part two", "2026-12-01T11:00:00Z");
    second.branch = Some("main".into());
    let outcomes = outcome_map(classify_parent_delegations(vec![first.clone(), second.clone()], &ParentFacts::default(), now));
    assert_eq!(outcomes["one"], DelegationOutcome::Accepted);

    first.worktree_path = Some("/parent/checkout".into());
    second.worktree_path = Some("/parent/checkout".into());
    let parent = ParentFacts { worktree_path: Some("/parent/checkout".into()), ..Default::default() };
    let outcomes = outcome_map(classify_parent_delegations(vec![first, second], &parent, now));
    assert_eq!(outcomes["one"], DelegationOutcome::Accepted);
}

#[test]
fn title_alone_marks_rework_only_when_it_names_the_earlier_task() {
    let now = epoch(NOW_ISO);
    let first = facts("one", "implementer", "Add pacing tiebreak", "2026-12-01T10:00:00Z");
    let related = facts("two", "reviewer", "Re-check: add pacing tiebreak", "2026-12-01T11:00:00Z");
    let outcomes = outcome_map(classify_parent_delegations(vec![first.clone(), related], &ParentFacts::default(), now));
    assert_eq!(outcomes["one"], DelegationOutcome::ReworkRequired);

    let unrelated = facts("three", "reviewer", "Fix unrelated flaky test", "2026-12-01T11:00:00Z");
    let outcomes = outcome_map(classify_parent_delegations(vec![first, unrelated], &ParentFacts::default(), now));
    assert_eq!(outcomes["one"], DelegationOutcome::Accepted);
}

#[test]
fn infrastructure_failure_needs_a_start_auth_quota_or_timeout_signature() {
    let now = epoch(NOW_ISO);
    let mut timed_out = facts("timeout", "implementer", "Slow", "2026-12-01T10:00:00Z");
    timed_out.status = "timed_out".into();
    let mut no_output = facts("silent", "implementer", "Silent", "2026-12-01T10:00:00Z");
    no_output.status = "failed".into();
    no_output.has_assistant_output = false;
    let mut quota = facts("quota", "implementer", "Quota", "2026-12-01T10:00:00Z");
    quota.status = "failed".into();
    quota.error_texts = vec!["429 rate limit exceeded".into()];
    let mut logic = facts("logic", "implementer", "Logic", "2026-12-01T10:00:00Z");
    logic.status = "failed".into();
    logic.error_texts = vec!["panic in generated code".into()];
    let outcomes = outcome_map(classify_parent_delegations(vec![timed_out, no_output, quota, logic], &ParentFacts::default(), now));
    assert_eq!(outcomes["timeout"], DelegationOutcome::InfrastructureFailure);
    assert_eq!(outcomes["silent"], DelegationOutcome::InfrastructureFailure);
    assert_eq!(outcomes["quota"], DelegationOutcome::InfrastructureFailure);
    assert_eq!(outcomes["logic"], DelegationOutcome::Unknown);
}

#[test]
fn negated_discard_does_not_reject() {
    let now = epoch(NOW_ISO);
    let mut delegation_facts = facts("one", "implementer", "Thing", "2026-12-01T10:00:00Z");
    delegation_facts.route_id = Some(route('a'));
    let parent = ParentFacts {
        messages: vec![ParentMessage {
            created_at: "2026-12-01T11:00:00Z".into(),
            text: format!("Not discarding {}, it is fine", route('a')),
        }],
        ..Default::default()
    };
    let outcomes = outcome_map(classify_parent_delegations(vec![delegation_facts], &parent, now));
    assert_eq!(outcomes["one"], DelegationOutcome::Accepted);
}

fn chunk_connection_from_catalog(cat: &Connection) -> Connection {
    let server_like = Connection::open_in_memory().unwrap();
    server_like
        .execute_batch(
            "create table chunks(seq integer primary key, chunk_id text, kind text, thread_id text, project_id text, project_title text,
                                 provider text, model text, created_at text, text text);",
        )
        .unwrap();
    let mut stmt = cat
        .prepare("select seq, chunk_id, kind, thread_id, project_id, project_title, provider, model, created_at, text from memory_chunks")
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, String>(9)?,
            ))
        })
        .unwrap();
    for row in rows {
        let row = row.unwrap();
        server_like
            .execute(
                "insert into chunks values(?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9],
            )
            .unwrap();
    }
    server_like
}

fn fresh_timestamp_fixture() -> CatalogFixture {
    let fixture = catalog_fixture();
    let now = chrono::Utc::now();
    let stamp = |minutes_ago: i64| (now - chrono::Duration::minutes(minutes_ago)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let started_a = stamp(60 * 30);
    let completed_a = stamp(60 * 29);
    let started_b = stamp(60 * 20);
    let completed_b = stamp(60 * 19);
    let started_c = stamp(60 * 10);
    let completed_c = stamp(60 * 9);
    fixture.add_child(&plain_child("ok1", "First task", &started_a, &completed_a));
    fixture.add_child(&ChildSpec { worktree: Some("/wt/x"), ..plain_child("redo1", "Second task", &started_b, &completed_b) });
    fixture.add_child(&ChildSpec { worktree: Some("/wt/x"), ..plain_child("redo2", "Second task redo", &started_c, &completed_c) });
    fixture
}

#[test]
fn aggregate_groups_by_role_provider_model_and_excludes_text_and_project_names() {
    let fixture = fresh_timestamp_fixture();
    let now_iso = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    delegation::index_delegations(&fixture.cat, &now_iso).unwrap();
    let server_like = chunk_connection_from_catalog(&fixture.cat);

    let report = delegation::routing_outcomes_on(&server_like, 30, "").unwrap();
    let groups = report["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group["role"], "implementer");
    assert_eq!(group["provider"], "cursor");
    assert_eq!(group["model"], "grok-4.7");
    assert_eq!(group["n"], 3);
    assert_eq!(group["accepted"], 2);
    assert_eq!(group["rework_required"], 1);
    assert_eq!(group["rejected"], 0);
    assert_eq!(group["infrastructure_failure"], 0);
    assert_eq!(group["unknown"], 0);
    assert_eq!(group["median_duration_sec"].as_f64(), Some(120.0));

    let rendered = serde_json::to_string(&report).unwrap();
    for forbidden in ["SecretProjectName", "proj1", "parent", "thread:delegated-task", "First task", "brief", "rt_"] {
        assert!(!rendered.contains(forbidden), "aggregate leaked {forbidden}: {rendered}");
    }
    assert!(report.get("project").is_none());
    let object_keys: Vec<&str> = group.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        object_keys,
        ["role", "provider", "model", "n", "accepted", "rework_required", "rejected", "infrastructure_failure", "unknown", "median_duration_sec"]
    );
}

#[test]
fn aggregate_project_filter_and_window() {
    let fixture = fresh_timestamp_fixture();
    let now_iso = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    delegation::index_delegations(&fixture.cat, &now_iso).unwrap();
    let server_like = chunk_connection_from_catalog(&fixture.cat);

    let named = delegation::routing_outcomes_on(&server_like, 30, "secretprojectname").unwrap();
    assert_eq!(named["groups"][0]["n"], 3);
    assert_eq!(named["project"], "secretprojectname");
    let other = delegation::routing_outcomes_on(&server_like, 30, "Other").unwrap();
    assert!(other["groups"].as_array().unwrap().is_empty());
    let last_day = delegation::routing_outcomes_on(&server_like, 1, "").unwrap();
    assert_eq!(last_day["groups"][0]["n"], 2);
}

#[test]
fn delegation_chunks_never_carry_prompt_text() {
    let fixture = catalog_fixture();
    fixture.add_child(&ChildSpec {
        brief_extra: "PRIVATE-BRIEF-MARKER",
        route: Some(route('a')),
        ..plain_child("one", "Add collector", "2026-12-01T10:00:00Z", "2026-12-01T10:20:00Z")
    });
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    let texts: Vec<String> = fixture
        .cat
        .prepare("select text from memory_chunks where kind='delegation_outcome'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(texts.len(), 1);
    assert!(!texts[0].contains("PRIVATE-BRIEF-MARKER"));
    assert!(!texts[0].contains("Add collector"));
    let parsed: Value = serde_json::from_str(&texts[0]).unwrap();
    assert_eq!(parsed["outcome"], "accepted");
    assert_eq!(parsed["route_id"], route('a'));
}

#[test]
fn reindex_updates_changed_outcome_and_drops_vanished_delegations() {
    let fixture = catalog_fixture();
    fixture.add_child(&plain_child("one", "Add collector", "2026-12-16T11:50:00Z", "2026-12-16T11:55:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("one").0, "unknown");
    delegation::index_delegations(&fixture.cat, "2026-12-16T14:00:00Z").unwrap();
    assert_eq!(fixture.outcome_of("one").0, "accepted");
    let chunk_outcome: String = fixture
        .cat
        .query_row("select json_extract(text, '$.outcome') from memory_chunks where kind='delegation_outcome'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunk_outcome, "accepted");
    fixture.cat.execute("delete from subagents", []).unwrap();
    fixture.cat.execute("delete from threads where thread_id like 'thread:delegated-task:%'", []).unwrap();
    delegation::index_delegations(&fixture.cat, "2026-12-16T14:00:00Z").unwrap();
    let remaining: i64 = fixture.cat.query_row("select count(*) from delegations", [], |row| row.get(0)).unwrap();
    assert_eq!(remaining, 0);
    let remaining_chunks: i64 =
        fixture.cat.query_row("select count(*) from memory_chunks where kind='delegation_outcome'", [], |row| row.get(0)).unwrap();
    assert_eq!(remaining_chunks, 0);
}
