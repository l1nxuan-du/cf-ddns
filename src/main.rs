mod cloudflare;
mod config;
mod engine;
mod ip;
mod platform;

use config::{default_config_path, expand_tilde};
use ip::{is_global_unicast_v4, is_global_unicast_v6};
use platform::list_addresses;
use std::env;
use std::net::IpAddr;
use std::process::ExitCode;

fn print_usage() {
    eprintln!(
        "cf-ddns {} - Event-driven, zero-polling Cloudflare DDNS

USAGE:
  cf-ddns watch [-c|--config <path>] [--log-file <path>]
  cf-ddns interfaces

  watch       Check Cloudflare on startup and update DNS as addresses change
  interfaces  List local addresses and interface names

OPTIONS:
  -c, --config <path>   Path to JSON config (default: {})
  --log-file <path>     Append logs to file instead of stderr
  -h, --help            Show this help message",
        env!("CARGO_PKG_VERSION"),
        default_config_path().display()
    );
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let watch = match args.next().as_deref() {
        None | Some("-h" | "--help" | "help") => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Some("watch") => true,
        Some("interfaces") => false,
        Some(other) => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            return ExitCode::from(2);
        }
    };
    let mut config = None;
    let mut log_file = None;
    while let Some(arg) = args.next() {
        let option = match arg.as_str() {
            "-c" | "--config" if watch => &mut config,
            "--log-file" if watch => &mut log_file,
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument `{other}`");
                print_usage();
                return ExitCode::from(2);
            }
        };
        let Some(path) = args.next() else {
            eprintln!("error: {arg} requires a path");
            return ExitCode::from(2);
        };
        *option = Some(expand_tilde(&path));
    }

    let result = if watch {
        engine::run_watch(
            &config.unwrap_or_else(default_config_path),
            log_file.as_deref(),
        )
    } else {
        run_interfaces()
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
