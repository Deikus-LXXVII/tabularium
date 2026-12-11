use crate::pyjson::{py_str, truthy};
use crate::server::cache::Lru;
use crate::server::config::Settings;
use crate::text::char_prefix;
use anyhow::{anyhow, bail, Result};
use ort::session::Session;
use ort::value::Tensor;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;
use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

pub trait Embedder: Send + Sync {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> Result<Vec<Vec<f32>>>;
    fn embed_query(&self, query: &str) -> Result<Vec<f32>>;
}

pub fn truncate_and_normalize(mut vector: Vec<f32>, dim: usize) -> Vec<f32> {
    if dim > 0 && vector.len() > dim {
        vector.truncate(dim);
    }
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
    vector
}

#[derive(Default)]
struct InferState {
    busy: bool,
    priority_waiters: usize,
}

pub struct PriorityGate {
    state: Mutex<InferState>,
    cond: Condvar,
}

pub struct GateGuard<'a> {
    gate: &'a PriorityGate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap_or_else(|p| p.into_inner());
        state.busy = false;
        self.gate.cond.notify_all();
    }
}

impl Default for PriorityGate {
    fn default() -> Self {
        Self { state: Mutex::new(InferState::default()), cond: Condvar::new() }
    }
}

impl PriorityGate {
    pub fn acquire(&self, priority: bool) -> GateGuard<'_> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if priority {
            state.priority_waiters += 1;
            while state.busy {
                state = self.cond.wait(state).unwrap_or_else(|p| p.into_inner());
            }
            state.priority_waiters -= 1;
        } else {
            while state.busy || state.priority_waiters > 0 {
                state = self.cond.wait(state).unwrap_or_else(|p| p.into_inner());
            }
        }
        state.busy = true;
        GateGuard { gate: self }
    }
}

struct Loaded {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
}

pub struct OnnxEmbedder {
    model_dir: PathBuf,
    onnx_repo: String,
    onnx_file: String,
    threads: usize,
    max_chars: usize,
    vector_dim: usize,
    max_tokens: usize,
    infer_batch_size: usize,
    is_gemma: bool,
    is_e5: bool,
    is_qwen: bool,
    loaded: OnceLock<Loaded>,
    load_lock: Mutex<()>,
    gate: PriorityGate,
    query_cache: Lru<String, Vec<f32>>,
}

impl OnnxEmbedder {
    pub fn new(settings: &Settings) -> Self {
        let lower = settings.model_name.to_lowercase();
        Self {
            model_dir: settings.model_cache_dir().join("direct-onnx").join(settings.onnx_repo.replace('/', "--")),
            onnx_repo: settings.onnx_repo.clone(),
            onnx_file: settings.onnx_file.clone(),
            threads: settings.ort_threads.max(1),
            max_chars: settings.max_text_chars,
            vector_dim: settings.vector_dim,
            max_tokens: settings.max_tokens,
            infer_batch_size: settings.infer_batch_size.max(1),
            is_gemma: lower.contains("embeddinggemma"),
            is_e5: lower.contains("e5"),
            is_qwen: lower.contains("qwen3-embedding"),
            loaded: OnceLock::new(),
            load_lock: Mutex::new(()),
            gate: PriorityGate::default(),
            query_cache: Lru::new(256, None),
        }
    }

    pub fn format_passage(&self, record: &Map<String, Value>) -> String {
        let header: Vec<String> = ["project_title", "kind", "tool_name", "model"]
            .iter()
            .filter_map(|key| record.get(*key).filter(|v| truthy(v)).map(py_str))
            .collect();
        let title = if header.is_empty() { "none".to_string() } else { header.join(" | ") };
        let text = record.get("text").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let body = char_prefix(&text, self.max_chars);
        if self.is_gemma {
            return format!("title: {title} | text: {body}");
        }
        let combined = if title != "none" { format!("{title}\n{body}") } else { body.to_string() };
        if self.is_e5 {
            format!("passage: {combined}")
        } else {
            combined
        }
    }

    pub fn format_query(&self, query: &str) -> String {
        let trimmed = char_prefix(query, self.max_chars);
        if self.is_gemma {
            format!("task: search result | query: {trimmed}")
        } else if self.is_e5 {
            format!("query: {trimmed}")
        } else if self.is_qwen {
            format!("Instruct: Retrieve relevant coding sessions, tool outputs, and messages\nQuery:{trimmed}")
        } else {
            trimmed.to_string()
        }
    }

    fn ensure_file(&self, rel: &str, required: bool) -> Result<Option<PathBuf>> {
        let target = self.model_dir.join(rel);
        if target.is_file() {
            return Ok(Some(target));
        }
        let url = format!("https://huggingface.co/{}/resolve/main/{rel}", self.onnx_repo);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(1800)))
            .http_status_as_error(false)
            .build()
            .into();
        let mut response = agent.get(&url).call().map_err(|err| anyhow!("download {url}: {err}"))?;
        let status = response.status().as_u16();
        if status == 404 && !required {
            return Ok(None);
        }
        if status >= 400 {
            bail!("download {url}: HTTP {status}");
        }
        let bytes = response.body_mut().with_config().limit(4 * 1024 * 1024 * 1024).read_to_vec()?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = target.with_extension("part");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, &target)?;
        Ok(Some(target))
    }

    fn load(&self) -> Result<&Loaded> {
        if let Some(loaded) = self.loaded.get() {
            return Ok(loaded);
        }
        let _guard = self.load_lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(loaded) = self.loaded.get() {
            return Ok(loaded);
        }
        let model_path = self.ensure_file(&self.onnx_file, true)?.ok_or_else(|| anyhow!("model file missing"))?;
        self.ensure_file(&format!("{}_data", self.onnx_file), false)?;
        let tokenizer_path = self.ensure_file("tokenizer.json", true)?.ok_or_else(|| anyhow!("tokenizer missing"))?;
        let loaded = Loaded { session: Mutex::new(build_session(&model_path, self.threads)?), tokenizer: build_tokenizer(&tokenizer_path, self.max_tokens)? };
        let _ = self.loaded.set(loaded);
        self.loaded.get().ok_or_else(|| anyhow!("embedder failed to initialize"))
    }

    fn encode_and_run(&self, loaded: &Loaded, texts: &[String], priority: bool) -> Result<Vec<Vec<f32>>> {
        let _gate = self.gate.acquire(priority);
        let encodings = loaded
            .tokenizer
            .encode_batch(texts.iter().map(String::as_str).collect::<Vec<_>>(), true)
            .map_err(|err| anyhow!("tokenize: {err}"))?;
        let batch = encodings.len();
        let seq_len = encodings.iter().map(|e| e.get_ids().len()).max().unwrap_or(0);
        let mut ids = Vec::with_capacity(batch * seq_len);
        let mut mask = Vec::with_capacity(batch * seq_len);
        for encoding in &encodings {
            ids.extend(encoding.get_ids().iter().map(|&v| i64::from(v)));
            mask.extend(encoding.get_attention_mask().iter().map(|&v| i64::from(v)));
            for _ in encoding.get_ids().len()..seq_len {
                ids.push(0);
                mask.push(0);
            }
        }
        let ids_tensor = Tensor::from_array(([batch, seq_len], ids)).map_err(|err| anyhow!("input_ids: {err}"))?;
        let mask_tensor = Tensor::from_array(([batch, seq_len], mask)).map_err(|err| anyhow!("attention_mask: {err}"))?;
        let mut session = loaded.session.lock().unwrap_or_else(|p| p.into_inner());
        let outputs = session
            .run(ort::inputs!["input_ids" => ids_tensor, "attention_mask" => mask_tensor])
            .map_err(|err| anyhow!("onnx run: {err}"))?;
        let output = outputs.get("sentence_embedding").ok_or_else(|| anyhow!("model has no sentence_embedding output"))?;
        let (shape, data) = output.try_extract_tensor::<f32>().map_err(|err| anyhow!("extract: {err}"))?;
        let width = shape.last().copied().unwrap_or(0).max(0) as usize;
        if width == 0 || data.len() != width * batch {
            bail!("unexpected embedding shape {shape:?}");
        }
        Ok(data.chunks(width).map(|row| truncate_and_normalize(row.to_vec(), self.vector_dim)).collect())
    }

    fn run(&self, texts: &[String], priority: bool) -> Result<Vec<Vec<f32>>> {
        let loaded = self.load()?;
        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_by_key(|&idx| texts[idx].chars().count());
        let step = if priority { 1 } else { self.infer_batch_size };
        let mut outputs: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
        for batch in order.chunks(step) {
            let batch_texts: Vec<String> = batch.iter().map(|&idx| texts[idx].clone()).collect();
            for (pos, vector) in self.encode_and_run(loaded, &batch_texts, priority)?.into_iter().enumerate() {
                outputs[batch[pos]] = Some(vector);
            }
        }
        outputs.into_iter().map(|v| v.ok_or_else(|| anyhow!("missing embedding"))).collect()
    }
}

fn build_session(path: &Path, threads: usize) -> Result<Session> {
    let environment = ort::init().with_name("tabularium").build().map_err(|err| anyhow!("onnx runtime init: {err}"))?;
    Session::builder(&environment)
        .map_err(|err| anyhow!("onnx session: {err}"))?
        .with_intra_threads(threads)
        .map_err(|err| anyhow!("onnx intra threads: {err}"))?
        .with_inter_threads(1)
        .map_err(|err| anyhow!("onnx inter threads: {err}"))?
        .with_memory_pattern(false)
        .map_err(|err| anyhow!("onnx memory pattern: {err}"))?
        .commit_from_file(path)
        .map_err(|err| anyhow!("onnx load {}: {err}", path.display()))
}

fn build_tokenizer(path: &Path, max_tokens: usize) -> Result<Tokenizer> {
    let mut tokenizer = Tokenizer::from_file(path).map_err(|err| anyhow!("tokenizer {}: {err}", path.display()))?;
    tokenizer
        .with_truncation(Some(TruncationParams { max_length: max_tokens, ..Default::default() }))
        .map_err(|err| anyhow!("tokenizer truncation: {err}"))?;
    tokenizer.with_padding(Some(PaddingParams { pad_id: 0, pad_token: "<pad>".to_string(), ..Default::default() }));
    Ok(tokenizer)
}

impl Embedder for OnnxEmbedder {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> Result<Vec<Vec<f32>>> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let texts: Vec<String> = records.iter().map(|r| self.format_passage(r)).collect();
        self.run(&texts, false)
    }

    fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let formatted = self.format_query(query);
        if let Some(hit) = self.query_cache.get(&formatted) {
            return Ok(hit);
        }
        let vector = self.run(std::slice::from_ref(&formatted), true)?.into_iter().next().ok_or_else(|| anyhow!("empty embedding"))?;
        self.query_cache.put(formatted, vector.clone());
        Ok(vector)
    }
}
