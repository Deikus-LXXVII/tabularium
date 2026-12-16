use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use tabularium::{client, compact, mcp};

type Router = Arc<dyn Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync>;

struct FakeServer {
    url: String,
    seen: Arc<Mutex<Vec<(String, String, Value)>>>,
}

fn spawn(router: Router) -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let trimmed = header.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            log.lock().unwrap().push((method.clone(), path.clone(), parsed.clone()));
            let (status, payload) = router(&method, &path, &parsed);
            let text = payload.to_string();
            let mut out = stream;
            let _ = write!(
                out,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    FakeServer { url, seen }
}

fn tool_json(result: &Value) -> Value {
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn legacy_router() -> Router {
    Arc::new(|_method, path, _body| {
        let route = path.split('?').next().unwrap_or("");
        match route {
            "/brief" => (404, json!({"error": "not found"})),
            "/distilled/search" => (200, json!({"query": "q", "count": 1, "results": [
                {"score": 0.5, "thread_id": "thr-legacy-0001", "project": "Demo", "updated_at": "2026-12-10T10:00:00Z",
                 "goal": "Speed up archive", "outcomes": "zstd level 3 || fsync optional",
                 "decisions": "keep it", "files": ["src/storage.rs"]}
            ]})),
            "/errors/search" => (200, json!({"query": "q", "count": 1, "results": [
                {"signature": "HTTP 429", "project": "Demo", "thread_id": "thr-legacy-0001", "date": "2026-12-09T08:00:00Z",
                 "tool": "command_execution", "error": "HTTP 429 Too Many Requests", "fix": "added exponential backoff",
                 "files": ["src/client.rs"]}
            ]})),
            "/search" => (200, json!({"query": "q", "mode": "hybrid", "count": 3, "elapsed_ms": 4.2, "results": [
                {"score": 0.03, "thread_id": "thr-a", "kind": "assistant_message", "created_at": "2026-12-10T10:00:00Z", "text": "Fixed with backoff", "file_paths": ["src/client.rs"]},
                {"score": 0.02, "thread_id": "thr-a", "kind": "assistant_message", "created_at": "2026-12-10T10:00:00Z", "text": "Fixed with backoff", "file_paths": []},
                {"score": 0.01, "thread_id": "thr-b", "kind": "user_message", "created_at": "2026-12-08T10:00:00Z", "text": "why 429?", "file_paths": []}
            ]})),
            "/analytics/models" => (200, json!({"window_days": 7, "since": "2026-12-03T00:00:00Z",
                "models": (0..12).map(|i| json!({"model": format!("m{i}"), "runs": i})).collect::<Vec<_>>(), "by_project": []})),
            "/health" => (200, json!({"status": "ok", "store": {"chunks": 3}})),
            _ => (404, json!({"error": "not found"})),
        }
    })
}

fn set_test_token() {
    std::env::set_var("TABULARIUM_TOKEN", "test-token");
}

#[test]
fn protocol_guards_and_tool_list() {
    assert_eq!(mcp::handle_request(&json!([])).unwrap()["error"]["code"], -32600);
    let init = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "tabularium");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    let bad_init = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": ["bad"]})).unwrap();
    assert_eq!(bad_init["error"]["code"], -32602);
    let bad_call = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": "bad"})).unwrap();
    assert_eq!(bad_call["error"]["code"], -32602);
    assert!(mcp::handle_request(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
    let unknown = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 9, "method": "nope"})).unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
    let listed = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
    let mut names: Vec<String> =
        listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        ["memory_analytics", "memory_audit", "memory_brief", "memory_distilled", "memory_error_fix", "memory_routing_outcomes", "memory_search", "memory_status", "memory_thread"]
    );
    let bad_args = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "memory_status", "arguments": [1]}})).unwrap();
    assert_eq!(bad_args["result"]["isError"], true);
}

#[test]
fn token_host_guard() {
    assert!(client::is_trusted_token_url("http://127.0.0.1:8742/health"));
    assert!(client::is_trusted_token_url("http://100.64.0.10:8742/search"));
    assert!(client::is_trusted_token_url("http://[::1]:8742/search"));
    assert!(!client::is_trusted_token_url("http://100.128.0.1:8742/search"));
    assert!(!client::is_trusted_token_url("https://memory.example.com/search"));
    assert!(!client::is_trusted_token_url("http://untrusted.example.com/search"));
}

#[test]
fn compact_helpers_match_python_contract() {
    let projects = compact::compact_projects(&json!({"projects": [{
        "project": "Demo", "threads": 42, "active_7d": 5, "last_activity": "2026-12-10T22:00:00Z",
        "top_models": ["m1", "m2", "m3", "m4"],
        "top_files": (0..10).map(|i| format!("/path/file{i}.py")).collect::<Vec<_>>(),
        "recent_threads": (0..5).map(|_| json!({"thread_id": "t".repeat(30), "updated_at": "2026-12-10T10:00:00Z", "goal": "g".repeat(300)})).collect::<Vec<_>>(),
    }]}));
    let p0 = &projects["projects"][0];
    assert_eq!(p0["top_models"].as_array().unwrap().len(), 3);
    assert_eq!(p0["top_files"].as_array().unwrap().len(), 5);
    assert_eq!(p0["recent"].as_array().unwrap().len(), 2);
    assert!(p0["recent"][0]["goal"].as_str().unwrap().chars().count() <= 112);
    assert_eq!(projects["compact"], true);

    let errors = compact::compact_error_fixes(
        &json!({"query": "oom", "results": [{"date": "2026-12-10T01:00:00Z", "project": "Demo", "error": "e".repeat(1500), "fix": "f".repeat(1500), "files": (0..8).map(|i| format!("f{i}")).collect::<Vec<_>>()}]}),
        200,
    );
    assert!(errors["results"][0]["error"].as_str().unwrap().chars().count() <= 202);
    assert_eq!(errors["results"][0]["files"].as_array().unwrap().len(), 5);

    let cards = compact::compact_distilled_cards(&json!({"query": "zstd", "results": [{
        "score": 0.9, "updated_at": "2026-12-10T20:00:00Z", "project": "Tabularium", "thread_id": "t-1",
        "goal": "Optimize zstd level", "decisions": "Use zstd level 3 for packs | Keep fsync optional",
        "outcomes": "Snapshots stay readable || CPU time dropped", "failed_approaches": ["level 19 was too slow"], "files": ["config.py"]
    }]}));
    let c0 = &cards["results"][0];
    assert!(c0["decisions"].as_str().unwrap().contains("zstd level 3"));
    assert!(c0["outcomes"].as_str().unwrap().contains("CPU time dropped"));
    assert_eq!(c0["failed_approaches"][0], "level 19 was too slow");

    let analytics = compact::compact_analytics(&json!({"window_days": 7, "since": "2026-12-03T00:00:00Z",
        "models": (0..12).map(|i| json!({"model": format!("m{i}"), "runs": i})).collect::<Vec<_>>(), "by_project": []}));
    assert_eq!(analytics["truncated"], true);
    assert_eq!(analytics["models"][0]["model"], "m11");
    assert_eq!(analytics["total_models"], 12);

    let search = compact::compact_search(&json!({"query": "q", "mode": "fts", "results": [
        {"thread_id": "a", "text": "same", "score": 1}, {"thread_id": "a", "text": "same", "score": 0.5}, {"thread_id": "b", "text": "same"}
    ]}), 600);
    assert_eq!(search["count"], 2);
}

#[test]
fn legacy_server_triggers_transparent_client_fallback() {
    set_test_token();
    let server = spawn(legacy_router());
    let empty = serde_json::Map::new();
    let brief_args = json!({"project": "Demo", "query": "429 backoff"});
    let brief = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", brief_args.as_object().unwrap()).unwrap());
    assert_eq!(brief["compact"], true);
    assert_eq!(brief["fallback"], true);
    assert_eq!(brief["distilled"][0]["goal"], "Speed up archive");
    assert_eq!(brief["error_fixes"][0]["fix"], "added exponential backoff");
    assert_eq!(brief["hits"].as_array().unwrap().len(), 2);
    assert_eq!(brief["hot_files"][0], "src/client.rs");
    assert!(serde_json::to_string(&brief).unwrap().len() <= 1100);

    let search_args = json!({"query": "429", "messages_only": true});
    let search = tool_json(&mcp::call_tool_at(&server.url, "memory_search", search_args.as_object().unwrap()).unwrap());
    assert_eq!(search["count"], 2);
    assert_eq!(search["compact"], true);
    let analytics = tool_json(&mcp::call_tool_at(&server.url, "memory_analytics", &empty).unwrap());
    assert_eq!(analytics["models"][0]["model"], "m11");

    let seen = server.seen.lock().unwrap();
    let search_call = seen.iter().find(|(_, path, body)| path == "/search" && body["query"] == "429").unwrap();
    assert_eq!(search_call.2["compact"], true);
    assert_eq!(search_call.2["max_chars"], 600);
    assert!(seen.iter().any(|(_, path, _)| path.starts_with("/analytics/models?days=30&compact=1")));
}

#[test]
fn routing_outcomes_tool_forwards_window_and_project() {
    set_test_token();
    let server = spawn(Arc::new(|_method, path, _body| {
        let route = path.split('?').next().unwrap_or("");
        match route {
            "/analytics/routing" => (200, json!({"since_days": 14, "groups": [{"role": "implementer", "provider": "claudeAgent", "model": "m", "n": 12}]})),
            _ => (404, json!({})),
        }
    }));
    let args = json!({"since_days": 14, "project": "Demo Project"});
    let result = tool_json(&mcp::call_tool_at(&server.url, "memory_routing_outcomes", args.as_object().unwrap()).unwrap());
    assert_eq!(result["groups"][0]["n"], 12);
    let seen = server.seen.lock().unwrap();
    assert!(seen.iter().any(|(_, path, _)| path == "/analytics/routing?since_days=14&project=Demo%20Project"));
    drop(seen);
    let empty = serde_json::Map::new();
    mcp::call_tool_at(&server.url, "memory_routing_outcomes", &empty).unwrap();
    assert!(server.seen.lock().unwrap().iter().any(|(_, path, _)| path == "/analytics/routing?since_days=30"));
}

#[test]
fn modern_server_payloads_pass_through_untouched() {
    set_test_token();
    let server = spawn(Arc::new(|_method, path, _body| {
        let route = path.split('?').next().unwrap_or("");
        match route {
            "/brief" => (200, json!({"compact": true, "project": "Demo", "server_side": true})),
            "/search" => (200, json!({"compact": true, "count": 0, "results": [], "server_side": true})),
            _ => (404, json!({})),
        }
    }));
    let args = json!({"query": "x"});
    let brief = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", args.as_object().unwrap()).unwrap());
    assert_eq!(brief["server_side"], true);
    assert!(brief.get("fallback").is_none());
    let search = tool_json(&mcp::call_tool_at(&server.url, "memory_search", args.as_object().unwrap()).unwrap());
    assert_eq!(search["server_side"], true);
    let verbose = json!({"query": "x", "verbose": true});
    mcp::call_tool_at(&server.url, "memory_search", verbose.as_object().unwrap()).unwrap();
    let seen = server.seen.lock().unwrap();
    let last = seen.iter().rev().find(|(_, path, _)| path == "/search").unwrap();
    assert!(last.2.get("compact").is_none());
}
