use std::fs;
use std::process::Command;

#[test]
fn only_writers_take_the_state_lock_and_log_conflicts_fail_before_open() {
    let dir = std::env::temp_dir().join(format!("cf-ddns-cli-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.json");
    let contents = r#"{"zone_id":"zone","api_token":"dummy","records":[{"name":"test.example.org","interface":"no-such-interface"}]}"#;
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
    assert_eq!(run(&["status", "--check"]).status.code(), Some(2));
    assert_eq!(
        run(&["watch", "--log-file", "config.json"]).status.code(),
        Some(1)
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), contents);
    assert!(run(&["sync", "--dry-run"]).status.success());
    let lock_path = dir.join("state.json.lock");
    assert!(!lock_path.exists());
    let lock = fs::File::create(&lock_path).unwrap();
    lock.try_lock().unwrap();
    let blocked = run(&["sync"]);
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("cannot lock"));
    assert!(run(&["status"]).status.success());
    drop(lock);
    assert!(run(&["sync"]).status.success());
    assert!(!dir.join("state.json").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn remote_check_distinguishes_missing_ambiguous_and_invalid_usage() {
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
        "records": [{"name":"test.example.org","interface":"no-such-interface"}]
    });
    fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
    let run = |count: &str, extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cf-ddns"))
            .current_dir(&dir)
            .env("COUNT", count)
            .env("CF_DDNS_API_TOKEN", "dummy")
            .args(["status", "-c", "config.json"])
            .args(extra)
            .output()
            .unwrap()
    };
    assert_eq!(run("0", &["--remote"]).status.code(), Some(0));
    let check = ["--remote", "--check"];
    let missing = run("0", &check);
    assert_eq!(missing.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&missing.stdout).contains("REMOTE MISSING"));
    let conflict = run("2", &check);
    assert_eq!(conflict.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&conflict.stdout).contains("REMOTE ERROR"));
    assert!(!dir.join("state.json").exists() && !dir.join("state.json.lock").exists());
    fs::remove_dir_all(dir).unwrap();
}
