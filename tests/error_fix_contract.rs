use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use tabularium::{compact, mcp};

fn error_fix_payload() -> Value {
    json!({"query": "frobnicate", "results": [
        {"signature": "error[E0599]", "project": "Demo", "thread_id": "thr-a", "date": "2026-02-01T10:00:00Z", "tool": "command_execution",
         "error": "error[E0599]: no method named frobnicate", "fix": "added the method to src/lib.rs", "files": ["src/lib.rs"],
         "resolution": "verified", "confidence": "high", "source_ref": "thr-a@2",
         "evidence": {"check_command": "cargo test --locked", "same_check_passed": true, "error_recurred": false, "changed_files": 1}},
        {"signature": "error[E0599]", "project": "Demo", "thread_id": "thr-b", "date": "2026-02-02T10:00:00Z", "tool": "command_execution",
         "error": "error[E0599]: no method named frobnicate", "fix": "reverted the method", "files": [],
         "resolution": "regressed", "confidence": "low", "source_ref": "thr-b@2", "warning": "verified earlier, but the same error returned afterwards; treat this fix as unreliable",
         "evidence": {"check_command": "cargo test --locked", "same_check_passed": true, "error_recurred": true, "changed_files": 1}}
    ]})
}

#[test]
fn compact_error_fixes_keep_resolution_evidence_and_warning() {
    let compacted = compact::compact_error_fixes(&error_fix_payload(), 450);
    let verified = &compacted["results"][0];
    assert_eq!(verified["resolution"], "verified");
    assert_eq!(verified["confidence"], "high");
    assert_eq!(verified["evidence"]["check_command"], "cargo test --locked");
    assert_eq!(verified["source_ref"], "thr-a@2");
    assert!(verified.get("warning").is_none());
    let regressed = &compacted["results"][1];
    assert_eq!(regressed["resolution"], "regressed");
    assert!(regressed["warning"].as_str().unwrap().contains("same error returned"));
}

#[test]
fn compact_error_fixes_from_older_servers_carry_no_resolution_fields() {
    let legacy = json!({"query": "q", "results": [{"date": "2026-02-01T10:00:00Z", "error": "boom", "fix": "patched", "files": []}]});
    let compacted = compact::compact_error_fixes(&legacy, 450);
    for key in ["resolution", "confidence", "evidence", "warning", "source_ref"] {
        assert!(compacted["results"][0].get(key).is_none(), "{key} should be absent");
    }
}

#[test]
fn brief_error_fixes_report_resolution_confidence_and_warning() {
    let errors = json!({"results": error_fix_payload()["results"].clone()});
    let brief = compact::build_brief("Demo", "frobnicate", &json!({"results": []}), &errors, &json!({"results": []}), 1000);
    assert_eq!(brief["error_fixes"][0]["resolution"], "verified");
    assert_eq!(brief["error_fixes"][0]["confidence"], "high");
    assert_eq!(brief["error_fixes"][1]["resolution"], "regressed");
    assert!(brief["error_fixes"][1]["warning"].as_str().is_some());
}

#[test]
fn error_fix_tool_schema_offers_min_resolution_as_optional_enum() {
    let listed = mcp::handle_request(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
    let tool = listed["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "memory_error_fix").unwrap();
    let property = &tool["inputSchema"]["properties"]["min_resolution"];
    assert_eq!(property["enum"], json!(["suggested", "attempted", "verified", "regressed"]));
    assert_eq!(tool["inputSchema"]["required"], json!(["query"]));
}

#[test]
fn min_resolution_reaches_the_server_only_when_given() {
    std::env::set_var("TABULARIUM_TOKEN", "test-token");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.trim().split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            log.lock().unwrap().push(serde_json::from_slice(&body).unwrap_or(Value::Null));
            let text = error_fix_payload().to_string();
            let mut out = stream;
            let _ = write!(out, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
        }
    });
    let without = json!({"query": "frobnicate"});
    mcp::call_tool_at(&url, "memory_error_fix", without.as_object().unwrap()).unwrap();
    let with = json!({"query": "frobnicate", "min_resolution": "verified"});
    let result = mcp::call_tool_at(&url, "memory_error_fix", with.as_object().unwrap()).unwrap();
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["results"][0]["resolution"], "verified");
    let seen = seen.lock().unwrap();
    assert!(seen[0].get("min_resolution").is_none());
    assert_eq!(seen[1]["min_resolution"], "verified");
}

fn serve_payload(payload: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.trim().split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let text = payload.to_string();
            let mut out = stream;
            let _ = write!(out, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
        }
    });
    url
}

#[test]
fn an_old_server_that_ignores_min_resolution_is_reported_instead_of_trusted() {
    std::env::set_var("TABULARIUM_TOKEN", "test-token");
    let legacy = json!({"query": "q", "count": 1, "results": [
        {"signature": "HTTP 429", "thread_id": "thr-old", "date": "2026-01-01T00:00:00Z", "error": "boom", "fix": "retry", "files": []}
    ]});
    let url = serve_payload(legacy);
    let strict = json!({"query": "q", "min_resolution": "verified"});
    let error = tabularium::client::memory_error_fix(&url, &strict).unwrap_err().to_string();
    assert!(error.contains("server_unsupported_min_resolution"), "{error}");
    let through_mcp = mcp::call_tool_at(&url, "memory_error_fix", strict.as_object().unwrap()).unwrap_err().to_string();
    assert!(through_mcp.contains("server_unsupported_min_resolution"), "{through_mcp}");
    let relaxed = json!({"query": "q"});
    assert!(tabularium::client::memory_error_fix(&url, &relaxed).is_ok());
}

#[test]
fn a_modern_server_answer_with_resolution_labels_passes_the_min_resolution_guard() {
    std::env::set_var("TABULARIUM_TOKEN", "test-token");
    let url = serve_payload(error_fix_payload());
    let strict = json!({"query": "q", "min_resolution": "verified"});
    assert!(tabularium::client::memory_error_fix(&url, &strict).is_ok());
    let empty_url = serve_payload(json!({"query": "q", "count": 0, "results": []}));
    assert!(tabularium::client::memory_error_fix(&empty_url, &strict).is_ok());
}
