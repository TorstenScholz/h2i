//! Installation check and interactive setup.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::ccu::{self, Device};
use crate::config::{self, DEFAULT_DATAPOINTS, DEFAULT_TAG_PATTERN};
use crate::{influx, rooted, sanitize, BIN_PATH, CONFIG_PATH, CRON_PATH};

/// System user the cron job runs as (created by the setup).
pub const SERVICE_USER: &str = "h2i";

#[derive(Debug, PartialEq)]
enum Binary {
    Missing,
    Different,
    Current,
}

pub struct Status {
    bin_path: PathBuf,
    config_path: PathBuf,
    cron_path: PathBuf,
    binary: Binary,
    config: bool,
    cron: bool,
}

impl Status {
    pub fn check(root: &Path) -> Status {
        let bin_path = rooted(root, BIN_PATH);
        let config_path = rooted(root, CONFIG_PATH);
        let cron_path = rooted(root, CRON_PATH);
        Status {
            binary: binary_state(&bin_path),
            config: config_path.exists(),
            cron: cron_path.exists(),
            bin_path,
            config_path,
            cron_path,
        }
    }

    pub fn complete(&self) -> bool {
        self.binary == Binary::Current && self.config && self.cron
    }

    pub fn print(&self) {
        let mark = |ok: bool| if ok { "ok       " } else { "missing  " };
        println!("h2i is not completely installed:");
        let bin = match self.binary {
            Binary::Current => "ok       ",
            Binary::Missing => "missing  ",
            Binary::Different => "different",
        };
        println!("  {bin} binary      {}", self.bin_path.display());
        println!(
            "  {} config      {}",
            mark(self.config),
            self.config_path.display()
        );
        println!(
            "  {} cron entry  {}",
            mark(self.cron),
            self.cron_path.display()
        );
    }
}

fn binary_state(target: &Path) -> Binary {
    if !target.exists() {
        return Binary::Missing;
    }
    let Ok(exe) = std::env::current_exe() else {
        return Binary::Different;
    };
    if let (Ok(a), Ok(b)) = (fs::canonicalize(&exe), fs::canonicalize(target)) {
        if a == b {
            return Binary::Current;
        }
    }
    let same_size = match (fs::metadata(&exe), fs::metadata(target)) {
        (Ok(a), Ok(b)) => a.len() == b.len(),
        _ => false,
    };
    if same_size && fs::read(&exe).ok() == fs::read(target).ok() {
        Binary::Current
    } else {
        Binary::Different
    }
}

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Yes/no question, default "no". Without a terminal the answer is "no".
pub fn confirm(question: &str) -> bool {
    if !interactive() {
        return false;
    }
    let answer = ask(&format!("{question} [y/N]"), "");
    matches!(answer.to_lowercase().as_str(), "y" | "yes")
}

/// Question with a default value. Without a terminal the default is returned.
pub fn ask(question: &str, default: &str) -> String {
    if !interactive() {
        return default.to_string();
    }
    if default.is_empty() {
        print!("{question} ");
    } else {
        print!("{question} [{default}] ");
    }
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return default.to_string();
    }
    let line = line.trim();
    if line.is_empty() {
        default.to_string()
    } else {
        line.to_string()
    }
}

fn effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    line.split_whitespace().nth(2)?.parse().ok()
}

/// Looks up a numeric id in an `/etc/passwd`- or `/etc/group`-style file.
fn lookup_id(file: &Path, name: &str) -> Option<u32> {
    let text = fs::read_to_string(file).ok()?;
    text.lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.len() > 2 && f[0] == name)
        .and_then(|f| f[2].parse().ok())
}

/// Creates the system user `h2i` (only when installing into `/`) and
/// returns its group id. `None` means: the cron job runs as root.
fn ensure_service_user(root: &Path) -> Option<u32> {
    if root != Path::new("/") {
        return None;
    }
    let passwd = Path::new("/etc/passwd");
    let group = Path::new("/etc/group");
    if lookup_id(passwd, SERVICE_USER).is_none() {
        // Absolute path: as root, never run whatever "useradd" PATH points to.
        let created = std::process::Command::new("/usr/sbin/useradd")
            .args([
                "--system",
                "--user-group",
                "--no-create-home",
                "--home-dir",
                "/nonexistent",
                "--shell",
                "/usr/sbin/nologin",
                SERVICE_USER,
            ])
            .status()
            .is_ok_and(|s| s.success());
        if created {
            println!("0. User:        system user {SERVICE_USER} created.");
        } else {
            println!("0. User:        warning: could not create system user {SERVICE_USER}, the cron job will run as root.");
            return None;
        }
    }
    lookup_id(group, SERVICE_USER)
}

pub fn run(root: &Path, ccu_arg: Option<&str>) -> Result<()> {
    if root == Path::new("/") && effective_uid() != Some(0) {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "h2i".into());
        bail!("the setup needs root privileges: sudo {exe} setup");
    }
    let status = Status::check(root);
    println!("h2i {} – setup\n", env!("CARGO_PKG_VERSION"));

    let gid = ensure_service_user(root);
    install_binary(&status)?;
    install_config(&status, ccu_arg, gid)?;
    install_cron(&status, root, gid)?;

    println!("\nNext steps:");
    println!(
        "  1. Set up the InfluxDB section in {} and uncomment the devices you want under [devices].",
        status.config_path.display()
    );
    println!("  2. Test:      h2i pull --dry-run");
    println!(
        "  3. Activate:  uncomment the line in {}.",
        status.cron_path.display()
    );
    Ok(())
}

fn install_binary(status: &Status) -> Result<()> {
    let target = &status.bin_path;
    match status.binary {
        Binary::Current => {
            println!("1. Binary:      {} is up to date.", target.display());
            return Ok(());
        }
        Binary::Different => {
            if !confirm(&format!(
                "1. Binary:      a different version exists at {}. Replace it (backup as h2i.old)?",
                target.display()
            )) {
                println!("                skipped.");
                return Ok(());
            }
        }
        Binary::Missing => {}
    }
    let exe = std::env::current_exe().context("path of the running binary unknown")?;
    let dir = target.parent().context("invalid target path")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;

    // Write a new file next to the target and rename it, so a running binary is
    // never overwritten. create_new (O_EXCL) never follows a planted symlink.
    let tmp = dir.join(".h2i.new");
    if fs::symlink_metadata(&tmp).is_ok() {
        fs::remove_file(&tmp).with_context(|| format!("cannot remove {}", tmp.display()))?;
    }
    {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&tmp)
            .with_context(|| format!("cannot create {}", tmp.display()))?;
        let mut src = fs::File::open(&exe).context("cannot read the running binary")?;
        io::copy(&mut src, &mut out)
            .with_context(|| format!("copying to {} failed", tmp.display()))?;
        out.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    if fs::symlink_metadata(target).is_ok() {
        let backup = dir.join("h2i.old");
        fs::rename(target, &backup)
            .with_context(|| format!("backup to {} failed", backup.display()))?;
        println!("                old version saved as {}", backup.display());
    }
    fs::rename(&tmp, target).with_context(|| format!("cannot write {}", target.display()))?;
    println!("1. Binary:      copied to {}.", target.display());
    Ok(())
}

fn install_config(status: &Status, ccu_arg: Option<&str>, gid: Option<u32>) -> Result<()> {
    let path = &status.config_path;
    if status.config {
        println!("2. Config:      {} exists, left unchanged.", path.display());
        return Ok(());
    }
    let address = match ccu_arg {
        Some(a) => a.to_string(),
        None => ask(
            "2. Config:      address of the CCU (host name, IP or URL)?",
            "homematic",
        ),
    };
    let url = ccu::normalize_url(&address);
    let (devices, error) = match ccu::fetch(&url, config::DEFAULT_TIMEOUT) {
        Ok(mut d) => {
            d.sort_by_key(|a| a.name.to_lowercase());
            (d, None)
        }
        Err(e) => {
            eprintln!("                warning: {}", sanitize(&format!("{e:#}")));
            (Vec::new(), Some(format!("{e:#}")))
        }
    };
    let dir = path.parent().context("invalid config path")?;
    if !dir.exists() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(config_template(&url, &devices, error.as_deref()).as_bytes())?;
    // Readable for the service user's group, never for everybody.
    if let Some(gid) = gid {
        std::os::unix::fs::fchown(&file, Some(0), Some(gid))?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
    }
    println!(
        "2. Config:      {} created ({} devices listed, all commented out).",
        path.display(),
        devices.len()
    );
    Ok(())
}

fn install_cron(status: &Status, root: &Path, gid: Option<u32>) -> Result<()> {
    let path = &status.cron_path;
    if status.cron {
        println!("3. Cron entry:  {} exists, left unchanged.", path.display());
        return Ok(());
    }
    // Run as the service user only if it can read the config.
    let user = match (gid, fs::metadata(&status.config_path)) {
        (Some(gid), Ok(m)) if m.gid() == gid && m.mode() & 0o040 != 0 => SERVICE_USER,
        _ => "root",
    };
    let dir = path.parent().context("invalid cron path")?;
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    let cron_installed = ["usr/sbin/cron", "usr/sbin/crond"]
        .iter()
        .any(|p| rooted(root, p).exists());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(cron_template(user).as_bytes())?;
    println!(
        "3. Cron entry:  {} created (commented out, every minute, as user {user}).",
        path.display()
    );
    if !cron_installed {
        println!(
            "                note: cron does not seem to be installed (Debian: apt install cron)."
        );
    }
    Ok(())
}

pub fn cron_template(user: &str) -> String {
    format!(
        "# h2i – Homematic to InfluxDB\n\
         # Pulls the values from the CCU every minute. Uncomment the last line to activate it.\n\
         # Warnings and errors go to the system log via logger (journalctl -t h2i).\n\
         SHELL=/bin/sh\n\
         PATH=/usr/local/sbin:/usr/local/bin:/sbin:/bin:/usr/sbin:/usr/bin\n\
         \n\
         #* * * * * {user} /usr/local/bin/h2i pull --no-setup 2>&1 | logger -t h2i\n"
    )
}

/// TOML basic string; escapes quotes, backslashes and control characters.
pub fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Text from the CCU that goes into a comment: no line breaks, so it cannot
/// end the comment and inject configuration.
fn comment_text(s: &str) -> String {
    sanitize(s)
}

/// Generates the default config with all CCU devices commented out.
pub fn config_template(url: &str, devices: &[Device], ccu_error: Option<&str>) -> String {
    let mut t = String::new();
    let _ = writeln!(t, "# h2i {} – configuration", env!("CARGO_PKG_VERSION"));
    t.push_str(
        "# Test changes with: h2i pull --dry-run\n\
         \n\
         [ccu]\n\
         # URL of statelist.cgi (add-on \"XML-API\" on the CCU)\n",
    );
    let _ = writeln!(t, "url = {}", toml_string(url));
    t.push_str(
        "# Name of the CCU, stored as tag \"ccu\"\n\
         name = \"ccu1\"\n\
         # Timeout in seconds (1 to 55)\n\
         timeout = 10\n\
         # Duty cycle of the radio interfaces via XML-RPC, written to \"<measurement>_ccu\"\n\
         duty_cycle = true\n\
         # XML-RPC ports: 2001 = BidCos-RF, 2010 = HmIP-RF (remove the one the CCU does not have)\n\
         rpc_ports = [2001, 2010]\n\
         \n\
         [influxdb]\n\
         # Major version of InfluxDB: 1, 2 or 3\n\
         version = 1\n\
         # Default ports: 8086 for InfluxDB 1.x and 2.x, 8181 for InfluxDB 3.x.\n\
         # For InfluxDB 3 set version = 3 AND change the port below to 8181.\n\
         url = \"http://localhost:8086\"\n\
         measurement = \"homematic\"\n\
         timeout = 10\n\
         # version 1: database, optional retention_policy, username and password\n\
         # version 2: org, bucket and token\n\
         # version 3: database and token (create one with: influxdb3 create token --admin)\n\
         database = \"homematic\"\n\
         # retention_policy = \"autogen\"\n\
         # username = \"h2i\"\n\
         # password = \"\"\n\
         # org = \"\"\n\
         # bucket = \"homematic\"\n\
         # token = \"\"\n\
         \n\
         [tags]\n\
         # Regular expression on the device name, named groups become tags.\n\
         # Example: \"HKT-1OG-Office\" -> kind=HKT, floor=1OG, room=Office\n\
         # The tags ccu, device and serial are always set.\n",
    );
    let _ = writeln!(t, "pattern = '{DEFAULT_TAG_PATTERN}'");
    t.push_str(
        "\n\
         [datapoints]\n\
         # CCU datapoint = { field = field name in InfluxDB, type = \"float\" | \"int\" }\n\
         # Without type the CCU value type decides. If a device has several datapoints\n\
         # for the same field, the first one wins. Datapoints not listed here are ignored.\n",
    );
    let width = DEFAULT_DATAPOINTS
        .iter()
        .map(|(d, _, _)| d.len())
        .max()
        .unwrap_or(0);
    for (dp, field, kind) in DEFAULT_DATAPOINTS {
        let kind = match kind {
            config::Kind::Float => "float",
            config::Kind::Int => "int",
        };
        let _ = writeln!(
            t,
            "{dp:<width$} = {{ field = \"{field}\", type = \"{kind}\" }}"
        );
    }

    t.push_str(
        "\n\
         [devices]\n\
         # Devices pulled by \"h2i pull\" (name as in the CCU).\n\
         # Uncomment a line to enable the device. Overview with current values: h2i --get-devices\n",
    );
    if let Some(e) = ccu_error {
        let _ = writeln!(
            t,
            "# The CCU was not reachable during setup: {}",
            comment_text(e)
        );
    }
    t.push_str("enabled = [\n");

    let map = config::default_datapoints();
    let rows: Vec<(String, &Device, Vec<String>)> = devices
        .iter()
        .map(|d| {
            let fields = influx::fields(d, &map)
                .into_iter()
                .map(|(f, _)| f)
                .filter(|f| f != "unreach" && f != "duty_cycle_limit")
                .collect();
            (toml_string(&d.name), d, fields)
        })
        .collect();
    let width = rows
        .iter()
        .map(|(n, _, _)| n.chars().count())
        .max()
        .unwrap_or(0)
        + 1;
    let (with, without): (Vec<_>, Vec<_>) = rows.iter().partition(|(_, _, f)| !f.is_empty());
    if !with.is_empty() {
        t.push_str("  # --- devices with values ---\n");
        for (name, d, fields) in &with {
            let entry = format!("{name},");
            let _ = writeln!(
                t,
                "  # {entry:<width$}  # {} {}  {}",
                comment_text(&d.interface),
                comment_text(&d.serial),
                fields.join(" ")
            );
        }
    }
    if !without.is_empty() {
        t.push_str("  # --- devices without matching datapoints ---\n");
        for (name, d, _) in &without {
            let entry = format!("{name},");
            let _ = writeln!(
                t,
                "  # {entry:<width$}  # {} {}",
                comment_text(&d.interface),
                comment_text(&d.serial)
            );
        }
    }
    t.push_str("]\n");
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ccu::Datapoint;
    use crate::config::Config;

    fn device(name: &str, interface: &str, serial: &str, kinds: &[&str]) -> Device {
        Device {
            name: name.into(),
            ise_id: "1".into(),
            interface: interface.into(),
            serial: serial.into(),
            datapoints: kinds
                .iter()
                .map(|k| Datapoint {
                    kind: k.to_string(),
                    value: "1".into(),
                    valuetype: 4,
                })
                .collect(),
        }
    }

    /// Removes the leading "# " of every device line, as a user would.
    fn uncomment_all(t: &str) -> String {
        t.lines()
            .map(|l| match l.strip_prefix("  # \"") {
                Some(rest) => format!("  \"{rest}"),
                None => l.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn toml_string_escapes() {
        assert_eq!(toml_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(toml_string("x\ny\u{1b}"), "\"x\\u000Ay\\u001B\"");
        assert_eq!(toml_string("Büro"), "\"Büro\"");
    }

    #[test]
    fn template_lists_devices_commented_out() {
        let devices = vec![
            device(
                "HKT-EG-Bad",
                "BidCos-RF",
                "LEQ1",
                &["ACTUAL_TEMPERATURE", "UNREACH", "DUTYCYCLE"],
            ),
            device("CCU", "BidCos-RF", "BidCoS-RF", &[]),
        ];
        let t = config_template("http://ccu", &devices, None);
        assert!(t.contains("# --- devices with values ---"));
        assert!(t.contains("  # \"HKT-EG-Bad\","));
        assert!(
            t.contains("LEQ1  temp\n"),
            "status flags are not listed as values"
        );
        assert!(
            t.contains("For InfluxDB 3 set version = 3 AND change the port below to 8181"),
            "the template must point out the InfluxDB 3 port"
        );
        assert!(!t.contains("unreach\n"), "unreach is not listed as a value");
        assert!(t.contains("# --- devices without matching datapoints ---\n  # \"CCU\","));
        let cfg = Config::parse(&t).unwrap();
        assert!(
            cfg.devices.enabled.is_empty(),
            "everything must be commented out"
        );
    }

    #[test]
    fn uncommented_names_round_trip() {
        let names = [
            "HKT-1OG-Büro",
            "Quote \"x\"",
            "back\\slash",
            "tab\there",
            "#hash",
            "a,b=c",
        ];
        let devices: Vec<Device> = names
            .iter()
            .map(|n| device(n, "I", "S", &["STATE"]))
            .collect();
        let t = uncomment_all(&config_template("http://ccu", &devices, None));
        let cfg = Config::parse(&t).unwrap();
        let mut expected: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        expected.sort_by_key(|n| n.to_lowercase());
        let mut got = cfg.devices.enabled.clone();
        got.sort_by_key(|n| n.to_lowercase());
        assert_eq!(got, expected);
    }

    #[test]
    fn ccu_data_cannot_inject_config() {
        // A hostile CCU tries to end the comment and set its own InfluxDB URL.
        let evil = "x\n[influxdb]\nurl = \"http://attacker\"\n";
        let devices = vec![device(evil, evil, evil, &["STATE"])];
        let t = config_template("http://ccu", &devices, Some(evil));
        let cfg = Config::parse(&t).expect("template must stay valid");
        assert_eq!(cfg.influxdb.url, "http://localhost:8086");
        assert!(cfg.devices.enabled.is_empty());
        assert!(!t.contains("\nurl = \"http://attacker\""));

        let cfg = Config::parse(&uncomment_all(&t)).expect("uncommented template must stay valid");
        assert_eq!(cfg.influxdb.url, "http://localhost:8086");
        assert_eq!(cfg.devices.enabled, vec![evil.to_string()]);
    }

    #[test]
    fn template_with_unreachable_ccu() {
        let t = config_template("http://ccu", &[], Some("CCU not reachable:\nline2"));
        assert!(t.contains("# The CCU was not reachable during setup: CCU not reachable:?line2"));
        Config::parse(&t).unwrap();
    }

    #[test]
    fn cron_line_is_commented_and_uses_user() {
        let c = cron_template("h2i");
        assert!(c.contains(
            "\n#* * * * * h2i /usr/local/bin/h2i pull --no-setup 2>&1 | logger -t h2i\n"
        ));
        assert!(c
            .lines()
            .all(|l| l.is_empty() || l.starts_with('#') || l.contains('=')));
        assert!(c.ends_with('\n'));
    }

    #[test]
    fn looks_up_ids() {
        // A file instead of a directory: nothing is left behind if an assertion fails.
        let file = std::env::temp_dir().join(format!("h2i-ids-{}", std::process::id()));
        fs::write(&file, "root:x:0:\nh2ix:x:5:\nh2i:x:997:\nbad\n").unwrap();
        let ids = [
            lookup_id(&file, "h2i"),
            lookup_id(&file, "root"),
            lookup_id(&file, "nobody"),
        ];
        fs::remove_file(&file).unwrap();
        assert_eq!(ids, [Some(997), Some(0), None]);
    }
}
