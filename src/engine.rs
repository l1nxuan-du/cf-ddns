use crate::cloudflare::CloudflareClient;
use crate::config::{Config, RecordConfig, RecordState, State};
use crate::ip::select_address;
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

pub fn run_status(cfg: &Config, config_path: &Path) -> Result<(), String> {
    let state_path = cfg.resolve_state_path(config_path);
    let state = State::load(&state_path);
    let addrs = list_addresses()?;

    println!("Config: {}", config_path.display());
    println!("State:  {}", state_path.display());
    if let Some(ref zid) = cfg
        .zone_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or(state.zone_id.clone())
    {
        println!("ZoneID: {zid}");
    }
    println!();

    for rec in &cfg.records {
        let key = rec.state_key();
        let current = select_address(&addrs, rec);
        let cached = state.records.get(&key);
        let current_str = current
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "<none>".into());
        let cached_str = cached
            .map(|s| s.last_ip.as_str())
            .unwrap_or("<never synced>");
        let status = match (current, cached) {
            (Some(ip), Some(c)) if c.last_ip == ip.to_string() => "IN SYNC",
            (Some(_), _) => "PENDING UPDATE",
            (None, _) => "NO ELIGIBLE IP",
        };
        println!(
            "{:<28} {:<4} iface={:<10} current={:<40} synced={:<40} [{}]",
            rec.name,
            rec.record_type.as_str(),
            rec.interface,
            current_str,
            cached_str,
            status
        );
    }

    Ok(())
}

fn sync_once(
    cfg: &Config,
    state: &mut State,
    state_path: &Path,
    client: Option<&CloudflareClient>,
    dry_run: bool,
    force: bool,
) -> SyncReport {
    let mut report = SyncReport::default();

    let addrs = match list_addresses() {
        Ok(a) => a,
        Err(e) => {
            log(&format!("ERROR reading local interfaces: {e}"));
            report.failed = cfg.records.len();
            return report;
        }
    };

    let mut state_dirty = false;

    for rec in &cfg.records {
        let Some(ip) = select_address(&addrs, rec) else {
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

        if !force {
            if let Some(ref c) = cached {
                if !c.record_id.is_empty() && c.last_ip == ip_str {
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
            }
        }

        if dry_run {
            let prev = cached
                .as_ref()
                .map(|c| c.last_ip.as_str())
                .unwrap_or("<none>");
            log(&format!(
                "DRY-RUN {} ({}) on {}: {} -> {}",
                rec.name,
                rec.record_type.as_str(),
                rec.interface,
                prev,
                ip_str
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
        if !force
            && existing.content == ip.to_string()
            && existing.ttl == rec.ttl
            && existing.proxied == rec.proxied
        {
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
