//! Configuration file (`/etc/h2i/h2i.toml`).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Deserialize;

pub const DEFAULT_TIMEOUT: u64 = 10;
/// Upper limit for timeouts in seconds; longer runs would overlap with the next cron run.
pub const MAX_TIMEOUT: u64 = 55;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub ccu: Ccu,
    pub influxdb: Influx,
    #[serde(default)]
    pub tags: Tags,
    #[serde(default = "default_datapoints")]
    pub datapoints: BTreeMap<String, Mapping>,
    #[serde(default)]
    pub devices: Devices,
    /// Compiled `tags.pattern`.
    #[serde(skip)]
    pub tag_regex: Option<Regex>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ccu {
    pub url: String,
    #[serde(default = "default_ccu_name")]
    pub name: String,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Also read the duty cycle of the radio interfaces via XML-RPC.
    #[serde(default)]
    pub duty_cycle: bool,
    /// XML-RPC ports of the interface processes (2001 = BidCos-RF, 2010 = HmIP-RF).
    #[serde(default = "default_rpc_ports")]
    pub rpc_ports: Vec<u16>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Influx {
    #[serde(default = "default_version")]
    pub version: u8,
    pub url: String,
    #[serde(default = "default_measurement")]
    pub measurement: String,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Database (version 1 and 3).
    pub database: Option<String>,
    /// Retention policy (version 1 only).
    pub retention_policy: Option<String>,
    /// User name and password (version 1 only).
    pub username: Option<String>,
    pub password: Option<String>,
    /// Organisation and bucket (version 2 only).
    pub org: Option<String>,
    pub bucket: Option<String>,
    /// API token (version 2 and 3).
    pub token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tags {
    pub pattern: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Devices {
    #[serde(default)]
    pub enabled: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Float,
    Int,
}

/// Mapping of a CCU datapoint type to an InfluxDB field:
/// either just the field name or `{ field = "...", type = "float" | "int" }`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Mapping {
    Field(String),
    Full {
        field: String,
        #[serde(rename = "type")]
        kind: Option<Kind>,
    },
}

impl Mapping {
    pub fn field(&self) -> &str {
        match self {
            Mapping::Field(f) | Mapping::Full { field: f, .. } => f,
        }
    }

    pub fn kind(&self) -> Option<Kind> {
        match self {
            Mapping::Field(_) => None,
            Mapping::Full { kind, .. } => *kind,
        }
    }
}

/// Built-in datapoint mapping: (CCU type, field, type).
pub const DEFAULT_DATAPOINTS: &[(&str, &str, Kind)] = &[
    // Heating / climate
    ("SET_TEMPERATURE", "set_temp", Kind::Float),
    ("SET_POINT_TEMPERATURE", "set_temp", Kind::Float),
    ("ACTUAL_TEMPERATURE", "temp", Kind::Float),
    ("ACTUAL_HUMIDITY", "humidity", Kind::Float),
    ("HUMIDITY", "humidity", Kind::Float),
    ("VALVE_STATE", "valve", Kind::Float),
    ("LEVEL", "level", Kind::Float),
    // Battery, reachability, duty cycle limit of the device
    ("BATTERY_STATE", "battery_v", Kind::Float),
    ("OPERATING_VOLTAGE", "battery_v", Kind::Float),
    ("LOWBAT", "lowbat", Kind::Int),
    ("LOW_BAT", "lowbat", Kind::Int),
    ("UNREACH", "unreach", Kind::Int),
    ("DUTYCYCLE", "duty_cycle_limit", Kind::Int),
    ("DUTY_CYCLE", "duty_cycle_limit", Kind::Int),
    // Switches, contacts
    ("STATE", "state", Kind::Int),
    // Energy meters
    ("ENERGY_COUNTER", "energy_wh", Kind::Float),
    ("POWER", "power_w", Kind::Float),
    ("CURRENT", "current_ma", Kind::Float),
    ("VOLTAGE", "voltage_v", Kind::Float),
    ("FREQUENCY", "freq_hz", Kind::Float),
    // Weather station
    ("ILLUMINATION", "lux", Kind::Float),
    ("RAIN_COUNTER", "rain_mm", Kind::Float),
    ("RAINING", "raining", Kind::Int),
    ("SUNSHINEDURATION", "sunshine_min", Kind::Float),
    ("WIND_SPEED", "wind_kmh", Kind::Float),
    ("WIND_DIR", "wind_dir", Kind::Int),
    ("WIND_DIR_RANGE", "wind_dir_range", Kind::Int),
];

pub const DEFAULT_TAG_PATTERN: &str =
    r"^(?P<kind>[A-Za-z]+)-(?:(?P<floor>KL|UG|EG|DG|[0-9]+OG)-)?(?P<room>.+)$";

/// Tag keys set by h2i itself; `[tags] pattern` must not use them as group names.
pub const RESERVED_TAGS: &[&str] = &["ccu", "device", "serial"];

pub fn default_datapoints() -> BTreeMap<String, Mapping> {
    DEFAULT_DATAPOINTS
        .iter()
        .map(|(dp, field, kind)| {
            (
                dp.to_string(),
                Mapping::Full {
                    field: field.to_string(),
                    kind: Some(*kind),
                },
            )
        })
        .collect()
}

/// XML-RPC ports read for the duty cycle: BidCos-RF and HmIP-RF.
pub const DEFAULT_RPC_PORTS: &[u16] = &[2001, 2010];

fn default_rpc_ports() -> Vec<u16> {
    DEFAULT_RPC_PORTS.to_vec()
}
fn default_ccu_name() -> String {
    "ccu1".into()
}
fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT
}
fn default_version() -> u8 {
    1
}
fn default_measurement() -> String {
    "homematic".into()
}

/// Treats `key = ""` like a missing key.
fn set(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

impl Influx {
    pub fn database(&self) -> Option<&str> {
        set(&self.database)
    }
    pub fn retention_policy(&self) -> Option<&str> {
        set(&self.retention_policy)
    }
    pub fn username(&self) -> Option<&str> {
        set(&self.username)
    }
    pub fn password(&self) -> Option<&str> {
        set(&self.password)
    }
    pub fn org(&self) -> Option<&str> {
        set(&self.org)
    }
    pub fn bucket(&self) -> Option<&str> {
        set(&self.bucket)
    }
    pub fn token(&self) -> Option<&str> {
        set(&self.token)
    }
}

fn check_url(section: &str, url: &str) -> Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("[{section}] url must start with http:// or https://");
    }
    if url.starts_with("https://") {
        bail!("[{section}] url: https is not supported by this build, use http://");
    }
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Config::parse(&text).with_context(|| format!("error in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config> {
        let mut cfg: Config = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&mut self) -> Result<()> {
        check_url("ccu", &self.ccu.url)?;
        check_url("influxdb", &self.influxdb.url)?;
        if self.ccu.name.is_empty() {
            bail!("[ccu] name must not be empty");
        }
        for (section, timeout) in [
            ("ccu", self.ccu.timeout),
            ("influxdb", self.influxdb.timeout),
        ] {
            if timeout == 0 || timeout > MAX_TIMEOUT {
                bail!("[{section}] timeout must be between 1 and {MAX_TIMEOUT} seconds");
            }
        }
        if self.ccu.duty_cycle {
            let ports = &self.ccu.rpc_ports;
            if ports.is_empty() {
                bail!("[ccu] rpc_ports must not be empty when duty_cycle = true");
            }
            if ports.contains(&0) {
                bail!("[ccu] rpc_ports: 0 is not a valid port");
            }
            if (1..ports.len()).any(|n| ports[n..].contains(&ports[n - 1])) {
                bail!("[ccu] rpc_ports contains a port twice");
            }
        }
        let i = &self.influxdb;
        match i.version {
            1 => {
                if i.database().is_none() {
                    bail!("[influxdb] database is required for version = 1");
                }
                if i.username().is_some() != i.password().is_some() {
                    bail!("[influxdb] username and password must be set together");
                }
            }
            2 => {
                if i.org().is_none() || i.bucket().is_none() || i.token().is_none() {
                    bail!("[influxdb] org, bucket and token are required for version = 2");
                }
            }
            3 => {
                if i.database().is_none() || i.token().is_none() {
                    bail!("[influxdb] database and token are required for version = 3");
                }
            }
            v => bail!("[influxdb] version = {v} is not supported (1, 2 or 3)"),
        }
        if i.measurement.is_empty() {
            bail!("[influxdb] measurement must not be empty");
        }
        for (dp, mapping) in &self.datapoints {
            if mapping.field().is_empty() {
                bail!("[datapoints] {dp}: field must not be empty");
            }
        }
        if let Some(p) = self.tags.pattern.as_deref().filter(|p| !p.is_empty()) {
            let re = Regex::new(p).context("[tags] pattern is not a valid regular expression")?;
            if let Some(name) = re
                .capture_names()
                .flatten()
                .find(|n| RESERVED_TAGS.contains(n))
            {
                bail!("[tags] pattern: group name \"{name}\" is reserved");
            }
            self.tag_regex = Some(re);
        }
        Ok(())
    }

    /// Measurement for the radio interfaces of the CCU.
    pub fn ccu_measurement(&self) -> String {
        format!("{}_ccu", self.influxdb.measurement)
    }

    /// True if the config contains a password, token or CCU credentials.
    pub fn has_secrets(&self) -> bool {
        self.influxdb.password().is_some()
            || self.influxdb.token().is_some()
            || crate::ccu::redact_url(&self.ccu.url) != self.ccu.url
    }
}

/// Warns if a config with credentials can be read by every user.
pub fn permission_warning(path: &Path, cfg: &Config) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    if !cfg.has_secrets() {
        return None;
    }
    let mode = std::fs::metadata(path).ok()?.permissions().mode();
    (mode & 0o004 != 0).then(|| {
        format!(
            "{} contains credentials and is readable by all users (fix: chmod 640 {})",
            path.display(),
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> String {
        crate::setup::config_template("http://ccu/addons/xmlapi/statelist.cgi", &[], None)
    }

    #[test]
    fn generated_template_parses() {
        let cfg = Config::parse(&template()).unwrap();
        assert!(cfg.devices.enabled.is_empty());
        assert_eq!(cfg.datapoints.len(), DEFAULT_DATAPOINTS.len());
        assert!(cfg.tag_regex.is_some());
        assert_eq!(cfg.influxdb.version, 1);
        assert_eq!(cfg.influxdb.database(), Some("homematic"));
        assert_eq!(cfg.influxdb.measurement, "homematic");
        assert!(!cfg.has_secrets());
    }

    #[test]
    fn version_2_needs_org_bucket_and_token() {
        let t = template().replace("version = 1", "version = 2");
        assert!(Config::parse(&t).is_err());
        let t = t
            .replace("# org = \"\"", "org = \"home\"")
            .replace("# bucket = \"homematic\"", "bucket = \"homematic\"");
        assert!(Config::parse(&t).is_err());
        let t = t.replace("# token = \"\"", "token = \"tok\"");
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(cfg.influxdb.bucket(), Some("homematic"));
        assert!(cfg.has_secrets());
    }

    #[test]
    fn version_3_needs_database_and_token() {
        let t = template().replace("version = 1", "version = 3");
        assert!(Config::parse(&t).is_err());
        let t = t.replace("# token = \"\"", "token = \"apiv3_x\"");
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(cfg.influxdb.token(), Some("apiv3_x"));
        let t = t.replace("database = \"homematic\"", "database = \"\"");
        assert!(Config::parse(&t).is_err());
    }

    #[test]
    fn rejects_unknown_version() {
        for v in ["0", "4"] {
            let t = template().replace("version = 1", &format!("version = {v}"));
            assert!(Config::parse(&t).is_err(), "version {v}");
        }
    }

    #[test]
    fn rejects_unknown_keys() {
        let t = template().replace("[tags]", "pasword = \"x\"\n\n[tags]");
        let err = format!("{:#}", Config::parse(&t).unwrap_err());
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn rejects_bad_urls() {
        let t = template().replace(
            "url = \"http://localhost:8086\"",
            "url = \"localhost:8086\"",
        );
        assert!(Config::parse(&t).is_err());
        let t = template().replace("url = \"http://ccu/", "url = \"file:///etc/");
        assert!(Config::parse(&t).is_err());
        let t = template().replace("url = \"http://ccu/", "url = \"https://ccu/");
        assert!(Config::parse(&t).is_err());
    }

    #[test]
    fn rejects_bad_timeouts() {
        for v in ["0", "56", "3600"] {
            let t = template().replacen("timeout = 10", &format!("timeout = {v}"), 1);
            assert!(Config::parse(&t).is_err(), "timeout {v}");
        }
    }

    #[test]
    fn username_needs_password() {
        let t = template().replace("# username = \"h2i\"", "username = \"h2i\"");
        assert!(Config::parse(&t).is_err());
        let t = t.replace("# password = \"\"", "password = \"pw\"");
        assert!(Config::parse(&t).unwrap().has_secrets());
    }

    #[test]
    fn empty_strings_count_as_missing() {
        let t = template().replace("# password = \"\"", "password = \"\"");
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(cfg.influxdb.password(), None);
    }

    #[test]
    fn validates_tag_pattern() {
        let t = template().replace(DEFAULT_TAG_PATTERN, "([");
        assert!(Config::parse(&t).is_err());
        let t = template().replace(DEFAULT_TAG_PATTERN, "^(?P<device>.+)$");
        assert!(Config::parse(&t).is_err());
        let t = template().replace(
            &format!("pattern = '{DEFAULT_TAG_PATTERN}'"),
            "pattern = ''",
        );
        assert!(Config::parse(&t).unwrap().tag_regex.is_none());
    }

    #[test]
    fn datapoint_mapping_forms() {
        let base = template();
        let start = base.find("[datapoints]").unwrap();
        let end = base.find("[devices]").unwrap();
        let t = format!(
            "{}[datapoints]\nSTATE = \"st\"\nPOWER = {{ field = \"p\" }}\n\n{}",
            &base[..start],
            &base[end..]
        );
        let cfg = Config::parse(&t).unwrap();
        assert_eq!(
            cfg.datapoints.len(),
            2,
            "own [datapoints] replaces the defaults"
        );
        assert_eq!(cfg.datapoints["STATE"].field(), "st");
        assert_eq!(cfg.datapoints["STATE"].kind(), None);
        assert_eq!(cfg.datapoints["POWER"].field(), "p");

        let t = t.replace("STATE = \"st\"", "STATE = \"\"");
        assert!(Config::parse(&t).is_err());
        let t = t.replace("STATE = \"\"", "STATE = { field = \"s\", type = \"text\" }");
        assert!(Config::parse(&t).is_err());
    }

    #[test]
    fn detects_ccu_credentials() {
        let t = template().replace("http://ccu/", "http://admin:pw@ccu/");
        assert!(Config::parse(&t).unwrap().has_secrets());
    }

    #[test]
    fn duty_cycle_settings() {
        let cfg = Config::parse(&template()).unwrap();
        assert!(
            cfg.ccu.duty_cycle,
            "the generated config reads the duty cycle"
        );
        assert_eq!(cfg.ccu.rpc_ports, vec![2001, 2010]);
        assert_eq!(cfg.ccu_measurement(), "homematic_ccu");

        // Configs of 2.0.x have neither key: no duty cycle, default ports.
        let old = template()
            .replace("duty_cycle = true\n", "")
            .replace("rpc_ports = [2001, 2010]\n", "");
        let cfg = Config::parse(&old).unwrap();
        assert!(!cfg.ccu.duty_cycle);
        assert_eq!(cfg.ccu.rpc_ports, DEFAULT_RPC_PORTS);

        let ports = |p: &str| template().replace("rpc_ports = [2001, 2010]", p);
        assert!(Config::parse(&ports("rpc_ports = [2010]")).is_ok());
        for bad in [
            "rpc_ports = []",
            "rpc_ports = [0]",
            "rpc_ports = [2001, 2010, 2001]",
            "rpc_ports = [70000]",
            "rpc_ports = [\"2001\"]",
        ] {
            assert!(Config::parse(&ports(bad)).is_err(), "{bad}");
        }
        // Without duty_cycle the ports are not used, an empty list is fine.
        let t = ports("rpc_ports = []").replace("duty_cycle = true", "duty_cycle = false");
        assert!(Config::parse(&t).is_ok());
    }

    #[test]
    fn maps_device_duty_cycle_flags() {
        let cfg = Config::parse(&template()).unwrap();
        assert_eq!(cfg.datapoints["DUTYCYCLE"].field(), "duty_cycle_limit");
        assert_eq!(cfg.datapoints["DUTY_CYCLE"].field(), "duty_cycle_limit");
        assert_eq!(cfg.datapoints["DUTY_CYCLE"].kind(), Some(Kind::Int));
    }

    /// Temporary directory, removed on drop, also when an assertion fails.
    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn warns_about_world_readable_secrets() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir(std::env::temp_dir().join(format!("h2i-perm-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("h2i.toml");
        let text = template()
            .replace("# password = \"\"", "password = \"pw\"")
            .replace("# username = \"h2i\"", "username = \"h2i\"");
        std::fs::write(&path, &text).unwrap();
        let cfg = Config::load(&path).unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(permission_warning(&path, &cfg).is_some());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(permission_warning(&path, &cfg).is_none());

        let plain = Config::parse(&template()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(permission_warning(&path, &plain).is_none());
    }
}
