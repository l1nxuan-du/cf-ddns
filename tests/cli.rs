use std::fs;
use std::process::Command;

#[test]
fn only_writers_take_the_state_lock_and_log_conflicts_fail_before_open() {
    let dir = std::env::temp_dir().join(format!("cf-ddns-cli-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.json");
    let contents = r#"{"zone_id":"zone","api_token":"dummy","curl_path":"cf-ddns-offline-test-curl","records":[{"name":"test.example.org","interface":"no-such-interface"}]}"#;
    fs::write(&config, contents).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cf-ddns"))
            .env_remove("CF_DDNS_API_TOKEN")
            .current_dir(&dir)
            .args(args)
            .args(["-c", "config.json"])
            .output()
            .unwrap()
    };
    assert_eq!(run(&["sync", "--dry-run"]).status.code(), Some(2));
    assert_eq!(run(&["watch", "--dry-run"]).status.code(), Some(2));
    assert_eq!(run(&["status", "--dry-run"]).status.code(), Some(2));
    assert_eq!(run(&["status", "--remote"]).status.code(), Some(2));
    assert_eq!(run(&["status", "--check"]).status.code(), Some(2));
    assert_eq!(
        run(&["watch", "--log-file", "config.json"]).status.code(),
        Some(1)
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), contents);
    let lock_path = dir.join("state.json.lock");
    assert!(!lock_path.exists());
    let lock = fs::File::create(&lock_path).unwrap();
    lock.try_lock().unwrap();
    let blocked = run(&["sync"]);
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("cannot lock"));
    // status is read-only and never blocks on the state lock; the missing curl_path keeps
    // this test offline while verifying exit 1 and preserved local fields.
    let status_out = run(&["status"]);
    assert_eq!(status_out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(stdout.contains("current=<none>"));
    assert!(stdout.contains("cached=<never synced>"));
    assert!(stdout.contains("remote=<unknown>"));
    drop(lock);
    assert!(run(&["sync"]).status.success());
    assert!(!dir.join("state.json").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn status_distinguishes_missing_ambiguous_token_error_and_invalid_usage() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("cf-ddns-check-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mock = dir.join("mock");
    fs::write(
        &mock,
        r#"#!/bin/sh
set -eu
test "$1" = "-q"
test -z "${CF_DDNS_API_TOKEN:-}"
case "$*" in *"-X GET "*) ;; *) exit 1 ;; esac
cat >/dev/null
printf '{"success":true,"result":[],"result_info":{"total_count":%s}}\n200' "$COUNT"
"#,
    )
    .unwrap();
    fs::set_permissions(&mock, fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = serde_json::json!({
        "zone_id": "zone",
        "curl_path": mock,
        "debounce_ms": 500,
        "records": [{
            "name": "test.example.org",
            "interface": "no-such-interface",
            "exclude_temporary": false,
            "prefer_eui64": true
        }]
    });
    fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
    let run = |token: Option<&str>, count: &str, extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cf-ddns"));
        cmd.current_dir(&dir)
            .env("COUNT", count)
            .env_remove("CF_DDNS_API_TOKEN")
            .args(["status", "-c", "config.json"])
            .args(extra);
        if let Some(t) = token {
            cmd.env("CF_DDNS_API_TOKEN", t);
        }
        cmd.output().unwrap()
    };
    let missing = run(Some("dummy"), "0", &[]);
    assert_eq!(missing.status.code(), Some(3));
    let missing_out = String::from_utf8_lossy(&missing.stdout);
    assert!(missing_out.contains("REMOTE MISSING"));
    assert!(missing_out.contains("cached=<never synced>"));

    let conflict = run(Some("dummy"), "2", &[]);
    assert_eq!(conflict.status.code(), Some(1));
    let conflict_out = String::from_utf8_lossy(&conflict.stdout);
    assert!(conflict_out.contains("remote=<unknown> [REMOTE ERROR]"));

    let no_token = run(None, "0", &[]);
    assert_eq!(no_token.status.code(), Some(1));
    let no_token_out = String::from_utf8_lossy(&no_token.stdout);
    assert!(no_token_out.contains("current=<none>"));
    assert!(no_token_out.contains("cached=<never synced>"));
    assert!(no_token_out.contains("remote=<unknown> [REMOTE ERROR]"));

    assert_eq!(
        run(Some("dummy"), "0", &["--remote"]).status.code(),
        Some(2)
    );
    assert_eq!(run(Some("dummy"), "0", &["--check"]).status.code(), Some(2));
    assert!(!dir.join("state.json").exists() && !dir.join("state.json.lock").exists());
    fs::remove_dir_all(dir).unwrap();
}
