use std::fs;
use tabularium::redact::{
    contains_redaction_marker, is_secret_filename, redact_json_row, redact_secrets, redact_text_bytes, scan_for_secrets,
    scan_path_for_secrets,
};

#[test]
fn provider_tokens_and_keys_are_redacted() {
    let samples = [
        "sk-ant-api03-1234567890abcdef1234567890abcdef",
        "sk-proj-abcdefghijklmnopqrstuvwxyz123456",
        "ghp_1234567890abcdefghij1234567890abcdef",
        "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
        "AKIAIOSFODNN7EXAMPLE",
        "ASIAIOSFODNN7EXAMPLE",
        "AIzaSyDummyKeyValue1234567890abcdefghijk",
        "ya29.a0AfH6SMBdummyOAuthTokenValue1234567890",
        "hf_abcdefghijklmnopqrstuvwxyz123456",
        "whsec_1234567890abcdef1234567890",
        "https://hooks.slack.com/services/T00000000/B00000000/XXXXXXXXXXXXXXXXXXXX",
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        "https://alice:supersecret99@example.com/repo.git",
        "postgres://alice:p@ssw0rd123@db.example.com:5432/app",
        "Authorization: Bearer abcdefghijklmnopqrstuvwxyz123456",
        "TABULARIUM_TOKEN=my_super_secret_value_12345",
        "password=SecretSauce12345",
        "PASSWORD=$uper$ecret99",
        "password=\"P@ss(word)123\"",
        "mysql --password mysecretpass99",
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
    ];
    for secret in samples {
        let cleaned = redact_secrets(&format!("prefix {secret} suffix"));
        assert!(!cleaned.contains(secret), "{secret} leaked: {cleaned}");
        assert!(cleaned.contains("[REDACTED:"), "{secret} not marked: {cleaned}");
        assert!(contains_redaction_marker(&cleaned), "{secret} marker not recognised: {cleaned}");
    }
    let non_cred_url = "http://localhost:3000,foo@bar.com";
    assert_eq!(redact_secrets(non_cred_url), non_cred_url);
}

#[test]
fn nested_json_rows_are_scrubbed_to_depth_two() {
    let inner = serde_json::json!({"cmd": "export api_key=SuperNestedKey99999"}).to_string();
    let row = serde_json::json!({"payload_json": inner}).to_string();
    let scrubbed = redact_json_row(&row);
    assert!(!scrubbed.contains("SuperNestedKey99999"));
    assert!(scrubbed.contains("[REDACTED:SECRET]"));

    let depth_two = serde_json::json!({"payload_json": serde_json::json!({"nested": serde_json::json!({"token": "ghp_1234567890abcdefghij1234567890abcdef"}).to_string()}).to_string()}).to_string();
    let scrubbed = redact_json_row(&depth_two);
    assert!(!scrubbed.contains("ghp_1234567890"));
}

#[test]
fn json_rows_match_python_serialization() {
    let row = r#"{"a": 1.0, "b": 1e16, "c": 0.0001, "d": 1e-05, "e": "caf\u00e9", "f": [1, 2], "g": null, "h": -0, "i": 12345678901234567890}"#;
    assert_eq!(
        redact_json_row(row),
        "{\"a\":1.0,\"b\":1e+16,\"c\":0.0001,\"d\":1e-05,\"e\":\"café\",\"f\":[1,2],\"g\":null,\"h\":0,\"i\":12345678901234567890}"
    );
    let canonical = r#"{"payload_json":"{ \"x\" : 1 }"}"#;
    assert_eq!(redact_json_row(canonical), r#"{"payload_json":"{\"x\":1}"}"#);
}

#[test]
fn secret_filenames_and_bytes_redaction() {
    for name in [".env", ".env.production", ".netrc", ".npmrc", ".pgpass", "server.key", "credentials.json", "rclone.conf", "kubeconfig"] {
        assert!(is_secret_filename(name), "{name}");
    }
    assert!(!is_secret_filename("session.jsonl"));
    let raw = b"api_key=super_secret_token_99999\nhello world\n";
    assert!(String::from_utf8_lossy(&redact_text_bytes(raw)).contains("[REDACTED:"));
    let bad_utf8 = b"\xff\xfe api_key=badutf8_secret_99999\n";
    let scrubbed = redact_text_bytes(bad_utf8).into_owned();
    assert!(!scrubbed.windows(20).any(|w| w == b"badutf8_secret_99999"));
    assert!(scrubbed.starts_with(b"\xff\xfe "));
    assert!(scrubbed.windows(10).any(|w| w == b"[REDACTED:"));
    let binary = b"\x89PNG\r\n\x1a\n\x00\x00sk-ant-api03-1234567890abcdef1234";
    assert_eq!(redact_text_bytes(binary).as_ref(), binary);
}

#[test]
fn normal_code_has_no_false_positives() {
    let text = "def compute_total(items: list[int]) -> int:\n    return sum(items)\n";
    assert_eq!(redact_secrets(text), text);
    assert!(scan_for_secrets(text).is_empty());
}

#[test]
fn the_crate_sources_pass_their_own_secret_scan() {
    let sources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let report = scan_path_for_secrets(&sources);
    assert_eq!(report["findings"].as_array().unwrap().len(), 0, "{report}");
}

#[test]
fn secrets_that_resemble_code_are_still_found() {
    for line in [
        "auth_token = \"Kx9vQ2mL7pR4tY8w\"\n",
        "API_KEY=Kx9vQ2mL7pR4tY8w\n",
        "password: Sunshine\n",
        "token = abc123(def)xyz\n",
        "password=\"K7x9mP(2qR!8zW\"\n",
        "PASSWORD=Tr0ub4dor(9!@#\n",
        "api_key=\"prod_key(v2!9xK7mP\"\n",
        "client_secret=\"&s3cr3t(8xK!9mP2\"\n",
        "let auth_token: String = \"Kx9vQ2mL7pR4tY8w\".to_string();\n",
        "let auth_token: Option<String> = Some(\"Kx9vQ2mL7pR4tY8w\".to_string());\n",
        "let password: Arc<str> = Arc::from(\"MyRealDbPassword2026!\");\n",
        "let api_key = String::from(\"Kx9vQ2mL7pR4tY8w\");\n",
        "password = SecretStr(\"SuperSecretProdPass123\")\n",
        "let token = env::var(\"TOK\").unwrap_or_else(|_| \"Kx9vQ2mL7pR4tY8w\".into());\n",
        "auth_token = base64.b64decode(\"U3VwZXJTZWNyZXRUb2tlbjEyMzQ1\")\n",
        "    let api_key = String::from(\n        \"Kx9vQ2mL7pR4tY8wKx9vQ2mL7pR4tY8w\",\n    );\n",
        "let auth_token = std::env::var(\"TABULARIUM_TOKEN\")\n    .unwrap_or_else(|_| \"Kx9vQ2mL7pR4tY8w\".to_string());\n",
        "let auth_token: String =\n    \"Kx9vQ2mL7pR4tY8w\".to_string();\n",
        "const api_key = config.get(\"API_KEY\")\n  ?? \"Kx9vQ2mL7pR4tY8w\";\n",
        "let signing_secret = hex::decode(\"A9F4E2C1B8D76543210FEDCBA9876543\")?;\n",
        "let secret_key = String::from(\"JBSWY3DPEHPK3PXP\");\n",
        "const api_key = Deno.env.get(\"API_KEY\") ?? `Kx9vQ2mL7pR4tY8w`;\n",
        "PASSWORD=Tr0ub4dor(x9K2mP\n",
        "password: MyPass(secret99)?\n",
        "let api_key = String::from(\"\\\n    Kx9vQ2mL7pR4tY8wKx9vQ2mL7pR4tY8w\\\n\");\n",
        "let api_key = String::from( // 1) fallback key\n    \"Kx9vQ2mL7pR4tY8w\",\n);\n",
    ] {
        assert_eq!(scan_for_secrets(line), vec!["secret_assignment"], "{line}");
    }
}

#[test]
fn scan_path_skips_pycache_git_and_binaries() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("__pycache__")).unwrap();
    fs::write(root.join("__pycache__/mod.cpython-313.pyc"), b"\x00\x00token=SuperSecretBytecode123456\x00").unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join(".git/config"), "token=GitDirIgnored123456\n").unwrap();
    fs::write(root.join("blob.bin"), b"\x89PNG\r\n\x1a\n\x00token=BinaryIgnored123456").unwrap();
    fs::write(root.join("clean.py"), "x = 1\n").unwrap();
    let clean = scan_path_for_secrets(root);
    assert_eq!(clean["scanned_files"], 1);
    assert_eq!(clean["findings"].as_array().unwrap().len(), 0);
    fs::write(root.join("leak.txt"), "api_key=RealTextLeak999999\n").unwrap();
    let leak = scan_path_for_secrets(root);
    assert_eq!(leak["scanned_files"], 2);
    let findings = leak["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1);
    assert!(findings[0]["path"].as_str().unwrap().ends_with("leak.txt"));
}

#[test]
fn every_redaction_leaves_a_marker_the_check_oracle_recognises() {
    let swallowing = [
        "-----BEGIN PRIVATE KEY-----\nwarning: unused\nerror: hidden",
        "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\npanicked at x",
        "git status --token=abcdef123&&rm -rf src",
        "echo TOKEN=abcdef123&&rm -rf src",
        "xoxb-1234567890-abcdefghij",
        "SG.abcdefghijklmnop.qrstuvwxyz012345",
        "123456789:ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghi",
    ];
    for text in swallowing {
        let cleaned = redact_secrets(text);
        assert_ne!(cleaned, text, "{text}");
        assert!(contains_redaction_marker(&cleaned), "{text} -> {cleaned}");
    }
    for text in ["", "plain output", "[REDACTED]", "[redacted:secret]", "[REDACTED:]", "REDACTED:SECRET"] {
        assert!(!contains_redaction_marker(text), "{text}");
    }
}
