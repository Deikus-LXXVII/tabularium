use crate::config;
use crate::pyjson;
use crate::secrets::configured_secret_or;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

static KEYCHAIN_CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);
const KEYCHAIN_TTL: Duration = Duration::from_secs(300);

pub struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
}

pub fn parse_url(url: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map(|(_, host)| host).unwrap_or(authority);
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, after) = stripped.split_once(']')?;
        (host.to_string(), after.strip_prefix(':').and_then(|p| p.parse().ok()))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host.to_string(), port.parse().ok()),
            _ => (authority.to_string(), None),
        }
    };
    Some(ParsedUrl { scheme: scheme.to_lowercase(), host: host.to_lowercase(), port })
}

pub fn is_trusted_token_url(url: &str) -> bool {
    let Some(parsed) = parse_url(url) else { return false };
    if parsed.host.is_empty() || !matches!(parsed.scheme.as_str(), "http" | "https") {
        return false;
    }
    if matches!(parsed.host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    if let Ok(IpAddr::V4(addr)) = parsed.host.parse::<IpAddr>() {
        let octets = addr.octets();
        if octets[0] == 100 && (64..128).contains(&octets[1]) {
            return true;
        }
    }
    let extra = config::env_str("TABULARIUM_TRUSTED_HOSTS");
    parsed.scheme == "https"
        && extra.split(',').map(|h| h.trim().to_lowercase()).any(|h| !h.is_empty() && h == parsed.host)
}

pub fn resolve_memory_token(force_refresh: bool) -> String {
    configured_secret_or("TABULARIUM_TOKEN", || token_from_keychain(force_refresh))
}

fn token_from_keychain(force_refresh: bool) -> String {
    if !force_refresh {
        if let Ok(guard) = KEYCHAIN_CACHE.lock() {
            if let Some((at, value)) = guard.as_ref() {
                if !value.is_empty() && at.elapsed() <= KEYCHAIN_TTL {
                    return value.clone();
                }
            }
        }
    }
    if cfg!(target_os = "macos") {
        let output = std::process::Command::new("security")
            .args(["find-generic-password", "-s", &config::keychain_service(), "-w"])
            .stderr(std::process::Stdio::null())
            .output();
        if let Ok(output) = output {
            if output.status.success() {
                let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !value.is_empty() {
                    if let Ok(mut guard) = KEYCHAIN_CACHE.lock() {
                        *guard = Some((Instant::now(), value.clone()));
                    }
                    return value;
                }
            }
        }
    }
    String::new()
}

pub struct HttpError {
    pub status: u16,
    pub body: String,
}

pub enum CallError {
    Http(HttpError),
    Other(anyhow::Error),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Http(err) => write!(f, "HTTP {}: {}", err.status, crate::text::char_prefix(&err.body, 400)),
            CallError::Other(err) => write!(f, "{err}"),
        }
    }
}

impl From<CallError> for anyhow::Error {
    fn from(err: CallError) -> Self {
        anyhow!("{err}")
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .user_agent(format!("tabularium/{}", config::VERSION))
        .build()
        .into()
}

pub fn http_json_raw(url: &str, payload: Option<&Value>, timeout: u64) -> std::result::Result<Value, CallError> {
    let client = agent(Duration::from_secs(timeout));
    let token = if is_trusted_token_url(url) { resolve_memory_token(false) } else { String::new() };
    let auth = (!token.is_empty()).then(|| format!("Bearer {token}"));
    let response = match payload {
        Some(body) => {
            let mut request = client
                .post(url)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json; charset=utf-8");
            if let Some(value) = &auth {
                request = request.header("Authorization", value);
            }
            request.send(pyjson::spaced(body).as_bytes())
        }
        None => {
            let mut request = client.get(url).header("Accept", "application/json");
            if let Some(value) = &auth {
                request = request.header("Authorization", value);
            }
            request.call()
        }
    };
    let mut response = response.map_err(|err| CallError::Other(anyhow!("connection failed to {url}: {err}")))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(64 * 1024 * 1024)
        .read_to_string()
        .map_err(|err| CallError::Other(anyhow!("read failed from {url}: {err}")))?;
    if status >= 400 {
        return Err(CallError::Http(HttpError { status, body }));
    }
    serde_json::from_str(&body).map_err(|err| CallError::Other(anyhow!("invalid JSON from {url}: {err}")))
}

pub fn http_json(url: &str, payload: Option<&Value>, timeout: u64) -> Result<Value> {
    Ok(http_json_raw(url, payload, timeout)?)
}

pub fn base(url: &str) -> &str {
    url.trim_end_matches('/')
}

pub fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn memory_health(base_url: &str, timeout: u64) -> Result<Value> {
    http_json(&format!("{}/health", base(base_url)), None, timeout)
}

pub fn memory_trigger_sync(base_url: &str) -> Result<Value> {
    http_json(&format!("{}/sync", base(base_url)), Some(&json!({})), 10)
}

pub fn search_payload(query: &str, limit: i64, mode: &str, filters: &Map<String, Value>, compact: bool) -> Value {
    let mut payload = Map::new();
    payload.insert("query".into(), json!(query));
    payload.insert("limit".into(), json!(limit));
    payload.insert("mode".into(), json!(mode));
    for (key, value) in filters {
        payload.insert(key.clone(), value.clone());
    }
    if compact {
        payload.insert("compact".into(), json!(true));
    }
    Value::Object(payload)
}

pub fn memory_search(base_url: &str, payload: &Value) -> std::result::Result<Value, CallError> {
    http_json_raw(&format!("{}/search", base(base_url)), Some(payload), 30)
}

pub fn memory_thread(
    base_url: &str,
    thread_id: &str,
    limit: i64,
    messages_only: bool,
    extra_query: &str,
) -> std::result::Result<Value, CallError> {
    let flag = if messages_only { "&messages_only=1" } else { "" };
    let url = format!("{}/thread/{}?limit={limit}{flag}{extra_query}", base(base_url), percent_encode(thread_id));
    http_json_raw(&url, None, 20)
}

pub fn memory_distilled(base_url: &str, payload: &Value) -> std::result::Result<Value, CallError> {
    http_json_raw(&format!("{}/distilled/search", base(base_url)), Some(payload), 20)
}

pub fn memory_projects(base_url: &str, extra_query: &str) -> std::result::Result<Value, CallError> {
    let suffix = extra_query.trim_start_matches('&');
    let url = if suffix.is_empty() {
        format!("{}/distilled/projects", base(base_url))
    } else {
        format!("{}/distilled/projects?{suffix}", base(base_url))
    };
    http_json_raw(&url, None, 20)
}

pub const MIN_RESOLUTION_UNSUPPORTED: &str = "server_unsupported_min_resolution";

pub fn memory_error_fix(base_url: &str, payload: &Value) -> std::result::Result<Value, CallError> {
    let response = http_json_raw(&format!("{}/errors/search", base(base_url)), Some(payload), 20)?;
    ensure_min_resolution_honored(payload, &response)?;
    Ok(response)
}

fn ensure_min_resolution_honored(payload: &Value, response: &Value) -> std::result::Result<(), CallError> {
    let requested = payload.get("min_resolution").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty());
    let unlabeled = response
        .get("results")
        .and_then(Value::as_array)
        .is_some_and(|rows| rows.iter().any(|row| row.get("resolution").and_then(Value::as_str).is_none()));
    if requested && unlabeled {
        return Err(CallError::Other(anyhow!(
            "{MIN_RESOLUTION_UNSUPPORTED}: the server returned fixes without a resolution label, so it cannot honor min_resolution; upgrade the server or omit min_resolution"
        )));
    }
    Ok(())
}

pub fn memory_analytics(base_url: &str, days: i64, extra_query: &str) -> std::result::Result<Value, CallError> {
    http_json_raw(&format!("{}/analytics/models?days={days}{extra_query}", base(base_url)), None, 30)
}

pub fn memory_routing_outcomes(base_url: &str, since_days: i64, project: &str) -> std::result::Result<Value, CallError> {
    let project_query = if project.is_empty() { String::new() } else { format!("&project={}", percent_encode(project)) };
    http_json_raw(&format!("{}/analytics/routing?since_days={since_days}{project_query}", base(base_url)), None, 30)
}

pub fn memory_audit(base_url: &str, days: i64, extra_query: &str) -> std::result::Result<Value, CallError> {
    http_json_raw(&format!("{}/audit?days={days}{extra_query}", base(base_url)), None, 30)
}

pub fn memory_brief(base_url: &str, payload: &Value) -> std::result::Result<Value, CallError> {
    http_json_raw(&format!("{}/brief", base(base_url)), Some(payload), 30)
}

pub fn memory_resume(base_url: &str, payload: &Value) -> std::result::Result<Value, CallError> {
    http_json_raw(&format!("{}/resume", base(base_url)), Some(payload), 30)
}

pub fn memory_refresh_intelligence(base_url: &str) -> Result<Value> {
    http_json(&format!("{}/intelligence/refresh", base(base_url)), Some(&json!({})), 120)
}

pub fn ensure_object(value: Value) -> Result<Value> {
    if !value.is_object() {
        bail!("server returned a non-object JSON payload");
    }
    Ok(value)
}
