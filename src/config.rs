use serde::{de::IgnoredAny, Deserialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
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

fn default_ttl() -> u32 {
    120
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(default)]
    pub comment: Option<String>,
    // Accept only the documented legacy fields, in their original locations.
    #[serde(default)]
    pub exclude_temporary: IgnoredAny,
    #[serde(default)]
    pub prefer_eui64: IgnoredAny,
}

impl RecordConfig {
    pub fn state_key(&self) -> String {
        format!(
            "{}:{}",
            self.record_type.as_str(),
            self.name.trim_end_matches('.').to_ascii_lowercase()
        )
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
#[serde(deny_unknown_fields)]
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
    pub state_file: IgnoredAny,
    #[serde(default)]
    pub debounce_ms: IgnoredAny,
    #[serde(default)]
    pub log_file: Option<String>,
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
        let mut cfg: Config = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
        cfg.validate()?;
        // Compare effective settings on reload, including Cloudflare's Auto TTL.
        cfg.zone_id = cfg.zone_id().map(str::to_owned);
        cfg.zone = if cfg.zone_id.is_some() {
            None
        } else {
            cfg.zone
                .map(|z| z.trim().trim_end_matches('.').to_ascii_lowercase())
        };
        for rec in &mut cfg.records {
            rec.name = rec.name.trim_end_matches('.').to_ascii_lowercase();
            rec.ttl = rec.effective_ttl();
            #[cfg(windows)]
            rec.interface.make_ascii_lowercase();
        }
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        let has_zone = self
            .zone
            .as_deref()
            .map(|s| !s.trim().trim_end_matches('.').is_empty())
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

    pub fn validate_paths(&self, config: &Path, log: Option<&Path>) -> Result<PathBuf, String> {
        // Resolve symlinks before adding the suffix so aliases share one lock.
        let lock = lock_path(config)?;
        let mut paths = vec![("config", config.to_owned()), ("watch lock", lock.clone())];
        let executable = self.curl_bin(config);
        if has_directory(&executable) {
            paths.push(("curl_path", executable));
        }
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
        Ok(lock)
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

    pub fn resolve_log_path(&self, config_path: &Path) -> Option<PathBuf> {
        self.log_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| resolve_path(s, config_path))
    }

    pub fn curl_bin(&self, config: &Path) -> PathBuf {
        match self
            .curl_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) if has_directory(Path::new(s)) => resolve_path(s, config),
            Some(s) => PathBuf::from(s),
            None if cfg!(windows) => "curl.exe".into(),
            None => "curl".into(),
        }
    }
}

fn has_directory(path: &Path) -> bool {
    path.parent().is_some_and(|p| !p.as_os_str().is_empty())
}

pub fn lock_path(config: &Path) -> Result<PathBuf, String> {
    config
        .canonicalize()
        .map(|real| real.with_added_extension("lock"))
        .map_err(|e| format!("cannot resolve config {}: {e}", config.display()))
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
            state_file: IgnoredAny,
            debounce_ms: IgnoredAny,
            log_file: None,
            curl_path: None,
            curl_extra_args: vec![],
            records: vec![RecordConfig {
                name: "dev.example.com".into(),
                record_id: None,
                record_type: RecordType::Aaaa,
                interface: "en0".into(),
                ttl: 120,
                proxied: false,
                comment: None,
                exclude_temporary: IgnoredAny,
                prefer_eui64: IgnoredAny,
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
    fn rejects_typos_and_wrong_levels_but_accepts_legacy_options() {
        let mut raw = serde_json::json!({
            "zone":"example.com","debounce_ms":300,"state_file":"old.json",
            "records":[{"name":"dev.example.com","interface":"en0",
                "exclude_temporary":false,"prefer_eui64":true}]
        });
        let cfg = serde_json::from_value::<Config>(raw.clone()).unwrap();
        assert!(!cfg.records[0].proxied);
        for key in ["proxeyd", "recordid", "state_file", "debounce_ms"] {
            raw["records"][0][key] = true.into();
            let err = serde_json::from_value::<Config>(raw.clone()).unwrap_err();
            assert!(err.to_string().contains(key));
            raw["records"][0].as_object_mut().unwrap().remove(key);
        }
        raw["proxied"] = true.into();
        assert!(serde_json::from_value::<Config>(raw).is_err());
    }

    #[test]
    fn rejects_aliased_inputs_and_outputs_before_opening() {
        let dir = std::env::temp_dir().join(format!("cf-ddns-paths-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        fs::write(&config, "untouched").unwrap();
        let mut cfg = sample_cfg();
        cfg.validate_paths(&config, None).unwrap();
        cfg.api_token_file = Some("./config.json".into());
        assert!(cfg.validate_paths(&config, None).is_err());
        cfg.api_token_file = Some("secrets/token".into());
        assert!(cfg
            .validate_paths(&config, Some(&dir.join("secrets/token")))
            .is_err());
        assert!(cfg
            .validate_paths(&config, Some(&dir.join("config.json.lock")))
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
