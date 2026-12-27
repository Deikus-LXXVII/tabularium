use tabularium::secrets::configured_secret;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn write_fake_op(directory: &Path) -> PathBuf {
    let program = directory.join("fake-op");
    let calls = directory.join("calls.log");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$3\" in\n  op://vault/good/credential|op://vault/drive/credential) printf 'resolved-secret' ;;\n  *) echo 'missing item' >&2; exit 1 ;;\nesac\n",
        calls.display()
    );
    std::fs::write(&program, body).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    program
}

fn recorded_calls(directory: &Path) -> Vec<String> {
    std::fs::read_to_string(directory.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn references_in_the_secrets_file_are_read_once_through_the_op_command() {
    let directory = tempfile::tempdir().unwrap();
    let secrets_file = directory.path().join("secrets.env");
    let program = write_fake_op(directory.path());
    std::fs::write(
        &secrets_file,
        format!(
            "TABULARIUM_OP_BIN={}\nGOOD_SECRET=op://vault/good/credential\nBROKEN_SECRET=op://vault/absent/credential\nPLAIN_SECRET=written-in-clear\n",
            program.display()
        ),
    )
    .unwrap();
    std::env::set_var("TABULARIUM_SECRETS_FILE", &secrets_file);
    std::env::remove_var("TABULARIUM_OP_BIN");
    std::env::set_var("DIRECT_SECRET", "from-environment");
    std::env::set_var("REFERENCE_SECRET", "op://vault/good/credential");

    assert_eq!(configured_secret("GOOD_SECRET"), Ok(Some("resolved-secret".to_string())));
    assert_eq!(configured_secret("REFERENCE_SECRET"), Ok(Some("resolved-secret".to_string())));
    assert!(configured_secret("BROKEN_SECRET").is_err());
    assert!(configured_secret("BROKEN_SECRET").is_err());
    assert!(configured_secret("PLAIN_SECRET").is_err());
    assert_eq!(configured_secret("DIRECT_SECRET"), Ok(Some("from-environment".to_string())));
    assert_eq!(configured_secret("UNSET_SECRET"), Ok(None));
    std::env::set_var("TABULARIUM_SECRETS_FILE", directory.path());
    assert!(configured_secret("UNSET_SECRET").is_err());
    std::env::set_var("TABULARIUM_SECRETS_FILE", &secrets_file);
    assert_eq!(
        recorded_calls(directory.path()),
        ["read --no-newline op://vault/good/credential", "read --no-newline op://vault/absent/credential"]
    );


    std::env::remove_var("TABULARIUM_TOKEN");
    std::fs::write(
        &secrets_file,
        format!("TABULARIUM_OP_BIN={}\nTABULARIUM_TOKEN=op://vault/good/credential\n", program.display()),
    )
    .unwrap();
    assert_eq!(tabularium::client::resolve_memory_token(false), "resolved-secret");

    std::fs::write(
        &secrets_file,
        format!(
            "TABULARIUM_OP_BIN={}\nTABULARIUM_TOKEN=op://vault/good/credential\nRCLONE_CONFIG_PASS=op://vault/drive/credential\n",
            program.display()
        ),
    )
    .unwrap();
    let rclone = directory.path().join("rclone");
    std::fs::write(&rclone, "#!/bin/sh\nprintf '%s|%s' \"$RCLONE_CONFIG_PASS\" \"$RCLONE_PASSWORD_COMMAND\"\n").unwrap();
    std::fs::set_permissions(&rclone, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", directory.path().display()));
    std::env::set_var("RCLONE_PASSWORD_COMMAND", "outdated");
    std::env::remove_var("RCLONE_CONFIG_PASS");
    let stream = || tabularium::cloud::stream_remote_file("remote:file", false).map(|bytes| String::from_utf8(bytes).unwrap());
    assert_eq!(stream().unwrap(), "resolved-secret|");
    assert_eq!(recorded_calls(directory.path()).last().unwrap(), "read --no-newline op://vault/drive/credential");
    std::env::set_var("RCLONE_CONFIG_PASS", " plain ");
    assert_eq!(stream().unwrap(), " plain |outdated");
    std::env::set_var("RCLONE_CONFIG_PASS", "op://vault/absent/credential");
    assert!(stream().is_err());
    std::env::remove_var("RCLONE_CONFIG_PASS");
    std::env::set_var("TABULARIUM_SECRETS_FILE", directory.path().join("absent.env"));
    assert_eq!(stream().unwrap(), "|outdated");
    std::env::set_var("TABULARIUM_SECRETS_FILE", &secrets_file);

    #[cfg(feature = "server")]
    {
        let load_server_token = tabularium::server::http::load_server_token;
        let server_file = directory.path().join("server.env");
        std::fs::write(&server_file, "TABULARIUM_TOKEN=from-server-file\n").unwrap();
        assert_eq!(load_server_token(directory.path()).as_deref(), Ok("resolved-secret"));
        std::fs::remove_file(&secrets_file).unwrap();
        assert_eq!(load_server_token(directory.path()).as_deref(), Ok("from-server-file"));
        std::env::set_var("TABULARIUM_OP_BIN", &program);
        std::fs::write(&server_file, "TABULARIUM_TOKEN=op://vault/server/credential\n").unwrap();
        assert!(load_server_token(directory.path()).is_err());
        assert_eq!(recorded_calls(directory.path()).last().unwrap(), "read --no-newline op://vault/server/credential");
    }
}
