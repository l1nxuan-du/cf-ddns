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
    assert!(!dir.join("state.json.lock").exists());
    fs::remove_dir_all(dir).unwrap();
}
