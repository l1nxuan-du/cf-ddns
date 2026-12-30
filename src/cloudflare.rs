use crate::config::{RecordConfig, RecordType};
use serde::Deserialize;
use serde_json::json;
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const CF_API_BASE: &str = "https://api.cloudflare.com/client/v4";

#[derive(Clone)]
pub struct CloudflareClient {
    api_token: String,
    curl_bin: PathBuf,
    extra_args: Vec<String>,
}

impl std::fmt::Debug for CloudflareClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudflareClient")
            .field("api_token", &"<redacted>")
            .field("curl_bin", &self.curl_bin)
            .field("extra_args", &self.extra_args)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CfDnsRecord {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub record_type: RecordType,
    pub content: String,
    pub ttl: u32,
    pub proxied: bool,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfEnvelope<T> {
    success: bool,
    result: Option<T>,
    result_info: Option<PageInfo>,
    #[serde(default)]
    errors: Vec<CfApiError>,
}

#[derive(Debug, Deserialize)]
struct PageInfo {
    total_count: Option<usize>,
    total_pages: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct CfApiError {
    code: Option<i64>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfZone {
    id: String,
    name: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub retry_after: Option<u32>,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status > 0 {
            write!(f, "HTTP {}: {}", self.status, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl CloudflareClient {
    pub fn new(api_token: String, curl_bin: PathBuf, extra_args: Vec<String>) -> Self {
        Self {
            api_token,
            curl_bin,
            extra_args,
        }
    }

    pub fn resolve_zone_id(&self, zone_name: &str) -> Result<String, ApiError> {
        let url = format!("{CF_API_BASE}/zones?name={}", url_encode(zone_name));
        let env: CfEnvelope<Vec<CfZone>> = self.request("GET", &url, None)?;
        let zones = unique_results(env, "zone")?;
        match zones.into_iter().next() {
            Some(z) if z.name.eq_ignore_ascii_case(zone_name) && !z.id.is_empty() => Ok(z.id),
            Some(_) => Err(invalid("unexpected zone in response")),
            None => Err(invalid(&format!(
                "zone `{zone_name}` not found or token lacks Zone:Read"
            ))),
        }
    }

    pub fn find_record(
        &self,
        zone_id: &str,
        rec: &RecordConfig,
    ) -> Result<Option<CfDnsRecord>, ApiError> {
        let base = format!("{CF_API_BASE}/zones/{}/dns_records", url_encode(zone_id));
        let found = if let Some(id) = &rec.record_id {
            let url = format!("{base}/{}", url_encode(id));
            let env: CfEnvelope<CfDnsRecord> = self.request("GET", &url, None)?;
            Some(env.result.ok_or_else(|| invalid("missing pinned record"))?)
        } else {
            let url = format!(
                "{base}?type={}&name={}",
                rec.record_type.as_str(),
                url_encode(rec.name.trim_end_matches('.'))
            );
            let env: CfEnvelope<Vec<CfDnsRecord>> = self.request("GET", &url, None)?;
            unique_results(env, "DNS record (specify record_id)")?
                .into_iter()
                .next()
        };
        if let Some(record) = &found {
            record.verify_identity(rec, rec.record_id.as_deref())?;
        }
        Ok(found)
    }

    pub fn create_record(
        &self,
        zone_id: &str,
        rec: &RecordConfig,
        ip: IpAddr,
    ) -> Result<CfDnsRecord, ApiError> {
        let url = format!("{CF_API_BASE}/zones/{}/dns_records", url_encode(zone_id));
        let body = build_record_payload(rec, ip, true);
        let env: CfEnvelope<CfDnsRecord> = self.request("POST", &url, Some(&body))?;
        env.result.ok_or_else(|| ApiError {
            status: 500,
            retry_after: None,
            message: "Cloudflare create_record returned empty result".into(),
        })
    }

    pub fn patch_record(
        &self,
        zone_id: &str,
        record_id: &str,
        rec: &RecordConfig,
        ip: IpAddr,
    ) -> Result<CfDnsRecord, ApiError> {
        let url = format!(
            "{CF_API_BASE}/zones/{}/dns_records/{}",
            url_encode(zone_id),
            url_encode(record_id)
        );
        let body = build_record_payload(rec, ip, false);
        let env: CfEnvelope<CfDnsRecord> = self.request("PATCH", &url, Some(&body))?;
        env.result.ok_or_else(|| ApiError {
            status: 500,
            retry_after: None,
            message: "Cloudflare patch_record returned empty result".into(),
        })
    }

    fn request<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        url: &str,
        body: Option<&str>,
    ) -> Result<CfEnvelope<T>, ApiError> {
        self.request_inner(method, url, body).map_err(|mut err| {
            err.message = err.message.replace(&self.api_token, "<redacted>");
            err
        })
    }

    fn request_inner<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        url: &str,
        body: Option<&str>,
    ) -> Result<CfEnvelope<T>, ApiError> {
        let mut cmd = Command::new(&self.curl_bin);
        // Must be the first argument. Explicit -K alone still loads ~/.curlrc.
        cmd.arg("-q").env_remove("CF_DDNS_API_TOKEN");
        cmd.arg("-sS")
            .arg("--connect-timeout")
            .arg("10")
            .arg("--max-time")
            .arg("20")
            .arg("-X")
            .arg(method)
            .arg("-H")
            .arg("Content-Type: application/json")
            .arg("--dump-header")
            .arg("-")
            .arg("-w")
            .arg("\n%{http_code}")
            .arg("-K")
            .arg("-");

        for arg in &self.extra_args {
            cmd.arg(arg);
        }

        if let Some(payload) = body {
            cmd.arg("--data-raw").arg(payload);
        }
        cmd.arg(url);

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| ApiError {
            status: 0,
            retry_after: None,
            message: format!("failed to spawn `{}`: {e}", self.curl_bin.display()),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let cfg_line = format!("header = \"Authorization: Bearer {}\"\n", self.api_token);
            let _ = stdin.write_all(cfg_line.as_bytes());
        }

        let output = child.wait_with_output().map_err(|e| ApiError {
            status: 0,
            retry_after: None,
            message: format!("failed waiting for curl: {e}"),
        })?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (raw, status_str) = stdout.rsplit_once('\n').unwrap_or(("", &stdout));
        let status = status_str.trim().parse().unwrap_or(0);
        let (json_body, retry_after) = split_headers(raw);
        if !output.status.success() {
            // Verbose/trace output can include credentials (even split over lines).
            return Err(ApiError {
                status,
                retry_after,
                message: format!("curl failed with {}", output.status),
            });
        }

        let parsed: CfEnvelope<T> = serde_json::from_str(json_body).map_err(|e| ApiError {
            status,
            retry_after,
            message: format!("invalid Cloudflare JSON response ({e})"),
        })?;

        if !(200..300).contains(&status) || !parsed.success {
            let detail = if parsed.errors.is_empty() {
                "Cloudflare API reported failure".to_string()
            } else {
                parsed
                    .errors
                    .iter()
                    .map(|e| {
                        format!(
                            "[{}] {}",
                            e.code.unwrap_or(-1),
                            e.message.as_deref().unwrap_or("unknown error")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            return Err(ApiError {
                status,
                retry_after,
                message: detail,
            });
        }

        Ok(parsed)
    }
}

// curl may emit CONNECT and 1xx headers first. Only the final response's
// Retry-After applies. Cloudflare reports the delay in seconds.
fn split_headers(mut raw: &str) -> (&str, Option<u32>) {
    let mut delay = None;
    while raw.starts_with("HTTP/") {
        let Some((headers, body)) = raw
            .split_once("\r\n\r\n")
            .or_else(|| raw.split_once("\n\n"))
        else {
            break;
        };
        delay = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("retry-after") {
                value.trim().parse().ok()
            } else {
                None
            }
        });
        raw = body;
    }
    (raw.trim(), delay)
}

fn invalid(message: &str) -> ApiError {
    ApiError {
        status: 0,
        retry_after: None,
        message: message.into(),
    }
}

fn unique_results<T>(env: CfEnvelope<Vec<T>>, kind: &str) -> Result<Vec<T>, ApiError> {
    let rows = env.result.ok_or_else(|| invalid("missing list result"))?;
    if rows.len() > 1
        || env.result_info.is_some_and(|p| {
            p.total_count.is_some_and(|n| n != rows.len()) || p.total_pages.is_some_and(|n| n > 1)
        })
    {
        return Err(invalid(&format!("ambiguous or incomplete {kind} lookup")));
    }
    Ok(rows)
}

impl CfDnsRecord {
    pub fn verify_identity(&self, rec: &RecordConfig, id: Option<&str>) -> Result<(), ApiError> {
        if self.id.is_empty()
            || id.is_some_and(|id| self.id != id)
            || !self
                .name
                .trim_end_matches('.')
                .eq_ignore_ascii_case(rec.name.trim_end_matches('.'))
            || self.record_type != rec.record_type
        {
            return Err(invalid("remote DNS record identity mismatch"));
        }
        Ok(())
    }
}

fn build_record_payload(rec: &RecordConfig, ip: IpAddr, create: bool) -> String {
    let mut obj = json!({
        "content": ip.to_string(),
        "ttl": rec.effective_ttl(),
        "proxied": rec.proxied,
    });
    if create {
        obj["type"] = json!(rec.record_type.as_str());
        obj["name"] = json!(rec.name.trim_end_matches('.'));
    }
    if let Some(ref c) = rec.comment {
        obj["comment"] = json!(c);
    }
    obj.to_string()
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_retry_after_only_from_the_last_response() {
        let proxy = "HTTP/1.1 200 Connection established\r\nRetry-After: 5\r\n\r\n";
        assert_eq!(
            split_headers(&format!("{proxy}HTTP/2 429\r\nretry-after: 60\r\n\r\n{{}}")),
            ("{}", Some(60))
        );
        assert_eq!(
            split_headers(&format!("{proxy}HTTP/2 200\r\n\r\n{{}}")),
            ("{}", None)
        );
        assert_eq!(
            split_headers("HTTP/1.1 429\nRetry-After: invalid\n\nerror"),
            ("error", None)
        );
    }

    #[test]
    fn encodes_query_and_path_values() {
        assert_eq!(url_encode("dev.example.com"), "dev.example.com");
        assert_eq!(url_encode("a b/c?x#y{z}"), "a%20b%2Fc%3Fx%23y%7Bz%7D");
    }
}
