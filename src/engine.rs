use crate::cloudflare::{CfDnsRecord, CloudflareClient};
use crate::config::{Config, RecordConfig, RecordState, State};
use crate::ip::{select_address, InterfaceAddr};
use crate::platform::{list_addresses, start_watcher, WatchEvent};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RETRY_BACKOFF_SECS: [u64; 5] = [5, 15, 45, 120, 300];
const MAX_DEBOUNCE_CAP_MS: u64 = 10_000;

static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();

pub fn init_log_file(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create log dir {}: {e}", parent.display()))?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("failed to open log file {}: {e}", path.display()))?;
    let _ = LOG_FILE.set(Mutex::new(file));
    Ok(())
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub updated: usize,
    pub unchanged: usize,
    pub skipped_no_ip: usize,
    pub failed: usize,
}

pub fn run_sync(
    cfg: &Config,
    config_path: &Path,
    dry_run: bool,
    force: bool,
) -> Result<SyncReport, String> {
    let state_path = cfg.resolve_state_path(config_path);
    let mut state = State::load(&state_path);
    let client = if dry_run {
        None
    } else {
        let token = cfg.resolve_api_token(config_path)?;
        Some(CloudflareClient::new(
            token,
            cfg.curl_bin().to_string(),
            cfg.curl_extra_args.clone(),
        ))
    };

    let report = sync_once(
        cfg,
        &mut state,
        &state_path,
        client.as_ref(),
        dry_run,
        force,
    );
    Ok(report)
}

pub fn run_watch(cfg: &Config, config_path: &Path) -> Result<(), String> {
    let token = cfg.resolve_api_token(config_path)?;
    let state_path = cfg.resolve_state_path(config_path);
    let mut state = State::load(&state_path);
    let client = CloudflareClient::new(
        token,
        cfg.curl_bin().to_string(),
        cfg.curl_extra_args.clone(),
    );

    let (tx, rx) = mpsc::channel::<WatchEvent>();
    let _guard = start_watcher(tx)?;

    log(&format!(
        "watching {} record(s) via OS kernel events (zero polling, debounce={}ms)",
        cfg.records.len(),
        cfg.debounce_ms
    ));

    // Initial sync on startup (verify/reconcile once; never polls once settled).
    let mut retry_idx: usize = 0;
    let initial = sync_once(cfg, &mut state, &state_path, Some(&client), false, false);
    let mut next_retry: Option<Instant> = if initial.failed > 0 {
        let wait = RETRY_BACKOFF_SECS[0];
        retry_idx = 1;
        log(&format!(
            "initial sync had {} failure(s); retrying in {wait}s",
            initial.failed
        ));
        Some(Instant::now() + Duration::from_secs(wait))
    } else {
        None
    };

    let debounce = Duration::from_millis(cfg.debounce_ms);
    let max_cap = Duration::from_millis(MAX_DEBOUNCE_CAP_MS.max(cfg.debounce_ms));

    loop {
        let (event, from_retry_timer) = match next_retry {
            None => match rx.recv() {
                Ok(ev) => (ev, false),
                Err(_) => return Err("OS network watcher stopped unexpectedly".into()),
            },
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    (WatchEvent::NetworkChanged, true)
                } else {
                    match rx.recv_timeout(deadline - now) {
                        Ok(ev) => (ev, false),
                        Err(RecvTimeoutError::Timeout) => (WatchEvent::NetworkChanged, true),
                        Err(RecvTimeoutError::Disconnected) => {
                            return Err("OS network watcher stopped unexpectedly".into());
                        }
                    }
                }
            }
        };

        if event == WatchEvent::Shutdown {
            log("received shutdown signal; exiting cleanly");
            break;
        }

        // Any fresh OS event or manual SIGHUP starts a clean retry budget.
        if !from_retry_timer {
            retry_idx = 0;
        }

        let mut force = event == WatchEvent::ForceRefresh;

        // Debounce rapid bursts of kernel address/link events (e.g., SLAAC + DAD).
        if !force && !from_retry_timer && debounce > Duration::ZERO {
            let started = Instant::now();
            loop {
                let elapsed = started.elapsed();
                if elapsed >= max_cap {
                    break;
                }
                let remaining = debounce.min(max_cap - elapsed);
                match rx.recv_timeout(remaining) {
                    Ok(WatchEvent::Shutdown) => {
                        log("received shutdown signal during debounce; exiting cleanly");
                        return Ok(());
                    }
                    Ok(WatchEvent::ForceRefresh) => {
                        force = true;
                        break;
                    }
                    Ok(WatchEvent::NetworkChanged) => {
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err("OS network watcher stopped unexpectedly".into());
                    }
                }
            }
        }

        let report = sync_once(cfg, &mut state, &state_path, Some(&client), false, force);
        if report.failed > 0 {
            if retry_idx < RETRY_BACKOFF_SECS.len() {
                let wait = RETRY_BACKOFF_SECS[retry_idx];
                retry_idx += 1;
                next_retry = Some(Instant::now() + Duration::from_secs(wait));
                log(&format!(
                    "sync had {} failure(s); retry {}/{} in {wait}s",
                    report.failed,
                    retry_idx,
                    RETRY_BACKOFF_SECS.len()
                ));
            } else {
                next_retry = None;
                log("max transient retries reached; waiting for next OS network event");
            }
        } else {
            retry_idx = 0;
            next_retry = None;
        }
    }

    Ok(())
}

pub fn run_status(cfg: &Config, config_path: &Path, remote: bool) -> Result<(), String> {
    let state_path = cfg.resolve_state_path(config_path);
    let state = State::load(&state_path);
    let addrs = list_addresses()?;
    let client = if remote {
        let token = cfg.resolve_api_token(config_path)?;
        Some(CloudflareClient::new(
            token,
            cfg.curl_bin().to_string(),
            cfg.curl_extra_args.clone(),
        ))
    } else {
        None
    };

    let mut out = String::new();
    let errors = format_status(
        cfg,
        config_path,
        &state_path,
        &state,
        &addrs,
        client.as_ref(),
        &mut out,
    );
    print!("{out}");
    if errors > 0 {
        return Err(format!("{errors} record(s) failed remote verification"));
    }
    Ok(())
}

fn format_status(
    cfg: &Config,
    config_path: &Path,
    state_path: &Path,
    state: &State,
    addrs: &[InterfaceAddr],
    remote_client: Option<&CloudflareClient>,
    out: &mut String,
) -> usize {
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

    let cached_zone_id = cfg
        .zone_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            state
                .zone_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        });

    let mut remote_zone_id: Option<Result<String, String>> = None;
    if let Some(cf) = remote_client {
        let resolved = resolve_zone_id_readonly(cfg, state, cf);
        if let Ok(ref zid) = resolved {
            let _ = writeln!(out, "ZoneID: {zid}");
        }
        remote_zone_id = Some(resolved);
    } else if let Some(ref zid) = cached_zone_id {
        let _ = writeln!(out, "ZoneID: {zid}");
    }
    let _ = writeln!(out);

    let mut errors = 0usize;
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
                    errors += 1;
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
            match cf.find_record(zid, rec.record_type, &rec.name) {
                Ok(Some(existing)) => {
                    let status = match current {
                        None => "NO ELIGIBLE IP",
                        Some(ip) if remote_matches(&existing, &ip.to_string(), rec) => {
                            "REMOTE SYNCED"
                        }
                        Some(_) => "REMOTE DRIFT",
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
                    errors += 1;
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

    errors
}

fn sync_once(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    client: Option<&CloudflareClient>,
    dry_run: bool,
    force: bool,
) -> SyncReport {
    let addrs = match list_addresses() {
        Ok(a) => a,
        Err(e) => {
            log(&format!("ERROR reading local interfaces: {e}"));
            return SyncReport {
                failed: cfg.records.len(),
                ..SyncReport::default()
            };
        }
    };

    sync_with_addrs(cfg, &addrs, state, state_path, client, dry_run, force)
}

fn sync_with_addrs(
    cfg: &Config,
    addrs: &[InterfaceAddr],
    state: &mut State,
    state_path: &Path,
    client: Option<&CloudflareClient>,
    dry_run: bool,
    force: bool,
) -> SyncReport {
    let mut report = SyncReport::default();
    let mut state_dirty = false;

    for rec in &cfg.records {
        let Some(ip) = select_address(addrs, rec) else {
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

        if !force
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

        let cf = client.expect("client required when not dry_run");
        let zone_id = match ensure_zone_id(cfg, state, cf) {
            Ok((zid, changed)) => {
                if changed {
                    state_dirty = true;
                }
                zid
            }
            Err(e) => {
                log(&format!("ERROR resolving zone_id for {}: {e}", rec.name));
                report.failed += 1;
                continue;
            }
        };

        match upsert_record(cf, &zone_id, rec, ip, cached.as_ref(), force) {
            Ok((record_id, action)) => {
                let now = unix_now();
                state.records.insert(
                    key,
                    RecordState {
                        record_id,
                        last_ip: ip_str.clone(),
                        last_ttl: Some(rec.effective_ttl()),
                        last_proxied: Some(rec.proxied),
                        last_comment: rec.comment.clone(),
                        updated_at_unix: now,
                    },
                );
                state_dirty = true;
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

    if state_dirty && !dry_run {
        if let Err(e) = state.save(state_path) {
            log(&format!("WARN failed to persist state file: {e}"));
        }
    }

    report
}

fn describe_change(cached: Option<&RecordState>, ip_str: &str, rec: &RecordConfig) -> String {
    let Some(c) = cached else {
        return format!("<none> -> {ip_str}");
    };
    let mut parts = Vec::new();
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
    existing.content == ip_str
        && existing.ttl == rec.effective_ttl()
        && existing.proxied == rec.proxied
        && (rec.comment.is_none() || existing.comment.as_deref() == rec.comment.as_deref())
}

fn resolve_zone_id_readonly(
    cfg: &Config,
    state: &State,
    cf: &CloudflareClient,
) -> Result<String, String> {
    if let Some(ref zid) = cfg.zone_id {
        if !zid.trim().is_empty() {
            return Ok(zid.trim().to_string());
        }
    }
    let zone = cfg
        .zone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing `zone` and `zone_id`".to_string())?;
    if let (Some(ref cached_zone), Some(ref zid)) = (&state.zone_name, &state.zone_id) {
        if !zid.trim().is_empty() && cached_zone.eq_ignore_ascii_case(zone) {
            return Ok(zid.trim().to_string());
        }
    }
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

fn ensure_zone_id(
    cfg: &Config,
    state: &mut State,
    cf: &CloudflareClient,
) -> Result<(String, bool), String> {
    if let Some(ref zid) = cfg.zone_id {
        if !zid.trim().is_empty() {
            return Ok((zid.trim().to_string(), false));
        }
    }
    let zone = cfg
        .zone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing `zone` and `zone_id`".to_string())?;
    if let (Some(ref cached_zone), Some(ref zid)) = (&state.zone_name, &state.zone_id) {
        if !zid.trim().is_empty() && cached_zone.eq_ignore_ascii_case(zone) {
            return Ok((zid.trim().to_string(), false));
        }
    }
    let zid = cf.resolve_zone_id(zone).map_err(|e| e.to_string())?;
    state.zone_name = Some(zone.to_ascii_lowercase());
    state.zone_id = Some(zid.clone());
    Ok((zid, true))
}

fn upsert_record(
    cf: &CloudflareClient,
    zone_id: &str,
    rec: &RecordConfig,
    ip: std::net::IpAddr,
    cached: Option<&RecordState>,
    force: bool,
) -> Result<(String, UpsertAction), String> {
    // Fast path: cached record_id exists -> single PATCH call.
    if let Some(c) = cached {
        if !c.record_id.is_empty() {
            match cf.patch_record(zone_id, &c.record_id, rec, ip) {
                Ok(updated) => return Ok((updated.id, UpsertAction::Updated)),
                Err(e) if e.status == 404 => {
                    log(&format!(
                        "cached record_id {} for {} no longer exists on Cloudflare; re-discovering",
                        c.record_id, rec.name
                    ));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    // Discovery path: look up existing record or create it.
    if let Some(existing) = cf
        .find_record(zone_id, rec.record_type, &rec.name)
        .map_err(|e| e.to_string())?
    {
        if !force && remote_matches(&existing, &ip.to_string(), rec) {
            return Ok((existing.id, UpsertAction::UnchangedRemote));
        }
        let updated = cf
            .patch_record(zone_id, &existing.id, rec, ip)
            .map_err(|e| e.to_string())?;
        return Ok((updated.id, UpsertAction::Updated));
    }

    let created = cf
        .create_record(zone_id, rec, ip)
        .map_err(|e| e.to_string())?;
    Ok((created.id, UpsertAction::Created))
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
    if let Some(lock) = LOG_FILE.get() {
        if let Ok(mut f) = lock.lock() {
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
  printf '{"success":true,"result":{"id":"rec1","content":"2001:db8::42","ttl":600,"proxied":true}}\n200'
else
  printf '{"success":true,"result":[{"id":"rec1","content":"2001:db8::42","ttl":120,"proxied":false,"comment":"old"}]}\n200'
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
        let dry = sync_with_addrs(&cfg, &addrs, &mut state, &state_path, None, true, false);
        assert_eq!(dry.updated, 1);
        assert!(!log_path.exists());

        let rep = sync_with_addrs(
            &cfg,
            &addrs,
            &mut state,
            &state_path,
            Some(&cf),
            false,
            false,
        );
        assert_eq!(rep.updated, 1);
        assert_eq!(rep.failed, 0);
        let logged = fs::read_to_string(&log_path).unwrap();
        assert!(logged.starts_with("PATCH "));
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
            false,
        );
        assert_eq!(rep.unchanged, 1);
        assert!(!log_path.exists());

        // 3. TTL-only change triggers dry-run & PATCH.
        let cfg_ttl = sample_cfg(sample_rec(600, false, None), &curl_path);
        assert_eq!(
            sync_with_addrs(&cfg_ttl, &addrs, &mut state, &state_path, None, true, false).updated,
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
                false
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
                false
            )
            .updated,
            1
        );
        let proxied_log = fs::read_to_string(&log_path).unwrap();
        assert!(proxied_log.contains("\"proxied\":true"));
        assert!(proxied_log.contains("\"ttl\":1"));
        let proxied_remote = CfDnsRecord {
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
                false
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
                false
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
            false,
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
    printf '{"success":true,"result":[{"id":"r1","content":"2001:db8::42","ttl":120,"proxied":false,"comment":"ok"}]}\n200' ;;
  *drift.example.com*)
    printf '{"success":true,"result":[{"id":"r2","content":"2001:db8::99","ttl":120,"proxied":false}]}\n200' ;;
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
        assert_eq!(errs, 0);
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
        assert_eq!(errs, 1);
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
}
