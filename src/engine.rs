use crate::cloudflare::{ApiError, CfDnsRecord, CloudflareClient};
use crate::config::{Config, RecordConfig};
use crate::ip::{select_address, InterfaceAddr};
use crate::platform::{list_addresses, start_watcher, WatchEvent};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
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

fn lock_config(path: &Path, active: &WatchConfig) -> Result<File, String> {
    // Editors can replace the config inode. Hold a separate lock for the entire watch.
    let file = private_open(&active.lock_path, true)?;
    file.try_lock()
        .map_err(|e| format!("cannot lock {} for watch: {e}", path.display()))?;
    if Config::load(path)? != active.cfg || crate::config::lock_path(path)? != active.lock_path {
        return Err("configuration changed while acquiring the watch lock".into());
    }
    Ok(file)
}

struct WatchConfig {
    cfg: Config,
    client: CloudflareClient,
    lock_path: PathBuf,
}

impl WatchConfig {
    fn load(path: &Path, log: Option<&Path>) -> Result<Self, String> {
        // A former log file may now be the token or config. Until the new
        // paths pass validation, even failure diagnostics must go to stderr.
        *LOG_FILE.lock().map_err(|_| "log lock poisoned")? = None;
        let cfg = Config::load(path)?;
        let log_path = log
            .map(Path::to_owned)
            .or_else(|| cfg.resolve_log_path(path));
        let lock_path = cfg.validate_paths(path, log_path.as_deref())?;
        // Never open a potential alias of the config or credentials for diagnostics.
        let file = log_path
            .as_deref()
            .map(|path| private_open(path, false))
            .transpose()?;
        *LOG_FILE.lock().map_err(|_| "log lock poisoned")? = file;
        let client = CloudflareClient::new(
            cfg.resolve_api_token(path)?,
            cfg.curl_bin(path),
            cfg.curl_extra_args.clone(),
        );
        Ok(Self {
            cfg,
            client,
            lock_path,
        })
    }
}

#[derive(Default, Clone, Copy)]
struct Retry {
    deadline: Option<Instant>,
    step: usize,
}

impl Retry {
    fn fail(&mut self, err: &str, retry_after: Option<u32>) {
        let secs = RETRY_BACKOFF_SECS[self.step].max(u64::from(retry_after.unwrap_or(0)));
        self.step = (self.step + 1).min(RETRY_BACKOFF_SECS.len() - 1);
        self.deadline = Some(Instant::now() + Duration::from_secs(secs));
        log_error(&format!("{err}; retrying in {secs}s"));
    }
}

enum Outcome {
    Verified(IpAddr),
    Failed(IpAddr, Retry),
}

#[derive(Default)]
struct SyncState {
    zone_id: Option<String>,
    records: BTreeMap<String, Outcome>,
    zone_retry: Retry,
    limited_until: Option<Instant>,
}

impl SyncState {
    fn note_limit(&mut self, error: &ApiError) {
        // Only the server's window is shared. A record's escalating local
        // backoff must not postpone other records after capacity returns.
        if let (429, Some(seconds @ 1..)) = (error.status, error.retry_after) {
            self.limited_until = Some(Instant::now() + Duration::from_secs(seconds.into()));
        }
    }

    fn reconfigure(&mut self, old: &Config, new: &Config) {
        if old.zone != new.zone || old.zone_id != new.zone_id {
            self.zone_id = None;
            self.zone_retry = Retry::default();
            self.records.clear();
        } else if old.records != new.records {
            self.records.retain(|key, _| {
                new.records
                    .iter()
                    .any(|rec| rec.state_key() == *key && old.records.contains(rec))
            });
        }
    }

    fn due(&self, key: &str, ip: IpAddr, now: Instant) -> bool {
        match self.records.get(key) {
            Some(Outcome::Verified(last)) => *last != ip,
            Some(Outcome::Failed(last, retry)) if *last == ip => {
                retry.deadline.is_none_or(|deadline| deadline <= now)
            }
            _ => true,
        }
    }

    fn sync(
        &mut self,
        active: &WatchConfig,
        addrs: &[InterfaceAddr],
        mut interrupted: impl FnMut() -> bool,
    ) -> Option<Instant> {
        let cfg = &active.cfg;
        let now = Instant::now();
        let mut selected: Vec<_> = cfg.records.iter().filter_map(|rec| {
            let Some(ip) = select_address(addrs, rec) else {
                log(&format!("SKIP {} ({}) on {}: no eligible global address (keeping existing DNS record)",
                    rec.name, rec.record_type.as_str(), rec.interface));
                return None;
            };
            Some((rec, rec.state_key(), ip))
        }).collect();
        if selected.is_empty() || interrupted() {
            return None;
        }
        // A server-specified rate limit covers the shared API credential.
        if let Some(until) = self.limited_until.take() {
            if until > now {
                self.limited_until = Some(until);
                return Some(until);
            }
            // Give other records a turn before retrying the rate-limited one.
            selected.sort_by_key(|(_, key, _)| {
                matches!(self.records.get(key), Some(Outcome::Failed(..)))
            });
        }

        // A new record or a retry can discover a recreated zone. Resolve it before
        // skipping any earlier verified records. Pure IP changes can reuse the ID.
        let refresh = selected.iter().any(|(_, key, ip)| {
            self.due(key, *ip, now) && !matches!(self.records.get(key), Some(Outcome::Verified(_)))
        });
        if refresh || self.zone_retry.deadline.is_some() {
            if let Some(until) = self.zone_retry.deadline.filter(|t| *t > now) {
                return Some(until);
            }
            let id = match cfg.zone_id() {
                Some(id) => id.to_owned(),
                None => match active
                    .client
                    .resolve_zone_id(cfg.zone.as_deref().expect("validated zone"))
                {
                    Ok(id) => id,
                    Err(e) => {
                        self.zone_retry
                            .fail(&format!("resolving zone_id: {e}"), e.retry_after);
                        self.note_limit(&e);
                        return self.zone_retry.deadline;
                    }
                },
            };
            self.zone_retry = Retry::default();
            if self.zone_id.as_ref() != Some(&id) {
                self.records.clear();
                self.zone_id = Some(id);
            }
        }

        let mut next: Option<Instant> = None;
        for (rec, key, ip) in selected {
            if interrupted() {
                return None;
            }
            if self.due(&key, ip, now) {
                let zone = self
                    .zone_id
                    .as_deref()
                    .expect("resolved before first check");
                match upsert_record(&active.client, zone, rec, ip, &mut interrupted) {
                    Ok(None) => return None,
                    Ok(Some(action)) => {
                        log(&format!(
                            "{} {} ({}) -> {} (iface={})",
                            action.label(),
                            rec.name,
                            rec.record_type.as_str(),
                            ip,
                            rec.interface
                        ));
                        self.records.insert(key, Outcome::Verified(ip));
                        continue;
                    }
                    Err(e) => {
                        // A lost reply can hide a successful write. Forget the old IP,
                        // so even a return to that IP requires fresh verification.
                        let mut retry = match self.records.get(&key) {
                            Some(Outcome::Failed(last, r)) if *last == ip => *r,
                            _ => Retry::default(),
                        };
                        retry.fail(
                            &format!(
                                "updating {} ({}) -> {}: {e}",
                                rec.name,
                                rec.record_type.as_str(),
                                ip
                            ),
                            e.retry_after,
                        );
                        self.records.insert(key.clone(), Outcome::Failed(ip, retry));
                        self.note_limit(&e);
                        if self.limited_until.is_some() {
                            return self.limited_until;
                        }
                    }
                }
            }
            if let Some(Outcome::Failed(_, retry)) = self.records.get(&key) {
                next = next.into_iter().chain(retry.deadline).min();
            }
        }
        next
    }
}

pub fn run_watch(config_path: &Path, log_override: Option<&Path>) -> Result<(), String> {
    let mut active = WatchConfig::load(config_path, log_override)?;
    let _lock = lock_config(config_path, &active)?;
    let (tx, rx) = mpsc::channel();
    let _guard = start_watcher(tx)?;
    log(&format!(
        "watching {} record(s) via OS kernel events (zero polling, debounce={}ms)",
        active.cfg.records.len(),
        DEBOUNCE_MS
    ));
    let mut state = SyncState::default();
    let mut local_retry = Retry::default();
    let mut first = true;
    let mut event = None;
    loop {
        let mut control = None;
        let mut network = false;
        let result = (|| -> Result<Option<Instant>, String> {
            if !first {
                let next = WatchConfig::load(config_path, log_override)?;
                if next.lock_path != active.lock_path {
                    return Err(
                        "configuration link target changed; restart watch to switch files".into(),
                    );
                }
                state.reconfigure(&active.cfg, &next.cfg);
                active = next;
                if event.is_some_and(|ev| ev != WatchEvent::NetworkChanged) {
                    log(&format!(
                        "configuration reloaded ({} records)",
                        active.cfg.records.len()
                    ));
                }
            }
            let addrs = list_addresses()?;
            Ok(state.sync(&active, &addrs, || {
                // Keep network changes for debouncing, but stop this batch on a
                // control event, including between lookup and POST/PATCH.
                for ev in rx.try_iter() {
                    if ev == WatchEvent::NetworkChanged {
                        network = true;
                    } else {
                        control = Some(ev);
                        return true;
                    }
                }
                false
            }))
        })();
        first = false;
        let deadline = match result {
            Ok(next) => {
                local_retry = Retry::default();
                next
            }
            Err(e) => {
                local_retry.fail(&e, None);
                local_retry.deadline
            }
        };
        event = match control {
            Some(ev) => Some(ev),
            None => wait_event(&rx, deadline, network)?,
        };
        if event == Some(WatchEvent::Shutdown) {
            log("received shutdown signal; exiting cleanly");
            return Ok(());
        }
    }
}

// A network event may wake the loop to handle new targets, but never moves
// an existing retry deadline. Control events bypass the debounce window.
fn wait_event(
    rx: &mpsc::Receiver<WatchEvent>,
    deadline: Option<Instant>,
    network: bool,
) -> Result<Option<WatchEvent>, String> {
    let disconnected = "OS network watcher stopped unexpectedly";
    let event = if network {
        WatchEvent::NetworkChanged
    } else if let Some(until) = deadline {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => return Err(disconnected.into()),
        }
    } else {
        rx.recv().map_err(|_| disconnected)?
    };
    if event == WatchEvent::NetworkChanged {
        let cap = Instant::now() + Duration::from_millis(MAX_DEBOUNCE_CAP_MS);
        let end = deadline.map_or(cap, |t| t.min(cap));
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(Duration::from_millis(DEBOUNCE_MS).min(left)) {
                Ok(WatchEvent::NetworkChanged) => continue,
                Ok(ev) => return Ok(Some(ev)),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Err(disconnected.into()),
            }
        }
    }
    Ok(Some(event))
}

fn remote_matches(existing: &CfDnsRecord, ip: IpAddr, rec: &RecordConfig) -> bool {
    existing.content.parse::<IpAddr>() == Ok(ip)
        && existing.ttl == rec.effective_ttl()
        && existing.proxied == rec.proxied
        && (rec.comment.is_none() || rec.comment == existing.comment)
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
    ip: IpAddr,
    interrupted: &mut impl FnMut() -> bool,
) -> Result<Option<UpsertAction>, ApiError> {
    let existing = cf.find_record(zone_id, rec)?;
    if interrupted() {
        return Ok(None);
    }
    let (written, action) = if let Some(existing) = existing {
        if remote_matches(&existing, ip, rec) {
            return Ok(Some(UpsertAction::UnchangedRemote));
        }
        let updated = cf.patch_record(zone_id, &existing.id, rec, ip)?;
        updated.verify_identity(rec, Some(&existing.id))?;
        (updated, UpsertAction::Updated)
    } else {
        let created = cf.create_record(zone_id, rec, ip)?;
        created.verify_identity(rec, None)?;
        (created, UpsertAction::Created)
    };
    if !remote_matches(&written, ip, rec) {
        return Err(ApiError {
            status: 0,
            retry_after: None,
            message: "Cloudflare write result differs from requested record".into(),
        });
    }
    Ok(Some(action))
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
    use std::fs;
    use std::net::Ipv6Addr;
    use std::os::unix::fs::PermissionsExt;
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
            state_file: serde::de::IgnoredAny,
            debounce_ms: serde::de::IgnoredAny,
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
            exclude_temporary: serde::de::IgnoredAny,
            prefer_eui64: serde::de::IgnoredAny,
        }
    }

    fn mock_client(curl_path: &Path) -> CloudflareClient {
        CloudflareClient::new("test-token".into(), curl_path.to_owned(), vec![])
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
        let active = WatchConfig::load(path, None).unwrap();
        let _lock = lock_config(path, &active).unwrap();
        SyncState::default().sync(&active, &sample_addr(ip), || false);
    }

    #[test]
    fn startup_ignores_broken_legacy_cache_and_recovers_missing_or_changed_dns() {
        let dir = temp_dir("startup");
        let (path, calls, remote) = watch_fixture(&dir);
        let ip = "2606:4700::42";
        let run = |expected| {
            fs::write(&calls, "").unwrap();
            start_once(&path, ip);
            assert_eq!(fs::read_to_string(&calls).unwrap(), expected);
        };
        let state_path = dir.join("state.json");
        run("GET\nPOST\n");
        assert!(!state_path.exists());
        fs::write(&state_path, "{").unwrap();
        let correct = fs::read_to_string(&remote).unwrap();
        assert!(correct.contains(ip));
        run("GET\n");
        for failure in ["error", "incomplete"] {
            fs::write(&remote, failure).unwrap();
            run("GET\n");
        }
        fs::write(&remote, correct.replace(ip, "2606:4700::99")).unwrap();
        run("GET\nPATCH\n");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&remote).unwrap()).unwrap(),
            serde_json::from_str::<serde_json::Value>(&correct).unwrap()
        );
        fs::write(&remote, "").unwrap();
        run("GET\nPOST\n");
        assert_eq!(fs::read_to_string(remote).unwrap(), correct);
        assert_eq!(fs::read_to_string(state_path).unwrap(), "{");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn effective_configuration_controls_reload_and_network_updates() {
        let dir = temp_dir("reload");
        let (path, calls, remote) = watch_fixture(&dir);
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut active = WatchConfig::load(&path, None).unwrap();
        let mut state = SyncState::default();
        let mut step = |cfg: &serde_json::Value, ip: &str, expected: &str| {
            fs::write(&path, cfg.to_string()).unwrap();
            let next = WatchConfig::load(&path, None).unwrap();
            state.reconfigure(&active.cfg, &next.cfg);
            active = next;
            fs::write(&calls, "").unwrap();
            assert!(state.sync(&active, &sample_addr(ip), || false).is_none());
            assert_eq!(fs::read_to_string(&calls).unwrap(), expected);
        };
        let ip = "2606:4700::42";
        step(&raw, ip, "GET\nPOST\n");
        fs::write(&remote, "").unwrap();
        raw["state_file"] = "./state.json".into();
        step(&raw, ip, "");
        raw["state_file"] = "other/unused".into();
        raw["records"][0]["name"] = "Dev.Example.COM.".into();
        step(&raw, ip, "");
        assert!(!dir.join("other").exists());
        raw["records"][0]["ttl"] = 600.into();
        step(&raw, ip, "GET\nPOST\n");
        raw["records"][0]["proxied"] = true.into();
        step(&raw, ip, "GET\nPATCH\n");
        assert!(fs::read_to_string(&remote).unwrap().contains("\"ttl\":1"));
        raw["records"][0]["ttl"] = 60.into();
        step(&raw, ip, "");
        raw["records"][0]["comment"] = "office".into();
        step(&raw, ip, "GET\nPATCH\n");
        step(&raw, "2606:4700::43", "GET\nPATCH\n");
        raw["zone_id"] = "other".into();
        step(&raw, "2606:4700::43", "GET\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn control_event_after_get_cancels_create_patch_and_remaining_records() {
        let dir = temp_dir("interrupt");
        let (path, calls, remote) = watch_fixture(&dir);
        let mut active = WatchConfig::load(&path, None).unwrap();
        active.cfg.records.push(sample_rec(60, false, None));
        active.cfg.records[1].name = "second.example.com".into();
        for data in [
            "",
            r#"{"id":"live","name":"dev.example.com","type":"AAAA","content":"2606:4700::99","ttl":120,"proxied":false}"#,
        ] {
            fs::write(&remote, data).unwrap();
            fs::write(&calls, "").unwrap();
            let mut state = SyncState::default();
            state.sync(&active, &sample_addr("2606:4700::42"), || {
                fs::metadata(&calls).unwrap().len() > 0
            });
            assert_eq!(fs::read_to_string(&calls).unwrap(), "GET\n");
            assert!(state.records.is_empty());
            assert_eq!(fs::read_to_string(&remote).unwrap(), data);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rate_limit_survives_reload_and_address_change() {
        let dir = temp_dir("rate");
        let (path, calls, _) = watch_fixture(&dir);
        write_mock_curl(
            &dir,
            r#"cat >/dev/null
echo GET >> "$LOG"
printf 'HTTP/2 429\r\nRetry-After: 60\r\n\r\nnot JSON\n429'"#,
        );
        let active = WatchConfig::load(&path, None).unwrap();
        let mut state = SyncState::default();
        let before = Instant::now();
        let deadline = state
            .sync(&active, &sample_addr("2606:4700::42"), || false)
            .unwrap();
        assert!(deadline >= before + Duration::from_secs(60));
        let next = WatchConfig::load(&path, None).unwrap();
        state.reconfigure(&active.cfg, &next.cfg);
        for ip in ["2606:4700::42", "2606:4700::43"] {
            assert_eq!(
                state.sync(&next, &sample_addr(ip), || false),
                Some(deadline)
            );
        }
        assert_eq!(fs::read_to_string(calls).unwrap(), "GET\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn short_rate_limit_does_not_share_local_backoff() {
        let dir = temp_dir("short-rate");
        let (path, calls, _) = watch_fixture(&dir);
        write_mock_curl(
            &dir,
            r#"cat >/dev/null
for url in "$@"; do :; done
name="${url##*name=}"
echo "$name" >> "$LOG"
if [ "$name" = dev.example.com ]; then
    printf 'HTTP/2 429\r\nRetry-After: 1\r\n\r\n{}\n429'
else
    printf '{"success":true,"result":[{"id":"other","type":"AAAA","name":"other.example.com","content":"2606:4700::42","ttl":120,"proxied":false}]}\n200'
fi"#,
        );
        let mut active = WatchConfig::load(&path, None).unwrap();
        active.cfg.records.push(RecordConfig {
            name: "other.example.com".into(),
            ..sample_rec(120, false, None)
        });
        let mut state = SyncState::default();
        let addrs = sample_addr("2606:4700::42");
        let shared = state.sync(&active, &addrs, || false).unwrap();
        assert_eq!(fs::read_to_string(&calls).unwrap(), "dev.example.com\n");
        state.limited_until = Some(Instant::now());
        let local = state.sync(&active, &addrs, || false).unwrap();
        assert!(local > shared);
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "dev.example.com\nother.example.com\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watch_respects_config_lock() {
        let dir = temp_dir("lock");
        let (path, calls, _) = watch_fixture(&dir);
        let active = WatchConfig::load(&path, None).unwrap();
        let lock = lock_config(&path, &active).unwrap();
        assert!(lock_config(&path, &active).is_err());
        let alias = dir.join("alias.json");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let other = WatchConfig::load(&alias, None).unwrap();
        assert_eq!(active.lock_path, other.lock_path);
        assert!(lock_config(&alias, &other).is_err());
        assert!(!calls.exists());
        lock.unlock().unwrap();
        start_once(&path, "2606:4700::42");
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
  *"/dns_records/pin") printf '{"success":true,"result":{"id":"pin","type":"AAAA","name":"renamed.example.com","content":"2606:4700::42","ttl":120,"proxied":false}}\n200';;
  *) printf '{"success":true,"result":[{"id":"one","type":"AAAA","name":"dev.example.com","content":"2606:4700::42","ttl":120,"proxied":false},{"id":"two","type":"AAAA","name":"dev.example.com","content":"2606:4700::99","ttl":120,"proxied":false}]}\n200';;
esac
"#,
        );
        let cf = mock_client(&curl);
        let mut rec = sample_rec(120, false, None);
        for id in [None, Some("pin".to_owned())] {
            rec.record_id = id;
            let err = upsert_record(
                &cf,
                "zone",
                &rec,
                "2606:4700::42".parse().unwrap(),
                &mut || false,
            )
            .unwrap_err()
            .to_string();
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
printf '{"success":true,"result":{"id":"%s","type":"AAAA","name":"%s.example.com","content":"2606:4700::%s","ttl":120,"proxied":false}}\n200' "$id" "$id" "$ip"
"#,
        );
        let cf = mock_client(&curl);
        let mut cfg = sample_cfg(sample_rec(120, false, None), &curl);
        cfg.records = ["good", "bad"]
            .into_iter()
            .map(|id| RecordConfig {
                name: format!("{id}.example.com"),
                record_id: Some(id.into()),
                ..sample_rec(120, false, None)
            })
            .collect();
        let addrs = sample_addr("2606:4700::42");
        let mut state = SyncState::default();
        let active = WatchConfig {
            cfg,
            client: cf,
            lock_path: dir.join("config.json.lock"),
        };
        let deadline = state.sync(&active, &addrs, || false).unwrap();
        assert_eq!(state.sync(&active, &addrs, || false), Some(deadline));
        let log = fs::read_to_string(&calls).unwrap();
        assert_eq!(log.lines().count(), 3);
        assert!(log.contains("-X PATCH"));
        assert!(!log.contains("\"name\""));
        fs::remove_file(&calls).unwrap();
        let Outcome::Failed(_, retry) = state.records.get_mut("AAAA:bad.example.com").unwrap()
        else {
            panic!()
        };
        retry.deadline = Some(Instant::now());
        assert!(state.sync(&active, &addrs, || false).is_none());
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
    printf '{"success":true,"result":{"id":"live","type":"AAAA","name":"dev.example.com","content":"2606:4700::a","ttl":120,"proxied":false}}\n200';;
  *)
    echo GET >> "$LOG"
    ip=a
    if [ -e "$LOG.applied" ]; then ip=b; fi
    printf '{"success":true,"result":[{"id":"live","type":"AAAA","name":"dev.example.com","content":"2606:4700::%s","ttl":120,"proxied":false}]}\n200' "$ip";;
esac
"#,
        );
        let cf = mock_client(&curl);
        let cfg = sample_cfg(sample_rec(120, false, None), &curl);
        let mut state = SyncState::default();
        let active = WatchConfig {
            cfg,
            client: cf,
            lock_path: dir.join("config.json.lock"),
        };
        let mut run = |ip: &str| state.sync(&active, &sample_addr(ip), || false);
        assert!(run("2606:4700::a").is_none());
        assert!(run("2606:4700::b").is_some());
        assert!(run("2606:4700::a").is_none());
        assert!(run("2606:4700::a").is_none());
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
printf '{"success":true,"result":[{"id":"%s","type":"AAAA","name":"%s","content":"2606:4700::42","ttl":120,"proxied":false}]}\n200' "$name" "$name"
"#,
        );
        let cf = mock_client(&curl);
        let mut cfg = sample_cfg(sample_rec(120, false, None), &curl);
        cfg.zone_id = None;
        cfg.records.push(RecordConfig {
            name: "last.example.com".into(),
            ..cfg.records[0].clone()
        });
        let mut state = SyncState {
            zone_id: Some("old".into()),
            ..Default::default()
        };
        let ip = "2606:4700::42";
        state.records.insert(
            cfg.records[0].state_key(),
            Outcome::Verified(ip.parse().unwrap()),
        );
        state.records.insert(
            cfg.records[1].state_key(),
            Outcome::Failed(ip.parse().unwrap(), Retry::default()),
        );
        let active = WatchConfig {
            cfg,
            client: cf,
            lock_path: dir.join("config.json.lock"),
        };
        assert!(state.sync(&active, &sample_addr(ip), || false).is_none());
        assert_eq!(state.zone_id.as_deref(), Some("new"));
        assert_eq!(state.records.len(), 2);
        assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 3);
        fs::remove_dir_all(dir).unwrap();
    }
}
