use std::fs;
use std::process::Command;

#[test]
fn only_watch_and_interfaces_are_available() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cf-ddns"))
            .env("HOME", env!("CARGO_BIN_EXE_cf-ddns"))
            .env("APPDATA", env!("CARGO_BIN_EXE_cf-ddns"))
            .env_remove("CF_DDNS_API_TOKEN")
            .args(args)
            .output()
            .unwrap()
    };
    let help = run(&["--help"]);
    assert!(help.status.success());
    let usage = String::from_utf8(help.stderr).unwrap();
    assert!(usage.contains("cf-ddns watch") && usage.contains("cf-ddns interfaces"));
    for removed in ["sync", "status", "--force"] {
        assert!(!usage.contains(removed));
    }
    for args in [
        &["sync"][..],
        &["sync", "--force"],
        &["status"],
        &["status", "--help"],
        &["watch", "--force"],
        &["watch", "--dry-run"],
        &["interfaces", "--force"],
        &["watch", "--config"],
    ] {
        assert_eq!(run(args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn watch_rejects_log_conflicts_before_opening_files() {
    let dir = std::env::temp_dir().join(format!("cf-ddns-cli-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.json");
    let contents = r#"{"zone_id":"zone","api_token":"dummy","records":[{"name":"test.example.org","interface":"no-such-interface"}]}"#;
    fs::write(&config, contents).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cf-ddns"))
        .env_remove("CF_DDNS_API_TOKEN")
        .current_dir(&dir)
        .args(["watch", "-c", "config.json", "--log-file", "config.json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("path conflict"));
    assert_eq!(fs::read_to_string(&config).unwrap(), contents);
    assert!(!dir.join("config.json.lock").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn startup_logs_token_failure_only_after_path_validation() {
    let dir = std::env::temp_dir().join(format!("cf-ddns-logs-{}", std::process::id()));
    fs::create_dir_all(dir.join("cfg")).unwrap();
    let config = dir.join("cfg/config.json");
    let log = dir.join("watch.log");
    let mut cfg = serde_json::json!({
        "zone_id":"zone","api_token_file":"missing","log_file":"other.log",
        "records":[{"name":"test.example.org","interface":"no-such-interface"}]
    });
    let run = |cfg: &serde_json::Value| {
        fs::write(&config, cfg.to_string()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_cf-ddns"))
            .current_dir(&dir)
            .env_remove("CF_DDNS_API_TOKEN")
            .args(["watch", "-c", "cfg/config.json", "--log-file", "watch.log"])
            .output()
            .unwrap()
    };
    fs::write(&log, "previous success\n").unwrap();
    let result = run(&cfg);
    assert_eq!(result.status.code(), Some(1));
    assert!(fs::read_to_string(&log)
        .unwrap()
        .contains("failed to read api_token_file"));
    assert!(!dir.join("cfg/other.log").exists());
    let original = fs::read(&log).unwrap();
    cfg["api_token_file"] = "../watch.log".into();
    let result = run(&cfg);
    assert!(String::from_utf8_lossy(&result.stderr).contains("path conflict"));
    assert_eq!(fs::read(&log).unwrap(), original);
    cfg["records"][0]["proxeyd"] = true.into();
    let result = run(&cfg);
    assert!(String::from_utf8_lossy(&result.stderr).contains("proxeyd"));
    assert_eq!(fs::read(&log).unwrap(), original);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn reload_does_not_log_to_a_file_that_has_become_a_credential() {
    use std::time::{Duration, Instant};
    let dir = std::env::temp_dir().join(format!("cf-ddns-reload-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.json");
    let log = dir.join("watch.log");
    let stderr = dir.join("stderr");
    let mut cfg = serde_json::json!({"zone_id":"zone","api_token_file":"token","log_file":"watch.log",
        "records":[{"name":"test.example.org","interface":"no-such-interface"}]});
    fs::write(&config, cfg.to_string()).unwrap();
    fs::write(dir.join("token"), "dummy").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cf-ddns"))
        .env_remove("CF_DDNS_API_TOKEN")
        .current_dir(&dir)
        .args(["watch", "-c", "config.json"])
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let observed = |path: &std::path::Path, needle: &str| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if fs::read_to_string(path).is_ok_and(|s| s.contains(needle)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    let ready = observed(&log, "SKIP");
    cfg["api_token_file"] = "watch.log".into();
    fs::write(&config, cfg.to_string()).unwrap();
    fs::write(&log, "dummy-new-token").unwrap();
    unsafe {
        libc::kill(child.id() as _, libc::SIGHUP);
    }
    let rejected = observed(&stderr, "path conflict");
    let _ = child.kill();
    child.wait().unwrap();
    assert!(ready && rejected);
    assert_eq!(fs::read_to_string(log).unwrap(), "dummy-new-token");
    fs::remove_dir_all(dir).unwrap();
}
