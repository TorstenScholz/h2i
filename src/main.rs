//! h2i – Homematic to InfluxDB
//!
//! Reads the state list of a Homematic CCU via the XML-API add-on and writes
//! the values of the configured devices into InfluxDB (1.x, 2.x or 3.x).

mod ccu;
mod config;
mod influx;
mod rpc;
mod setup;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use crate::config::Config;

/// Install locations, relative to the install root (`--root`, default `/`).
pub const BIN_PATH: &str = "usr/local/bin/h2i";
pub const CONFIG_PATH: &str = "etc/h2i/h2i.toml";
pub const CRON_PATH: &str = "etc/cron.d/h2i";

#[derive(Parser)]
#[command(
    name = "h2i",
    version,
    about = "Homematic to InfluxDB – pulls values from a Homematic CCU via the XML-API and writes them into InfluxDB.",
    arg_required_else_help = true
)]
struct Cli {
    /// Config file [default: /etc/h2i/h2i.toml]
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// CCU address (host name, IP or URL of statelist.cgi), overrides the config
    #[arg(long, global = true, value_name = "ADDRESS")]
    ccu: Option<String>,

    /// Don't check the installation and never offer the setup
    #[arg(long, global = true)]
    no_setup: bool,

    /// Install root (for tests and packaging)
    #[arg(long, global = true, hide = true, default_value = "/")]
    root: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pull values of the enabled devices and write them to InfluxDB
    #[command(short_flag = 'p', long_flag = "pull")]
    Pull {
        /// Print the line protocol instead of writing it
        #[arg(short = 'n', long, visible_alias = "debug")]
        dry_run: bool,
        /// Print a summary
        #[arg(short, long)]
        verbose: bool,
    },
    /// List all devices available on the CCU
    #[command(short_flag = 'g', long_flag = "get-devices")]
    GetDevices {
        /// Also show all datapoints of every device
        #[arg(short, long)]
        all: bool,
    },
    /// Install binary, config and cron entry
    #[command(long_flag = "setup")]
    Setup,
    /// Print version
    Version,
}

/// Only `pull` checks the installation and offers the setup.
fn offers_setup(command: &Command) -> bool {
    matches!(command, Command::Pull { .. })
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if !cli.no_setup && offers_setup(&cli.command) && setup::interactive() {
        let status = setup::Status::check(&cli.root);
        if !status.complete() {
            status.print();
            if setup::confirm("Run setup now?") {
                return report(setup::run(&cli.root, cli.ccu.as_deref()));
            }
            println!();
        }
    }

    report(match &cli.command {
        Command::Pull { dry_run, verbose } => pull(&cli, *dry_run, *verbose),
        Command::GetDevices { all } => get_devices(&cli, *all),
        Command::Setup => setup::run(&cli.root, cli.ccu.as_deref()),
        Command::Version => {
            println!("h2i {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    })
}

fn report(result: Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("h2i: error: {}", sanitize(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

/// Replaces control characters (including ANSI escape sequences) with `?`,
/// so that data from the CCU or InfluxDB cannot manipulate terminal or log.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Joins a path below the install root.
pub fn rooted(root: &Path, rel: &str) -> PathBuf {
    root.join(rel)
}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config
        .clone()
        .unwrap_or_else(|| rooted(&cli.root, CONFIG_PATH))
}

fn load_config(path: &Path) -> Result<Config> {
    let cfg = Config::load(path)?;
    if let Some(warning) = config::permission_warning(path, &cfg) {
        eprintln!("h2i: warning: {warning}");
    }
    Ok(cfg)
}

fn pull(cli: &Cli, dry_run: bool, verbose: bool) -> Result<()> {
    let start = Instant::now();
    let path = config_path(cli);
    if !path.exists() {
        bail!("no config at {} – run \"h2i setup\" first", path.display());
    }
    let cfg = load_config(&path)?;
    if cfg.devices.enabled.is_empty() {
        bail!(
            "no devices enabled – uncomment them under [devices] in {}",
            path.display()
        );
    }

    let url = cli
        .ccu
        .as_deref()
        .map(ccu::normalize_url)
        .unwrap_or_else(|| cfg.ccu.url.clone());
    let devices = ccu::fetch(&url, cfg.ccu.timeout)?;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system time is before 1970")?
        .as_secs();

    let mut lines = Vec::new();
    let mut values = 0;
    for name in &cfg.devices.enabled {
        let Some(device) = devices.iter().find(|d| &d.name == name) else {
            eprintln!(
                "h2i: warning: device \"{}\" not found on the CCU",
                sanitize(name)
            );
            continue;
        };
        let fields = influx::fields(device, &cfg.datapoints);
        if fields.is_empty() {
            eprintln!(
                "h2i: warning: device \"{}\" has no datapoints listed in [datapoints]",
                sanitize(name)
            );
            continue;
        }
        values += fields.len();
        lines.push(influx::line(&cfg, device, &fields, timestamp));
    }
    if lines.is_empty() {
        bail!("no values found – nothing written");
    }
    let device_count = lines.len();

    // The duty cycle is optional: a failing interface only causes a warning.
    let mut interfaces = 0;
    if cfg.ccu.duty_cycle {
        for &port in &cfg.ccu.rpc_ports {
            match rpc::fetch(&url, port, cfg.ccu.timeout) {
                Ok(list) => {
                    for i in &list {
                        if let Some(l) = influx::interface_line(&cfg, i, timestamp) {
                            lines.push(l);
                            interfaces += 1;
                        }
                    }
                }
                Err(e) => eprintln!(
                    "h2i: warning: duty cycle of {} not read: {}",
                    rpc::interface_name(port),
                    sanitize(&format!("{e:#}"))
                ),
            }
        }
    }

    let body = lines.join("\n");
    if dry_run {
        println!("{body}");
    } else {
        influx::write(&cfg.influxdb, &body)?;
    }
    if verbose || dry_run {
        let interfaces = if cfg.ccu.duty_cycle {
            format!(", {interfaces} interfaces")
        } else {
            String::new()
        };
        eprintln!(
            "h2i: {} devices, {} values{}, {} ms{}",
            device_count,
            values,
            interfaces,
            start.elapsed().as_millis(),
            if dry_run {
                " (dry run, nothing written)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

fn get_devices(cli: &Cli, all: bool) -> Result<()> {
    let path = config_path(cli);
    let cfg = if path.exists() {
        Some(load_config(&path)?)
    } else {
        None
    };
    let url = match (&cli.ccu, &cfg) {
        (Some(ccu), _) => ccu::normalize_url(ccu),
        (None, Some(cfg)) => cfg.ccu.url.clone(),
        (None, None) => bail!(
            "no config at {} – give the CCU with --ccu <ADDRESS>",
            path.display()
        ),
    };
    let timeout = cfg
        .as_ref()
        .map_or(config::DEFAULT_TIMEOUT, |c| c.ccu.timeout);
    let datapoints = cfg
        .as_ref()
        .map_or_else(config::default_datapoints, |c| c.datapoints.clone());

    let mut devices = ccu::fetch(&url, timeout)?;
    devices.sort_by_key(|a| a.name.to_lowercase());

    let name_w = devices
        .iter()
        .map(|d| d.name.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let serial_w = devices
        .iter()
        .map(|d| d.serial.chars().count())
        .max()
        .unwrap_or(6)
        .max(6);

    print!(
        "{:<7} {:<name_w$} {:<serial_w$} ",
        "ISE_ID", "NAME", "SERIAL"
    );
    if cfg.is_some() {
        print!("ENABLED ");
    }
    println!("VALUES");

    for d in &devices {
        let values = influx::fields(d, &datapoints)
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        print!(
            "{:<7} {:<name_w$} {:<serial_w$} ",
            sanitize(&d.ise_id),
            sanitize(&d.name),
            sanitize(&d.serial)
        );
        if let Some(cfg) = &cfg {
            let on = cfg.devices.enabled.iter().any(|n| n == &d.name);
            print!("{:<7} ", if on { "yes" } else { "-" });
        }
        println!("{}", sanitize(&values));
        if all {
            for dp in &d.datapoints {
                println!("{:>9} {} = {}", "", sanitize(&dp.kind), sanitize(&dp.value));
            }
        }
    }
    eprintln!("{} devices on {}", devices.len(), ccu::redact_url(&url));

    // Duty cycle of the radio interfaces; without a config the default ports.
    let (enabled, ports) = match &cfg {
        Some(c) => (c.ccu.duty_cycle, c.ccu.rpc_ports.clone()),
        None => (true, config::DEFAULT_RPC_PORTS.to_vec()),
    };
    if enabled {
        println!();
        println!(
            "{:<13} {:<26} {:<10} {:<10} DUTY_CYCLE",
            "INTERFACE", "ADDRESS", "TYPE", "CONNECTED"
        );
        for port in ports {
            match rpc::fetch(&url, port, timeout) {
                Ok(list) => {
                    for i in list {
                        println!(
                            "{:<13} {:<26} {:<10} {:<10} {}",
                            sanitize(&i.interface),
                            sanitize(&i.address),
                            sanitize(&i.kind),
                            i.connected.map_or("-", |c| if c { "yes" } else { "no" }),
                            i.duty_cycle.map_or("-".to_string(), |d| format!("{d} %"))
                        );
                    }
                }
                Err(e) => eprintln!(
                    "h2i: warning: duty cycle of {} not read: {}",
                    rpc::interface_name(port),
                    sanitize(&format!("{e:#}"))
                ),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pull_offers_setup() {
        assert!(offers_setup(&Command::Pull {
            dry_run: false,
            verbose: false
        }));
        assert!(!offers_setup(&Command::GetDevices { all: false }));
        assert!(!offers_setup(&Command::Setup));
        assert!(!offers_setup(&Command::Version));
    }

    #[test]
    fn get_devices_flag_parses_without_setup_check() {
        let cli = Cli::try_parse_from(["h2i", "--get-devices", "--ccu", "x"]).unwrap();
        assert!(matches!(cli.command, Command::GetDevices { all: false }));
        assert!(!offers_setup(&cli.command));
    }

    #[test]
    fn sanitizes_control_characters() {
        assert_eq!(sanitize("a\x1b[31mb\nc\td"), "a?[31mb?c?d");
        assert_eq!(sanitize("Büro"), "Büro");
    }

    #[test]
    fn cli_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
