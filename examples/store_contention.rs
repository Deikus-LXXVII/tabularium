use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tabularium::server::config::Settings;
use tabularium::server::embedder::{truncate_and_normalize, Embedder};
use tabularium::server::http::AppState;
use tabularium::server::intelligence;
use tabularium::server::store::MemoryStore;
use tabularium::server::worker::SyncWorker;

const VECTOR_DIM: usize = 64;
const UPSERT_BATCH: usize = 64;
const SAVE_EVERY_BATCHES: usize = 16;
const PROJECTS: usize = 10;

struct HashEmbedder;

impl HashEmbedder {
    fn vector(text: &str) -> Vec<f32> {
        let mut out = vec![0f32; VECTOR_DIM];
        for (position, byte) in text.bytes().enumerate() {
            out[position % VECTOR_DIM] += f32::from(byte % 31) + 1.0;
        }
        truncate_and_normalize(out, VECTOR_DIM)
    }
}

impl Embedder for HashEmbedder {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(records.iter().map(|record| Self::vector(record.get("text").and_then(Value::as_str).unwrap_or(""))).collect())
    }

    fn embed_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        Ok(Self::vector(query))
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|raw| raw.parse().ok()).unwrap_or(default)
}

fn thread_records(thread_number: usize, chunks_per_thread: usize, next_seq: &mut i64) -> Vec<Map<String, Value>> {
    let project = format!("Project-{}", thread_number % PROJECTS);
    let thread_id = format!("thr-{thread_number:06}");
    let mut records = Vec::with_capacity(chunks_per_thread);
    for turn in 0..chunks_per_thread {
        let seq = *next_seq;
        *next_seq += 1;
        let minute = turn % 60;
        let created_at = format!("2026-01-{:02}T{:02}:{minute:02}:00Z", 1 + thread_number % 28, 1 + turn / 60);
        let (kind, tool_name, status, text) = match turn % 4 {
            0 => ("user_message", "", "", format!("Fix the retry loop in module_{thread_number} so requests stop failing")),
            1 => (
                "command_execution",
                "command_execution",
                "failed",
                format!(
                    "[command_execution] (failed)\nInput: cargo test -p module_{thread_number}\nOutput: error[E0{:03}]: mismatched types in src/mod_{thread_number}.rs line {turn}",
                    thread_number % 1000
                ),
            ),
            2 => ("file_change", "file_change", "completed", format!("Edited src/mod_{thread_number}.rs to add exponential backoff")),
            _ => (
                "assistant_message",
                "",
                "",
                format!("The retry loop without jitter didn't work. Fixed module_{thread_number} by adding backoff and batching."),
            ),
        };
        let record = json!({
            "seq": seq, "chunk_id": format!("chunk:{seq}"), "content_sha256": format!("sha-{seq}"), "generation": "gen-bench",
            "kind": kind, "thread_id": thread_id, "project_title": project, "run_id": format!("run-{thread_number}"),
            "provider": "bench", "model": "bench-model", "tool_name": tool_name, "status": status,
            "file_paths": [format!("src/mod_{thread_number}.rs")], "created_at": created_at, "text": text,
        });
        records.push(record.as_object().cloned().unwrap_or_default());
    }
    records
}

#[derive(Default)]
struct Latencies {
    by_endpoint: Vec<(&'static str, Vec<Duration>)>,
}

impl Latencies {
    fn record(&mut self, endpoint: &'static str, elapsed: Duration) {
        match self.by_endpoint.iter_mut().find(|(name, _)| *name == endpoint) {
            Some((_, samples)) => samples.push(elapsed),
            None => self.by_endpoint.push((endpoint, vec![elapsed])),
        }
    }

    fn merge(&mut self, other: Latencies) {
        for (endpoint, samples) in other.by_endpoint {
            for sample in samples {
                self.record(endpoint, sample);
            }
        }
    }
}

fn percentile(sorted: &[Duration], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let position = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
    sorted[position].as_secs_f64() * 1000.0
}

fn reader_loop(app: &AppState, reader_number: usize, done: &AtomicBool, request_counter: &AtomicUsize) -> Latencies {
    let headers = vec![("Host".to_string(), "127.0.0.1:8742".to_string())];
    let mut latencies = Latencies::default();
    let mut round = 0usize;
    while !done.load(Ordering::SeqCst) {
        let unique = request_counter.fetch_add(1, Ordering::SeqCst);
        let project = format!("Project-{}", (reader_number + round) % PROJECTS);
        let (endpoint, method, path, body) = match round % 4 {
            0 => ("health", "GET", "/health", Value::Null),
            1 => ("search", "POST", "/search", json!({"query": format!("retry backoff module_{unique}"), "limit": 10})),
            2 => ("brief", "POST", "/brief", json!({"project": project, "query": format!("mismatched types {unique}")})),
            _ => ("resume", "POST", "/resume", json!({"project": project, "since_seq": unique % 1000})),
        };
        let payload = if body.is_null() { Vec::new() } else { body.to_string().into_bytes() };
        let started = Instant::now();
        let reply = app.handle(method, path, &headers, &payload);
        let elapsed = started.elapsed();
        assert_eq!(reply.status, 200, "{path} failed: {}", reply.body);
        latencies.record(endpoint, elapsed);
        round += 1;
    }
    latencies
}

fn measure_phase(app: &Arc<AppState>, readers: usize, phase: &str, work: impl FnOnce()) {
    let done = Arc::new(AtomicBool::new(false));
    let request_counter = Arc::new(AtomicUsize::new(0));
    let collected = Arc::new(Mutex::new(Latencies::default()));
    let handles: Vec<_> = (0..readers)
        .map(|reader_number| {
            let app = Arc::clone(app);
            let done = Arc::clone(&done);
            let request_counter = Arc::clone(&request_counter);
            let collected = Arc::clone(&collected);
            std::thread::spawn(move || {
                let latencies = reader_loop(&app, reader_number, &done, &request_counter);
                collected.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).merge(latencies);
            })
        })
        .collect();
    let started = Instant::now();
    work();
    let worker_seconds = started.elapsed().as_secs_f64();
    done.store(true, Ordering::SeqCst);
    for handle in handles {
        handle.join().expect("reader thread");
    }
    println!("phase={phase} worker_seconds={worker_seconds:.2} readers={readers}");
    let mut collected = collected.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for (endpoint, samples) in collected.by_endpoint.iter_mut() {
        samples.sort();
        println!(
            "  {endpoint:<7} requests={:<6} p50_ms={:<9.2} p99_ms={:<9.2} max_ms={:.2}",
            samples.len(),
            percentile(samples, 0.50),
            percentile(samples, 0.99),
            percentile(samples, 1.0),
        );
    }
}

fn main() -> anyhow::Result<()> {
    let thread_count = env_usize("BENCH_THREADS", 2000);
    let chunks_per_thread = env_usize("BENCH_CHUNKS_PER_THREAD", 20);
    let readers = env_usize("BENCH_READERS", 8);
    let scratch = tempfile::tempdir()?;
    let mut settings = Settings::from_env();
    settings.data_dir = scratch.path().join("server");
    settings.chunks_dir_override = Some(scratch.path().join("chunks"));
    settings.vector_dim = VECTOR_DIM;
    settings.rclone_remote = String::new();
    settings.bind_host = "127.0.0.1".into();
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), VECTOR_DIM, settings.concurrent_searches().max(readers + 1))?);
    let embedder: Arc<dyn Embedder> = Arc::new(HashEmbedder);
    let worker = SyncWorker::new(settings.clone(), Arc::clone(&store), Arc::clone(&embedder));
    let app = Arc::new(AppState::new(settings.clone(), Arc::clone(&store), Arc::clone(&embedder), worker, String::new()));

    let mut next_seq = 1i64;
    let warmup: Vec<Map<String, Value>> = (0..PROJECTS).flat_map(|number| thread_records(number, 4, &mut next_seq)).collect();
    store.upsert_batch(&warmup, &embedder.embed_passages(&warmup)?)?;
    let records: Vec<Map<String, Value>> =
        (PROJECTS..PROJECTS + thread_count).flat_map(|number| thread_records(number, chunks_per_thread, &mut next_seq)).collect();
    println!("chunks={} threads={thread_count} vector_dim={VECTOR_DIM}", records.len() + warmup.len());

    measure_phase(&app, readers, "upsert", || {
        for (batch_number, batch) in records.chunks(UPSERT_BATCH).enumerate() {
            let vectors = embedder.embed_passages(batch).expect("embed");
            store.upsert_batch(batch, &vectors).expect("upsert");
            if batch_number % SAVE_EVERY_BATCHES == 0 {
                store.save_vectors().expect("save vectors");
            }
        }
        store.save_vectors().expect("save vectors");
    });
    measure_phase(&app, readers, "distill", || {
        intelligence::refresh_intelligence(&store).expect("refresh intelligence");
    });
    let idle_seconds = env_usize("BENCH_IDLE_SECONDS", 10) as u64;
    measure_phase(&app, readers, "idle", || std::thread::sleep(Duration::from_secs(idle_seconds)));
    Ok(())
}
