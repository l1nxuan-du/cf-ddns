use crate::cloudflare::{CfDnsRecord, CloudflareClient};
use crate::config::{Config, RecordConfig, RecordState, State};
use crate::ip::{select_address, InterfaceAddr};
use crate::platform::{list_addresses, start_watcher, WatchEvent};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RETRY_BACKOFF_SECS: [u64; 5] = [5, 15, 45, 120, 300];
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum Refresh {
    Force,
    Verify,
}

type Pending = BTreeMap<String, Refresh>;

fn force_records(cfg: &Config, pending: &mut Pending) {
    pending.extend(
        cfg.records
            .iter()
            .map(|rec| (rec.state_key(), Refresh::Force)),
    );
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub updated: usize,
    pub unchanged: usize,
    pub skipped_no_ip: usize,
    pub failed: usize,
}

fn client(cfg: &Config, path: &Path) -> Result<CloudflareClient, String> {
    Ok(CloudflareClient::new(
        cfg.resolve_api_token(path)?,
        cfg.curl_bin().into(),
        cfg.curl_extra_args.clone(),
    ))
}

pub fn run_sync(
    cfg: &Config,
    config_path: &Path,
    dry_run: bool,
    force: bool,
) -> Result<SyncReport, String> {
    let state_path = cfg.resolve_state_path(config_path);
    let _lock = (!dry_run)
        .then(|| lock_state(&state_path, cfg, config_path))
        .transpose()?;
    let mut state = State::load(&state_path, cfg)?;
    let client = (!dry_run).then(|| client(cfg, config_path)).transpose()?;
    let mut pending = Pending::new();
    if force {
        force_records(cfg, &mut pending);
    }
    Ok(sync_with_addrs(
        cfg,
        &list_addresses()?,
        &mut state,
        &state_path,
        client.as_ref(),
        dry_run,
        &mut pending,
    ))
}

struct WatchConfig {
    cfg: Config,
    client: CloudflareClient,
    log_path: Option<std::path::PathBuf>,
}

impl WatchConfig {
    fn load(cfg: Config, path: &Path, log: Option<&Path>) -> Result<Self, String> {
        let log_path = log
            .map(Path::to_owned)
            .or_else(|| cfg.resolve_log_path(path));
        cfg.validate_paths(path, log_path.as_deref())?;
        let client = client(&cfg, path)?;
        Ok(Self {
            cfg,
            client,
            log_path,
        })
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

pub fn run_watch(
    cfg: Config,
    config_path: &Path,
    log_override: Option<&Path>,
) -> Result<(), String> {
    let mut active = WatchConfig::load(cfg, config_path, log_override)?;
    active.switch_log()?;
    let (tx, rx) = mpsc::channel::<WatchEvent>();
    let _guard = start_watcher(tx)?;
    log(&format!(
        "watching {} record(s) via OS kernel events (zero polling, debounce={}ms)",
        active.cfg.records.len(),
        active.cfg.debounce_ms
    ));
    let mut retry_idx = 0;
    let mut pending = Pending::new();
    let mut reload = false;
    let mut force_all = false;
    loop {
        let result = (|| -> Result<SyncReport, String> {
            // Reload only when there is work. Keep the last valid configuration
            // on failure, without writing stale settings over a manual sync.
            let candidate = if reload {
                Some(WatchConfig::load(
                    Config::load(config_path)?,
                    config_path,
                    log_override,
                )?)
            } else {
                None
            };
            let cfg = &candidate.as_ref().unwrap_or(&active).cfg;
            let state_path = cfg.resolve_state_path(config_path);
            let _lock = lock_state(&state_path, cfg, config_path)?;
            let mut state = State::load(&state_path, cfg)?;
            if let Some(new) = candidate {
                if new.log_path != active.log_path {
                    new.switch_log()?;
                }
                if new.cfg.zone_id != active.cfg.zone_id || new.cfg.zone != active.cfg.zone {
                    pending.clear();
                }
                active = new;
            }
            let cfg = &active.cfg;
            pending.retain(|k, _| cfg.records.iter().any(|rec| rec.state_key() == *k));
            if force_all {
                force_records(cfg, &mut pending);
                force_all = false;
            }
            Ok(sync_with_addrs(
                cfg,
                &list_addresses()?,
                &mut state,
                &state_path,
                Some(&active.client),
                false,
                &mut pending,
            ))
        })();
        reload = true;
        let failed = match result {
            Ok(report) => report.failed,
            Err(e) => {
                log_error(&e);
                1
            }
        };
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
        let Some(next) = wait_event(&rx, retry, active.cfg.debounce_ms)? else {
            continue;
        };
        if next == WatchEvent::Shutdown {
            log("received shutdown signal; exiting cleanly");
            return Ok(());
        }
        if next == WatchEvent::ForceRefresh {
            retry_idx = 0;
            force_all = true;
        }
    }
}

// None is a retry deadline. Only network events are debounced.
fn wait_event(
    rx: &mpsc::Receiver<WatchEvent>,
    retry: Option<Duration>,
    debounce_ms: u64,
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
    if event == WatchEvent::NetworkChanged && debounce_ms > 0 {
        let started = Instant::now();
        let debounce = Duration::from_millis(debounce_ms);
        let cap = Duration::from_millis(MAX_DEBOUNCE_CAP_MS.max(debounce_ms));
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

#[derive(Default, Debug, PartialEq)]
struct StatusReport {
    errors: usize,
    mismatches: usize,
}

pub fn run_status(cfg: &Config, config_path: &Path, remote: bool) -> Result<bool, String> {
    let state_path = cfg.resolve_state_path(config_path);
    let state = State::load(&state_path, cfg)?;
    let addrs = list_addresses()?;
    let client = remote.then(|| client(cfg, config_path)).transpose()?;
    let mut out = String::new();
    let report = format_status(
        cfg,
        config_path,
        &state_path,
        &state,
        &addrs,
        client.as_ref(),
        &mut out,
    );
    print!("{out}");
    if report.errors > 0 {
        let errors = report.errors;
        return Err(format!("{errors} record(s) failed remote verification"));
    }
    Ok(report.mismatches == 0)
}

fn format_status(
    cfg: &Config,
    config_path: &Path,
    state_path: &Path,
    state: &State,
    addrs: &[InterfaceAddr],
    remote_client: Option<&CloudflareClient>,
    out: &mut String,
) -> StatusReport {
    use std::fmt::Write as _;

    let _ = writeln!(out, "Config: {}", config_path.display());
    let _ = writeln!(out, "State:  {}", state_path.display());
    if remote_client.is_some() {
        let _ = writeln!(
            out,
            "Mode:   remote read-only check (Cloudflare API; no DNS writes)"
        );
    } else {
        let _ = writeln!(
            out,
            "Mode:   local cache only (remote NOT verified; use --remote to query Cloudflare)"
        );
    }

    let mut remote_zone_id: Option<Result<String, String>> = None;
    if let Some(cf) = remote_client {
        let resolved = resolve_zone_id(cfg, cf);
        if let Ok(ref zid) = resolved {
            let _ = writeln!(out, "ZoneID: {zid}");
        }
        remote_zone_id = Some(resolved);
    } else if let Some(ref zid) = state.zone_id {
        let _ = writeln!(out, "ZoneID: {zid}");
    }
    let _ = writeln!(out);

    let mut report = StatusReport::default();
    for rec in &cfg.records {
        let key = rec.state_key();
        let current = select_address(addrs, rec);
        let cached = state.records.get(&key);
        let current_str = current
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "<none>".into());
        let cached_str = cached
            .map(|s| s.last_ip.as_str())
            .unwrap_or("<never synced>");

        if let Some(cf) = remote_client {
            let zid = match remote_zone_id
                .as_ref()
                .expect("set when remote_client is Some")
            {
                Ok(z) => z.as_str(),
                Err(e) => {
                    report.errors += 1;
                    let _ = writeln!(
                        out,
                        "{:<28} {:<4} iface={:<10} current={:<40} remote=<error> [REMOTE ERROR] {e}",
                        rec.name,
                        rec.record_type.as_str(),
                        rec.interface,
                        current_str
                    );
                    continue;
                }
            };
            match cf.find_record(zid, rec) {
                Ok(Some(existing)) => {
                    let status = match current {
                        Some(ip) if remote_matches(&existing, &ip.to_string(), rec) => {
                            "REMOTE SYNCED"
                        }
                        other => {
                            report.mismatches += 1;
                            if other.is_some() {
                                "REMOTE DRIFT"
                            } else {
                                "NO ELIGIBLE IP"
                            }
                        }
                    };
                    let mut detail = format!("ttl={} proxied={}", existing.ttl, existing.proxied);
                    if let Some(ref want) = rec.comment {
                        let got = existing.comment.as_deref().unwrap_or("<none>");
                        if existing.comment.as_deref() != Some(want.as_str()) {
                            let _ = write!(detail, " comment={got} (want={want})");
                        }
                    }
                    let _ = writeln!(
                        out,
                        "{:<28} {:<4} iface={:<10} current={:<40} remote={:<40} [{status}] {detail}",
                        rec.name,
                        rec.record_type.as_str(),
                        rec.interface,
                        current_str,
                        existing.content
                    );
                }
                Ok(None) => {
                    report.mismatches += 1;
                    let _ = writeln!(
                        out,
                        "{:<28} {:<4} iface={:<10} current={:<40} remote=<missing> [REMOTE MISSING]",
                        rec.name,
                        rec.record_type.as_str(),
                        rec.interface,
                        current_str
                    );
                }
                Err(e) => {
                    report.errors += 1;
                    let _ = writeln!(
                        out,
                        "{:<28} {:<4} iface={:<10} current={:<40} remote=<error> [REMOTE ERROR] {e}",
                        rec.name,
                        rec.record_type.as_str(),
                        rec.interface,
                        current_str
                    );
                }
            }
        } else {
            let status = match (current, cached) {
                (Some(ip), Some(c)) if c.matches_record(&ip.to_string(), rec) => {
                    "LOCAL MATCH; UNVERIFIED"
                }
                (Some(ip), Some(c)) if !c.record_id.is_empty() && c.last_ip == ip.to_string() => {
                    "CONFIG CHANGED"
                }
                (Some(_), _) => "PENDING UPDATE",
                (None, _) => "NO ELIGIBLE IP",
            };
            let _ = writeln!(
                out,
                "{:<28} {:<4} iface={:<10} current={:<40} cached={:<40} [{status}]",
                rec.name,
                rec.record_type.as_str(),
                rec.interface,
                current_str,
                cached_str
            );
        }
    }

    report
}

fn sync_with_addrs(
    cfg: &Config,
    addrs: &[InterfaceAddr],
    state: &mut State,
    state_path: &Path,
    client: Option<&CloudflareClient>,
    dry_run: bool,
    pending: &mut Pending,
) -> SyncReport {
    let mut report = SyncReport::default();
    let mut verified = Vec::new();
    let selected: Vec<_> = cfg
        .records
        .iter()
        .map(|rec| (rec, select_address(addrs, rec)))
        .collect();
    // A retry can discover a recreated zone. Invalidate the whole snapshot
    // before any earlier record can take the cache fast path.
    let mut zone = if !dry_run
        && selected
            .iter()
            .any(|(rec, ip)| ip.is_some() && pending.contains_key(&rec.state_key()))
    {
        let result = resolve_zone_id(cfg, client.expect("live sync requires a client"));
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
            report.skipped_no_ip += 1;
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
        let cached = state.records.get(&key).cloned();

        let refresh = pending.get(&key).copied();
        if refresh.is_none()
            && cached
                .as_ref()
                .is_some_and(|c| c.matches_record(&ip_str, rec))
        {
            report.unchanged += 1;
            if dry_run {
                log(&format!(
                    "DRY-RUN UNCHANGED {} ({}) on {}: {}",
                    rec.name,
                    rec.record_type.as_str(),
                    rec.interface,
                    ip_str
                ));
            }
            continue;
        }

        if dry_run {
            let reason = describe_change(cached.as_ref(), &ip_str, rec);
            log(&format!(
                "DRY-RUN {} ({}) on {}: {reason}",
                rec.name,
                rec.record_type.as_str(),
                rec.interface
            ));
            report.updated += 1;
            continue;
        }

        // A failed response may follow a successful write. Re-check remotely
        // even if the address changes back to the cached value before retry.
        pending.entry(key.clone()).or_insert(Refresh::Verify);
        let cf = client.expect("client required when not dry_run");
        let zone_id = match zone.get_or_insert_with(|| resolve_zone_id(cfg, cf)) {
            Ok(zid) => zid.as_str(),
            Err(e) => {
                log(&format!("ERROR resolving zone_id for {}: {e}", rec.name));
                report.failed += 1;
                continue;
            }
        };

        match upsert_record(cf, zone_id, rec, ip, refresh == Some(Refresh::Force)) {
            Ok((record_id, action)) => {
                pending.remove(&key);
                verified.push(key.clone());
                state.zone_id = Some(zone_id.into());
                let now = unix_now();
                state.records.insert(
                    key,
                    RecordState {
                        record_id,
                        pinned: rec.record_id.is_some(),
                        last_ip: ip_str.clone(),
                        last_ttl: Some(rec.effective_ttl()),
                        last_proxied: Some(rec.proxied),
                        last_comment: rec.comment.clone(),
                        updated_at_unix: now,
                    },
                );
                if action == UpsertAction::UnchangedRemote {
                    report.unchanged += 1;
                    log(&format!(
                        "SYNCED {} ({}) already {} on Cloudflare (cached record_id)",
                        rec.name,
                        rec.record_type.as_str(),
                        ip_str
                    ));
                } else {
                    report.updated += 1;
                    log(&format!(
                        "{} {} ({}) -> {} (iface={})",
                        action.label(),
                        rec.name,
                        rec.record_type.as_str(),
                        ip_str,
                        rec.interface
                    ));
                }
            }
            Err(e) => {
                log(&format!(
                    "ERROR updating {} ({}) -> {}: {e}",
                    rec.name,
                    rec.record_type.as_str(),
                    ip_str
                ));
                report.failed += 1;
            }
        }
    }

    if !verified.is_empty() {
        if let Err(e) = state.save(state_path) {
            pending.extend(verified.into_iter().map(|key| (key, Refresh::Verify)));
            log_error(&format!("failed to persist state file: {e}"));
            report.failed += 1;
        }
    }

    report
}

fn describe_change(cached: Option<&RecordState>, ip_str: &str, rec: &RecordConfig) -> String {
    let Some(c) = cached else {
        return format!("<none> -> {ip_str}");
    };
    let mut parts = Vec::new();
    if c.pinned != rec.record_id.is_some()
        || rec.record_id.as_ref().is_some_and(|id| id != &c.record_id)
    {
        parts.push("record_id changed".into());
    }
    if c.last_ip != ip_str {
        parts.push(format!("{} -> {ip_str}", c.last_ip));
    }
    if c.last_ttl != Some(rec.effective_ttl()) {
        parts.push(format!(
            "ttl={} -> {}",
            fmt_opt_u32(c.last_ttl),
            rec.effective_ttl()
        ));
    }
    if c.last_proxied != Some(rec.proxied) {
        parts.push(format!(
            "proxied={} -> {}",
            fmt_opt_bool(c.last_proxied),
            rec.proxied
        ));
    }
    if rec.comment.is_some() && c.last_comment.as_deref() != rec.comment.as_deref() {
        parts.push("comment changed".into());
    }
    if parts.is_empty() {
        format!("{ip_str} (forced)")
    } else {
        parts.join(", ")
    }
}

fn fmt_opt_u32(v: Option<u32>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "<unset>".into())
}

fn fmt_opt_bool(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "true",
        Some(false) => "false",
        None => "<unset>",
    }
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
    force: bool,
) -> Result<(String, UpsertAction), String> {
    // A cached ID is only a snapshot. Re-discover before every write, including
    // a retry after a lost response. A pinned ID is verified by the client.
    let existing = cf.find_record(zone_id, rec).map_err(|e| e.to_string())?;
    let ip_str = ip.to_string();
    let (written, action) = if let Some(existing) = existing {
        if !force && remote_matches(&existing, &ip_str, rec) {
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
            debounce_ms: 2000,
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
            exclude_temporary: true,
            prefer_eui64: false,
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
        let (curl_path, log_path) = write_mock_curl(
            &dir,
            r#"
method=""
data=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift 2 ;;
    --data-raw) data="$2"; shift 2 ;;
    *) shift ;;
  esac
done
cat >/dev/null
printf '%s %s\n' "$method" "$data" >> "$LOG"
if [ "$method" = "PATCH" ]; then
  printf '{"success":true,"result":{"id":"rec1","name":"dev.example.com","type":"AAAA",%s}\n200' "${data#\{}"
else
  printf '{"success":true,"result":[{"id":"rec1","name":"dev.example.com","type":"AAAA","content":"2001:db8::43","ttl":120,"proxied":false,"comment":"old"}]}\n200'
fi
"#,
        );
        let cf = mock_client(&curl_path);

        // 1. Old-format cache (missing last_ttl/last_proxied) triggers update and backfills cache.
        let mut state: State = serde_json::from_str(
            r#"{"zone_id":"zone123","records":{"AAAA:dev.example.com":{"record_id":"rec1","last_ip":"2001:db8::42","updated_at_unix":1}}}"#,
        )
        .unwrap();
        let rec = sample_rec(120, false, None);
        let cfg = sample_cfg(rec.clone(), &curl_path);
        let dry = sync_with_addrs(
            &cfg,
            &addrs,
            &mut state,
            &state_path,
            None,
            true,
            &mut Pending::new(),
        );
        assert_eq!(dry.updated, 1);
        assert!(!log_path.exists());

        let rep = sync_with_addrs(
            &cfg,
            &addrs,
            &mut state,
            &state_path,
            Some(&cf),
            false,
            &mut Pending::new(),
        );
        assert_eq!(rep.updated, 1);
        assert_eq!(rep.failed, 0);
        let logged = fs::read_to_string(&log_path).unwrap();
        assert!(logged.starts_with("GET "));
        assert!(logged.contains("PATCH "));
        assert!(
            !logged.contains("\"comment\""),
            "omitted comment must not overwrite remote"
        );

        // 2. Exact cache match skips curl completely.
        fs::remove_file(&log_path).unwrap();
        let rep = sync_with_addrs(
            &cfg,
            &addrs,
            &mut state,
            &state_path,
            Some(&cf),
            false,
            &mut Pending::new(),
        );
        assert_eq!(rep.unchanged, 1);
        assert!(!log_path.exists());

        // 3. TTL-only change triggers dry-run & PATCH.
        let cfg_ttl = sample_cfg(sample_rec(600, false, None), &curl_path);
        assert_eq!(
            sync_with_addrs(
                &cfg_ttl,
                &addrs,
                &mut state,
                &state_path,
                None,
                true,
                &mut Pending::new()
            )
            .updated,
            1
        );
        assert_eq!(
            sync_with_addrs(
                &cfg_ttl,
                &addrs,
                &mut state,
                &state_path,
                Some(&cf),
                false,
                &mut Pending::new()
            )
            .updated,
            1
        );
        assert!(fs::read_to_string(&log_path)
            .unwrap()
            .contains("\"ttl\":600"));

        // 4. Proxied-only change triggers PATCH; Cloudflare normalizes proxied TTL to 1 (Auto).
        fs::remove_file(&log_path).unwrap();
        let cfg_proxied = sample_cfg(sample_rec(600, true, None), &curl_path);
        assert_eq!(
            sync_with_addrs(
                &cfg_proxied,
                &addrs,
                &mut state,
                &state_path,
                Some(&cf),
                false,
                &mut Pending::new()
            )
            .updated,
            1
        );
        let proxied_log = fs::read_to_string(&log_path).unwrap();
        assert!(proxied_log.contains("\"proxied\":true"));
        assert!(proxied_log.contains("\"ttl\":1"));
        let proxied_remote = CfDnsRecord {
            name: "dev.example.com".into(),
            record_type: RecordType::Aaaa,
            id: "rec1".into(),
            content: ip.into(),
            ttl: 1,
            proxied: true,
            comment: Some("old".into()),
        };
        assert!(remote_matches(&proxied_remote, ip, &cfg_proxied.records[0]));
        assert!(state
            .records
            .get("AAAA:dev.example.com")
            .unwrap()
            .matches_record(ip, &cfg_proxied.records[0]));

        // 5. Comment-only change triggers PATCH.
        fs::remove_file(&log_path).unwrap();
        let cfg_comment = sample_cfg(sample_rec(600, true, Some("office")), &curl_path);
        assert_eq!(
            sync_with_addrs(
                &cfg_comment,
                &addrs,
                &mut state,
                &state_path,
                Some(&cf),
                false,
                &mut Pending::new()
            )
            .updated,
            1
        );
        assert!(fs::read_to_string(&log_path)
            .unwrap()
            .contains("\"comment\":\"office\""));

        // 6. Discovery path with matching IP/ttl/proxied but different explicit comment still PATCHes.
        fs::remove_file(&log_path).unwrap();
        let mut empty_state = State::default();
        let cfg_discover = sample_cfg(sample_rec(120, false, Some("new")), &curl_path);
        assert_eq!(
            sync_with_addrs(
                &cfg_discover,
                &addrs,
                &mut empty_state,
                &state_path,
                Some(&cf),
                false,
                &mut Pending::new()
            )
            .updated,
            1
        );
        let discover_log = fs::read_to_string(&log_path).unwrap();
        assert!(discover_log.contains("GET "));
        assert!(discover_log.contains("PATCH "));
        assert!(discover_log.contains("\"comment\":\"new\""));

        let _ = fs::remove_dir_all(&dir);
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
printf '{"success":false,"errors":[{"code":9999,"message":"boom"}]}\n500'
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
        let rep = sync_with_addrs(
            &cfg,
            &addrs,
            &mut state,
            &state_path,
            Some(&cf),
            false,
            &mut Pending::new(),
        );
        assert_eq!(rep.failed, 1);
        assert_eq!(rep.updated, 0);
        let cached = state.records.get("AAAA:dev.example.com").unwrap();
        assert_eq!(cached.last_ttl, Some(120));
        assert_eq!(cached.last_proxied, Some(false));
        assert_eq!(cached.last_comment, None);
        assert!(!state_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_distinguishes_local_cache_and_remote_states_without_writing() {
        let dir = temp_dir("status-modes");
        let state_path = dir.join("state.json");
        let cfg_path = dir.join("config.json");
        let addrs = sample_addr("2001:db8::42");
        let (curl_path, log_path) = write_mock_curl(
            &dir,
            r#"
method=""
url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift 2 ;;
    *) url="$1"; shift ;;
  esac
done
cat >/dev/null
printf '%s %s\n' "$method" "$url" >> "$LOG"
case "$url" in
  *synced.example.com*)
    printf '{"success":true,"result":[{"id":"r1","name":"synced.example.com","type":"AAAA","content":"2001:db8::42","ttl":120,"proxied":false,"comment":"ok"}]}\n200' ;;
  *drift.example.com*)
    printf '{"success":true,"result":[{"id":"r2","name":"drift.example.com","type":"AAAA","content":"2001:db8::99","ttl":120,"proxied":false}]}\n200' ;;
  *missing.example.com*)
    printf '{"success":true,"result":[]}\n200' ;;
  *)
    printf '{"success":false,"errors":[{"code":1000,"message":"denied"}]}\n403' ;;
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
        let state = State {
            zone_name: Some("example.com".into()),
            zone_id: Some("zone123".into()),
            records,
        };

        // Local-only status marks cache match as unverified and never invokes curl.
        let cfg_local = sample_cfg(sample_rec(120, false, None), &curl_path);
        let mut out = String::new();
        let errs = format_status(
            &cfg_local,
            &cfg_path,
            &state_path,
            &state,
            &addrs,
            None,
            &mut out,
        );
        assert_eq!(errs.errors, 0);
        assert!(out.contains("LOCAL MATCH; UNVERIFIED"));
        assert!(!out.contains("[IN SYNC]"));
        assert!(!log_path.exists());

        // Local-only status flags config change when IP matches cache.
        let cfg_changed = sample_cfg(sample_rec(600, false, None), &curl_path);
        out.clear();
        format_status(
            &cfg_changed,
            &cfg_path,
            &state_path,
            &state,
            &addrs,
            None,
            &mut out,
        );
        assert!(out.contains("[CONFIG CHANGED]"));
        assert!(!log_path.exists());

        // Remote read-only check distinguishes synced, drift, missing, and error without writes.
        let cfg_remote = Config {
            records: vec![
                RecordConfig {
                    name: "synced.example.com".into(),
                    ..sample_rec(120, false, Some("ok"))
                },
                RecordConfig {
                    name: "drift.example.com".into(),
                    ..sample_rec(120, false, None)
                },
                RecordConfig {
                    name: "missing.example.com".into(),
                    ..sample_rec(120, false, None)
                },
                RecordConfig {
                    name: "err.example.com".into(),
                    ..sample_rec(120, false, None)
                },
            ],
            ..sample_cfg(sample_rec(120, false, None), &curl_path)
        };
        out.clear();
        let errs = format_status(
            &cfg_remote,
            &cfg_path,
            &state_path,
            &state,
            &addrs,
            Some(&cf),
            &mut out,
        );
        assert_eq!(errs.errors, 1);
        assert_eq!(errs.mismatches, 2);
        assert!(out.contains("[REMOTE SYNCED]"));
        assert!(out.contains("[REMOTE DRIFT]"));
        assert!(out.contains("[REMOTE MISSING]"));
        assert!(out.contains("[REMOTE ERROR]"));
        assert!(!state_path.exists());
        let log_body = fs::read_to_string(&log_path).unwrap();
        assert!(log_body.contains("GET "));
        assert!(!log_body.contains("PATCH"));
        assert!(!log_body.contains("POST"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ownership_conflicts_do_not_write_even_when_forced() {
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
            let err = upsert_record(&cf, "zone", &rec, "2001:db8::42".parse().unwrap(), true)
                .unwrap_err();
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
    fn forced_retries_preserve_only_failed_records() {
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
printf '{"success":true,"result":{"id":"%s","type":"AAAA","name":"%s.example.com","content":"2001:db8::42","ttl":120,"proxied":false}}\n200' "$id" "$id"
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
            sync_with_addrs(&cfg, &addrs, &mut state, &path, Some(&cf), false, pending)
        };
        let mut pending = Pending::new();
        assert_eq!(run(&mut pending).unchanged, 2);
        force_records(&cfg, &mut pending);
        assert_eq!(run(&mut pending).failed, 1);
        assert_eq!(
            pending,
            Pending::from([(cfg.records[1].state_key(), Refresh::Force)])
        );
        fs::remove_file(&calls).unwrap();
        assert_eq!(run(&mut pending).updated, 1);
        assert!(pending.is_empty());
        let log = fs::read_to_string(calls).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.lines().all(|l| l.contains("/dns_records/bad")));
        assert!(!log.contains("\"name\""));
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
            sync_with_addrs(
                &cfg,
                &sample_addr(ip),
                &mut state,
                &path,
                Some(&cf),
                false,
                &mut pending,
            )
        };
        assert_eq!(run("2001:db8::a").unchanged, 1);
        assert_eq!(run("2001:db8::b").failed, 1);
        assert_eq!(run("2001:db8::a").updated, 1);
        assert_eq!(run("2001:db8::a").unchanged, 1);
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
        let mut pending = Pending::from([(cfg.records[1].state_key(), Refresh::Verify)]);
        let report = sync_with_addrs(
            &cfg,
            &sample_addr("2001:db8::42"),
            &mut state,
            &dir.join("state.json"),
            Some(&cf),
            false,
            &mut pending,
        );
        assert_eq!(report.failed, 0);
        assert_eq!(state.zone_id.as_deref(), Some("new"));
        assert_eq!(state.records.len(), 2);
        assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 3);
        fs::remove_dir_all(dir).unwrap();
    }
}
