use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RecordType {
    #[default]
    #[serde(rename = "AAAA")]
    Aaaa,
    #[serde(rename = "A")]
    A,
}

impl RecordType {
    pub fn as_str(self) -> &'static str {
        match self {
            RecordType::Aaaa => "AAAA",
            RecordType::A => "A",
        }
    }
}

fn default_debounce_ms() -> u64 {
    2000
}

fn default_ttl() -> u32 {
    120
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RecordConfig {
    pub name: String,
    #[serde(default)]
    pub record_id: Option<String>,
    #[serde(rename = "type", default)]
    pub record_type: RecordType,
    pub interface: String,
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    #[serde(default)]
    pub proxied: bool,
    #[serde(default = "default_true")]
    pub exclude_temporary: bool,
    #[serde(default)]
    pub prefer_eui64: bool,
    #[serde(default)]
    pub comment: Option<String>,
}

impl RecordConfig {
    pub fn state_key(&self) -> String {
        format!(
            "{}:{}",
            self.record_type.as_str(),
            self.name.trim_end_matches('.').to_ascii_lowercase()
        )
    }

    pub fn matches(
        &self,
        ip: &str,
        content: &str,
        ttl: Option<u32>,
        proxied: Option<bool>,
        comment: Option<&str>,
    ) -> bool {
        (ip == content
            || ip
                .parse::<std::net::IpAddr>()
                .is_ok_and(|addr| Ok(addr) == content.parse()))
            && ttl == Some(self.effective_ttl())
            && proxied == Some(self.proxied)
            && (self.comment.is_none() || self.comment.as_deref() == comment)
    }

    /// Cloudflare forces TTL to 1 (Auto) for proxied records.
    pub fn effective_ttl(&self) -> u32 {
        if self.proxied {
            1
        } else {
            self.ttl
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub zone: Option<String>,
    #[serde(default)]
    pub zone_id: Option<String>,
    #[serde(default)]
    pub api_token: Option<String>,
    #[serde(default)]
    pub api_token_file: Option<String>,
    #[serde(default)]
    pub state_file: Option<String>,
    #[serde(default)]
    pub log_file: Option<String>,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default)]
    pub curl_path: Option<String>,
    #[serde(default)]
    pub curl_extra_args: Vec<String>,
    pub records: Vec<RecordConfig>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        let cfg: Config = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        let has_zone = self
            .zone
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_zone && self.zone_id().is_none() {
            return Err("config must specify either `zone` or `zone_id`".into());
        }
        if self.records.is_empty() {
            return Err("config `records` must contain at least one entry".into());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut seen = std::collections::BTreeSet::new();
        for rec in &self.records {
            if rec.name.trim_end_matches('.').is_empty()
                || rec.name.chars().any(char::is_whitespace)
                || rec.name.ends_with("..")
            {
                return Err("invalid record `name`".into());
            }
            if rec.interface.trim().is_empty() {
                return Err(format!("record `{}` must specify `interface`", rec.name));
            }
            if let Some(id) = &rec.record_id {
                if id.is_empty()
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    || !ids.insert(id)
                {
                    return Err(format!("invalid or duplicate record_id for {}", rec.name));
                }
            }
            let key = rec.state_key();
            if !seen.insert(key.clone()) {
                return Err(format!("duplicate record entry `{key}` in config"));
            }
        }
        Ok(())
    }

    pub fn zone_id(&self) -> Option<&str> {
        self.zone_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn validate_paths(&self, config: &Path, log: Option<&Path>) -> Result<(), String> {
        let state = self.resolve_state_path(config);
        let mut paths = vec![
            ("config", config.to_owned()),
            ("state_file", state.clone()),
            ("state lock", lock_path(&state)),
        ];
        if let Some(token) = self
            .api_token_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            paths.push(("api_token_file", resolve_path(token, config)));
        }
        if let Some(log) = log {
            paths.push(("log_file", log.to_owned()));
        }
        let mut seen = Vec::new();
        for (label, path) in paths {
            let canonical = normalized_path(&path)
                .map_err(|e| format!("cannot resolve {label} {}: {e}", path.display()))?;
            let id = file_id(&path)
                .map_err(|e| format!("cannot inspect {label} {}: {e}", path.display()))?;
            for (other, previous, prev_id) in &seen {
                if canonical == *previous || (id.is_some() && id == *prev_id) {
                    return Err(format!(
                        "path conflict between {label} and {other}: {}",
                        path.display()
                    ));
                }
            }
            seen.push((label, canonical, id));
        }
        Ok(())
    }

    pub fn resolve_api_token(&self, config_path: &Path) -> Result<String, String> {
        let raw = if let Ok(v) = std::env::var("CF_DDNS_API_TOKEN") {
            v
        } else if let Some(inline) = self
            .api_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            inline.to_string()
        } else if let Some(f) = self
            .api_token_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let path = resolve_path(f, config_path);
            fs::read_to_string(&path)
                .map_err(|e| format!("failed to read api_token_file {}: {e}", path.display()))?
        } else {
            String::new()
        };

        let token = raw.trim().to_string();
        if token.is_empty() {
            return Err(
                "Cloudflare API token is empty (set `api_token` in config.json, `api_token_file`, or CF_DDNS_API_TOKEN)"
                    .into(),
            );
        }
        if token
            .bytes()
            .any(|b| !(0x21..=0x7e).contains(&b) || b == b'"' || b == b'\\')
        {
            return Err(
                "Cloudflare API token contains illegal control/whitespace/quote characters".into(),
            );
        }
        Ok(token)
    }

    pub fn resolve_state_path(&self, config_path: &Path) -> PathBuf {
        if let Some(ref s) = self.state_file {
            if !s.trim().is_empty() {
                return resolve_path(s.trim(), config_path);
            }
        }
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("state.json")
    }

    pub fn resolve_log_path(&self, config_path: &Path) -> Option<PathBuf> {
        self.log_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| resolve_path(s, config_path))
    }

    pub fn curl_bin(&self) -> &str {
        if let Some(ref p) = self.curl_path {
            if !p.trim().is_empty() {
                return p.trim();
            }
        }
        if cfg!(windows) {
            "curl.exe"
        } else {
            "curl"
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecordState {
    pub record_id: String,
    #[serde(default)]
    pub pinned: bool,
    pub last_ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ttl: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_proxied: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_comment: Option<String>,
    pub updated_at_unix: u64,
}

impl RecordState {
    /// Returns true only when the cached record ID, IP, and configured record attributes match.
    /// Old cache entries missing `last_ttl` or `last_proxied` return false so they reconcile once.
    /// When `rec.comment` is omitted (`None`), remote comments are preserved and not compared.
    pub fn matches_record(&self, ip_str: &str, rec: &RecordConfig) -> bool {
        !self.record_id.is_empty()
            && self.pinned == rec.record_id.is_some()
            && rec
                .record_id
                .as_ref()
                .is_none_or(|id| id == &self.record_id)
            && rec.matches(
                ip_str,
                &self.last_ip,
                self.last_ttl,
                self.last_proxied,
                self.last_comment.as_deref(),
            )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub zone_name: Option<String>,
    #[serde(default)]
    pub zone_id: Option<String>,
    #[serde(default)]
    pub records: BTreeMap<String, RecordState>,
}

impl State {
    pub fn load(path: &Path, cfg: &Config) -> Result<Self, String> {
        let mut state: Self = match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map_err(|e| format!("invalid state {}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(format!("cannot read state {}: {e}", path.display())),
        };
        let name = cfg
            .zone
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let same_zone = match cfg.zone_id() {
            Some(id) => state.zone_id.as_deref() == Some(id),
            None => {
                state.zone_name == name && state.zone_id.as_deref().is_some_and(|id| !id.is_empty())
            }
        };
        if !same_zone {
            state.records.clear();
            state.zone_id = cfg.zone_id().map(String::from);
        }
        // Only a lookup by name establishes the name -> ID mapping.
        state.zone_name = if cfg.zone_id().is_some() { None } else { name };
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create state dir {}: {e}", parent.display()))?;
            }
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize state: {e}"))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = path.with_added_extension(format!("{}.{stamp}.tmp", std::process::id()));
        write_private_file(&tmp, format!("{body}\n").as_bytes())
            .map_err(|e| format!("failed to write temp state {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!(
                "failed to replace state {} -> {}: {e}",
                tmp.display(),
                path.display()
            )
        })?;
        Ok(())
    }
}

fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    let result = file.write_all(content).and_then(|_| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

pub fn lock_path(state: &Path) -> PathBuf {
    state.with_added_extension("lock")
}

// Resolve existing symlinks even when the final file or directory is new.
fn normalized_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut result = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        if part == std::path::Component::ParentDir {
            result.pop();
            continue;
        }
        result.push(part);
        if matches!(part, std::path::Component::Prefix(_)) {
            continue;
        }
        match result.canonicalize() {
            Ok(full) => result = full,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && result.symlink_metadata().is_err() => {}
            Err(e) => return Err(e),
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    result.as_mut_os_string().make_ascii_lowercase();
    Ok(result)
}

fn file_id(path: &Path) -> std::io::Result<Option<(u64, u64)>> {
    let meta = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err(std::io::Error::other("expected a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some((meta.dev(), meta.ino())))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let _ = meta;
        let file = fs::File::open(path)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Some((
            info.dwVolumeSerialNumber as u64,
            (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64,
        )))
    }
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    } else if input == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    PathBuf::from(input)
}

fn resolve_path(input: &str, config_path: &Path) -> PathBuf {
    let expanded = expand_tilde(input);
    if expanded.is_absolute() {
        expanded
    } else {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(expanded)
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub fn default_config_path() -> PathBuf {
    if cfg!(windows) {
        if let Some(base) = std::env::var_os("APPDATA").or_else(|| std::env::var_os("ProgramData"))
        {
            return PathBuf::from(base).join("cf-ddns").join("config.json");
        }
    }
    if let Some(home) = home_dir() {
        return home.join(".config").join("cf-ddns").join("config.json");
    }
    PathBuf::from("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cfg() -> Config {
        Config {
            zone: Some("example.com".into()),
            zone_id: None,
            api_token: Some("valid-token-123".into()),
            api_token_file: None,
            state_file: None,
            log_file: None,
            debounce_ms: 2000,
            curl_path: None,
            curl_extra_args: vec![],
            records: vec![RecordConfig {
                name: "dev.example.com".into(),
                record_id: None,
                record_type: RecordType::Aaaa,
                interface: "en0".into(),
                ttl: 120,
                proxied: false,
                exclude_temporary: true,
                prefer_eui64: false,
                comment: None,
            }],
        }
    }

    #[test]
    fn validates_zone_and_duplicate_records() {
        assert!(sample_cfg().validate().is_ok());

        let mut no_zone = sample_cfg();
        no_zone.zone = None;
        assert!(no_zone.validate().is_err());

        let mut dup = sample_cfg();
        let mut second = dup.records[0].clone();
        second.name = "DEV.EXAMPLE.COM".into();
        dup.records.push(second);
        assert!(dup.validate().is_err());
    }

    #[test]
    fn rejects_control_chars_in_token() {
        let mut cfg = sample_cfg();
        cfg.api_token = Some("bad\"token".into());
        assert!(cfg
            .resolve_api_token(Path::new("/tmp/config.json"))
            .is_err());

        cfg.api_token = Some("bad\0token".into());
        assert!(cfg
            .resolve_api_token(Path::new("/tmp/config.json"))
            .is_err());

        cfg.api_token = Some("bad token".into());
        assert!(cfg
            .resolve_api_token(Path::new("/tmp/config.json"))
            .is_err());
    }

    #[test]
    fn state_save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cf-ddns-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let mut s = State {
            zone_name: Some("example.com".into()),
            zone_id: Some("zone123".into()),
            records: BTreeMap::new(),
        };
        s.records.insert(
            "AAAA:dev.example.com".into(),
            RecordState {
                record_id: "rec456".into(),
                pinned: false,
                last_ip: "2001:db8::1".into(),
                last_ttl: Some(120),
                last_proxied: Some(false),
                last_comment: Some("home".into()),
                updated_at_unix: 1_700_000_000,
            },
        );
        s.save(&path).unwrap();
        let loaded = State::load(&path, &sample_cfg()).unwrap();
        assert_eq!(loaded.zone_id.as_deref(), Some("zone123"));
        let rec = loaded.records.get("AAAA:dev.example.com").unwrap();
        assert_eq!(rec.last_ip, "2001:db8::1");
        assert_eq!(rec.last_ttl, Some(120));
        assert_eq!(rec.last_proxied, Some(false));
        assert_eq!(rec.last_comment.as_deref(), Some("home"));
        let mut changed = sample_cfg();
        changed.zone_id = Some("other-zone".into());
        let reset = State::load(&path, &changed).unwrap();
        assert!(reset.records.is_empty());
        assert_eq!(reset.zone_id.as_deref(), Some("other-zone"));
        changed.zone_id = None;
        changed.zone = Some("other.example.com".into());
        let reset = State::load(&path, &changed).unwrap();
        assert!(reset.records.is_empty() && reset.zone_id.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_aliased_inputs_and_outputs_before_opening() {
        let dir = std::env::temp_dir().join(format!("cf-ddns-paths-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        fs::write(&config, "untouched").unwrap();
        let mut cfg = sample_cfg();
        cfg.validate_paths(&config, None).unwrap();
        cfg.state_file = Some("./config.json".into());
        assert!(cfg.validate_paths(&config, None).is_err());
        cfg.state_file = None;
        cfg.api_token_file = Some("secrets/token".into());
        assert!(cfg
            .validate_paths(&config, Some(&dir.join("secrets/token")))
            .is_err());
        assert!(cfg
            .validate_paths(&config, Some(&dir.join("state.json.lock")))
            .is_err());
        let alias = dir.join("alias");
        fs::hard_link(&config, &alias).unwrap();
        assert!(cfg.validate_paths(&config, Some(&alias)).is_err());
        #[cfg(unix)]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&config, &link).unwrap();
            assert!(cfg.validate_paths(&config, Some(&link)).is_err());
        }
        assert_eq!(fs::read_to_string(config).unwrap(), "untouched");
        fs::remove_dir_all(dir).unwrap();
    }
}
