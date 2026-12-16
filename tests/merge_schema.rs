use rusqlite::Connection;
use std::collections::BTreeSet;
use tabularium::catalog;

type SchemaObject = (String, String, String);

fn schema_objects(con: &Connection) -> BTreeSet<SchemaObject> {
    let mut statement = con
        .prepare("select type, name, coalesce(sql, '') from sqlite_master where name not like 'sqlite_%'")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .unwrap()
}

fn schema_shape(con: &Connection) -> BTreeSet<(String, String, Vec<String>)> {
    schema_objects(con)
        .into_iter()
        .map(|(kind, name, _)| {
            let mut columns = if kind == "table" { column_names(con, &name) } else { Vec::new() };
            columns.sort();
            (kind, name, columns)
        })
        .collect()
}

fn column_names(con: &Connection, table: &str) -> Vec<String> {
    let mut statement = con.prepare(&format!("pragma table_info({table})")).unwrap();
    statement.query_map([], |row| row.get::<_, String>(1)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

fn assert_catalog_has_both_sides(con: &Connection) {
    let objects = schema_objects(con);
    for table in ["experiment_files", "delegations", "subagents", "actions", "deleted_chunks"] {
        assert!(objects.iter().any(|(kind, name, _)| kind == "table" && name == table), "missing table {table}");
    }
    for column in ["route_id", "task_kind", "rework_of"] {
        assert!(column_names(con, "subagents").iter().any(|existing| existing == column), "subagents.{column}");
    }
    assert!(column_names(con, "actions").iter().any(|existing| existing == "route_id"));
    assert!(column_names(con, "deleted_chunks").iter().any(|existing| existing == "deleted_seq"));
}

fn downgrade_catalog_to_base_schema(con: &Connection) {
    con.execute_batch(
        "drop table delegations;
        alter table subagents drop column route_id;
        alter table subagents drop column task_kind;
        alter table subagents drop column rework_of;
        alter table actions drop column route_id;",
    )
    .unwrap();
}

#[test]
fn catalog_opens_twice_on_a_fresh_directory_and_equals_the_route_outcomes_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let first = catalog::open_catalog(tmp.path()).unwrap();
    assert_catalog_has_both_sides(&first);
    let after_first_open = schema_objects(&first);
    drop(first);
    let second = catalog::open_catalog(tmp.path()).unwrap();
    assert_catalog_has_both_sides(&second);
    assert_eq!(schema_objects(&second), after_first_open);
}

#[test]
fn catalog_at_the_shared_base_and_integration_schema_gains_the_delegation_schema_once() {
    let tmp = tempfile::tempdir().unwrap();
    let fresh_schema = {
        let fresh = catalog::open_catalog(tmp.path()).unwrap();
        let before_downgrade = schema_objects(&fresh);
        fresh
            .execute(
                "insert into subagents(subagent_id, parent_thread_id, status, model, role) values('sub-1', 'parent', 'completed', 'm', 'review')",
                [],
            )
            .unwrap();
        fresh
            .execute("insert into actions(item_id, thread_id, type, tool_name) values('act-1', 'parent', 'tool', 'delegate_task')", [])
            .unwrap();
        downgrade_catalog_to_base_schema(&fresh);
        assert!(!column_names(&fresh, "subagents").iter().any(|column| column == "route_id"));
        before_downgrade
    };
    for _ in 0..2 {
        let reopened = catalog::open_catalog(tmp.path()).unwrap();
        assert_catalog_has_both_sides(&reopened);
        assert_eq!(schema_objects(&reopened), fresh_schema);
        let role: String = reopened.query_row("select role from subagents where subagent_id = 'sub-1'", [], |row| row.get(0)).unwrap();
        assert_eq!(role, "review");
        let route_id: Option<String> = reopened.query_row("select route_id from subagents where subagent_id = 'sub-1'", [], |row| row.get(0)).unwrap();
        assert_eq!(route_id, None);
        let action_count: i64 = reopened.query_row("select count(*) from actions where item_id = 'act-1'", [], |row| row.get(0)).unwrap();
        assert_eq!(action_count, 1);
    }
}

#[test]
fn catalog_without_the_deleted_seq_column_and_without_delegations_upgrades_in_one_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let fresh_schema = {
        let fresh = catalog::open_catalog(tmp.path()).unwrap();
        let expected = schema_shape(&fresh);
        downgrade_catalog_to_base_schema(&fresh);
        fresh.execute_batch("alter table deleted_chunks drop column deleted_seq;").unwrap();
        expected
    };
    for _ in 0..2 {
        let reopened = catalog::open_catalog(tmp.path()).unwrap();
        assert_catalog_has_both_sides(&reopened);
        assert_eq!(schema_shape(&reopened), fresh_schema);
    }
}
