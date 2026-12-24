use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use tabularium::catalog;
use tabularium::config::DbSource;
use tabularium::delegation::{
    self, classify_parent_delegations, DelegationFacts, DelegationOutcome, ParentFacts, ParentMessage,
};
use tabularium::mirror::{self, RunOptions};
use tabularium::storage;

const NOW_ISO: &str = "2026-12-16T12:00:00Z";

fn route(letter: char) -> String {
    format!("rt_{}", letter.to_string().repeat(26))
}

fn header(letter: char, role: &str) -> String {
    format!("Route: {} role={role} task_kind=implementation", route(letter))
}

struct SourceFixture {
    _tmp: tempfile::TempDir,
    db: PathBuf,
    root: PathBuf,
}

fn insert_subagent(con: &Connection, id: &str, started: &str, completed: &str, prompt: &str) {
    con.execute(
        "insert into orchestration_v2_projection_subagents values(?,'parent',?,?,'cursor','completed',?,?,?)",
        rusqlite::params![
            id,
            format!("child-{id}"),
            format!("run-{id}"),
            started,
            completed,
            json!({"prompt": prompt, "title": id, "model": "grok-4.7"}).to_string()
        ],
    )
    .unwrap();
}

fn insert_turn_item(con: &Connection, id: &str, item_type: &str, payload: Value) {
    con.execute(
        "insert into orchestration_v2_projection_turn_items values(?,'parent','run0',?,'completed',?,'2026-12-01T10:00:01Z')",
        rusqlite::params![id, item_type, payload.to_string()],
    )
    .unwrap();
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
    insert_subagent(
        &con,
        "sub1",
        "2026-12-01T10:00:00Z",
        "2026-12-01T10:10:00Z",
        &format!("{}\nAct as the implementer sub-agent for this task.\nUse the change-review skill.", header('a', "review")),
    );
    insert_subagent(&con, "sub2", "2026-12-01T11:00:00Z", "2026-12-01T11:10:00Z", "Act as the explorer sub-agent. no route here");
    insert_subagent(
        &con,
        "sub3",
        "2026-12-01T12:00:00Z",
        "2026-12-01T12:10:00Z",
        "Act as the reviewer who must read the secret plan carefully and never stop talking",
    );
    insert_subagent(
        &con,
        "sub4",
        "2026-12-01T13:00:00Z",
        "2026-12-01T13:10:00Z",
        &format!("Act as the reviewer sub-agent.\nFirst line\nSecond line\nThird line\nCompare against {}", route('z')),
    );
    insert_turn_item(
        &con,
        "item1",
        "subagent",
        json!({"prompt": format!("{}\nBrief body", header('a', "review")), "title": "Review the collector", "childThreadId": "child-sub1"}),
    );
    insert_turn_item(
        &con,
        "item2",
        "dynamic_tool",
        json!({"toolName": "t3-code.delegate_task", "input": {"task": format!("{}\nUse it for routing", header('b', "feature"))}}),
    );
    insert_turn_item(&con, "item3", "dynamic_tool", json!({"toolName": "Bash", "input": {"command": format!("echo {}", route('c'))}}));
    insert_turn_item(
        &con,
        "item4",
        "dynamic_tool",
        json!({"toolName": "t3-code.delegate_task", "input": {"task": format!("Review the result.\nLine two.\nLine three.\nCompare with {}", route('y'))}}),
    );
    insert_turn_item(
        &con,
        "item5",
        "subagent",
        json!({"prompt": format!("Please review rt_{} for me", "q".repeat(26)), "title": "Mention", "childThreadId": "child-sub4"}),
    );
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
fn route_header_gives_route_id_role_and_task_kind() {
    let markers = delegation::parse_brief_markers(&format!("Route: {} role=Bug_Fix task_kind=Hard-Bug\nrest of brief", route('a')));
    let found = markers.route.unwrap();
    assert_eq!(found.route_id, route('a'));
    assert_eq!(found.role, "bug-fix");
    assert_eq!(found.task_kind.as_deref(), Some("hard-bug"));
    assert!(markers.rework_of.is_empty());

    let leading_blank_lines = delegation::parse_brief_markers(&format!("\n\n  Route: {} role=review\nbody", route('b')));
    assert!(leading_blank_lines.route.is_none());
}

#[test]
fn route_header_role_outside_the_enum_is_unknown_and_task_kind_is_bounded() {
    let found = delegation::parse_brief_markers(&format!("Route: {} role=implementer task_kind=secret/plan*now", route('a')))
        .route
        .unwrap();
    assert_eq!(found.role, "unknown");
    assert_eq!(found.task_kind, None);

    let missing_role = delegation::parse_brief_markers(&format!("Route: {}", route('b'))).route.unwrap();
    assert_eq!(missing_role.role, "unknown");

    for role in [
        "feature", "refactoring", "bug-fix", "perf-issue", "hillclimb", "judgment", "strongest-judgment", "thermos", "no-comments",
        "swarm", "arena", "interrogate", "review", "research", "general",
    ] {
        let parsed = delegation::parse_brief_markers(&format!("Route: {} role={role}", route('c'))).route.unwrap();
        assert_eq!(parsed.role, role);
    }
}

#[test]
fn route_id_mentioned_outside_the_header_is_ignored() {
    assert_eq!(delegation::extract_route_id(&format!("please track {} carefully", route('a'))), None);
    assert_eq!(delegation::extract_route_id(&format!("Review the work\nof {}", route('a'))), None);
    let fourth_line = format!("one\ntwo\nthree\nRoute: {} role=review", route('a'));
    assert_eq!(delegation::extract_route_id(&fourth_line), None);
    let after_blank_line = format!("one\n\ntwo\nRoute: {} role=review", route('a'));
    assert_eq!(delegation::extract_route_id(&after_blank_line), None);
    let first_line = format!("Route: {} role=review\nbody", route('a'));
    assert_eq!(delegation::extract_route_id(&first_line), Some(route('a')));
    assert_eq!(delegation::extract_route_id(&format!("{{\"route_id\":\"{}\"}}", route('a'))), None);
    assert_eq!(delegation::extract_route_id("Route: rt_short role=review"), None);
    assert_eq!(delegation::extract_route_id(&format!("Route: {}x role=review", route('h'))), None);
    assert_eq!(delegation::extract_route_id(&format!("Route: RT_{} role=review", "j".repeat(26))), None);
}

#[test]
fn rework_markers_are_explicit_header_lines_only() {
    let explicit = delegation::parse_brief_markers(&format!("{}\nRework-of: {}\nbody", header('b', "bug-fix"), route('a')));
    assert_eq!(explicit.rework_of, vec![route('a')]);

    let fix_for = delegation::parse_brief_markers(&format!("Fix for {}: login crash\nbody", route('a')));
    assert_eq!(fix_for.rework_of, vec![route('a')]);
    let recheck = delegation::parse_brief_markers(&format!("Re-check of {}\nbody", route('a')));
    assert_eq!(recheck.rework_of, vec![route('a')]);

    let late_alias = delegation::parse_brief_markers(&format!("{}\nFix for {}\nbody", header('b', "review"), route('a')));
    assert!(late_alias.rework_of.is_empty());
    let prose = delegation::parse_brief_markers(&format!("Review the diff and check whether fix for {} holds", route('a')));
    assert!(prose.rework_of.is_empty());
    let citation = delegation::parse_brief_markers(&format!("{}\nReview the implementation done under {}", header('b', "review"), route('a')));
    assert!(citation.rework_of.is_empty());
    let fourth_line = delegation::parse_brief_markers(&format!("a\nb\nc\nRework-of: {}", route('a')));
    assert!(fourth_line.rework_of.is_empty());
}

#[test]
fn archive_sync_stores_header_route_ids_and_never_prose_roles() {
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
    assert_eq!(role_of_subagent("sub1"), "review");
    assert_eq!(route_of_subagent("sub2"), None);
    assert_eq!(role_of_subagent("sub2"), "explorer");
    assert_eq!(route_of_subagent("sub3"), None);
    assert_eq!(role_of_subagent("sub3"), "");
    assert_eq!(route_of_subagent("sub4"), None);

    let route_of_action = |id: &str| -> Option<String> {
        cat.query_row("select route_id from actions where item_id=?", [id], |row| row.get(0)).unwrap()
    };
    assert_eq!(route_of_action("item1"), Some(route('a')));
    assert_eq!(route_of_action("item2"), Some(route('b')));
    assert_eq!(route_of_action("item3"), None);
    assert_eq!(route_of_action("item4"), None);
    assert_eq!(route_of_action("item5"), None);

    let rows: Vec<(String, String)> = cat
        .prepare("select delegation_id, role from delegations")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (delegation_id, role) in rows {
        assert!(
            delegation::ROUTE_ROLES.contains(&role.as_str()) || role == delegation::UNKNOWN_ROLE,
            "delegation {delegation_id} stored role {role:?}"
        );
    }
}

#[test]
fn prompt_without_terminator_never_leaks_prose_into_role_or_skill() {
    let leaked = "Act as the reviewer who must read the secret plan carefully and never stop talking";
    assert_eq!(catalog::role_and_skill(leaked), (String::new(), String::new()));
    let prose_skill = "Use the very secret internal procedure that never ends";
    assert_eq!(catalog::role_and_skill(prose_skill), (String::new(), String::new()));
    let terminated_but_prose = "Act as the senior engineer who reviews everything sub-agent";
    assert_eq!(catalog::role_and_skill(terminated_but_prose).0, "");
    let oversize = format!("Act as the {} sub-agent", "x".repeat(60));
    assert_eq!(catalog::role_and_skill(&oversize).0, "");
    assert_eq!(
        catalog::role_and_skill("Act as the explorer sub-agent.\nUse the change-review skill."),
        ("explorer".to_string(), "change-review".to_string())
    );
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
    status: &'a str,
    started: &'a str,
    completed: &'a str,
    worktree: Option<&'a str>,
    assistant_reply: bool,
    error_text: Option<&'a str>,
    brief: String,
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
                "insert into subagents(subagent_id, parent_thread_id, child_thread_id, provider, model, role, status, started_at, completed_at, duration_sec, title)
                 values(?, 'parent', ?, 'cursor', 'grok-4.7', 'implementer', ?, ?, ?, 120.0, ?)",
                rusqlite::params![spec.id, child_thread, spec.status, spec.started, spec.completed, spec.title],
            )
            .unwrap();
        self.cat
            .execute(
                "insert into messages(message_id, thread_id, role, created_at, text_len, text) values(?, ?, 'user', ?, 10, ?)",
                rusqlite::params![format!("{}-brief", spec.id), child_thread, spec.started, spec.brief],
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
        status: "completed",
        started,
        completed,
        worktree: None,
        assistant_reply: true,
        error_text: None,
        brief: String::new(),
    }
}

fn routed_child<'a>(id: &'a str, letter: char, title: &'a str, started: &'a str, completed: &'a str) -> ChildSpec<'a> {
    ChildSpec { brief: format!("{}\nDo the task.", header(letter, "feature")), ..plain_child(id, title, started, completed) }
}

#[test]
fn fixture_threads_produce_every_outcome_class() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("accepted", 'a', "Add collector", "2026-12-01T10:00:00Z", "2026-12-01T10:20:00Z"));
    fixture.add_child(&routed_child("reworked", 'b', "Add outcome endpoint", "2026-12-02T10:00:00Z", "2026-12-02T10:20:00Z"));
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nRework-of: {}\nFix the findings.", header('c', "bug-fix"), route('b')),
        ..plain_child("fixer", "Fix outcome endpoint review findings", "2026-12-02T12:00:00Z", "2026-12-02T12:20:00Z")
    });
    fixture.add_child(&routed_child("rejected", 'd', "Rewrite parser", "2026-12-03T10:00:00Z", "2026-12-03T10:20:00Z"));
    fixture.add_child(&ChildSpec {
        status: "failed",
        assistant_reply: false,
        error_text: Some("401 Unauthorized: token expired"),
        ..routed_child("infra", 'e', "Tune ranking", "2026-12-04T10:00:00Z", "2026-12-04T10:00:05Z")
    });
    fixture.add_child(&ChildSpec {
        status: "running",
        assistant_reply: false,
        ..routed_child("running", 'f', "Long job", "2026-12-05T10:00:00Z", "")
    });
    fixture.add_child(&ChildSpec {
        status: "failed",
        error_text: Some("assertion failed in tool call"),
        ..routed_child("crashed", 'g', "Odd crash", "2026-12-06T10:00:00Z", "2026-12-06T10:20:00Z")
    });
    fixture.add_child(&plain_child("unrouted", "No header", "2026-12-07T10:00:00Z", "2026-12-07T10:20:00Z"));
    fixture.parent_message("pm1", "assistant", "2026-12-03T11:00:00Z", &format!("Rejected {}: it rewrote the wrong module.", route('d')));

    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();

    assert_eq!(fixture.outcome_of("accepted"), ("accepted".to_string(), 0));
    assert_eq!(fixture.outcome_of("reworked").0, "rework_required");
    assert_eq!(fixture.outcome_of("fixer"), ("accepted".to_string(), 1));
    assert_eq!(fixture.outcome_of("rejected").0, "rejected");
    assert_eq!(fixture.outcome_of("infra").0, "infrastructure_failure");
    assert_eq!(fixture.outcome_of("running").0, "unknown");
    assert_eq!(fixture.outcome_of("crashed").0, "unknown");
    assert_eq!(fixture.outcome_of("unrouted").0, "unknown");

    let route_id: Option<String> = fixture
        .cat
        .query_row("select route_id from delegations where delegation_id='accepted'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(route_id, Some(route('a')));
    let role: String =
        fixture.cat.query_row("select role from delegations where delegation_id='fixer'", [], |row| row.get(0)).unwrap();
    assert_eq!(role, "bug-fix");
    let unrouted_role: String =
        fixture.cat.query_row("select role from delegations where delegation_id='unrouted'", [], |row| row.get(0)).unwrap();
    assert_eq!(unrouted_role, "unknown");
}

#[test]
fn reviewer_citing_the_implementer_id_does_not_mark_rework() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nReview the implementation of {} against the spec. Also compare {} again.", header('b', "review"), route('a'), route('a')),
        ..plain_child("review", "Review exporter", "2026-12-01T11:00:00Z", "2026-12-01T11:30:00Z")
    });
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("impl"), ("accepted".to_string(), 0));
    assert_eq!(fixture.outcome_of("review"), ("accepted".to_string(), 0));
}

#[test]
fn review_fix_titles_do_not_mark_rework() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("one", 'a', "Fix login crash", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.add_child(&routed_child("two", 'b', "Review fix login crash", "2026-12-01T11:00:00Z", "2026-12-01T11:30:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("one"), ("accepted".to_string(), 0));
    assert_eq!(fixture.outcome_of("two"), ("accepted".to_string(), 0));
}

#[test]
fn review_fix_recheck_loop_only_marks_the_explicit_rework_of_target() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nReview {} and list findings.", header('b', "review"), route('a')),
        ..plain_child("review", "Review exporter", "2026-12-01T11:00:00Z", "2026-12-01T11:30:00Z")
    });
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nRework-of: {}\nApply the findings of {}.", header('c', "bug-fix"), route('a'), route('b')),
        ..plain_child("fix", "Apply findings", "2026-12-01T12:00:00Z", "2026-12-01T12:30:00Z")
    });
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nRe-verify the fix {} for the findings in {}.", header('d', "review"), route('c'), route('b')),
        ..plain_child("recheck", "Re-check exporter", "2026-12-01T13:00:00Z", "2026-12-01T13:30:00Z")
    });
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("impl"), ("rework_required".to_string(), 0));
    assert_eq!(fixture.outcome_of("review"), ("accepted".to_string(), 0));
    assert_eq!(fixture.outcome_of("fix"), ("accepted".to_string(), 1));
    assert_eq!(fixture.outcome_of("recheck"), ("accepted".to_string(), 0));
}

#[test]
fn parallel_same_role_tasks_on_one_worktree_are_not_rework() {
    let fixture = catalog_fixture();
    fixture.add_child(&ChildSpec {
        worktree: Some("/wt/shared"),
        ..routed_child("left", 'a', "Part one", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z")
    });
    fixture.add_child(&ChildSpec {
        worktree: Some("/wt/shared"),
        ..routed_child("right", 'b', "Part two", "2026-12-01T10:05:00Z", "2026-12-01T10:35:00Z")
    });
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("left"), ("accepted".to_string(), 0));
    assert_eq!(fixture.outcome_of("right"), ("accepted".to_string(), 0));
}

#[test]
fn delegated_task_thread_without_subagent_row_is_classified_from_its_header() {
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
            rusqlite::params![child_thread, format!("Route: {} role=review task_kind=review\nUse the change-review skill.", route('k'))],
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
        .execute(
            "insert into runs(run_id, thread_id, ordinal, status, completed_at, duration_sec)
             values('orun', ?, 1, 'completed', '2026-12-01T10:05:00Z', 300.0)",
            [child_thread],
        )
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
    assert_eq!(role, "review");
    assert_eq!(task_kind, "review");
    assert_eq!(outcome, "accepted");
    assert_eq!(duration, 300.0);
}

fn facts(id: &str, letter: Option<char>, started: &str, completed: &str) -> DelegationFacts {
    DelegationFacts {
        delegation_id: id.to_string(),
        route_id: letter.map(route),
        parent_thread_id: "parent".to_string(),
        role: "feature".to_string(),
        provider: "cursor".to_string(),
        model: "grok-4.7".to_string(),
        status: "completed".to_string(),
        started_at: started.to_string(),
        completed_at: completed.to_string(),
        has_assistant_output: true,
        ..Default::default()
    }
}

fn epoch(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso).unwrap().timestamp()
}

fn outcome_map(records: Vec<delegation::DelegationRecord>) -> HashMap<String, DelegationOutcome> {
    records.into_iter().map(|record| (record.facts.delegation_id, record.outcome)).collect()
}

fn message(created_at: &str, text: &str) -> ParentMessage {
    ParentMessage { created_at: created_at.into(), text: text.into() }
}

#[test]
fn notification_right_after_completion_does_not_settle_acceptance() {
    let fresh = facts("fresh", Some('a'), "2026-12-16T11:40:00Z", "2026-12-16T11:50:00Z");
    let now = epoch(NOW_ISO);
    let with_notification = ParentFacts {
        messages: vec![
            message("2026-12-16T11:50:05Z", "<task-notification>\nDelegated task fresh completed\n</task-notification>"),
            message("2026-12-16T11:50:06Z", "Delegated task fresh completed"),
        ],
    };
    let quiet = classify_parent_delegations(vec![fresh.clone()], &with_notification, now);
    assert_eq!(quiet[0].outcome, DelegationOutcome::Unknown);

    let human_moves_on = ParentFacts { messages: vec![message("2026-12-16T11:55:00Z", "thanks, next step")] };
    let after_human = classify_parent_delegations(vec![fresh.clone()], &human_moves_on, now);
    assert_eq!(after_human[0].outcome, DelegationOutcome::Unknown);

    let after_an_hour = classify_parent_delegations(vec![fresh.clone()], &ParentFacts::default(), epoch("2026-12-16T12:50:00Z"));
    assert_eq!(after_an_hour[0].outcome, DelegationOutcome::Accepted);
    let before_an_hour = classify_parent_delegations(vec![fresh], &ParentFacts::default(), epoch("2026-12-16T12:49:59Z"));
    assert_eq!(before_an_hour[0].outcome, DelegationOutcome::Unknown);
}

#[test]
fn missing_completion_time_stays_unknown() {
    let open_ended = facts("open", Some('a'), "2026-12-01T10:00:00Z", "");
    let records = classify_parent_delegations(vec![open_ended], &ParentFacts::default(), epoch(NOW_ISO));
    assert_eq!(records[0].outcome, DelegationOutcome::Unknown);
}

#[test]
fn rework_of_marker_marks_only_its_target_and_counts_retries() {
    let now = epoch(NOW_ISO);
    let first = facts("first", Some('a'), "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z");
    let bystander = facts("bystander", Some('b'), "2026-12-01T10:10:00Z", "2026-12-01T10:40:00Z");
    let mut fix = facts("fix", Some('c'), "2026-12-01T12:00:00Z", "2026-12-01T12:30:00Z");
    fix.rework_of = vec![route('a')];
    let records = classify_parent_delegations(vec![first, bystander, fix], &ParentFacts::default(), now);
    let by_id = outcome_map(records.clone());
    assert_eq!(by_id["first"], DelegationOutcome::ReworkRequired);
    assert_eq!(by_id["bystander"], DelegationOutcome::Accepted);
    assert_eq!(by_id["fix"], DelegationOutcome::Accepted);
    assert_eq!(records.iter().find(|record| record.facts.delegation_id == "fix").unwrap().retry_count, 1);
}

#[test]
fn rework_marker_ignores_self_reference_and_unknown_targets() {
    let now = epoch(NOW_ISO);
    let mut selfish = facts("selfish", Some('a'), "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z");
    selfish.rework_of = vec![route('a'), route('z')];
    let records = classify_parent_delegations(vec![selfish], &ParentFacts::default(), now);
    assert_eq!(records[0].outcome, DelegationOutcome::Accepted);
    assert_eq!(records[0].retry_count, 0);
}

#[test]
fn explicit_rejection_lines_reject_but_prose_and_notifications_do_not() {
    let now = epoch(NOW_ISO);
    let delegation_facts = || facts("one", Some('a'), "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z");
    let classify = |text: &str| {
        let parent = ParentFacts { messages: vec![message("2026-12-01T11:00:00Z", text)] };
        classify_parent_delegations(vec![delegation_facts()], &parent, now)[0].outcome
    };
    assert_eq!(classify(&format!("Discarding {} because it is wrong", route('a'))), DelegationOutcome::Rejected);
    assert_eq!(classify(&format!("Some context.\nRejected {}: wrong module", route('a'))), DelegationOutcome::Accepted);

    assert_eq!(classify(&format!("Auth tokens are rejected by the server in {}", route('a'))), DelegationOutcome::Accepted);
    assert_eq!(classify(&format!("The reviewer rejected {} as noisy", route('a'))), DelegationOutcome::Accepted);
    assert_eq!(classify(&format!("Not discarding {}", route('a'))), DelegationOutcome::Accepted);
    assert_eq!(classify(&format!("Rejected {} wrong module", route('a'))), DelegationOutcome::Accepted);
    assert_eq!(classify(&format!("> Rejected {}: quoted", route('a'))), DelegationOutcome::Accepted);
    assert_eq!(classify(&format!("Discarding {}: not mine", route('b'))), DelegationOutcome::Accepted);
    assert_eq!(
        classify(&format!("<task-notification>\nRejected {}: automatic\n</task-notification>", route('a'))),
        DelegationOutcome::Accepted
    );
    assert_eq!(classify(&format!("Delegated task Rejected {}: automatic", route('a'))), DelegationOutcome::Accepted);
}

#[test]
fn rejection_before_the_delegation_started_does_not_count() {
    let now = epoch(NOW_ISO);
    let parent = ParentFacts { messages: vec![message("2026-12-01T09:00:00Z", &format!("Discarding {}", route('a')))] };
    let records = classify_parent_delegations(vec![facts("one", Some('a'), "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z")], &parent, now);
    assert_eq!(records[0].outcome, DelegationOutcome::Accepted);
}

#[test]
fn infrastructure_failure_needs_a_start_auth_quota_or_timeout_signature() {
    let now = epoch(NOW_ISO);
    let started = "2026-12-01T10:00:00Z";
    let mut timed_out = facts("timeout", Some('a'), started, started);
    timed_out.status = "timed_out".into();
    let mut no_output = facts("silent", Some('b'), started, started);
    no_output.status = "failed".into();
    no_output.has_assistant_output = false;
    let mut quota = facts("quota", Some('c'), started, started);
    quota.status = "failed".into();
    quota.error_texts = vec!["429 rate limit exceeded".into()];
    let mut logic = facts("logic", Some('d'), started, started);
    logic.status = "failed".into();
    logic.error_texts = vec!["panic in generated code".into()];
    let outcomes = outcome_map(classify_parent_delegations(vec![timed_out, no_output, quota, logic], &ParentFacts::default(), now));
    assert_eq!(outcomes["timeout"], DelegationOutcome::InfrastructureFailure);
    assert_eq!(outcomes["silent"], DelegationOutcome::InfrastructureFailure);
    assert_eq!(outcomes["quota"], DelegationOutcome::InfrastructureFailure);
    assert_eq!(outcomes["logic"], DelegationOutcome::Unknown);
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
    fixture.add_child(&routed_child("ok1", 'a', "First task", &started_a, &completed_a));
    fixture.add_child(&routed_child("redo1", 'b', "Second task", &started_b, &completed_b));
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nRework-of: {}\nRedo it.", header('c', "feature"), route('b')),
        ..plain_child("redo2", "Second task redo", &started_c, &completed_c)
    });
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
    assert_eq!(group["role"], "feature");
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
    for forbidden in ["SecretProjectName", "proj1", "parent", "thread:delegated-task", "First task", "brief", "rt_", "Redo it"] {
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
        brief: format!("{}\nPRIVATE-BRIEF-MARKER", header('a', "feature")),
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
    assert_eq!(parsed["role"], "feature");
}

#[test]
fn reindex_updates_changed_outcome_and_drops_vanished_delegations() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("one", 'a', "Add collector", "2026-12-16T11:50:00Z", "2026-12-16T11:55:00Z"));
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

fn rejection_outcome(text: &str) -> DelegationOutcome {
    let parent = ParentFacts { messages: vec![message("2026-12-01T11:00:00Z", text)] };
    let delegation = facts("one", Some('a'), "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z");
    classify_parent_delegations(vec![delegation], &parent, epoch(NOW_ISO))[0].outcome
}

const NON_MARKER_LEADS: [&str; 16] = [
    "<task-notification>\n<task-notification>\ninner\n</task-notification>\n</task-notification>",
    "<task-notification>first</task-notification> <task-notification>second</task-notification>",
    "The <task-notification> tag marks automatic messages.",
    "  <task-notification>",
    "```x``` inline code",
    "```\ncode\n```",
    "~~~\ncode\n~~~",
    "    indented code",
    "\tindented code",
    "- list item",
    "> quoted line",
    "Some context.",
    "Read AGENTS.md first.",
    "Delegated task finished",
    "<task-notification>",
    "diff --git a b",
];

fn rejected_line(letter: char) -> String {
    format!("Rejected {}: wrong module", route(letter))
}

fn brief_marker_block() -> String {
    format!("{}\nRework-of: {}", header('a', "review"), route('b'))
}

#[test]
fn brief_markers_below_or_behind_anything_at_the_top_are_ignored() {
    for lead in NON_MARKER_LEADS {
        let brief = format!("{lead}\n{}", brief_marker_block());
        assert_eq!(delegation::parse_brief_markers(&brief), delegation::BriefMarkers::default(), "lead {lead:?}");
    }
    let header_line = header('a', "review");
    let rework_line = format!("Rework-of: {}", route('b'));
    for prefix in ["- ", "* ", "+ ", "+", "> ", "  ", "    ", "\t", "`"] {
        let brief = format!("{prefix}{header_line}\n{prefix}{rework_line}");
        assert_eq!(delegation::parse_brief_markers(&brief), delegation::BriefMarkers::default(), "prefix {prefix:?}");
    }
    let inline_notification = format!("intro <task-notification>{header_line}</task-notification>");
    assert!(delegation::parse_brief_markers(&inline_notification).route.is_none());
    let notification_block = format!("<task-notification>\n{header_line}\n{rework_line}\n</task-notification>");
    assert_eq!(delegation::parse_brief_markers(&notification_block), delegation::BriefMarkers::default());
    let line_four = format!("one\ntwo\nthree\n{header_line}\n{rework_line}");
    assert_eq!(delegation::parse_brief_markers(&line_four), delegation::BriefMarkers::default());
    let leading_blank_line = format!("\n{header_line}");
    assert!(delegation::parse_brief_markers(&leading_blank_line).route.is_none());
    let only_the_second_line_is_a_marker = format!("Read the plan.\n{header_line}");
    assert!(delegation::parse_brief_markers(&only_the_second_line_is_a_marker).route.is_none());
}

#[test]
fn genuine_brief_markers_at_the_top_are_read() {
    let markers = delegation::parse_brief_markers(&format!("{}\nbody", brief_marker_block()));
    assert_eq!(markers.route.unwrap().route_id, route('a'));
    assert_eq!(markers.rework_of, vec![route('b')]);

    let crlf = delegation::parse_brief_markers(&format!("Route: {} role=review\r\nRework-of: {}\r\nbody\r\n", route('a'), route('b')));
    assert_eq!(crlf.route.as_ref().unwrap().role, "review");
    assert_eq!(crlf.rework_of, vec![route('b')]);

    let alias_then_route = delegation::parse_brief_markers(&format!("Fix for {}: crash\n{}", route('c'), header('a', "bug-fix")));
    assert_eq!(alias_then_route.rework_of, vec![route('c')]);
    assert_eq!(alias_then_route.route.unwrap().route_id, route('a'));

    let two_targets = delegation::parse_brief_markers(&format!("{}\nRework-of: {}\nRework-of: {}\nRework-of: {}", header('a', "review"), route('b'), route('c'), route('d')));
    assert_eq!(two_targets.rework_of, vec![route('b'), route('c')]);

    let stops_at_blank_line = delegation::parse_brief_markers(&format!("{}\n\nRework-of: {}", header('a', "review"), route('b')));
    assert!(stops_at_blank_line.rework_of.is_empty());
    assert!(stops_at_blank_line.route.is_some());
    let stops_at_prose = delegation::parse_brief_markers(&format!("{}\nDo the task.\nRework-of: {}", header('a', "review"), route('b')));
    assert!(stops_at_prose.rework_of.is_empty());
}

#[test]
fn rejections_count_only_on_the_first_non_empty_line_of_a_message() {
    for lead in NON_MARKER_LEADS {
        assert_eq!(rejection_outcome(&format!("{lead}\n{}", rejected_line('a'))), DelegationOutcome::Accepted, "lead {lead:?}");
        assert_eq!(rejection_outcome(&format!("{lead}\n\n{}", rejected_line('a'))), DelegationOutcome::Accepted, "lead {lead:?}");
    }
    let discarding = format!("Discarding {}", route('a'));
    let rejected = rejected_line('a');
    for prefix in ["- ", "* ", "+ ", "1. ", "+", "-", "> ", "> - ", " ", "   ", "    ", "\t"] {
        assert_eq!(rejection_outcome(&format!("{prefix}{rejected}")), DelegationOutcome::Accepted, "prefix {prefix:?}");
        assert_eq!(rejection_outcome(&format!("{prefix}{discarding}")), DelegationOutcome::Accepted, "prefix {prefix:?}");
    }
    assert_eq!(rejection_outcome(&format!("```\n{rejected}\n```")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("Status update.\n<task-notification>\n{rejected}\n</task-notification>")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("<task-notification>\n{rejected}\n</task-notification>")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("<task-notification>{rejected}</task-notification>")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("Delegated task {rejected}")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("diff --git a b\n+{rejected}")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("Reasons.\n{rejected}")), DelegationOutcome::Accepted);
}

#[test]
fn genuine_rejection_blocks_at_the_top_of_a_message_count() {
    assert_eq!(rejection_outcome(&rejected_line('a')), DelegationOutcome::Rejected);
    assert_eq!(rejection_outcome(&format!("\n\n{}", rejected_line('a'))), DelegationOutcome::Rejected);
    assert_eq!(rejection_outcome(&format!("Discarding {}.", route('a'))), DelegationOutcome::Rejected);
    assert_eq!(rejection_outcome(&format!("{}\r\nbody\r\n", rejected_line('a'))), DelegationOutcome::Rejected);

    let rejected_ids = |text: &str| -> Vec<char> {
        let delegations: Vec<DelegationFacts> =
            "abcdefg".chars().map(|letter| facts(&letter.to_string(), Some(letter), "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z")).collect();
        let parent = ParentFacts { messages: vec![message("2026-12-01T11:00:00Z", text)] };
        let outcomes = outcome_map(classify_parent_delegations(delegations, &parent, epoch(NOW_ISO)));
        "abcdefg".chars().filter(|letter| outcomes[&letter.to_string()] == DelegationOutcome::Rejected).collect()
    };
    let block = format!(
        "Discarding {} because it is wrong\nRejected {}: noisy\nDiscarding {}.\nRejected {}: stale\nDiscarding {}\nRejected {}: late",
        route('a'),
        route('b'),
        route('c'),
        route('d'),
        route('e'),
        route('f'),
    );
    assert_eq!(rejected_ids(&block), vec!['a', 'b', 'c', 'd', 'e']);
    let crlf_block = format!("Discarding {}\r\nRejected {}: x\r\nbody", route('a'), route('b'));
    assert_eq!(rejected_ids(&crlf_block), vec!['a', 'b']);
    let blank_line_stops = format!("Discarding {}\n\nDiscarding {}", route('a'), route('b'));
    assert_eq!(rejected_ids(&blank_line_stops), vec!['a']);
    let prose_stops = format!("Discarding {}\nBecause it is wrong.\nDiscarding {}", route('a'), route('b'));
    assert_eq!(rejected_ids(&prose_stops), vec!['a']);
}

#[test]
fn prefixing_a_message_with_any_non_marker_line_removes_its_markers() {
    const FRAGMENTS: [&str; 14] = [
        "", " ", "    ", "\t", "- ", "> ", "```", "~~~", "<task-notification>", "</task-notification>", "text ", "Route:", "Rejected", "Fix for",
    ];
    let mut prefixes = Vec::new();
    for first in FRAGMENTS {
        prefixes.push(first.to_string());
        for second in FRAGMENTS {
            prefixes.push(format!("{first}{second}"));
            prefixes.push(format!("{first}x{second}"));
        }
    }
    let brief_messages = [
        format!("Route: {} role=review", route('a')),
        brief_marker_block(),
        format!("Fix for {}: crash\n{}", route('c'), header('a', "bug-fix")),
        format!("{}\r\nRework-of: {}\r\nbody", header('a', "review"), route('b')),
    ];
    let rejection_messages = [
        rejected_line('a'),
        format!("Discarding {} because it is wrong", route('a')),
        format!("Discarding {}\nRejected {}: noisy", route('b'), route('a')),
        format!("{}\r\nbody", rejected_line('a')),
    ];
    for message_text in &brief_messages {
        assert_ne!(delegation::parse_brief_markers(message_text), delegation::BriefMarkers::default(), "message {message_text:?}");
    }
    for message_text in &rejection_messages {
        assert_eq!(rejection_outcome(message_text), DelegationOutcome::Rejected, "message {message_text:?}");
    }
    let mut checked = 0;
    for prefix in &prefixes {
        let prefix_is_marker_free = delegation::parse_brief_markers(prefix) == delegation::BriefMarkers::default()
            && rejection_outcome(prefix) == DelegationOutcome::Accepted;
        if !prefix_is_marker_free {
            continue;
        }
        for message_text in &brief_messages {
            let prefixed = format!("{prefix}\n{message_text}");
            assert_eq!(delegation::parse_brief_markers(&prefixed), delegation::BriefMarkers::default(), "brief {prefixed:?}");
            checked += 1;
        }
        if prefix.trim().is_empty() {
            continue;
        }
        for message_text in &rejection_messages {
            let prefixed = format!("{prefix}\n{message_text}");
            assert_eq!(rejection_outcome(&prefixed), DelegationOutcome::Accepted, "rejection {prefixed:?}");
            checked += 1;
        }
    }
    assert!(checked > 1000, "only {checked} prefixed messages were checked");
}

#[test]
fn route_id_must_end_at_a_boundary_for_every_marker() {
    let long = format!("rt_{}X", "a".repeat(26));
    assert_eq!(rejection_outcome(&format!("Discarding {long}")), DelegationOutcome::Accepted);
    assert_eq!(rejection_outcome(&format!("Discarding {}", route('a'))), DelegationOutcome::Rejected);
    assert_eq!(rejection_outcome(&format!("Discarding {}.", route('a'))), DelegationOutcome::Rejected);
    assert!(delegation::parse_brief_markers(&format!("Rework-of: {long}")).rework_of.is_empty());
    assert!(delegation::parse_brief_markers(&format!("Fix for {long}")).rework_of.is_empty());
    assert!(delegation::parse_brief_markers(&format!("Re-check of {long}")).rework_of.is_empty());
    assert_eq!(delegation::parse_brief_markers(&format!("Rework-of: {}", route('a'))).rework_of, vec![route('a')]);
    assert!(delegation::parse_brief_markers(&format!("Route: {long} role=review")).route.is_none());
}

#[test]
fn rejection_at_a_sub_second_offset_after_the_start_counts() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("one", 'a', "Add collector", "2026-12-01T10:00:00Z", "2026-12-01T10:20:00Z"));
    fixture.parent_message("pm1", "assistant", "2026-12-01T10:00:00.500Z", &format!("Discarding {}", route('a')));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("one").0, "rejected");
}

#[test]
fn rejection_with_a_utc_offset_is_compared_as_an_instant() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("one", 'a', "Add collector", "2026-12-01T10:00:00+02:00", "2026-12-01T10:30:00+02:00"));
    fixture.add_child(&routed_child("two", 'b', "Add exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.parent_message("pm1", "assistant", "2026-12-01T09:00:00Z", &format!("Discarding {}", route('a')));
    fixture.parent_message("pm2", "assistant", "2026-12-01 11:00:00+02:00", &format!("Discarding {}", route('b')));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("one").0, "rejected");
    assert_eq!(fixture.outcome_of("two").0, "accepted");
}

#[test]
fn rejection_a_fraction_of_a_second_before_the_start_does_not_count() {
    let parent = ParentFacts { messages: vec![message("2026-12-01T10:00:00.200Z", &format!("Discarding {}", route('a')))] };
    let delegation_facts = facts("one", Some('a'), "2026-12-01T10:00:00.500Z", "2026-12-01T10:30:00Z");
    let records = classify_parent_delegations(vec![delegation_facts], &parent, epoch(NOW_ISO));
    assert_eq!(records[0].outcome, DelegationOutcome::Accepted);
}

#[test]
fn tasks_starting_in_the_same_second_are_ordered_by_the_precise_instant() {
    let early_with_late_id = facts("zeta", Some('a'), "2026-12-01T10:00:00.100Z", "2026-12-01T10:30:00Z");
    let mut late_with_early_id = facts("alpha", Some('b'), "2026-12-01T10:00:00.900Z", "2026-12-01T10:30:00Z");
    late_with_early_id.rework_of = vec![route('a')];
    let records = classify_parent_delegations(vec![late_with_early_id, early_with_late_id], &ParentFacts::default(), epoch(NOW_ISO));
    let by_id: HashMap<String, (DelegationOutcome, i64)> =
        records.into_iter().map(|record| (record.facts.delegation_id, (record.outcome, record.retry_count))).collect();
    assert_eq!(by_id["zeta"].0, DelegationOutcome::ReworkRequired);
    assert_eq!(by_id["alpha"], (DelegationOutcome::Accepted, 1));
}

#[test]
fn rework_link_is_honoured_when_the_rework_sorts_before_the_original() {
    let now = epoch(NOW_ISO);
    let original = facts("sub-z", Some('a'), "2026-12-01T10:00:00Z", "2026-12-01T10:00:00Z");
    let mut rework = facts("sub-a", Some('b'), "2026-12-01T10:00:00Z", "2026-12-01T10:05:00Z");
    rework.rework_of = vec![route('a')];
    let records = classify_parent_delegations(vec![original, rework], &ParentFacts::default(), now);
    let by_id: HashMap<String, (DelegationOutcome, i64)> =
        records.into_iter().map(|record| (record.facts.delegation_id, (record.outcome, record.retry_count))).collect();
    assert_eq!(by_id["sub-z"], (DelegationOutcome::ReworkRequired, 0));
    assert_eq!(by_id["sub-a"], (DelegationOutcome::Accepted, 1));
}

#[test]
fn rework_link_is_honoured_when_the_original_has_no_start_time() {
    let now = epoch(NOW_ISO);
    let original = facts("sub-1", Some('a'), "", "2026-12-01T10:00:00Z");
    let mut rework = facts("sub-2", Some('b'), "2026-12-01T10:05:00Z", "2026-12-01T10:30:00Z");
    rework.rework_of = vec![route('a')];
    let records = classify_parent_delegations(vec![rework, original], &ParentFacts::default(), now);
    let by_id: HashMap<String, (DelegationOutcome, i64)> =
        records.into_iter().map(|record| (record.facts.delegation_id, (record.outcome, record.retry_count))).collect();
    assert_eq!(by_id["sub-1"], (DelegationOutcome::ReworkRequired, 0));
    assert_eq!(by_id["sub-2"], (DelegationOutcome::Accepted, 1));
}

#[test]
fn acceptance_settles_against_the_precise_completion_instant() {
    let completed = facts("one", Some('a'), "2026-12-16T10:00:00Z", "2026-12-16T11:00:00.600Z");
    let just_short = classify_parent_delegations(vec![completed.clone()], &ParentFacts::default(), epoch("2026-12-16T12:00:00Z"));
    assert_eq!(just_short[0].outcome, DelegationOutcome::Unknown);
    let settled = classify_parent_delegations(vec![completed], &ParentFacts::default(), epoch("2026-12-16T12:00:01Z"));
    assert_eq!(settled[0].outcome, DelegationOutcome::Accepted);
}

fn add_orphan_thread(fixture: &CatalogFixture, name: &str, letter: char, updated_at: &str) -> String {
    let child_thread = format!("thread:delegated-task:{name}");
    fixture
        .cat
        .execute(
            "insert into threads(thread_id, project_id, title, default_provider, model, parent_thread_id, created_at, updated_at)
             values(?, 'proj1', 'Orphan', 'cursor', 'grok-4.7', 'parent', '2026-12-01T10:00:00Z', ?)",
            rusqlite::params![child_thread, updated_at],
        )
        .unwrap();
    fixture
        .cat
        .execute(
            "insert into messages(message_id, thread_id, role, created_at, text_len, text) values(?, ?, 'user', '2026-12-01T10:00:00Z', 5, ?)",
            rusqlite::params![format!("{name}-brief"), child_thread, header(letter, "review")],
        )
        .unwrap();
    child_thread
}

fn add_run(fixture: &CatalogFixture, thread_id: &str, run_id: &str, ordinal: i64, status: &str, completed_at: Option<&str>) {
    fixture
        .cat
        .execute(
            "insert into runs(run_id, thread_id, ordinal, status, completed_at) values(?, ?, ?, ?, ?)",
            rusqlite::params![run_id, thread_id, ordinal, status, completed_at],
        )
        .unwrap();
}

#[test]
fn delegated_task_thread_completion_comes_from_its_run_not_the_thread_update_time() {
    let fixture = catalog_fixture();
    let finished_long_ago = add_orphan_thread(&fixture, "finished", 'a', "2026-12-16T11:50:00Z");
    add_run(&fixture, &finished_long_ago, "run-finished", 1, "completed", Some("2026-12-01T10:05:00Z"));
    let touched_without_run_completion = add_orphan_thread(&fixture, "touched", 'b', "2026-12-01T10:05:00Z");
    add_run(&fixture, &touched_without_run_completion, "run-touched", 1, "completed", None);
    let reopened = add_orphan_thread(&fixture, "reopened", 'c', "2026-12-01T10:05:00Z");
    add_run(&fixture, &reopened, "run-reopened-1", 1, "completed", Some("2026-12-01T10:05:00Z"));
    add_run(&fixture, &reopened, "run-reopened-2", 2, "completed", Some("2026-12-16T11:30:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of(&finished_long_ago).0, "accepted");
    assert_eq!(fixture.outcome_of(&touched_without_run_completion).0, "unknown");
    assert_eq!(fixture.outcome_of(&reopened).0, "unknown");
}

#[test]
fn subagent_upgraded_to_completed_from_its_run_gets_the_run_completion_time() {
    let fixture = catalog_fixture();
    let spec = ChildSpec { status: "running", ..routed_child("late", 'a', "Late status", "2026-12-01T10:00:00Z", "") };
    fixture.add_child(&spec);
    add_run(&fixture, "thread:delegated-task:late", "run-late", 1, "completed", Some("2026-12-01T10:20:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("late").0, "accepted");
}

#[test]
fn subagent_task_kind_and_rework_markers_survive_without_a_child_message() {
    let fixture = source_fixture();
    let con = Connection::open(&fixture.db).unwrap();
    insert_subagent(
        &con,
        "sub5",
        "2026-12-01T14:00:00Z",
        "2026-12-01T14:10:00Z",
        &format!("Route: {} role=bug-fix task_kind=hotfix\nRework-of: {}\nFix the findings.", route('e'), route('a')),
    );
    drop(con);
    archive_run(&fixture);
    let cat = Connection::open(fixture.root.join("catalog.sqlite")).unwrap();
    let (task_kind, retry_count): (String, i64) = cat
        .query_row("select task_kind, retry_count from delegations where delegation_id='sub5'", [], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    assert_eq!(task_kind, "hotfix");
    assert_eq!(retry_count, 1);
    let reworked: String = cat.query_row("select outcome from delegations where delegation_id='sub1'", [], |row| row.get(0)).unwrap();
    assert_eq!(reworked, "rework_required");
}

fn chunk_sequences(cat: &Connection) -> Vec<(i64, String)> {
    cat.prepare("select seq, content_sha256 from memory_chunks where kind='delegation_outcome' order by seq")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn add_fixer(fixture: &CatalogFixture, id: &str, letter: char, target: char, started: &str, completed: &str) {
    fixture.add_child(&ChildSpec {
        brief: format!("{}\nRework-of: {}\nFix it.", header(letter, "bug-fix"), route(target)),
        ..plain_child(id, "Fix exporter", started, completed)
    });
}

#[test]
fn later_rework_of_upgrades_accepted_to_rework_required_while_sources_exist() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("impl"), ("accepted".to_string(), 0));
    let chunk_before = chunk_sequences(&fixture.cat);

    add_fixer(&fixture, "fixer", 'c', 'a', "2026-12-02T10:00:00Z", "2026-12-02T10:30:00Z");
    delegation::index_delegations(&fixture.cat, "2026-12-17T12:00:00Z").unwrap();
    assert_eq!(fixture.outcome_of("impl"), ("rework_required".to_string(), 0));
    assert_eq!(fixture.outcome_of("fixer"), ("accepted".to_string(), 1));
    let impl_chunk_outcome: String = fixture
        .cat
        .query_row(
            "select json_extract(text, '$.outcome') from memory_chunks where item_id='impl' and kind='delegation_outcome'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(impl_chunk_outcome, "rework_required");
    assert_ne!(chunk_sequences(&fixture.cat), chunk_before);
}

#[test]
fn later_rejection_upgrades_rework_required_to_rejected_while_sources_exist() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    add_fixer(&fixture, "fixer", 'c', 'a', "2026-12-02T10:00:00Z", "2026-12-02T10:30:00Z");
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("impl").0, "rework_required");

    fixture.parent_message("pm1", "assistant", "2026-12-03T11:00:00Z", &rejected_line('a'));
    delegation::index_delegations(&fixture.cat, "2026-12-17T12:00:00Z").unwrap();
    assert_eq!(fixture.outcome_of("impl").0, "rejected");
    assert_eq!(fixture.outcome_of("fixer"), ("accepted".to_string(), 1));
}

#[test]
fn outcome_precedence_holds_regardless_of_sync_timing() {
    let incremental = catalog_fixture();
    incremental.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    delegation::index_delegations(&incremental.cat, NOW_ISO).unwrap();
    add_fixer(&incremental, "fixer", 'c', 'a', "2026-12-02T10:00:00Z", "2026-12-02T10:30:00Z");
    delegation::index_delegations(&incremental.cat, NOW_ISO).unwrap();
    incremental.parent_message("pm1", "assistant", "2026-12-03T11:00:00Z", &rejected_line('a'));
    delegation::index_delegations(&incremental.cat, NOW_ISO).unwrap();

    let at_once = catalog_fixture();
    at_once.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    add_fixer(&at_once, "fixer", 'c', 'a', "2026-12-02T10:00:00Z", "2026-12-02T10:30:00Z");
    at_once.parent_message("pm1", "assistant", "2026-12-03T11:00:00Z", &rejected_line('a'));
    delegation::index_delegations(&at_once.cat, NOW_ISO).unwrap();

    for id in ["impl", "fixer"] {
        assert_eq!(incremental.outcome_of(id), at_once.outcome_of(id), "delegation {id}");
    }
    assert_eq!(incremental.outcome_of("impl").0, "rejected");
    assert_eq!(chunk_sequences(&incremental.cat).len(), chunk_sequences(&at_once.cat).len());
}

#[test]
fn recomputing_unchanged_delegations_keeps_chunk_sequences() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.add_child(&routed_child("bad", 'b', "Rewrite parser", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.parent_message("pm1", "assistant", "2026-12-01T11:00:00Z", &rejected_line('b'));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    let chunks_before = chunk_sequences(&fixture.cat);
    assert_eq!(chunks_before.len(), 2);
    delegation::index_delegations(&fixture.cat, "2026-12-17T12:00:00Z").unwrap();
    delegation::index_delegations(&fixture.cat, "2026-12-18T12:00:00Z").unwrap();
    assert_eq!(chunk_sequences(&fixture.cat), chunks_before);

    fixture.add_child(&routed_child("later", 'c', "Another task", "2026-12-05T10:00:00Z", "2026-12-05T10:30:00Z"));
    delegation::index_delegations(&fixture.cat, "2026-12-18T12:00:00Z").unwrap();
    assert_eq!(chunk_sequences(&fixture.cat)[..chunks_before.len()], chunks_before[..]);
}

#[test]
fn pruned_delegations_keep_their_stored_outcome_when_their_sources_are_gone() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("impl", 'a', "Build exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.add_child(&routed_child("bad", 'b', "Rewrite parser", "2026-12-01T10:00:00Z", "2026-12-01T10:30:00Z"));
    fixture.parent_message("pm1", "assistant", "2026-12-01T11:00:00Z", &rejected_line('b'));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("impl").0, "accepted");
    assert_eq!(fixture.outcome_of("bad").0, "rejected");
    let chunks_before = chunk_sequences(&fixture.cat);

    for (id, letter) in [("impl", 'a'), ("bad", 'b')] {
        fixture.cat.execute("update subagents set route_id=? where subagent_id=?", [route(letter), id.to_string()]).unwrap();
    }
    fixture.cat.execute("delete from messages", []).unwrap();
    fixture.cat.execute("delete from actions", []).unwrap();
    tabularium::db::set_meta(&fixture.cat, "thin_pruned_at", "2026-12-10T00:00:00.000000000Z").unwrap();
    add_fixer(&fixture, "fixer", 'c', 'a', "2026-12-12T10:00:00Z", "2026-12-12T10:30:00Z");
    delegation::index_delegations(&fixture.cat, "2026-12-17T12:00:00Z").unwrap();
    assert_eq!(fixture.outcome_of("impl").0, "accepted");
    assert_eq!(fixture.outcome_of("bad").0, "rejected");
    assert_eq!(fixture.outcome_of("fixer"), ("accepted".to_string(), 1));
    assert_eq!(chunk_sequences(&fixture.cat)[..chunks_before.len()], chunks_before[..]);
}

#[test]
fn task_started_in_the_second_of_a_whole_second_prune_stamp_counts_as_pruned() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("same_second", 'a', "Same second", "2026-12-10T00:00:00.200Z", "2026-12-10T00:10:00Z"));
    fixture.add_child(&routed_child("next_second", 'b', "Next second", "2026-12-10T00:00:01.000Z", "2026-12-10T00:10:00Z"));
    tabularium::db::set_meta(&fixture.cat, "thin_pruned_at", "2026-12-10T00:00:00Z").unwrap();
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("same_second").0, "unknown");
    assert_eq!(fixture.outcome_of("next_second").0, "accepted");
}

#[test]
fn sub_second_prune_stamp_separates_tasks_started_in_the_same_second() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("before", 'a', "Before prune", "2026-12-10T00:00:00.200Z", "2026-12-10T00:10:00Z"));
    fixture.add_child(&routed_child("after", 'b', "After prune", "2026-12-10T00:00:00.400Z", "2026-12-10T00:10:00Z"));
    tabularium::db::set_meta(&fixture.cat, "thin_pruned_at", "2026-12-10T00:00:00.300000000Z").unwrap();
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("before").0, "unknown");
    assert_eq!(fixture.outcome_of("after").0, "accepted");
}

#[test]
fn run_without_completion_time_after_a_failed_run_leaves_completion_unknown() {
    let fixture = catalog_fixture();
    let retried = add_orphan_thread(&fixture, "retried", 'a', "2026-12-16T11:50:00Z");
    add_run(&fixture, &retried, "run-retried-1", 1, "failed", Some("2026-12-01T10:05:00Z"));
    add_run(&fixture, &retried, "run-retried-2", 2, "completed", None);
    let finished = add_orphan_thread(&fixture, "finished", 'b', "2026-12-16T11:50:00Z");
    add_run(&fixture, &finished, "run-finished-1", 1, "failed", Some("2026-12-01T10:05:00Z"));
    add_run(&fixture, &finished, "run-finished-2", 2, "completed", Some("2026-12-01T10:15:00Z"));
    let failed_last = add_orphan_thread(&fixture, "failed_last", 'c', "2026-12-16T11:50:00Z");
    add_run(&fixture, &failed_last, "run-failed-last-1", 1, "completed", Some("2026-12-01T10:05:00Z"));
    add_run(&fixture, &failed_last, "run-failed-last-2", 2, "failed", Some("2026-12-01T10:15:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of(&retried).0, "unknown");
    assert_eq!(fixture.outcome_of(&finished).0, "accepted");
    assert_eq!(fixture.outcome_of(&failed_last).0, "infrastructure_failure");
}

#[test]
fn timestamps_with_leading_whitespace_survive_the_date_prefilter() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("one", 'a', "Add collector", "2026-12-01T10:00:00Z", "2026-12-01T10:20:00Z"));
    fixture.parent_message("pm1", "assistant", "  2026-12-01T11:00:00Z", &rejected_line('a'));
    fixture.add_child(&routed_child("two", 'b', "Add exporter", "2026-12-01T10:00:00Z", "2026-12-01T10:20:00Z"));
    fixture.parent_message("pm2", "assistant", "\t2026-12-01T11:00:00Z", &rejected_line('b'));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("one").0, "rejected");
    assert_eq!(fixture.outcome_of("two").0, "rejected");
}

#[test]
fn aggregate_counts_chunks_whose_start_time_has_leading_whitespace() {
    let fixture = catalog_fixture();
    let started = (chrono::Utc::now() - chrono::Duration::hours(30)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let completed = (chrono::Utc::now() - chrono::Duration::hours(29)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    fixture.add_child(&routed_child("padded", 'a', "Padded", &format!("  {started}"), &completed));
    let now_iso = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    delegation::index_delegations(&fixture.cat, &now_iso).unwrap();
    let server_like = chunk_connection_from_catalog(&fixture.cat);
    let report = delegation::routing_outcomes_on(&server_like, 30, "").unwrap();
    assert_eq!(report["groups"][0]["n"], 1);
}

#[test]
fn delegations_whose_sources_were_thin_pruned_never_invent_an_outcome() {
    let fixture = catalog_fixture();
    fixture.add_child(&routed_child("stored", 'a', "Stored before prune", "2026-12-01T10:00:00Z", ""));
    fixture.add_child(&ChildSpec { status: "running", ..routed_child("openended", 'b', "Open ended", "2026-12-02T10:00:00Z", "") });
    delegation::index_delegations(&fixture.cat, "2026-12-03T00:00:00Z").unwrap();
    assert_eq!(fixture.outcome_of("stored").0, "unknown");
    assert_eq!(fixture.outcome_of("openended").0, "unknown");

    fixture.add_child(&routed_child("never_stored", 'c', "Never indexed", "2026-12-04T10:00:00Z", "2026-12-04T10:20:00Z"));
    fixture
        .cat
        .execute("update subagents set completed_at='2026-12-01T10:20:00Z', status='completed' where subagent_id='stored'", [])
        .unwrap();
    fixture.cat.execute("update subagents set route_id=?, status='completed' where subagent_id in ('stored', 'never_stored')", [route('a')]).unwrap();
    fixture.cat.execute("delete from messages", []).unwrap();
    fixture.cat.execute("delete from actions", []).unwrap();
    tabularium::db::set_meta(&fixture.cat, "thin_pruned_at", "2026-12-10T00:00:00Z").unwrap();
    fixture.add_child(&routed_child("after_prune", 'd', "Started after prune", "2026-12-12T10:00:00Z", "2026-12-12T10:20:00Z"));

    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of("stored").0, "unknown");
    assert_eq!(fixture.outcome_of("openended").0, "unknown");
    assert_eq!(fixture.outcome_of("never_stored").0, "unknown");
    assert_eq!(fixture.outcome_of("after_prune").0, "accepted");
}

fn prunable_fixture() -> SourceFixture {
    let fixture = source_fixture();
    let con = Connection::open(&fixture.db).unwrap();
    let message_row = |id: &str, thread: &str, role: &str, created: &str, text: &str| {
        con.execute(
            "insert into orchestration_v2_projection_messages values(?,?,'run0',?,?,?,?)",
            rusqlite::params![id, thread, role, json!({"text": text}).to_string(), created, created],
        )
        .unwrap();
    };
    let prompts = [
        ("implemented", "2026-12-02T10:00:00Z", format!("{}\nBuild it.", header('e', "feature"))),
        ("fixer", "2026-12-02T12:00:00Z", format!("{}\nRework-of: {}\nFix it.", header('f', "bug-fix"), route('e'))),
        ("discarded", "2026-12-03T10:00:00Z", format!("{}\nRewrite it.", header('g', "feature"))),
    ];
    for (id, started, prompt) in &prompts {
        let completed = started.replace("T10:00:00Z", "T10:20:00Z").replace("T12:00:00Z", "T12:20:00Z");
        insert_subagent(&con, id, started, &completed, prompt);
        message_row(&format!("{id}-brief"), &format!("child-{id}"), "user", started, prompt);
        message_row(&format!("{id}-reply"), &format!("child-{id}"), "assistant", &completed, "done");
    }
    message_row("parent-reject", "parent", "assistant", "2026-12-03T11:00:00Z", &format!("Rejected {}: wrong module", route('g')));
    con.execute(
        "insert into orchestration_v2_projection_threads values('thread:delegated-task:orphan','p1','Orphan','cursor','pi1','auto','default','main',null,?,'2026-12-04T10:00:00Z','2026-12-04T10:05:00Z',null,null)",
        [json!({"lineage": {"parentThreadId": "parent"}}).to_string()],
    )
    .unwrap();
    con.execute(
        "insert into orchestration_v2_projection_runs values('orphan-run','thread:delegated-task:orphan','pi1','completed','{}','2026-12-04T10:00:00Z','2026-12-04T10:05:00Z',1)",
        [],
    )
    .unwrap();
    message_row("orphan-brief", "thread:delegated-task:orphan", "user", "2026-12-04T10:00:00Z", &header('h', "review"));
    message_row("orphan-reply", "thread:delegated-task:orphan", "assistant", "2026-12-04T10:05:00Z", "findings");
    drop(con);
    fixture
}

type OutcomeRow = (String, String, i64);
type ChunkRow = (i64, String, String);

fn delegation_snapshot(root: &std::path::Path) -> (Vec<OutcomeRow>, Vec<ChunkRow>) {
    let cat = Connection::open(root.join("catalog.sqlite")).unwrap();
    let outcomes = cat
        .prepare("select delegation_id, outcome, retry_count from delegations order by delegation_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let chunks = cat
        .prepare("select seq, chunk_id, content_sha256 from memory_chunks where kind='delegation_outcome' order by seq")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (outcomes, chunks)
}

#[test]
fn thin_prune_then_sync_keeps_outcomes_and_exported_chunk_sequences() {
    let fixture = prunable_fixture();
    archive_run(&fixture);
    let (outcomes_before, chunks_before) = delegation_snapshot(&fixture.root);
    let outcome_of = |id: &str| outcomes_before.iter().find(|(name, _, _)| name == id).unwrap().clone();
    assert_eq!(outcome_of("implemented").1, "rework_required");
    assert_eq!(outcome_of("fixer"), ("fixer".to_string(), "accepted".to_string(), 1));
    assert_eq!(outcome_of("discarded").1, "rejected");
    assert_eq!(outcome_of("thread:delegated-task:orphan").1, "accepted");

    for segment in storage::walk_files(&fixture.root.join("sync")).into_iter().filter(|path| path.to_string_lossy().ends_with(".jsonl.zst")) {
        std::fs::remove_file(segment).unwrap();
    }
    let index = tabularium::archive_db::open_index(&fixture.root).unwrap();
    index
        .execute("insert or replace into remote_files values('sync/chunks/g/c1.jsonl.zst','r:c',10,1.0)", [])
        .unwrap();
    drop(index);
    let pruned = tabularium::cloud::thin_prune_local_data(&fixture.root, false, false).unwrap();
    assert!(pruned["catalog"]["cleared_messages"].as_i64().unwrap() > 0, "{pruned}");
    let pruned_at = tabularium::db::get_meta(&Connection::open(fixture.root.join("catalog.sqlite")).unwrap(), "thin_pruned_at")
        .unwrap()
        .unwrap();
    assert!(pruned_at.contains('.'), "prune stamp {pruned_at:?} has no sub-second part");

    let archive = Connection::open(fixture.root.join("db/t3code.sqlite")).unwrap();
    archive.execute("update versions set seen_at='2025-12-31T00:00:00Z'", []).unwrap();
    drop(archive);
    let con = Connection::open(&fixture.db).unwrap();
    con.execute(
        "insert into orchestration_v2_projection_messages values('after-prune','parent','run0','user',?,'2026-12-05T10:00:00Z','2026-12-05T10:00:00Z')",
        [json!({"text": "Unrelated follow-up"}).to_string()],
    )
    .unwrap();
    drop(con);
    let modified = std::fs::metadata(&fixture.db).unwrap().modified().unwrap() + std::time::Duration::from_secs(1);
    std::fs::File::options().write(true).open(&fixture.db).unwrap().set_modified(modified).unwrap();
    let resynced = archive_run(&fixture);
    assert_eq!(resynced["catalog"]["messages"], 1);
    assert_eq!(resynced["catalog"]["exported_chunks"], 1);
    let (outcomes_after, chunks_after) = delegation_snapshot(&fixture.root);
    assert_eq!(outcomes_after, outcomes_before);
    assert_eq!(chunks_after, chunks_before);
}

fn add_run_started(fixture: &CatalogFixture, thread_id: &str, run_id: &str, ordinal: Option<i64>, started_at: Option<&str>, status: &str, completed_at: Option<&str>) {
    fixture
        .cat
        .execute(
            "insert into runs(run_id, thread_id, ordinal, started_at, status, completed_at) values(?, ?, ?, ?, ?, ?)",
            rusqlite::params![run_id, thread_id, ordinal, started_at, status, completed_at],
        )
        .unwrap();
}

#[test]
fn the_latest_run_is_chosen_by_ordinal_then_start_instant_and_ambiguity_leaves_completion_unknown() {
    let fixture = catalog_fixture();
    let null_ordinal = add_orphan_thread(&fixture, "null_ordinal", 'a', "2026-12-16T11:50:00Z");
    add_run_started(&fixture, &null_ordinal, "a1", Some(1), Some("2026-12-01T10:00:00Z"), "completed", Some("2026-12-01T10:05:00Z"));
    add_run_started(&fixture, &null_ordinal, "a2", None, Some("2026-12-16T11:55:00Z"), "running", None);
    let tied_offset = add_orphan_thread(&fixture, "tied_offset", 'b', "2026-12-16T11:50:00Z");
    add_run_started(&fixture, &tied_offset, "b1", Some(1), Some("2026-12-01T10:00:00+02:00"), "completed", Some("2026-12-01T10:05:00+02:00"));
    add_run_started(&fixture, &tied_offset, "b2", Some(1), Some("2026-12-01T09:00:00Z"), "running", None);
    let tied_space = add_orphan_thread(&fixture, "tied_space", 'c', "2026-12-16T11:50:00Z");
    add_run_started(&fixture, &tied_space, "c1", Some(1), Some("2026-12-01T10:00:00Z"), "completed", Some("2026-12-01T10:05:00Z"));
    add_run_started(&fixture, &tied_space, "c2", Some(1), Some(" 2026-12-01 10:00:01Z"), "running", None);
    let tied_unknown_start = add_orphan_thread(&fixture, "tied_unknown_start", 'd', "2026-12-16T11:50:00Z");
    add_run_started(&fixture, &tied_unknown_start, "d1", Some(1), Some("2026-12-01T10:00:00Z"), "completed", Some("2026-12-01T10:05:00Z"));
    add_run_started(&fixture, &tied_unknown_start, "d2", Some(1), None, "running", None);
    let ordered = add_orphan_thread(&fixture, "ordered", 'e', "2026-12-16T11:50:00Z");
    add_run_started(&fixture, &ordered, "e1", Some(1), None, "failed", Some("2026-12-01T10:05:00Z"));
    add_run_started(&fixture, &ordered, "e2", Some(2), None, "completed", Some("2026-12-01T10:15:00Z"));
    delegation::index_delegations(&fixture.cat, NOW_ISO).unwrap();
    assert_eq!(fixture.outcome_of(&null_ordinal).0, "unknown");
    assert_eq!(fixture.outcome_of(&tied_offset).0, "unknown");
    assert_eq!(fixture.outcome_of(&tied_space).0, "unknown");
    assert_eq!(fixture.outcome_of(&tied_unknown_start).0, "unknown");
    assert_eq!(fixture.outcome_of(&ordered).0, "accepted");
}

#[test]
fn markers_match_ascii_keywords_and_split_on_a_lone_carriage_return() {
    let kelvin_rework = format!("Route: {} role=review\nRewor\u{212A}-of: {}", route('a'), route('b'));
    assert!(delegation::parse_brief_markers(&kelvin_rework).rework_of.is_empty());
    let kelvin_first_line = format!("Re-chec\u{212A} of {}", route('b'));
    assert!(delegation::parse_brief_markers(&kelvin_first_line).rework_of.is_empty());
    let carriage_split = format!("Route: {} role=review\rRework-of: {}", route('a'), route('b'));
    let markers = delegation::parse_brief_markers(&carriage_split);
    assert_eq!(markers.route.map(|header| header.route_id), Some(route('a')));
    assert_eq!(markers.rework_of, vec![route('b')]);
    let carriage_inside = format!("Route:\r{} role=review", route('a'));
    assert_eq!(delegation::parse_brief_markers(&carriage_inside).route, None);
}

#[test]
fn route_header_attributes_use_ascii_keys_and_separators() {
    let kelvin_key = format!("Route: {} role=review tas\u{212A}_kind=hotfix", route('a'));
    assert_eq!(delegation::parse_brief_markers(&kelvin_key).route.unwrap().task_kind, None);
    let kelvin_value = format!("Route: {} role=review task_kind=\u{212A}ind", route('a'));
    assert_eq!(delegation::parse_brief_markers(&kelvin_value).route.unwrap().task_kind, None);
    let nbsp_separator = format!("Route: {} role=review\u{00A0}task_kind=hotfix", route('a'));
    let header = delegation::parse_brief_markers(&nbsp_separator).route.unwrap();
    assert_eq!(header.task_kind, None);
    assert_eq!(header.role, "unknown");
    let plain = format!("Route: {} role=Bug_Fix\ttask_kind=Hot-Fix", route('a'));
    let header = delegation::parse_brief_markers(&plain).route.unwrap();
    assert_eq!((header.role.as_str(), header.task_kind.as_deref()), ("bug-fix", Some("hot-fix")));
}
