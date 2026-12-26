mod cloudflare;
mod config;
mod engine;
mod ip;
mod platform;

use config::{default_config_path, expand_tilde, Config};
use ip::{is_global_unicast_v4, is_global_unicast_v6};
use platform::list_addresses;
use std::env;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;

fn print_usage() {
    eprintln!(
        "cf-ddns {} - Event-driven, zero-polling Cloudflare DDNS

USAGE:
  cf-ddns watch  [-c|--config <path>] [--log-file <path>]
  cf-ddns sync   [-c|--config <path>] [--dry-run] [--force]
  cf-ddns status [-c|--config <path>] [--remote [--check]]
  cf-ddns interfaces

OPTIONS:
  -c, --config <path>   Path to JSON config (default: {})
  --log-file <path>     Append logs to file instead of stderr (for watch)
  --dry-run             Detect IPs and print planned updates without calling Cloudflare
  --force               Force update even if IP and config match local state cache
  --remote              Read-only verify current DNS records on Cloudflare (for status)
  --check               With status --remote, exit 3 for drift, missing records or no eligible IP
  -h, --help            Show this help message",
        env!("CARGO_PKG_VERSION"),
        default_config_path().display()
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let cmd = args[0].as_str();
    let mut config_path: Option<PathBuf> = None;
    let mut log_file: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut force = false;
    let mut remote = false;
    let mut check = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "--config" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --config requires a path");
                    return ExitCode::from(2);
                }
                config_path = Some(expand_tilde(&args[i]));
            }
            "--log-file" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --log-file requires a path");
                    return ExitCode::from(2);
                }
                log_file = Some(expand_tilde(&args[i]));
            }
            "--dry-run" => dry_run = true,
            "--force" => force = true,
            "--remote" => remote = true,
            "--check" => check = true,
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument `{other}`");
                print_usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    if cmd != "sync" && (dry_run || force) {
        eprintln!("error: --dry-run and --force are only supported by `sync`");
        return ExitCode::from(2);
    }
    if cmd != "status" && remote {
        eprintln!("error: --remote is only supported by `status`");
        return ExitCode::from(2);
    }
    if cmd != "watch" && log_file.is_some() {
        eprintln!("error: --log-file is only supported by `watch`");
        return ExitCode::from(2);
    }
    if check && !remote {
        eprintln!("error: --check requires status --remote");
        return ExitCode::from(2);
    }

    if cmd == "interfaces" {
        return match run_interfaces() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let cfg_path = config_path.unwrap_or_else(default_config_path);
    let cfg = match Config::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            engine::log_error(&e);
            return ExitCode::FAILURE;
        }
    };

    if cmd != "watch" {
        let configured_log = cfg.resolve_log_path(&cfg_path);
        if let Err(e) = cfg.validate_paths(&cfg_path, configured_log.as_deref()) {
            engine::log_error(&e);
            return ExitCode::FAILURE;
        }
    }

    let result = match cmd {
        "watch" => engine::run_watch(cfg, &cfg_path, log_file.as_deref()),
        "sync" => engine::run_sync(&cfg, &cfg_path, dry_run, force).and_then(|r| {
            if r.failed > 0 {
                Err(format!("{} record(s) failed to sync", r.failed))
            } else {
                Ok(())
            }
        }),
        "status" => match engine::run_status(&cfg, &cfg_path, remote) {
            Ok(false) if check => return ExitCode::from(3),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        },
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            engine::log_error(&e);
            ExitCode::FAILURE
        }
    }
}

fn run_interfaces() -> Result<(), String> {
    let mut addrs = list_addresses()?;
    addrs.sort_by(|a, b| a.interface.cmp(&b.interface).then(a.ip.cmp(&b.ip)));
    println!(
        "{:<16} {:<6} {:<40} {:<8} FLAGS",
        "INTERFACE", "TYPE", "ADDRESS", "GLOBAL"
    );
    for a in addrs {
        let (kind, global) = match a.ip {
            IpAddr::V6(v6) => ("AAAA", is_global_unicast_v6(v6)),
            IpAddr::V4(v4) => ("A", is_global_unicast_v4(v4)),
        };
        println!(
            "{:<16} {:<6} {:<40} {:<8} {}",
            a.interface,
            kind,
            a.ip,
            if global { "yes" } else { "no" },
            a.flags_summary()
        );
    }
    Ok(())
}
