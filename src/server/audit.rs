use crate::server::config::Settings;
use crate::server::intelligence;
use crate::server::store::register_functions;
use crate::pyjson;
use anyhow::Result;
use std::path::PathBuf;

pub fn run(days: i64, db: &str, out_dir: &str) -> Result<()> {
    let settings = Settings::from_env();
    let db_path = if db.is_empty() { settings.db_path() } else { PathBuf::from(db) };
    let out = if out_dir.is_empty() { settings.data_dir.clone() } else { PathBuf::from(out_dir) };
    std::fs::create_dir_all(&out)?;
    let con = crate::db::open_ro(&db_path)?;
    register_functions(&con)?;
    let audit = intelligence::weekly_audit_on(&con, days)?;
    let json_path = out.join("audit-latest.json");
    let md_path = out.join("audit-latest.md");
    let tmp_json = out.join(".audit-latest.json.tmp");
    let tmp_md = out.join(".audit-latest.md.tmp");
    std::fs::write(&tmp_json, pyjson::pretty(&audit) + "\n")?;
    std::fs::write(&tmp_md, intelligence::format_audit_markdown(&audit))?;
    std::fs::rename(&tmp_json, &json_path)?;
    std::fs::rename(&tmp_md, &md_path)?;
    let alerts = audit["alerts"].as_array().map(Vec::len).unwrap_or(0);
    println!("wrote {} and {} (alerts={alerts})", json_path.display(), md_path.display());
    Ok(())
}
