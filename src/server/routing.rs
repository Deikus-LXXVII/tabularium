use crate::db;
use crate::delegation;
use crate::server::store::MemoryStore;
use anyhow::Result;
use serde_json::Value;

pub fn compute_routing_outcomes(store: &MemoryStore, since_days: i64, project: &str) -> Result<Value> {
    let con = db::open_ro(&store.db_path)?;
    delegation::routing_outcomes_on(&con, since_days, project)
}
