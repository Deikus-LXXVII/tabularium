use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use tabularium::config::{DbSource, FileSource};
use tabularium::mirror::{self, RunOptions};
use tabularium::{catalog, cloud, query, storage, zstd_compat};

struct Fixture {
    _tmp: tempfile::TempDir,
    src_files: PathBuf,
    src_db: PathBuf,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    let src_files = base.join("src_files");
    fs::create_dir(&src_files).unwrap();
    let src_db = base.join("statev2.sqlite");
    let con = Connection::open(&src_db).unwrap();
    con.execute_batch(
        "create table projection_projects(project_id text primary key, title text, workspace_root text, created_at text, updated_at text, deleted_at text);
         create table orchestration_v2_projection_threads(thread_id text primary key, project_id text, title text, default_provider text, provider_instance_id text, runtime_mode text, interaction_mode text, branch text, worktree_path text, payload_json text, created_at text, updated_at text, archived_at text, deleted_at text);
         create table orchestration_v2_projection_runs(run_id text primary key, thread_id text, provider_instance_id text, status text, payload_json text, created_at text, started_at text, finished_at text, updated_at text);
         create table orchestration_v2_projection_messages(message_id text primary key, thread_id text, run_id text, role text, payload_json text, created_at text, updated_at text);
         create table orchestration_v2_projection_turn_items(item_id text primary key, thread_id text, run_id text, type text, status text, payload_json text, started_at text, updated_at text);
         create table orchestration_v2_projection_subagents(subagent_id text primary key, parent_thread_id text, child_thread_id text, status text, payload_json text, created_at text, updated_at text);
         insert into projection_projects values('p1','DemoProject','/workspace/demo','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',null);
         insert into orchestration_v2_projection_threads values('t1','p1','Demo Thread','demo','pi1','auto','default','main',null,'{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',null,null);",
    )
    .unwrap();
    con.execute(
        "insert into orchestration_v2_projection_messages values('m1','t1','r1','user',?,'2026-01-01T00:00:01Z','2026-01-01T00:00:01Z')",
        [json!({"text": "Token is sk-ant-api03-secretvalue1234567890abcdef and fix bug"}).to_string()],
    )
    .unwrap();
    Fixture { root: base.join("archive"), _tmp: tmp, src_files, src_db }
}

fn db_sources(path: &Path) -> Vec<DbSource> {
    vec![DbSource::new("t3code", path, &["projection_*", "orchestration_v2_projection_*"])]
}

fn options(files: Vec<FileSource>, dbs: Vec<DbSource>) -> RunOptions {
    RunOptions { file_sources: files, db_sources: dbs, update_catalog: true, redact_ingest: true }
}

fn run(root: &Path, opts: &RunOptions) -> Value {
    match mirror::run(root, opts) {
        Ok(stats) => stats,
        Err(err) => panic!("run failed: {err}"),
    }
}

fn read_zst_text(path: &Path) -> String {
    String::from_utf8(zstd_compat::read_all(path).unwrap()).unwrap()
}

fn files_with_suffix(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    storage::walk_files(dir).into_iter().filter(|p| p.to_string_lossy().ends_with(suffix)).collect()
}

#[test]
fn ingest_redacts_secrets_in_files_db_and_chunks() {
    let fx = fixture();
    fs::write(fx.src_files.join(".env"), "API_KEY=should_never_be_copied_12345\n").unwrap();
    fs::write(
        fx.src_files.join("session.jsonl"),
        json!({"msg": "key ghp_1234567890abcdefghij1234567890abcdef"}).to_string() + "\n",
    )
    .unwrap();
    fs::write(fx.src_files.join("hash@v2"), "api_key=extensionless_secret_99999\n").unwrap();
    let opts = options(vec![FileSource::new("demo", &fx.src_files)], db_sources(&fx.src_db));
    let stats = run(&fx.root, &opts);
    assert_eq!(stats["demo"]["skipped_secrets"], 1);
    assert!(!fx.root.join("files/demo/.env").exists());
    let kept = fs::read_to_string(fx.root.join("files/demo/session.jsonl")).unwrap();
    assert!(!kept.contains("ghp_1234567890"));
    assert!(kept.contains("[REDACTED:GITHUB_TOKEN]"));
    let extensionless = fs::read_to_string(fx.root.join("files/demo/hash@v2")).unwrap();
    assert!(!extensionless.contains("extensionless_secret_99999"));

    let rows = query::latest_rows(&fx.root, "t3code", "orchestration_v2_projection_messages").unwrap();
    assert_eq!(rows.len(), 1);
    let dumped = serde_json::to_string(&rows).unwrap();
    assert!(!dumped.contains("sk-ant-api03-secretvalue"));
    assert!(dumped.contains("[REDACTED:ANTHROPIC_KEY]"));

    let db_segs = files_with_suffix(&fx.root.join("sync/db/t3code"), ".jsonl.zst");
    assert!(!db_segs.is_empty());
    let seg_text = read_zst_text(&db_segs[0]);
    assert!(!seg_text.contains("sk-ant-api03-secretvalue"));
    assert!(seg_text.starts_with("{\"tbl\":"));

    let chunk_segs = files_with_suffix(&fx.root.join("sync/chunks"), ".jsonl.zst");
    assert!(!chunk_segs.is_empty());
    let chunk_text = read_zst_text(&chunk_segs[0]);
    assert!(!chunk_text.contains("sk-ant-api03-secretvalue"));
    let first: Value = serde_json::from_str(chunk_text.lines().next().unwrap()).unwrap();
    assert_eq!(first["op"], "upsert");
    assert_eq!(first["kind"], "user_message");
    assert_eq!(first["project_title"], "DemoProject");
    assert_eq!(first["redacted"], true);

    let second = run(&fx.root, &opts);
    assert_eq!(second["t3code"]["unchanged"], true);
}

#[test]
fn large_text_files_stream_redact_across_chunk_boundaries() {
    let fx = fixture();
    let mut body = vec![b'a'; (4 << 20) - 30];
    body.extend_from_slice(b" ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n");
    body.extend_from_slice(b"\xff\xfe invalid utf8 then api_key=boundary_secret_777777\n");
    let pad_to_second = (8 << 20) - 19 - body.len();
    body.extend(std::iter::repeat_n(b'b', pad_to_second));
    body.extend_from_slice(b" api_key=BOUNDARYSECRETVALUE99999TAIL\n");
    let pad_to_nul = (12 << 20) - 10 - body.len();
    body.extend(std::iter::repeat_n(b'c', pad_to_nul));
    body.push(0u8);
    body.extend(std::iter::repeat_n(b'd', 5000));
    body.extend_from_slice(b" api_key=nul_window_secret_424242\n");
    fs::write(fx.src_files.join("terminal"), &body).unwrap();
    let opts = options(vec![FileSource::new("big", &fx.src_files)], Vec::new());
    run(&fx.root, &opts);
    let kept = fs::read(fx.root.join("files/big/terminal")).unwrap();
    let contains = |needle: &[u8]| kept.windows(needle.len()).any(|w| w == needle);
    assert!(!contains(b"ghp_ABCDEFGHIJ"));
    assert!(!contains(b"Zabcdefghij"));
    assert!(!contains(b"boundary_secret_777777"));
    assert!(!contains(b"BOUNDARYSECRETVALUE99999TAIL"));
    assert!(!contains(b"VALUE99999TAIL"));
    assert!(!contains(b"nul_window_secret_424242"));
    assert!(contains(b"\xff\xfe invalid utf8"));
    assert!(kept.len() > 11 << 20);
}

#[test]
fn stream_redact_handles_pem_blocks_and_long_tokens_across_boundaries() {
    let fx = fixture();
    let pem = concat!(
        "-----BEGIN RSA PRIVATE KEY-----\n",
        "MIIEowIBAAKCAQEA0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF\n",
        "MIIEowIBAAKCAQEA0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF\n",
        "LEAKPRIVKEYTAILLINE1234567890ABCD\n",
        "-----END RSA PRIVATE KEY-----\n",
    );
    let mut pem_big = vec![b'x'; (4 << 20) - 165];
    pem_big.push(b'\n');
    pem_big.extend_from_slice(pem.as_bytes());
    pem_big.extend_from_slice(b"after pem ok\n");
    fs::write(fx.src_files.join("pem_big.log"), &pem_big).unwrap();

    let mut pem_small = vec![b'y'; 8037];
    pem_small.push(b'\n');
    pem_small.extend_from_slice(pem.as_bytes());
    pem_small.extend(std::iter::repeat_n(b'z', 5000));
    fs::write(fx.src_files.join("pem_small.log"), &pem_small).unwrap();

    let mut long_tok = vec![b'a'; (4 << 20) - 5200];
    long_tok.push(b' ');
    long_tok.extend_from_slice(b"ghp_");
    long_tok.extend(std::iter::repeat_n(b'Q', 5200));
    long_tok.extend_from_slice(b"Zz9LongTailLEAK\n");
    fs::write(fx.src_files.join("long_tok.log"), &long_tok).unwrap();

    let opts = options(vec![FileSource::new("edge", &fx.src_files)], Vec::new());
    run(&fx.root, &opts);

    let kept_big = fs::read(fx.root.join("files/edge/pem_big.log")).unwrap();
    assert!(!kept_big.windows(19).any(|w| w == b"LEAKPRIVKEYTAILLINE"));
    assert!(!kept_big.windows(20).any(|w| w == b"END RSA PRIVATE KEY"));
    assert!(kept_big.windows(22).any(|w| w == b"[REDACTED:PRIVATE_KEY]"));

    let kept_small = fs::read(fx.root.join("files/edge/pem_small.log")).unwrap();
    assert!(!kept_small.windows(19).any(|w| w == b"LEAKPRIVKEYTAILLINE"));
    assert!(!kept_small.windows(20).any(|w| w == b"END RSA PRIVATE KEY"));

    let kept_tok = fs::read(fx.root.join("files/edge/long_tok.log")).unwrap();
    assert!(!kept_tok.windows(15).any(|w| w == b"Zz9LongTailLEAK"));
    assert!(!kept_tok.windows(4).any(|w| w == b"QQQQ"));
    assert!(kept_tok.windows(23).any(|w| w == b"[REDACTED:GITHUB_TOKEN]"));

    let mut nl_aligned = Vec::with_capacity((4 << 20) + 1024);
    let line = b"info ok\n";
    while nl_aligned.len() < (4 << 20) - 4112 {
        nl_aligned.extend_from_slice(line);
    }
    nl_aligned.extend_from_slice(b"note ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456\n");
    while nl_aligned.len() + 8 <= (4 << 20) {
        nl_aligned.extend_from_slice(line);
    }
    while nl_aligned.len() < (4 << 20) - 1 {
        nl_aligned.push(b'x');
    }
    nl_aligned.push(b'\n');
    assert_eq!(nl_aligned[(4 << 20) - 1], b'\n');
    nl_aligned.extend_from_slice(b"tail ok\n");
    fs::write(fx.src_files.join("nl_aligned.log"), &nl_aligned).unwrap();

    let mut giant_pem = vec![b'p'; 2_500_000];
    giant_pem.push(b'\n');
    giant_pem.extend_from_slice(b"-----BEGIN RSA PRIVATE KEY-----\n");
    let b64_line = b"MIIEowIBAAKCAQEA0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF\n";
    while giant_pem.len() < (4 << 20) + 8192 {
        giant_pem.extend_from_slice(b64_line);
    }
    giant_pem.extend_from_slice(b"LEAKGIANTPEMTAIL999999999999\n-----END RSA PRIVATE KEY-----\nafter giant pem ok\n");
    fs::write(fx.src_files.join("giant_pem.log"), &giant_pem).unwrap();

    run(&fx.root, &opts);
    let kept_nl = fs::read(fx.root.join("files/edge/nl_aligned.log")).unwrap();
    assert!(!kept_nl.windows(36).any(|w| w == b"ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456"));
    assert!(kept_nl.windows(23).any(|w| w == b"[REDACTED:GITHUB_TOKEN]"));

    let kept_giant = fs::read(fx.root.join("files/edge/giant_pem.log")).unwrap();
    assert!(!kept_giant.windows(16).any(|w| w == b"LEAKGIANTPEMTAIL"));
    assert!(!kept_giant.windows(19).any(|w| w == b"END RSA PRIVATE KEY"));
    assert!(kept_giant.windows(22).any(|w| w == b"[REDACTED:PRIVATE_KEY]"));
    assert!(kept_giant.windows(18).any(|w| w == b"after giant pem ok"));
}

#[test]
fn thin_prune_safety_gates_and_incremental_dedup() {
    let fx = fixture();
    let opts = options(Vec::new(), db_sources(&fx.src_db));
    run(&fx.root, &opts);

    let blocked = cloud::thin_prune_local_data(&fx.root, true, false).unwrap();
    assert!(blocked["skipped_dbs"].get("t3code").is_some());
    assert!(!blocked["catalog"]["skipped"].is_null());

    let idx = mirror::open_index(&fx.root).unwrap();
    idx.execute_batch(
        "insert or replace into remote_files values('sync/db/t3code/b/p1.jsonl.zst','r:t',10,1.0);
         insert or replace into remote_files values('sync/chunks/g/c1.jsonl.zst','r:c',10,1.0);
         update db_sync_coverage set genesis=0 where db='t3code';",
    )
    .unwrap();
    drop(idx);
    for path in files_with_suffix(&fx.root.join("sync"), ".jsonl.zst") {
        fs::remove_file(path).unwrap();
    }
    let no_backfill = cloud::thin_prune_local_data(&fx.root, true, true).unwrap();
    assert!(no_backfill["skipped_dbs"]["t3code"].as_str().unwrap().contains("backfill"));

    let idx = mirror::open_index(&fx.root).unwrap();
    idx.execute_batch(
        "insert or replace into remote_files values('sync/db/t3code/backfill-1/p1.jsonl.zst','r:bf',10,1.0);
         update db_sync_coverage set dirty=1, dirty_reason='io error' where db='t3code';",
    )
    .unwrap();
    drop(idx);
    let dirty = cloud::thin_prune_local_data(&fx.root, true, true).unwrap();
    assert!(dirty["skipped_dbs"]["t3code"].as_str().unwrap().contains("dirty"));

    let idx = mirror::open_index(&fx.root).unwrap();
    idx.execute("update db_sync_coverage set dirty=0, dirty_reason='' where db='t3code'", []).unwrap();
    drop(idx);
    let arc = Connection::open(fx.root.join("db/t3code.sqlite")).unwrap();
    arc.execute("update versions set seen_at='2025-12-31T00:00:00Z' where tbl='orchestration_v2_projection_messages'", []).unwrap();
    drop(arc);

    let pruned = cloud::thin_prune_local_data(&fx.root, true, false).unwrap();
    assert_eq!(pruned["skipped_dbs"], json!({}));
    assert!(pruned["dbs"]["t3code"]["pruned_rows"].as_i64().unwrap() >= 1);
    assert!(pruned["catalog"]["pruned_chunks"].as_i64().unwrap() >= 1);

    assert!(catalog::sync_catalog(&fx.root, true, true).is_err());
    assert!(query::iter_memory_chunks(&fx.root, 0, 1000, None, None, false).is_err());

    let con = Connection::open(&fx.src_db).unwrap();
    con.execute(
        "insert into orchestration_v2_projection_messages values('m2','t1','r1','assistant',?,'2026-01-02T00:00:01Z','2026-01-02T00:00:01Z')",
        [json!({"text": "Second message after thin prune"}).to_string()],
    )
    .unwrap();
    drop(con);
    let meta = fs::metadata(&fx.src_db).unwrap();
    let bumped = meta.modified().unwrap() + std::time::Duration::from_secs(1);
    fs::File::options().write(true).open(&fx.src_db).unwrap().set_modified(bumped).unwrap();
    let res = run(&fx.root, &opts);
    assert_eq!(res["t3code"]["versions"], 1);
    assert_eq!(res["catalog"]["exported_chunks"], 1);
}

#[test]
fn legacy_madelta1_and_tbdelta1_roundtrip() {
    let mut key = b"header-".to_vec();
    key.extend(std::iter::repeat_n(b'a', 2048));
    let mut target = key.clone();
    target.extend_from_slice(b"\nappended-tail-data");
    let key_name = "0".repeat(40);
    let frame = zstd_compat::compress_prefix_delta(&target, &key, 3).unwrap();
    let mut legacy = b"MADELTA1".to_vec();
    legacy.push(key_name.len() as u8);
    legacy.extend_from_slice(key_name.as_bytes());
    legacy.extend_from_slice(&frame);
    let (parsed, _) = storage::delta_header(&legacy).unwrap();
    assert_eq!(parsed, key_name);
    assert_eq!(storage::apply_delta(&legacy, &key).unwrap(), target);
    let modern = storage::make_delta(&target, &key_name, &key).unwrap();
    assert!(modern.starts_with(b"TBDELTA1"));
    assert_eq!(storage::apply_delta(&modern, &key).unwrap(), target);
    assert!(storage::delta_header(b"NOTADELTA").is_err());
}

#[test]
fn pack_deltas_versions_and_verify_reads_back() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("archive");
    let folder = root.join("versions/demo/log.txt");
    fs::create_dir_all(&folder).unwrap();
    let mut base = Vec::new();
    let mut state = 12345u64;
    while base.len() < (1 << 20) + 4096 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        base.extend_from_slice(format!("line {state:x}\n").as_bytes());
    }
    let mut names = Vec::new();
    for step in 0..3u8 {
        let mut data = base.clone();
        data.extend(std::iter::repeat_n(b'x', 100 * (step as usize + 1)));
        let name = storage::sha1_hex(&data);
        fs::write(folder.join(&name), &data).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200 - step as u64);
        fs::File::options().write(true).open(folder.join(&name)).unwrap().set_modified(old).unwrap();
        names.push(name);
    }
    let stats = storage::pack(&root, 3600.0, None);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.packed, 1);
    assert_eq!(stats.deltas, 2);
    let mut lines = Vec::new();
    let verified = storage::verify(&root, true, &mut |line| lines.push(line));
    assert_eq!(verified.bad, 0, "{lines:?}");
    assert_eq!(verified.deltas, 2);
    for name in &names {
        let plain = folder.join(name);
        assert!(!plain.exists());
        assert_eq!(storage::sha1_hex(&storage::open_kept(&root, &plain).unwrap()), *name);
    }
}

#[test]
fn fornax_experiments_are_indexed_as_colab_chunks() {
    let fx = fixture();
    let exp_dir = fx.src_files.join("experiments");
    fs::create_dir(&exp_dir).unwrap();
    let records = [
        json!({"id": "exp-7", "project": "DemoProject", "status": "crashed", "gpu": "L4", "error": "CUDA out of memory", "diagnosis": "batch 64 too large", "hint": "use batch 16"}),
        json!({"id": "exp-8", "project": "DemoProject", "status": "completed", "gpu": "A100", "efficiency": "GPU util 91%"}),
    ];
    let body: String = records.iter().map(|r| r.to_string() + "\n").collect();
    fs::write(exp_dir.join("2026-12.jsonl"), body).unwrap();
    let opts = options(vec![FileSource::new("fornax-experiments", &exp_dir)], Vec::new());
    let stats = run(&fx.root, &opts);
    assert_eq!(stats["catalog"]["colab_experiments"], 2);
    let chunks = query::iter_memory_chunks(&fx.root, 0, 100, Some("colab_experiment"), None, false).unwrap();
    assert_eq!(chunks.len(), 2);
    let failed = chunks.iter().find(|c| c["chunk_id"] == "fornax:exp:exp-7").unwrap();
    assert_eq!(failed["status"], "failed");
    assert!(failed["text"].as_str().unwrap().contains("Diagnosis: batch 64 too large"));
    let hits = query::search_archive(&fx.root, "CUDA", Some("colab_experiment"), None, None, 5).unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn fornax_v1_and_v2_experiment_cards_are_indexed_and_session_lost_is_infrastructure() {
    let fx = fixture();
    let exp_dir = fx.src_files.join("experiments");
    fs::create_dir(&exp_dir).unwrap();
    let digest = "ab".repeat(32);
    let records = [
        json!({"event": "job_failed", "job_id": "job-v1", "name": "legacy", "status": "failed", "accelerator": "L4", "diagnosis": {"kind": "cuda_oom"}}),
        json!({"schema": 2, "event": "job_completed", "job_id": "job-v2", "status": "completed", "experiment_id": "exp-lora-7",
               "parent_experiment_id": "exp-lora-6", "project_id": "proj-a", "thread_id": "thread-9", "script_digest": digest,
               "dataset_digest": "sha256:data-1", "accelerator": "A100", "high_mem": true, "precision": "bf16", "micro_batch_size": 16,
               "expected_vram_gb": 60.0, "observed_peak_vram_gb": 31.5, "observed_gpu_util_avg": 82.4, "steps": 1200,
               "duration_sec": 3600.0, "estimated_cu": 6.73, "cu_estimate_basis": "rate_x_time", "outcome": "succeeded",
               "artifact_status": "delivered"}),
        json!({"schema": 2, "event": "job_session_lost", "job_id": "job-lost", "status": "session_lost", "experiment_id": "exp-lora-8",
               "project_id": "proj-a", "accelerator": "A100", "duration_sec": 900.0, "estimated_cu": 1.68,
               "cu_estimate_basis": "rate_x_time", "outcome": "session_lost"}),
        json!({"schema": 2, "event": "job_session_lost", "job_id": "job-stop", "status": "session_lost", "experiment_id": "exp-lora-9",
               "accelerator": "T4", "outcome": "stopped"}),
    ];
    let body: String = records.iter().map(|r| r.to_string() + "\n").collect();
    fs::write(exp_dir.join("2026-12.jsonl"), body).unwrap();
    let opts = options(vec![FileSource::new("fornax-experiments", &exp_dir)], Vec::new());
    let stats = run(&fx.root, &opts);
    assert_eq!(stats["catalog"]["colab_experiments"], 4);
    let chunks = query::iter_memory_chunks(&fx.root, 0, 100, Some("colab_experiment"), None, false).unwrap();
    let find = |id: &str| chunks.iter().find(|c| c["chunk_id"] == format!("fornax:exp:{id}")).unwrap_or_else(|| panic!("missing {id}"));

    let legacy = find("job-v1");
    assert_eq!(legacy["status"], "failed");
    assert!(legacy["text"].as_str().unwrap().contains("Failure category: code"));

    let card = find("job-v2");
    assert_eq!(card["status"], "completed");
    assert_eq!(card["thread_id"], "thread-9");
    assert_eq!(card["project_title"], "proj-a");
    assert_eq!(card["model"], "A100");
    let text = card["text"].as_str().unwrap();
    for expected in [
        "Experiment: exp-lora-7",
        "Parent experiment: exp-lora-6",
        "Script digest:",
        "Dataset digest: sha256:data-1",
        "Precision: bf16",
        "Micro batch size: 16",
        "Steps: 1200",
        "Expected VRAM (GB): 60",
        "Observed peak VRAM (GB): 31.5",
        "Observed GPU utilisation (%): 82.4",
        "Estimated CU: 6.73",
        "CU estimate basis: rate_x_time",
        "Outcome: succeeded",
        "Artifact status: delivered",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }
    assert!(!text.contains("Failure category"));

    let lost = find("job-lost");
    assert_eq!(lost["status"], "session_lost");
    assert!(lost["text"].as_str().unwrap().contains("Failure category: infrastructure"));

    let stopped = find("job-stop");
    assert_eq!(stopped["status"], "stopped");
    assert!(!stopped["text"].as_str().unwrap().contains("Failure category"));

    let hits = query::search_archive(&fx.root, "exp-lora-7", Some("colab_experiment"), None, None, 5).unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn experiment_chunk_ids_stay_stable_for_v1_and_use_job_id_for_v2_across_reingest() {
    let fx = fixture();
    let exp_dir = fx.src_files.join("experiments");
    fs::create_dir(&exp_dir).unwrap();
    let records = [
        json!({"experiment_id": "exp-A", "job_id": "job-A", "project": "DemoProject", "status": "completed", "gpu": "L4"}),
        json!({"schema": 2, "job_id": "retry-1", "experiment_id": "exp-R", "outcome": "failed", "accelerator": "T4"}),
        json!({"schema": 2, "job_id": "retry-2", "experiment_id": "exp-R", "outcome": "succeeded", "accelerator": "T4"}),
    ];
    let body: String = records.iter().map(|r| r.to_string() + "\n").collect();
    fs::write(exp_dir.join("2026-12.jsonl"), body).unwrap();
    let opts = options(vec![FileSource::new("fornax-experiments", &exp_dir)], Vec::new());
    run(&fx.root, &opts);
    let chunk_ids = || -> Vec<String> {
        let mut ids: Vec<String> = query::iter_memory_chunks(&fx.root, 0, 100, Some("colab_experiment"), None, false)
            .unwrap()
            .iter()
            .map(|chunk| chunk["chunk_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(chunk_ids(), vec!["fornax:exp:exp-A", "fornax:exp:retry-1", "fornax:exp:retry-2"]);

    let shorter = records[0].to_string() + "\n";
    fs::write(exp_dir.join("2026-12.jsonl"), shorter).unwrap();
    run(&fx.root, &opts);
    assert_eq!(chunk_ids(), vec!["fornax:exp:exp-A", "fornax:exp:retry-1", "fornax:exp:retry-2"]);
}

#[test]
fn thin_prune_migrates_a_catalog_written_before_the_fact_columns_existed() {
    let fx = fixture();
    let opts = options(Vec::new(), db_sources(&fx.src_db));
    run(&fx.root, &opts);
    let idx = mirror::open_index(&fx.root).unwrap();
    idx.execute_batch(
        "insert or replace into remote_files values('sync/db/t3code/backfill-1/p1.jsonl.zst','r:bf',10,1.0);
         insert or replace into remote_files values('sync/chunks/g/c1.jsonl.zst','r:c',10,1.0);
         update db_sync_coverage set genesis=0, dirty=0, dirty_reason='' where db='t3code';",
    )
    .unwrap();
    drop(idx);
    for path in files_with_suffix(&fx.root.join("sync"), ".jsonl.zst") {
        fs::remove_file(path).unwrap();
    }
    let legacy = Connection::open(fx.root.join("catalog.sqlite")).unwrap();
    for column in ["exit_code", "exit_conflict", "output_tail", "output_tail_whole", "output_signals"] {
        let _ = legacy.execute(&format!("alter table memory_chunks drop column {column}"), []);
    }
    let remaining: Vec<String> = legacy.prepare("pragma table_info(memory_chunks)").unwrap().query_map([], |row| row.get(1)).unwrap().collect::<Result<_, _>>().unwrap();
    assert!(!remaining.iter().any(|name| name == "output_tail"), "the fixture must look like a 1.1.0 catalog: {remaining:?}");
    drop(legacy);

    let pruned = cloud::thin_prune_local_data(&fx.root, false, false).unwrap();
    assert!(pruned["catalog"]["pruned_chunks"].as_i64().unwrap() >= 1, "{pruned}");
    let migrated = Connection::open(fx.root.join("catalog.sqlite")).unwrap();
    let columns: Vec<String> = migrated.prepare("pragma table_info(memory_chunks)").unwrap().query_map([], |row| row.get(1)).unwrap().collect::<Result<_, _>>().unwrap();
    for column in ["exit_code", "exit_conflict", "output_tail", "output_tail_whole", "output_signals"] {
        assert_eq!(columns.iter().filter(|name| name.as_str() == column).count(), 1, "{column}");
    }
}
