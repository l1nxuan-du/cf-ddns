use crate::cloudflare::{CfDnsRecord, CloudflareClient};
use crate::config::{Config, RecordConfig, RecordState, State};
use crate::ip::{select_address, InterfaceAddr};
use crate::platform::{list_addresses, start_watcher, WatchEvent};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RETRY_BACKOFF_SECS: [u64; 5] = [5, 15, 45, 120, 300];
const DEBOUNCE_MS: u64 = 2000;
const MAX_DEBOUNCE_CAP_MS: u64 = 10_000;

static LOG_FILE: Mutex<Option<File>> = Mutex::new(None);

fn private_open(path: &Path, lock: bool) -> Result<File, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).read(lock).write(lock).append(!lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))
}

fn lock_state(path: &Path, cfg: &Config, config_path: &Path) -> Result<File, String> {
    // The state inode itself is replaced by rename. Keep the lock inode stable.
    let file = private_open(&crate::config::lock_path(path), true)?;
    file.try_lock()
        .map_err(|e| format!("cannot lock {} for sync: {e}", path.display()))?;
    if Config::load(config_path)? != *cfg {
        return Err("configuration changed while acquiring the sync lock".into());
    }
    Ok(file)
}

// Records that still need a remote check, even if the local cache matches.
type Pending = BTreeSet<String>;

struct WatchConfig {
    state: Option<State>,
    cfg: Config,
    client: CloudflareClient,
    log_path: Option<std::path::PathBuf>,
}

impl WatchConfig {
    fn load(path: &Path, log: Option<&Path>) -> Result<Self, String> {
        let cfg = Config::load(path)?;
        let log_path = log
            .map(Path::to_owned)
            .or_else(|| cfg.resolve_log_path(path));
        cfg.validate_paths(path, log_path.as_deref())?;
        let client = CloudflareClient::new(
            cfg.resolve_api_token(path)?,
            cfg.curl_bin().into(),
            cfg.curl_extra_args.clone(),
        );
        Ok(Self {
            state: None,
            cfg,
            client,
            log_path,
        })
    }

    fn reload(
        &mut self,
        path: &Path,
        log: Option<&Path>,
        pending: &mut Pending,
    ) -> Result<(), String> {
        let mut next = Self::load(path, log)?;
        if next.log_path != self.log_path {
            next.switch_log()?;
        }
        let old = &self.cfg;
        let new = &next.cfg;
        let reset =
            old.zone_id != new.zone_id || old.zone != new.zone || old.state_file != new.state_file;
        // A reload must not turn a missing disk snapshot into a DNS update.
        if !reset {
            next.state = self.state.take();
        }
        if reset || old.records != new.records {
            // Keep unfinished checks and verify newly configured records, including
            // those with a matching cache entry from a previous configuration.
            *pending = new
                .records
                .iter()
                .filter(|rec| {
                    reset || pending.contains(&rec.state_key()) || !old.records.contains(rec)
                })
                .map(RecordConfig::state_key)
                .collect();
        }
        *self = next;
        Ok(())
    }

    fn switch_log(&self) -> Result<(), String> {
        let file = self
            .log_path
            .as_deref()
            .map(|path| private_open(path, false))
            .transpose()?;
        *LOG_FILE.lock().map_err(|_| "log lock poisoned")? = file;
        Ok(())
    }
}

pub fn run_watch(config_path: &Path, log_override: Option<&Path>) -> Result<(), String> {
    let active = WatchConfig::load(config_path, log_override)?;
    active.switch_log()?;
    let (tx, rx) = mpsc::channel();
    let _guard = start_watcher(tx)?;
    watch_loop(active, config_path, log_override, rx, list_addresses)
}

fn watch_loop(
    mut active: WatchConfig,
    config_path: &Path,
    log_override: Option<&Path>,
    rx: mpsc::Receiver<WatchEvent>,
    mut addresses: impl FnMut() -> Result<Vec<InterfaceAddr>, String>,
) -> Result<(), String> {
    log(&format!(
        "watching {} record(s) via OS kernel events (zero polling, debounce={}ms)",
        active.cfg.records.len(),
        DEBOUNCE_MS
    ));
    let mut retry_idx = 0;
    // Defer startup checks for interfaces that don't have an address yet.
    let mut pending: Pending = active
        .cfg
        .records
        .iter()
        .map(RecordConfig::state_key)
        .collect();
    let mut reload = false;
    loop {
        let result = (|| -> Result<usize, String> {
            if reload {
                active.reload(config_path, log_override, &mut pending)?;
            }
            let cfg = &active.cfg;
            let state_path = cfg.resolve_state_path(config_path);
            let _lock = lock_state(&state_path, cfg, config_path)?;
            let state = match &mut active.state {
                Some(state) => state,
                None => active.state.insert(State::load(&state_path, cfg)?),
            };
            Ok(sync_with_addrs(
                cfg,
                &addresses()?,
                state,
                &state_path,
                &active.client,
                &mut pending,
            ))
        })();
        reload = true;
        let failed = result.unwrap_or_else(|e| {
            log_error(&e);
            1
        });
        let retry = if failed > 0 {
            let wait = RETRY_BACKOFF_SECS[retry_idx];
            retry_idx = (retry_idx + 1).min(RETRY_BACKOFF_SECS.len() - 1);
            log(&format!(
                "sync had {failed} failure(s); retrying in {wait}s"
            ));
            Some(Duration::from_secs(wait))
        } else {
            retry_idx = 0;
            None
        };
        if wait_event(&rx, retry)? == Some(WatchEvent::Shutdown) {
            log("received shutdown signal; exiting cleanly");
            return Ok(());
        }
    }
}

// None is a retry deadline. Only network events are debounced.
fn wait_event(
    rx: &mpsc::Receiver<WatchEvent>,
    retry: Option<Duration>,
) -> Result<Option<WatchEvent>, String> {
    let disconnected = "OS network watcher stopped unexpectedly";
    let event = if let Some(wait) = retry {
        match rx.recv_timeout(wait) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => return Err(disconnected.into()),
        }
    } else {
        rx.recv().map_err(|_| disconnected)?
    };
    if event == WatchEvent::NetworkChanged {
        let started = Instant::now();
        let debounce = Duration::from_millis(DEBOUNCE_MS);
        let cap = Duration::from_millis(MAX_DEBOUNCE_CAP_MS.max(DEBOUNCE_MS));
        while let Some(left) = cap.checked_sub(started.elapsed()) {
            match rx.recv_timeout(debounce.min(left)) {
                Ok(WatchEvent::NetworkChanged) => continue,
                Ok(ev) => return Ok(Some(ev)),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Err(disconnected.into()),
            }
        }
    }
    Ok(Some(event))
}

fn sync_with_addrs(
    cfg: &Config,
    addrs: &[InterfaceAddr],
    state: &mut State,
    state_path: &Path,
    cf: &CloudflareClient,
    pending: &mut Pending,
) -> usize {
    let mut failed = 0;
    let mut changed = Vec::new();
    let selected: Vec<_> = cfg
        .records
        .iter()
        .map(|rec| (rec, select_address(addrs, rec)))
        .collect();
    // A retry can discover a recreated zone. Invalidate the whole snapshot
    // before any earlier record can take the cache fast path.
    let mut zone = if selected
        .iter()
        .any(|(rec, ip)| ip.is_some() && pending.contains(&rec.state_key()))
    {
        let result = resolve_zone_id(cfg, cf);
        if let Ok(id) = &result {
            if state.zone_id.as_ref() != Some(id) {
                state.records.clear();
                state.zone_id = Some(id.clone());
            }
        }
        Some(result)
    } else {
        state.zone_id.clone().map(Ok)
    };

    for (rec, ip) in selected {
        let Some(ip) = ip else {
            log(&format!(
                "SKIP {} ({}) on {}: no eligible global address (keeping existing DNS record)",
                rec.name,
                rec.record_type.as_str(),
                rec.interface
            ));
            continue;
        };

        let ip_str = ip.to_string();
        let key = rec.state_key();
        let cached = state.records.get(&key);

        let matches_cache = cached.is_some_and(|c| c.matches_record(&ip_str, rec));
        if matches_cache && !pending.contains(&key) {
            continue;
        }

        // A failed response may follow a successful write. Re-check remotely
        // even if the address changes back to the cached value before retry.
        pending.insert(key.clone());
        let zone_id = match zone.get_or_insert_with(|| resolve_zone_id(cfg, cf)) {
            Ok(zid) => zid.as_str(),
            Err(e) => {
                log(&format!("ERROR resolving zone_id for {}: {e}", rec.name));
                failed += 1;
                continue;
            }
        };

        match upsert_record(cf, zone_id, rec, ip) {
            Ok((record_id, action)) => {
                pending.remove(&key);
                log(&format!(
                    "{} {} ({}) -> {} (iface={})",
                    action.label(),
                    rec.name,
                    rec.record_type.as_str(),
                    ip_str,
                    rec.interface
                ));
                if action == UpsertAction::UnchangedRemote
                    && matches_cache
                    && cached.is_some_and(|c| c.record_id == record_id)
                {
                    continue;
                }
                changed.push(key.clone());
                state.zone_id = Some(zone_id.into());
                state.records.insert(
                    key,
                    RecordState {
                        record_id,
                        pinned: rec.record_id.is_some(),
                        last_ip: ip_str,
                        last_ttl: Some(rec.effective_ttl()),
                        last_proxied: Some(rec.proxied),
                        last_comment: rec.comment.clone(),
                        updated_at_unix: unix_now(),
                    },
                );
            }
            Err(e) => {
                log(&format!(
                    "ERROR updating {} ({}) -> {}: {e}",
                    rec.name,
                    rec.record_type.as_str(),
                    ip_str
                ));
                failed += 1;
            }
        }
    }

    if !changed.is_empty() {
        if let Err(e) = state.save(state_path) {
            for key in changed {
                state.records.remove(&key);
                pending.insert(key);
            }
            log_error(&format!("failed to persist state file: {e}"));
            failed += 1;
        }
    }

    failed
}

fn remote_matches(existing: &CfDnsRecord, ip_str: &str, rec: &RecordConfig) -> bool {
    rec.matches(
        ip_str,
        &existing.content,
        Some(existing.ttl),
        Some(existing.proxied),
        existing.comment.as_deref(),
    )
}

fn resolve_zone_id(cfg: &Config, cf: &CloudflareClient) -> Result<String, String> {
    if let Some(id) = cfg.zone_id() {
        return Ok(id.to_owned());
    }
    let zone = cfg.zone.as_deref().ok_or("missing zone")?.trim();
    cf.resolve_zone_id(zone).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpsertAction {
    Created,
    Updated,
    UnchangedRemote,
}

impl UpsertAction {
    fn label(self) -> &'static str {
        match self {
            UpsertAction::Created => "CREATED",
            UpsertAction::Updated => "UPDATED",
            UpsertAction::UnchangedRemote => "SYNCED",
        }
    }
}

fn upsert_record(
    cf: &CloudflareClient,
    zone_id: &str,
    rec: &RecordConfig,
    ip: std::net::IpAddr,
) -> Result<(String, UpsertAction), String> {
    // A cached ID is only a snapshot. Re-discover before every write, including
    // a retry after a lost response. A pinned ID is verified by the client.
    let existing = cf.find_record(zone_id, rec).map_err(|e| e.to_string())?;
    let ip_str = ip.to_string();
    let (written, action) = if let Some(existing) = existing {
        if remote_matches(&existing, &ip_str, rec) {
            return Ok((existing.id, UpsertAction::UnchangedRemote));
        }
        let updated = cf
            .patch_record(zone_id, &existing.id, rec, ip)
            .map_err(|e| e.to_string())?;
        updated
            .verify_identity(rec, Some(&existing.id))
            .map_err(|e| e.to_string())?;
        (updated, UpsertAction::Updated)
    } else {
        let created = cf
            .create_record(zone_id, rec, ip)
            .map_err(|e| e.to_string())?;
        created
            .verify_identity(rec, None)
            .map_err(|e| e.to_string())?;
        (created, UpsertAction::Created)
    };
    if !remote_matches(&written, &ip_str, rec) {
        return Err("Cloudflare write result differs from requested record".into());
    }
    Ok((written.id, action))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn log_error(msg: &str) {
    log(&format!("ERROR {msg}"));
}

fn log(msg: &str) {
    let secs = unix_now();
    let (y, m, d, hh, mm, ss) = unix_to_utc(secs);
    let line = format!("[{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z] {msg}");
    if let Ok(mut lock) = LOG_FILE.lock() {
        if let Some(f) = lock.as_mut() {
            let _ = writeln!(f, "{line}");
            return;
        }
    }
    eprintln!("{line}");
}

// Howard Hinnant's civil-from-days algorithm (zero external date crate needed).
fn unix_to_utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = (rem / 3600) as u32;
    let mm = ((rem % 3600) / 60) as u32;
    let ss = (rem % 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d, hh, mm, ss)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::RecordType;
    use std::collections::BTreeMap;
    use std::fs;
    use std::net::{IpAddr, Ipv6Addr};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cf-ddns-engine-test-{}-{}-{seq}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_mock_curl(dir: &Path, script: &str) -> (PathBuf, PathBuf) {
        let log_path = dir.join("curl.log");
        let curl_path = dir.join("mock-curl.sh");
        let body = format!(
            "#!/bin/sh\nset -eu\nLOG='{}'\n{script}\n",
            log_path.display()
        );
        fs::write(&curl_path, body).unwrap();
        let mut perms = fs::metadata(&curl_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&curl_path, perms).unwrap();
        (curl_path, log_path)
    }

    fn sample_addr(ip_str: &str) -> Vec<InterfaceAddr> {
        vec![InterfaceAddr {
            interface: "en0".into(),
            ip: IpAddr::V6(Ipv6Addr::from_str(ip_str).unwrap()),
            is_temporary: false,
            is_deprecated: false,
            is_tentative: false,
            is_duplicated: false,
            is_detached: false,
            is_anycast: false,
            is_secured: true,
            is_permanent: false,
            is_eui64: false,
            is_dynamic: true,
            preferred_lifetime: Some(3600),
            created_at: Some(100),
        }]
    }

    fn sample_cfg(rec: RecordConfig, curl_path: &Path) -> Config {
        Config {
            zone: Some("example.com".into()),
            zone_id: Some("zone123".into()),
            api_token: Some("test-token".into()),
            api_token_file: None,
            state_file: None,
            log_file: None,
            curl_path: Some(curl_path.to_string_lossy().into_owned()),
            curl_extra_args: vec![],
            records: vec![rec],
        }
    }

    fn sample_rec(ttl: u32, proxied: bool, comment: Option<&str>) -> RecordConfig {
        RecordConfig {
            name: "dev.example.com".into(),
            record_id: None,
            record_type: RecordType::Aaaa,
            interface: "en0".into(),
            ttl,
            proxied,
            comment: comment.map(String::from),
        }
    }

    fn mock_client(curl_path: &Path) -> CloudflareClient {
        CloudflareClient::new(
            "test-token".into(),
            curl_path.to_string_lossy().into_owned(),
            vec![],
        )
    }

    #[test]
    fn sync_detects_ttl_proxied_comment_and_legacy_cache_changes() {
        let dir = temp_dir("config-changes");
        let state_path = dir.join("state.json");
        let ip = "2001:db8::42";
        let addrs = sample_addr(ip);
        let (_, calls, remote) = watch_fixture(&dir);
        let curl = dir.join("mock-curl.sh");
        let cf = mock_client(&curl);
        fs::write(&remote, r#"{"id":"live","name":"dev.example.com","type":"AAAA","content":"2001:db8::43","ttl":120,"proxied":false,"comment":"old"}"#).unwrap();
        // A legacy cache without TTL and proxy settings cannot establish a match.
        let mut state: State = serde_json::from_str(
            r#"{"zone_id":"zone123","records":{"AAAA:dev.example.com":{"record_id":"live","last_ip":"2001:db8::42","updated_at_unix":1}}}"#,
        ).unwrap();
        let mut check = |rec: RecordConfig, expected: &str| {
            fs::write(&calls, "").unwrap();
            let cfg = sample_cfg(rec, &curl);
            assert_eq!(
                sync_with_addrs(
                    &cfg,
                    &addrs,
                    &mut state,
                    &state_path,
                    &cf,
                    &mut Pending::new()
                ),
                0
            );
            assert_eq!(fs::read_to_string(&calls).unwrap(), expected);
            let rec = &cfg.records[0];
            assert!(state.records[&rec.state_key()].matches_record(ip, rec));
            let row: CfDnsRecord = serde_json::from_slice(&fs::read(&remote).unwrap()).unwrap();
            assert!(remote_matches(&row, ip, rec));
        };
        let patch = "GET\nPATCH\n";
        check(sample_rec(120, false, None), patch);
        // The mock stores the PATCH payload, so an omitted comment must be absent.
        assert!(!fs::read_to_string(&remote).unwrap().contains("\"comment\""));
        check(sample_rec(120, false, None), "");
        check(sample_rec(600, false, None), patch);
        check(sample_rec(600, true, None), patch);
        assert!(fs::read_to_string(&remote).unwrap().contains("\"ttl\":1"));
        check(sample_rec(600, true, Some("office")), patch);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_write_does_not_update_cached_config() {
        let dir = temp_dir("failed-write");
        let state_path = dir.join("state.json");
        let addrs = sample_addr("2001:db8::42");
        let (curl_path, _) = write_mock_curl(
            &dir,
            r#"
cat >/dev/null
case "$*" in
  *"-X GET "*) printf '{"success":true,"result":[{"id":"rec1","name":"dev.example.com","type":"AAAA","content":"2001:db8::42","ttl":120,"proxied":false}]}\n200' ;;
  *"-X PATCH "*) printf '{"success":false,"errors":[{"code":9999,"message":"boom"}]}\n500' ;;
esac
"#,
        );
        let cf = mock_client(&curl_path);
        let mut records = BTreeMap::new();
        records.insert(
            "AAAA:dev.example.com".into(),
            RecordState {
                record_id: "rec1".into(),
                pinned: false,
                last_ip: "2001:db8::42".into(),
                last_ttl: Some(120),
                last_proxied: Some(false),
                last_comment: None,
                updated_at_unix: 1,
            },
        );
        let mut state = State {
            zone_name: Some("example.com".into()),
            zone_id: Some("zone123".into()),
            records,
        };
        let cfg = sample_cfg(sample_rec(600, true, Some("new")), &curl_path);
        let failed = sync_with_addrs(
            &cfg,
            &addrs,
            &mut state,
            &state_path,
            &cf,
            &mut Pending::new(),
        );
        assert_eq!(failed, 1);
        let cached = state.records.get("AAAA:dev.example.com").unwrap();
        assert_eq!(cached.last_ttl, Some(120));
        assert_eq!(cached.last_proxied, Some(false));
        assert_eq!(cached.last_comment, None);
        assert!(!state_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn watch_fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (curl, calls) = write_mock_curl(
            dir,
            r#"
test "$1" = "-q"
test -z "${CF_DDNS_API_TOKEN:-}"
cat >/dev/null
while [ $# -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift 2 ;;
    --data-raw) data="$2"; shift 2 ;;
    *) shift ;;
  esac
done
echo "$method" >> "$LOG"
if [ "$method" = GET ]; then
  case "$(cat "$LOG.remote")" in
    error) printf '{"success":false,"errors":[]}\n503' ;;
    incomplete) printf '{"success":true,"result":[],"result_info":{"total_count":1}}\n200' ;;
    *) printf '{"success":true,"result":[%s]}\n200' "$(cat "$LOG.remote")" ;;
  esac
else
  if [ "$method" = PATCH ]; then
    data='{"name":"dev.example.com","type":"AAAA",'"${data#\{}"
  fi
  printf '{"id":"live",%s' "${data#\{}" > "$LOG.remote"
  printf '{"success":true,"result":%s}\n200' "$(cat "$LOG.remote")"
fi
"#,
        );
        let path = dir.join("config.json");
        let cfg = serde_json::json!({
            "zone_id":"zone123", "api_token":"dummy", "curl_path":curl,
            "records":[{"name":"dev.example.com","interface":"en0","ttl":120}]
        });
        fs::write(&path, cfg.to_string()).unwrap();
        let remote = dir.join("curl.log.remote");
        fs::write(&remote, "").unwrap();
        (path, calls, remote)
    }

    fn start_once(path: &Path, ip: &str) {
        let (tx, rx) = mpsc::channel();
        tx.send(WatchEvent::Shutdown).unwrap();
        watch_loop(
            WatchConfig::load(path, None).unwrap(),
            path,
            None,
            rx,
            || Ok(sample_addr(ip)),
        )
        .unwrap();
    }

    #[test]
    fn watch_verifies_cached_records_on_startup_and_recovers_missing_or_changed_dns() {
        let dir = temp_dir("startup");
        let (path, calls, remote) = watch_fixture(&dir);
        let ip = "2001:db8::42";
        let run = |expected| {
            fs::write(&calls, "").unwrap();
            start_once(&path, ip);
            assert_eq!(fs::read_to_string(&calls).unwrap(), expected);
        };
        run("GET\nPOST\n");
        let state_path = dir.join("state.json");
        let cache = fs::read(&state_path).unwrap();
        let correct = fs::read_to_string(&remote).unwrap();
        assert!(correct.contains(ip));
        run("GET\n");
        for failure in ["error", "incomplete"] {
            fs::write(&remote, failure).unwrap();
            run("GET\n");
            assert_eq!(fs::read(&state_path).unwrap(), cache);
        }
        fs::write(&remote, correct.replace(ip, "2001:db8::99")).unwrap();
        run("GET\nPATCH\n");
        assert!(fs::read_to_string(&remote).unwrap().contains(ip));
        fs::write(&remote, "").unwrap();
        run("GET\nPOST\n");
        assert_eq!(fs::read_to_string(remote).unwrap(), correct);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watch_reload_ignores_drift_but_applies_changed_configuration() {
        let dir = temp_dir("reload");
        let (path, calls, remote) = watch_fixture(&dir);
        let (tx, rx) = mpsc::channel();
        for event in [
            WatchEvent::Reload,
            WatchEvent::Reload,
            WatchEvent::Reload,
            WatchEvent::Reload,
            WatchEvent::Shutdown,
        ] {
            tx.send(event).unwrap();
        }
        let mut step = 0;
        watch_loop(
            WatchConfig::load(&path, None).unwrap(),
            &path,
            None,
            rx,
            || {
                step += 1;
                // The current configuration has already loaded. Edit the file for the next event.
                let set_ttl = |ttl: u32| {
                    let mut cfg: serde_json::Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    cfg["records"][0]["ttl"] = ttl.into();
                    fs::write(&path, cfg.to_string()).unwrap();
                };
                match step {
                    1 => {}
                    2 => {
                        let row = fs::read_to_string(&remote).unwrap().replace("120", "600");
                        fs::write(&remote, row).unwrap();
                        fs::remove_file(dir.join("state.json")).unwrap();
                    }
                    3 => {
                        assert_eq!(fs::read_to_string(&calls).unwrap(), "GET\nPOST\n");
                        set_ttl(600);
                    }
                    4 => {
                        assert_eq!(fs::read_to_string(&calls).unwrap(), "GET\nPOST\n");
                        set_ttl(300);
                    }
                    5 => assert_eq!(fs::read_to_string(&calls).unwrap(), "GET\nPOST\nGET\n"),
                    _ => unreachable!(),
                }
                Ok(sample_addr("2001:db8::42"))
            },
        )
        .unwrap();
        assert_eq!(step, 5);
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "GET\nPOST\nGET\nGET\nPATCH\n"
        );
        assert!(fs::read_to_string(remote).unwrap().contains("\"ttl\":300"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watch_updates_dns_on_network_change() {
        let dir = temp_dir("network");
        let (path, calls, remote) = watch_fixture(&dir);
        let (tx, rx) = mpsc::channel();
        let mut addresses = ["2001:db8::42", "2001:db8::43"].into_iter();
        watch_loop(
            WatchConfig::load(&path, None).unwrap(),
            &path,
            None,
            rx,
            || {
                let ip = addresses.next().unwrap();
                tx.send(if addresses.len() == 0 {
                    WatchEvent::Shutdown
                } else {
                    WatchEvent::NetworkChanged
                })
                .unwrap();
                Ok(sample_addr(ip))
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "GET\nPOST\nGET\nPATCH\n"
        );
        assert!(fs::read_to_string(remote).unwrap().contains("2001:db8::43"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_cache_save_retries_without_repeating_the_dns_write() {
        let dir = temp_dir("save-retry");
        let (path, calls, _) = watch_fixture(&dir);
        let active = WatchConfig::load(&path, None).unwrap();
        let state_path = dir.join("state.json");
        let mut state = State::default();
        let mut pending = Pending::new();
        let mut run = || {
            sync_with_addrs(
                &active.cfg,
                &sample_addr("2001:db8::42"),
                &mut state,
                &state_path,
                &active.client,
                &mut pending,
            )
        };
        fs::create_dir(&state_path).unwrap();
        assert_eq!(run(), 1);
        fs::remove_dir(&state_path).unwrap();
        assert_eq!(run(), 0);
        assert_eq!(fs::read_to_string(calls).unwrap(), "GET\nPOST\nGET\n");
        let saved = State::load(&state_path, &active.cfg).unwrap();
        assert_eq!(saved.records["AAAA:dev.example.com"].record_id, "live");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watch_respects_the_state_lock() {
        let dir = temp_dir("lock");
        let (path, calls, _) = watch_fixture(&dir);
        let lock = File::create(dir.join("state.json.lock")).unwrap();
        lock.try_lock().unwrap();
        start_once(&path, "2001:db8::42");
        assert!(!calls.exists());
        // Parallel tests can briefly inherit this descriptor before exec on Linux.
        lock.unlock().unwrap();
        start_once(&path, "2001:db8::42");
        assert_eq!(fs::read_to_string(calls).unwrap(), "GET\nPOST\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ownership_conflicts_do_not_write() {
        let dir = temp_dir("identity");
        let (curl, calls) = write_mock_curl(
            &dir,
            r#"
test "$1" = "-q"
cat >/dev/null
printf '%s\n' "$*" | tr '\n' ' ' >> "$LOG"
echo >> "$LOG"
case "$*" in
  *"/dns_records/pin") printf '{"success":true,"result":{"id":"pin","type":"AAAA","name":"renamed.example.com","content":"2001:db8::42","ttl":120,"proxied":false}}\n200';;
  *) printf '{"success":true,"result":[{"id":"one","type":"AAAA","name":"dev.example.com","content":"2001:db8::42","ttl":120,"proxied":false},{"id":"two","type":"AAAA","name":"dev.example.com","content":"2001:db8::99","ttl":120,"proxied":false}]}\n200';;
esac
"#,
        );
        let cf = mock_client(&curl);
        let mut rec = sample_rec(120, false, None);
        for id in [None, Some("pin".to_owned())] {
            rec.record_id = id;
            let err =
                upsert_record(&cf, "zone", &rec, "2001:db8::42".parse().unwrap()).unwrap_err();
            assert!(err.contains(if rec.record_id.is_some() {
                "identity mismatch"
            } else {
                "ambiguous"
            }));
        }
        let log = fs::read_to_string(calls).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.lines().all(|l| l.contains("-X GET")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retries_verify_only_failed_records() {
        let dir = temp_dir("retry");
        let (curl, calls) = write_mock_curl(
            &dir,
            r#"
cat >/dev/null
printf '%s\n' "$*" | tr '\n' ' ' >> "$LOG"
echo >> "$LOG"
case "$*" in
  *"/dns_records/bad"*) id=bad;;
  *) id=good;;
esac
case "$*" in
  *"-X PATCH"*"/dns_records/bad"*)
    if [ ! -e "$LOG.retry" ]; then touch "$LOG.retry"; exit 28; fi;;
esac
ip=42
if [ "$id" = bad ] && [ ! -e "$LOG.retry" ]; then ip=99; fi
printf '{"success":true,"result":{"id":"%s","type":"AAAA","name":"%s.example.com","content":"2001:db8::%s","ttl":120,"proxied":false}}\n200' "$id" "$id" "$ip"
"#,
        );
        let cf = mock_client(&curl);
        let path = dir.join("state.json");
        let mut cfg = sample_cfg(sample_rec(120, false, None), &curl);
        cfg.records = ["good", "bad"]
            .into_iter()
            .map(|id| RecordConfig {
                name: format!("{id}.example.com"),
                record_id: Some(id.into()),
                ..sample_rec(120, false, None)
            })
            .collect();
        let addrs = sample_addr("2001:db8::42");
        let run = |pending: &mut Pending| {
            let mut state = State::load(&path, &cfg).unwrap();
            sync_with_addrs(&cfg, &addrs, &mut state, &path, &cf, pending)
        };
        let mut pending = Pending::new();
        assert_eq!(run(&mut pending), 1);
        assert_eq!(pending, Pending::from([cfg.records[1].state_key()]));
        let log = fs::read_to_string(&calls).unwrap();
        assert_eq!(log.lines().count(), 3);
        assert!(log.contains("-X PATCH"));
        assert!(!log.contains("\"name\""));
        fs::remove_file(&calls).unwrap();
        assert_eq!(run(&mut pending), 0);
        assert!(pending.is_empty());
        let log = fs::read_to_string(calls).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains("-X GET") && log.contains("/dns_records/bad"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transport_and_api_failures_redact_credentials() {
        let dir = temp_dir("redaction");
        for (script, expected) in [
            ("cat >&2; exit 28", "28"),
            (
                r#"cat >/dev/null; printf '{"success":false,"errors":[{"message":"token test-token"}]}\n403'"#,
                "<redacted>",
            ),
        ] {
            let (curl, _) = write_mock_curl(&dir, script);
            let err = mock_client(&curl)
                .resolve_zone_id("example.com")
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected));
            assert!(!err.contains("test-token"));
        }
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn lost_response_then_return_to_cached_ip_requires_remote_verification() {
        let dir = temp_dir("lost-response");
        let (curl, calls) = write_mock_curl(
            &dir,
            r#"
cat >/dev/null
case "$*" in
  *"-X PATCH"*)
    echo PATCH >> "$LOG"
    if [ ! -e "$LOG.applied" ]; then touch "$LOG.applied"; exit 28; fi
    printf '{"success":true,"result":{"id":"live","type":"AAAA","name":"dev.example.com","content":"2001:db8::a","ttl":120,"proxied":false}}\n200';;
  *)
    echo GET >> "$LOG"
    ip=a
    if [ -e "$LOG.applied" ]; then ip=b; fi
    printf '{"success":true,"result":[{"id":"live","type":"AAAA","name":"dev.example.com","content":"2001:db8::%s","ttl":120,"proxied":false}]}\n200' "$ip";;
esac
"#,
        );
        let cf = mock_client(&curl);
        let cfg = sample_cfg(sample_rec(120, false, None), &curl);
        let path = dir.join("state.json");
        let mut pending = Pending::new();
        let mut run = |ip: &str| {
            let mut state = State::load(&path, &cfg).unwrap();
            sync_with_addrs(&cfg, &sample_addr(ip), &mut state, &path, &cf, &mut pending)
        };
        assert_eq!(run("2001:db8::a"), 0);
        assert_eq!(run("2001:db8::b"), 1);
        assert_eq!(run("2001:db8::a"), 0);
        assert_eq!(run("2001:db8::a"), 0);
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "GET\nGET\nPATCH\nGET\nPATCH\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retry_discovers_recreated_zone_before_skipping_earlier_cached_records() {
        let dir = temp_dir("zone-retry");
        let (curl, calls) = write_mock_curl(
            &dir,
            r#"
cat >/dev/null
for url in "$@"; do :; done
echo "$url" >> "$LOG"
case "$url" in
    *"/zones?name="*) printf '{"success":true,"result":[{"name":"example.com","id":"new"}]}\n200'; exit 0;;
    *"/new/dns_records?"*) name="${url##*name=}" ;;
    *) exit 1;;
esac
printf '{"success":true,"result":[{"id":"%s","type":"AAAA","name":"%s","content":"2001:db8::42","ttl":120,"proxied":false}]}\n200' "$name" "$name"
"#,
        );
        let cf = mock_client(&curl);
        let mut cfg = sample_cfg(sample_rec(120, false, None), &curl);
        cfg.zone_id = None;
        cfg.records.push(RecordConfig {
            name: "last.example.com".into(),
            ..cfg.records[0].clone()
        });
        let mut state: State = serde_json::from_str(r#"{"zone_name":"example.com","zone_id":"old","records":{"AAAA:dev.example.com":{"record_id":"stale","last_ip":"2001:db8::42","last_ttl":120,"last_proxied":false,"updated_at_unix":1}}}"#).unwrap();
        let mut pending = Pending::from([cfg.records[1].state_key()]);
        let failed = sync_with_addrs(
            &cfg,
            &sample_addr("2001:db8::42"),
            &mut state,
            &dir.join("state.json"),
            &cf,
            &mut pending,
        );
        assert_eq!(failed, 0);
        assert_eq!(state.zone_id.as_deref(), Some("new"));
        assert_eq!(state.records.len(), 2);
        assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 3);
        fs::remove_dir_all(dir).unwrap();
    }
}
