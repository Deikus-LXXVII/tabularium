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
        [
            "memory_analytics",
            "memory_audit",
            "memory_brief",
            "memory_distilled",
            "memory_error_fix",
            "memory_resume",
            "memory_routing_outcomes",
            "memory_search",
            "memory_status",
            "memory_thread"
        ]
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
    assert!(serde_json::to_string(&brief).unwrap().len() <= 1000);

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

fn tool_schema(name: &str) -> Value {
    let listed = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
    listed["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["inputSchema"].clone()
}

#[test]
fn tool_schemas_expose_resume_scope_and_thread_windows() {
    let brief = tool_schema("memory_brief");
    assert!(brief.get("required").is_none(), "query must be optional when project is given");
    assert_eq!(brief["properties"]["scope"]["enum"], json!(["project", "global", "project_then_global"]));
    let resume = tool_schema("memory_resume");
    assert_eq!(resume["required"], json!(["project"]));
    for key in ["since_seq", "thread_id", "limit", "max_bytes"] {
        assert!(resume["properties"].get(key).is_some(), "memory_resume lacks {key}");
    }
    let thread = tool_schema("memory_thread");
    assert_eq!(thread["properties"]["tail"]["type"], "boolean");
    assert_eq!(thread["properties"]["around_seq"]["type"], "integer");
    assert_eq!(thread["required"], json!(["thread_id"]));
}

#[test]
fn memory_resume_forwards_only_the_arguments_it_was_given() {
    set_test_token();
    let server = spawn(Arc::new(|_method, path, _body| match path {
        "/resume" => (200, json!({"project": "Demo", "next_seq": 7, "decisions": []})),
        _ => (404, json!({})),
    }));
    let minimal = json!({"project": "Demo"});
    let result = tool_json(&mcp::call_tool_at(&server.url, "memory_resume", minimal.as_object().unwrap()).unwrap());
    assert_eq!(result["next_seq"], 7);
    let full = json!({"project": " Demo ", "since_seq": 5, "thread_id": "thr-1", "limit": 3, "max_bytes": 900});
    mcp::call_tool_at(&server.url, "memory_resume", full.as_object().unwrap()).unwrap();
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen[0].2, json!({"project": "Demo"}));
    assert_eq!(seen[1].2, json!({"project": "Demo", "since_seq": 5, "thread_id": "thr-1", "limit": 3, "max_bytes": 900}));
}

#[test]
fn memory_resume_rejects_missing_project_and_old_servers() {
    set_test_token();
    let server = spawn(Arc::new(|_method, _path, _body| (404, json!({"error": "not found"}))));
    let empty = serde_json::Map::new();
    assert!(mcp::call_tool_at(&server.url, "memory_resume", &empty).is_err());
    let args = json!({"project": "Demo"});
    let message = mcp::call_tool_at(&server.url, "memory_resume", args.as_object().unwrap()).unwrap_err().to_string();
    assert!(message.contains("upgrade"), "{message}");
}

#[test]
fn memory_brief_sends_the_resolved_scope_and_accepts_project_only() {
    set_test_token();
    let server = spawn(Arc::new(|_method, path, _body| match path {
        "/brief" => (200, json!({"compact": true, "scope": "project"})),
        _ => (404, json!({})),
    }));
    let project_only = json!({"project": "Demo"});
    mcp::call_tool_at(&server.url, "memory_brief", project_only.as_object().unwrap()).unwrap();
    let query_only = json!({"query": "429"});
    mcp::call_tool_at(&server.url, "memory_brief", query_only.as_object().unwrap()).unwrap();
    let widened = json!({"project": "Demo", "scope": "project_then_global"});
    mcp::call_tool_at(&server.url, "memory_brief", widened.as_object().unwrap()).unwrap();
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen[0].2["scope"], "project");
    assert_eq!(seen[1].2["scope"], "global");
    assert_eq!(seen[2].2["scope"], "project_then_global");

    drop(seen);
    let nothing = serde_json::Map::new();
    assert!(mcp::call_tool_at(&server.url, "memory_brief", &nothing).is_err());
    let bad_scope = json!({"project": "Demo", "scope": "everywhere"});
    assert!(mcp::call_tool_at(&server.url, "memory_brief", bad_scope.as_object().unwrap()).is_err());
    let scope_without_project = json!({"query": "x", "scope": "project"});
    assert!(mcp::call_tool_at(&server.url, "memory_brief", scope_without_project.as_object().unwrap()).is_err());
}

#[test]
fn legacy_brief_fallback_honors_scope_and_marks_widening() {
    set_test_token();
    let router: Router = Arc::new(|method, path, body| {
        let route = path.split('?').next().unwrap_or("");
        if route == "/search" && method == "POST" {
            let results = if body.get("project").is_some() {
                json!([])
            } else {
                json!([{"score": 0.1, "thread_id": "thr-x", "project_title": "Elsewhere", "kind": "assistant_message",
                        "created_at": "2026-12-10T10:00:00Z", "text": "found globally"}])
            };
            return (200, json!({"query": "q", "mode": "hybrid", "count": 0, "results": results}));
        }
        legacy_router()(method, path, body)
    });
    let server = spawn(router);
    let strict = json!({"project": "Demo", "query": "429"});
    let brief = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", strict.as_object().unwrap()).unwrap());
    assert_eq!(brief["fallback"], true);
    assert_eq!(brief["scope"], "project");
    assert!(brief.get("scope_widened").is_none());
    assert!(brief.get("hits").is_none_or(|hits| hits.as_array().unwrap().is_empty()));

    let widening = json!({"project": "Demo", "query": "429", "scope": "project_then_global"});
    let widened = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", widening.as_object().unwrap()).unwrap());
    assert_eq!(widened["scope_widened"], true);
    assert_eq!(widened["hits"][0]["project"], "Elsewhere");
}

#[test]
fn memory_thread_windows_are_forwarded_and_unsupported_servers_are_reported() {
    set_test_token();
    let modern = spawn(Arc::new(|_method, path, _body| {
        let window = if path.contains("tail=1") { "tail" } else { "around_seq" };
        (200, json!({"thread_id": "thr-1", "count": 1, "window": window, "chunks": [{"seq": 9, "kind": "user_message", "text": "hi", "created_at": "2026-12-10T10:00:00Z"}]}))
    }));
    let tail = json!({"thread_id": "thr-1", "tail": true, "limit": 4});
    let tail_result = tool_json(&mcp::call_tool_at(&modern.url, "memory_thread", tail.as_object().unwrap()).unwrap());
    assert_eq!(tail_result["window"], "tail");
    assert_eq!(tail_result["chunks"][0]["seq"], 9);
    let around = json!({"thread_id": "thr-1", "around_seq": 42, "limit": 4});
    mcp::call_tool_at(&modern.url, "memory_thread", around.as_object().unwrap()).unwrap();
    {
        let seen = modern.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
    }
    let both = json!({"thread_id": "thr-1", "tail": true, "around_seq": 42});
    assert!(mcp::call_tool_at(&modern.url, "memory_thread", both.as_object().unwrap()).is_err());

    let old_server = spawn(Arc::new(|_method, _path, _body| (200, json!({"thread_id": "thr-1", "count": 1, "chunks": []}))));
    let message = mcp::call_tool_at(&old_server.url, "memory_thread", tail.as_object().unwrap()).unwrap_err().to_string();
    assert!(message.contains("upgrade"), "{message}");
    let plain = json!({"thread_id": "thr-1"});
    mcp::call_tool_at(&old_server.url, "memory_thread", plain.as_object().unwrap()).unwrap();
}

#[test]
fn byte_cap_is_a_hard_limit_for_compact_briefs() {
    let distilled = json!({"results": [
        {"project": "Demo", "thread_id": "t".repeat(40), "goal": "g".repeat(400), "outcomes": "o".repeat(500), "failed_approaches": ["f".repeat(300)], "files": ["a.rs"]},
        {"project": "Demo", "thread_id": "u".repeat(40), "goal": "g".repeat(400), "outcomes": "o".repeat(500), "failed_approaches": ["f".repeat(300)], "files": ["b.rs"]},
    ]});
    let errors = json!({"results": [{"date": "2026-12-01", "error": "e".repeat(400), "fix": "x".repeat(400)}]});
    let hits: Vec<Value> = (0..5)
        .map(|i| json!({"thread_id": format!("thr-{i}"), "project_title": "Demo", "kind": "assistant_message", "created_at": "2026-12-01T00:00:00Z", "text": "h".repeat(400)}))
        .collect();
    let search = json!({"results": hits});
    for max_bytes in [400usize, 500, 700, 1000] {
        let brief = compact::build_brief("Demo", &"q".repeat(900), &distilled, &errors, &search, max_bytes);
        let size = serde_json::to_string(&brief).unwrap().len();
        assert!(size <= max_bytes, "max_bytes {max_bytes} exceeded: {size}");
        assert_eq!(brief["truncated"], true);
        assert_eq!(brief["compact"], true);
    }
    let roomy = compact::build_brief("Demo", "q", &distilled, &errors, &search, 4000);
    assert!(roomy.get("truncated").is_none());
    assert_eq!(roomy["hits"][0]["project"], "Demo");
}

#[test]
fn enforce_byte_cap_drops_from_the_requested_end_of_the_longest_list() {
    let value = json!({"compact": true, "project": "p", "older_first": (0..30).map(|i| format!("item-{i:02}")).collect::<Vec<_>>(), "short": ["keep"]});
    let capped = compact::enforce_byte_cap(
        value.clone(),
        260,
        &[("older_first", compact::DropEnd::Front), ("short", compact::DropEnd::Back)],
        &["project"],
    );
    assert!(serde_json::to_string(&capped).unwrap().len() <= 260);
    assert_eq!(capped["truncated"], true);
    let kept = capped["older_first"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < 30);
    assert_eq!(kept.last().unwrap(), "item-29");
    assert_eq!(capped["short"], json!(["keep"]));

    let untouched = compact::enforce_byte_cap(value.clone(), 100_000, &[("older_first", compact::DropEnd::Front)], &[]);
    assert_eq!(untouched, value);

    let impossible = compact::enforce_byte_cap(json!({"compact": true, "project": "x".repeat(2000)}), 400, &[], &["project"]);
    assert!(serde_json::to_string(&impossible).unwrap().len() <= 400);
    assert_eq!(impossible["truncated"], true);
}

#[test]
fn compact_hits_always_carry_their_project() {
    let search = compact::compact_search(
        &json!({"query": "q", "mode": "fts", "results": [
            {"thread_id": "a", "text": "one", "project_title": "Demo"},
            {"thread_id": "b", "text": "two"}
        ]}),
        600,
    );
    assert_eq!(search["results"][0]["project"], "Demo");
    assert_eq!(search["results"][1]["project"], "");
}

fn project_aware_legacy_router() -> Router {
    Arc::new(|method, path, body| {
        let route = path.split('?').next().unwrap_or("");
        let scoped = body.get("project").and_then(Value::as_str).is_some_and(|project| !project.is_empty());
        match route {
            "/distilled/search" if scoped => (200, json!({"query": "q", "count": 0, "results": []})),
            "/errors/search" if scoped => (200, json!({"query": "q", "count": 0, "results": []})),
            "/search" if scoped => (200, json!({"query": "q", "mode": "hybrid", "count": 0, "results": []})),
            _ => legacy_router()(method, path, body),
        }
    })
}

#[test]
fn legacy_brief_fallback_never_exceeds_max_bytes_including_its_own_markers() {
    set_test_token();
    let long = "x".repeat(900);
    let server = spawn(Arc::new(move |method, path, body| {
        let route = path.split('?').next().unwrap_or("");
        match route {
            "/distilled/search" => (200, json!({"results": [
                {"project": "Demo", "thread_id": "t".repeat(30), "updated_at": "2026-12-10T10:00:00Z", "goal": long.clone(), "outcomes": long.clone(), "files": ["a.rs"]},
                {"project": "Demo", "thread_id": "u".repeat(30), "updated_at": "2026-12-10T10:00:00Z", "goal": long.clone(), "outcomes": long.clone(), "files": ["b.rs"]}
            ]})),
            "/errors/search" => (200, json!({"results": [{"project": "Demo", "date": "2026-12-09", "error": long.clone(), "fix": long.clone()}]})),
            "/search" => (200, json!({"results": (0..8).map(|i| json!({"thread_id": format!("thr-{i}"), "project_title": "Demo", "kind": "assistant_message",
                "created_at": "2026-12-10T10:00:00Z", "text": long.clone(), "file_paths": ["c.rs"]})).collect::<Vec<_>>()})),
            _ => legacy_router()(method, path, body),
        }
    }));
    for max_bytes in 400..470usize {
        let args = json!({"project": "Demo", "query": "429 backoff", "max_bytes": max_bytes});
        let brief = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", args.as_object().unwrap()).unwrap());
        let size = serde_json::to_string(&brief).unwrap().len();
        assert!(size <= max_bytes, "max_bytes {max_bytes} exceeded: {size}");
        assert_eq!(brief["truncated"], true);
    }
    let roomy_args = json!({"project": "Demo", "query": "429 backoff", "max_bytes": 4000});
    let roomy = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", roomy_args.as_object().unwrap()).unwrap());
    assert_eq!(roomy["fallback"], true);
    assert_eq!(roomy["scope_unverified"], true);
}

#[test]
fn legacy_brief_fallback_widens_every_section_and_leaves_the_distilled_query_empty_without_a_query() {
    set_test_token();
    let server = spawn(project_aware_legacy_router());
    let args = json!({"project": "Demo", "scope": "project_then_global"});
    let brief = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", args.as_object().unwrap()).unwrap());
    assert_eq!(brief["scope_widened"], true);
    assert_eq!(brief["distilled"][0]["goal"], "Speed up archive");
    assert_eq!(brief["error_fixes"][0]["fix"], "added exponential backoff");
    assert_eq!(brief["hits"].as_array().unwrap().len(), 2);
    let seen = server.seen.lock().unwrap();
    let first_distilled = seen.iter().find(|(_, path, _)| path == "/distilled/search").unwrap();
    assert_eq!(first_distilled.2["query"], "");
    assert_eq!(first_distilled.2["project"], "Demo");
    let first_errors = seen.iter().find(|(_, path, _)| path == "/errors/search").unwrap();
    assert_eq!(first_errors.2["query"], "Demo");
}

#[test]
fn old_server_brief_without_scope_is_marked_unverified_and_stays_under_the_cap() {
    set_test_token();
    let long = "y".repeat(120);
    let server = spawn(Arc::new(move |_method, path, _body| match path {
        "/brief" => (200, json!({"compact": true, "project": "Demo",
            "hits": (0..3).map(|i| json!({"thread_id": format!("thr-{i}"), "text": long.clone(), "project": "Demo-legacy"})).collect::<Vec<_>>()})),
        _ => (404, json!({})),
    }));
    let args = json!({"project": "Demo", "query": "x", "max_bytes": 400});
    let brief = tool_json(&mcp::call_tool_at(&server.url, "memory_brief", args.as_object().unwrap()).unwrap());
    assert_eq!(brief["scope_unverified"], true);
    assert!(serde_json::to_string(&brief).unwrap().len() <= 400);

    let modern = spawn(Arc::new(|_method, path, _body| match path {
        "/brief" => (200, json!({"compact": true, "project": "Demo", "scope": "project"})),
        _ => (404, json!({})),
    }));
    let verified = tool_json(&mcp::call_tool_at(&modern.url, "memory_brief", args.as_object().unwrap()).unwrap());
    assert!(verified.get("scope_unverified").is_none());
}

#[test]
fn brief_cards_and_error_fixes_carry_their_project() {
    let distilled = json!({"results": [{"project": "Alpha", "thread_id": "t-1", "updated_at": "2026-12-10T10:00:00Z", "goal": "Fix sync", "outcomes": "done"}]});
    let errors = json!({"results": [{"project": "Beta", "date": "2026-12-09", "error": "HTTP 429", "fix": "backoff"}]});
    let brief = compact::build_brief("", "sync", &distilled, &errors, &json!({"results": []}), 1000);
    assert_eq!(brief["distilled"][0]["project"], "Alpha");
    assert_eq!(brief["error_fixes"][0]["project"], "Beta");
}

#[test]
fn compact_error_fixes_keep_only_non_code_categories() {
    let errors = compact::compact_error_fixes(
        &json!({"query": "lost", "results": [
            {"signature": "session_lost", "error": "e", "fix": "f", "category": "infrastructure"},
            {"signature": "oom", "error": "e", "fix": "f", "category": "code"},
        ]}),
        200,
    );
    assert_eq!(errors["results"][0]["category"], "infrastructure");
    assert!(errors["results"][1].get("category").is_none());
}

#[test]
fn brief_error_fixes_keep_non_code_categories() {
    let errors = json!({"results": [
        {"signature": "session_lost", "error": "e", "fix": "f", "category": "infrastructure"},
        {"signature": "oom", "error": "e2", "fix": "f2", "category": "code"},
    ]});
    let brief = compact::build_brief("proj", "lost", &json!({"results": []}), &errors, &json!({"results": []}), 4000);
    assert_eq!(brief["error_fixes"][0]["category"], "infrastructure");
    assert!(brief["error_fixes"][1].get("category").is_none());
}
