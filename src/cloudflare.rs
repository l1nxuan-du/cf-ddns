use crate::config::{RecordConfig, RecordType};
use serde::Deserialize;
use serde_json::json;
use std::io::Write;
use std::net::IpAddr;
use std::process::{Command, Stdio};

const CF_API_BASE: &str = "https://api.cloudflare.com/client/v4";

#[derive(Clone)]
pub struct CloudflareClient {
    api_token: String,
    curl_bin: String,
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
    #[serde(default)]
    errors: Vec<CfApiError>,
}

#[derive(Debug, Deserialize)]
struct CfApiError {
    code: Option<i64>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfZone {
    id: String,
    #[allow(dead_code)]
    name: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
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
    pub fn new(api_token: String, curl_bin: String, extra_args: Vec<String>) -> Self {
        Self {
            api_token,
            curl_bin,
            extra_args,
        }
    }

    pub fn resolve_zone_id(&self, zone_name: &str) -> Result<String, ApiError> {
        let url = format!("{CF_API_BASE}/zones?name={}", url_encode(zone_name));
        let env: CfEnvelope<Vec<CfZone>> = self.request("GET", &url, None)?;
        let zones = env.result.unwrap_or_default();
        zones
            .into_iter()
            .next()
            .map(|z| z.id)
            .ok_or_else(|| ApiError {
                status: 404,
                message: format!("zone `{zone_name}` not found or token lacks Zone:Read"),
            })
    }

    pub fn find_record(
        &self,
        zone_id: &str,
        record_type: RecordType,
        name: &str,
    ) -> Result<Option<CfDnsRecord>, ApiError> {
        let url = format!(
            "{CF_API_BASE}/zones/{}/dns_records?type={}&name={}",
            url_encode(zone_id),
            record_type.as_str(),
            url_encode(name)
        );
        let env: CfEnvelope<Vec<CfDnsRecord>> = self.request("GET", &url, None)?;
        Ok(env.result.unwrap_or_default().into_iter().next())
    }

    pub fn create_record(
        &self,
        zone_id: &str,
        rec: &RecordConfig,
        ip: IpAddr,
    ) -> Result<CfDnsRecord, ApiError> {
        let url = format!("{CF_API_BASE}/zones/{}/dns_records", url_encode(zone_id));
        let body = build_record_payload(rec, ip);
        let env: CfEnvelope<CfDnsRecord> = self.request("POST", &url, Some(&body))?;
        env.result.ok_or_else(|| ApiError {
            status: 500,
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
        let body = build_record_payload(rec, ip);
        let env: CfEnvelope<CfDnsRecord> = self.request("PATCH", &url, Some(&body))?;
        env.result.ok_or_else(|| ApiError {
            status: 500,
            message: "Cloudflare patch_record returned empty result".into(),
        })
    }

    fn request<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        url: &str,
        body: Option<&str>,
    ) -> Result<CfEnvelope<T>, ApiError> {
        let mut cmd = Command::new(&self.curl_bin);
        cmd.arg("-sS")
            .arg("--connect-timeout")
            .arg("10")
            .arg("--max-time")
            .arg("20")
            .arg("-X")
            .arg(method)
            .arg("-H")
            .arg("Content-Type: application/json")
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
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| ApiError {
            status: 0,
            message: format!("failed to spawn `{}`: {e}", self.curl_bin),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let cfg_line = format!("header = \"Authorization: Bearer {}\"\n", self.api_token);
            let _ = stdin.write_all(cfg_line.as_bytes());
        }

        let output = child.wait_with_output().map_err(|e| ApiError {
            status: 0,
            message: format!("failed waiting for curl: {e}"),
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(ApiError {
                status: 0,
                message: if stderr.is_empty() {
                    format!("curl exited with status {}", output.status)
                } else {
                    format!("curl failed: {stderr}")
                },
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (json_body, status_str) = match stdout.rsplit_once('\n') {
            Some((b, s)) => (b.trim(), s.trim()),
            None => ("", stdout.trim()),
        };
        let status: u16 = status_str.parse().unwrap_or(0);

        let parsed: CfEnvelope<T> = serde_json::from_str(json_body).map_err(|e| ApiError {
            status,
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
                message: detail,
            });
        }

        Ok(parsed)
    }
}

fn build_record_payload(rec: &RecordConfig, ip: IpAddr) -> String {
    let mut obj = json!({
        "type": rec.record_type.as_str(),
        "name": rec.name,
        "content": ip.to_string(),
        "ttl": rec.effective_ttl(),
        "proxied": rec.proxied,
    });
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
    fn encodes_query_and_path_values() {
        assert_eq!(url_encode("dev.example.com"), "dev.example.com");
        assert_eq!(url_encode("a b/c?x#y{z}"), "a%20b%2Fc%3Fx%23y%7Bz%7D");
    }
}
