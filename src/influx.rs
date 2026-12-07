//! Conversion into InfluxDB line protocol and writing via HTTP.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::ccu::{self, Datapoint, Device};
use crate::config::{Config, Influx, Kind, Mapping};
use crate::rpc::Interface;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Float(f64),
    Int(i64),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Value::Float(v) => write!(f, "{v}"),
            Value::Int(v) => write!(f, "{v}"),
        }
    }
}

/// Converts a CCU value. Without an explicit type the CCU value type decides.
pub fn convert(dp: &Datapoint, kind: Option<Kind>) -> Option<Value> {
    let number: f64 = match dp.value.trim() {
        "" => return None,
        "true" => 1.0,
        "false" => 0.0,
        s => s.parse().ok()?,
    };
    if !number.is_finite() {
        return None;
    }
    let kind = kind.unwrap_or(match dp.valuetype {
        2 | 8 | 16 => Kind::Int,
        _ => Kind::Float,
    });
    Some(match kind {
        Kind::Float => Value::Float(number),
        // `as` saturates at i64::MIN / i64::MAX.
        Kind::Int => Value::Int(number.round() as i64),
    })
}

/// Fields of a device, in datapoint order. The first datapoint of a field wins.
pub fn fields(device: &Device, map: &BTreeMap<String, Mapping>) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for dp in &device.datapoints {
        let Some(mapping) = map.get(&dp.kind) else {
            continue;
        };
        let field = mapping.field();
        if field.is_empty() || out.iter().any(|(f, _)| f == field) {
            continue;
        }
        if let Some(value) = convert(dp, mapping.kind()) {
            out.push((field.to_string(), value));
        }
    }
    out
}

pub fn tags(cfg: &Config, device: &Device) -> Vec<(String, String)> {
    let mut tags = vec![
        ("ccu".to_string(), cfg.ccu.name.clone()),
        ("device".to_string(), device.name.clone()),
        ("serial".to_string(), device.serial.clone()),
    ];
    if let Some(re) = &cfg.tag_regex {
        if let Some(caps) = re.captures(&device.name) {
            for name in re.capture_names().flatten() {
                if let Some(m) = caps.name(name) {
                    if !tags.iter().any(|(k, _)| k == name) {
                        tags.push((name.to_string(), m.as_str().to_string()));
                    }
                }
            }
        }
    }
    tags.retain(|(_, v)| !v.is_empty());
    tags.sort();
    tags
}

/// Escapes for line protocol. Measurement: `,` and space; tag keys, tag values
/// and field keys additionally `=`. Backslashes are doubled, so a trailing
/// backslash cannot escape the following separator. Control characters
/// (newlines would start a new point) become escaped spaces.
fn escape(s: &str, measurement: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ',' | ' ' => {
                out.push('\\');
                out.push(c);
            }
            '=' if !measurement => out.push_str("\\="),
            c if c.is_control() => out.push_str("\\ "),
            _ => out.push(c),
        }
    }
    out
}

pub fn line(cfg: &Config, device: &Device, fields: &[(String, Value)], timestamp: u64) -> String {
    point(
        &cfg.influxdb.measurement,
        &tags(cfg, device),
        fields,
        timestamp,
    )
}

/// Point of a radio interface: measurement `<measurement>_ccu`, tags ccu,
/// interface, address and type, fields duty_cycle and connected.
/// None if the interface reports neither value.
pub fn interface_line(cfg: &Config, i: &Interface, timestamp: u64) -> Option<String> {
    let mut fields = Vec::new();
    if let Some(d) = i.duty_cycle {
        fields.push(("duty_cycle".to_string(), Value::Int(d)));
    }
    if let Some(c) = i.connected {
        fields.push(("connected".to_string(), Value::Int(i64::from(c))));
    }
    if fields.is_empty() {
        return None;
    }
    let mut tags: Vec<(String, String)> = [
        ("address", &i.address),
        ("ccu", &cfg.ccu.name),
        ("interface", &i.interface),
        ("type", &i.kind),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| (k.to_string(), v.clone()))
    .collect();
    tags.sort();
    Some(point(&cfg.ccu_measurement(), &tags, &fields, timestamp))
}

fn point(
    measurement: &str,
    tags: &[(String, String)],
    fields: &[(String, Value)],
    timestamp: u64,
) -> String {
    let mut line = escape(measurement, true);
    for (k, v) in tags {
        line.push(',');
        line.push_str(&escape(k, false));
        line.push('=');
        line.push_str(&escape(v, false));
    }
    line.push(' ');
    let fields: Vec<String> = fields
        .iter()
        .map(|(k, v)| match v {
            Value::Float(f) => format!("{}={f}", escape(k, false)),
            Value::Int(i) => format!("{}={i}i", escape(k, false)),
        })
        .collect();
    line.push_str(&fields.join(","));
    line.push(' ');
    line.push_str(&timestamp.to_string());
    line
}

/// Base64 (RFC 4648) for HTTP basic authentication.
fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Target, query parameters and headers of a write request.
pub struct WriteRequest {
    pub url: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(&'static str, String)>,
}

/// Builds the write request without sending anything.
pub fn request(cfg: &Influx) -> Result<WriteRequest> {
    let base = cfg.url.trim_end_matches('/');
    let token = cfg.token().unwrap_or_default();
    let mut headers = Vec::new();
    let mut query = Vec::new();
    let mut q = |k: &str, v: &str| query.push((k.to_string(), v.to_string()));
    let url = match cfg.version {
        1 => {
            q("db", cfg.database().unwrap_or_default());
            q("precision", "s");
            if let Some(rp) = cfg.retention_policy() {
                q("rp", rp);
            }
            // Credentials go into the header, never into the URL (logs, error messages).
            if let (Some(u), Some(p)) = (cfg.username(), cfg.password()) {
                headers.push((
                    "Authorization",
                    format!("Basic {}", base64(format!("{u}:{p}").as_bytes())),
                ));
            }
            format!("{base}/write")
        }
        2 => {
            q("org", cfg.org().unwrap_or_default());
            q("bucket", cfg.bucket().unwrap_or_default());
            q("precision", "s");
            headers.push(("Authorization", format!("Token {token}")));
            format!("{base}/api/v2/write")
        }
        3 => {
            q("db", cfg.database().unwrap_or_default());
            q("precision", "second");
            headers.push(("Authorization", format!("Bearer {token}")));
            format!("{base}/api/v3/write_lp")
        }
        v => bail!("InfluxDB version {v} is not supported"),
    };
    headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    Ok(WriteRequest {
        url,
        query,
        headers,
    })
}

/// Writes line protocol with second precision.
///
/// * version 1: `/write`, optional basic authentication
/// * version 2: `/api/v2/write`, `Authorization: Token …`
/// * version 3: `/api/v3/write_lp`, `Authorization: Bearer …`
///
/// Redirects are not followed, so credentials never go to another host.
pub fn write(cfg: &Influx, body: &str) -> Result<()> {
    let target = request(cfg)?;
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(cfg.timeout))
        .build();
    let mut req = agent.post(&target.url);
    for (k, v) in &target.query {
        req = req.query(k, v);
    }
    for (k, v) in &target.headers {
        req = req.set(k, v);
    }
    let shown = ccu::redact_url(cfg.url.trim_end_matches('/'));
    match req.send_bytes(body.as_bytes()) {
        Ok(response) if response.status() < 300 => Ok(()),
        Ok(response) => bail!(
            "InfluxDB answered with HTTP {} (redirects are not followed)",
            response.status()
        ),
        Err(e @ ureq::Error::Status(..)) => Err(ccu::describe(e))
            .with_context(|| format!("InfluxDB rejected the write{}", port_hint(cfg))),
        Err(e) => Err(ccu::describe(e))
            .with_context(|| format!("InfluxDB not reachable: {shown}{}", port_hint(cfg))),
    }
}

/// A hint when the port in the URL is the default port of another InfluxDB
/// version (8086 for 1.x and 2.x, 8181 for 3.x), an easy mistake in the config.
pub fn port_hint(cfg: &Influx) -> &'static str {
    let rest = cfg
        .url
        .split_once("://")
        .map_or(cfg.url.as_str(), |(_, r)| r);
    let host = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let port = host.rsplit_once(':').map(|(_, p)| p);
    match (cfg.version, port) {
        (3, Some("8086")) => " (hint: InfluxDB 3 listens on port 8181 by default, not 8086)",
        (1 | 2, Some("8181")) => {
            " (hint: InfluxDB 1.x and 2.x listen on port 8086 by default, not 8181)"
        }
        _ => "",
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn dp(kind: &str, value: &str, valuetype: u8) -> Datapoint {
        Datapoint {
            kind: kind.into(),
            value: value.into(),
            valuetype,
        }
    }

    fn config(extra: &[(&str, &str)]) -> Config {
        let mut t = crate::setup::config_template("http://ccu", &[], None);
        for (from, to) in extra {
            t = t.replace(from, to);
        }
        Config::parse(&t).unwrap()
    }

    fn device(name: &str, serial: &str, datapoints: Vec<Datapoint>) -> Device {
        Device {
            name: name.into(),
            ise_id: "1".into(),
            interface: "BidCos-RF".into(),
            serial: serial.into(),
            datapoints,
        }
    }

    /// Splits at `sep` where it is not escaped by a backslash (as InfluxDB does).
    fn split_unescaped(s: &str, sep: char) -> Vec<String> {
        let mut parts = vec![String::new()];
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                parts.last_mut().unwrap().push(c);
                if let Some(n) = chars.next() {
                    parts.last_mut().unwrap().push(n);
                }
            } else if c == sep {
                parts.push(String::new());
            } else {
                parts.last_mut().unwrap().push(c);
            }
        }
        parts
    }

    /// Checks the structure of one point: measurement, tags, fields, timestamp.
    pub fn assert_valid_line(line: &str, expected_tags: usize) {
        assert!(
            !line.contains('\n') && !line.contains('\r'),
            "line break in {line:?}"
        );
        let parts = split_unescaped(line, ' ');
        assert_eq!(parts.len(), 3, "expected 3 sections in {line:?}");
        let series = split_unescaped(&parts[0], ',');
        assert!(!series[0].is_empty());
        assert_eq!(series.len() - 1, expected_tags, "tag count in {line:?}");
        for tag in &series[1..] {
            let kv = split_unescaped(tag, '=');
            assert_eq!(kv.len(), 2, "tag {tag:?} in {line:?}");
            assert!(
                !kv[0].is_empty() && !kv[1].is_empty(),
                "empty tag in {line:?}"
            );
            assert!(
                !kv[1].ends_with('\\') || kv[1].ends_with("\\\\"),
                "dangling escape in {line:?}"
            );
        }
        for field in split_unescaped(&parts[1], ',') {
            let kv = split_unescaped(&field, '=');
            assert_eq!(kv.len(), 2, "field {field:?} in {line:?}");
            let v = &kv[1];
            let ok = v
                .strip_suffix('i')
                .is_some_and(|i| i.parse::<i64>().is_ok())
                || v.parse::<f64>().is_ok();
            assert!(ok, "field value {v:?} in {line:?}");
        }
        assert!(
            parts[2].chars().all(|c| c.is_ascii_digit()),
            "timestamp in {line:?}"
        );
    }

    #[test]
    fn converts_values() {
        assert_eq!(convert(&dp("X", "true", 2), None), Some(Value::Int(1)));
        assert_eq!(
            convert(&dp("X", "false", 2), Some(Kind::Float)),
            Some(Value::Float(0.0))
        );
        assert_eq!(
            convert(&dp("X", "20.500000", 4), None),
            Some(Value::Float(20.5))
        );
        assert_eq!(
            convert(&dp("X", "39.000000", 4), Some(Kind::Int)),
            Some(Value::Int(39))
        );
        assert_eq!(convert(&dp("X", "2.5", 8), None), Some(Value::Int(3)));
        assert_eq!(convert(&dp("X", "-2.3", 4), None), Some(Value::Float(-2.3)));
        assert_eq!(convert(&dp("X", " 7 ", 16), None), Some(Value::Int(7)));
        assert_eq!(convert(&dp("X", "", 4), None), None);
        assert_eq!(convert(&dp("X", "abc", 20), None), None);
        assert_eq!(convert(&dp("X", "NaN", 4), None), None);
        assert_eq!(convert(&dp("X", "inf", 4), None), None);
        assert_eq!(convert(&dp("X", "1e400", 4), None), None);
        assert_eq!(
            convert(&dp("X", "1e30", 8), None),
            Some(Value::Int(i64::MAX))
        );
    }

    #[test]
    fn first_datapoint_per_field_wins() {
        let cfg = config(&[]);
        let d = device(
            "x",
            "s",
            vec![
                dp("ACTUAL_HUMIDITY", "", 4),
                dp("HUMIDITY", "40", 8),
                dp("ACTUAL_HUMIDITY", "50", 4),
                dp("UNKNOWN", "1", 4),
            ],
        );
        assert_eq!(
            fields(&d, &cfg.datapoints),
            vec![("humidity".to_string(), Value::Float(40.0))]
        );
    }

    #[test]
    fn escapes() {
        assert_eq!(escape("a b,c=d", false), "a\\ b\\,c\\=d");
        assert_eq!(escape("m=1 x", true), "m=1\\ x");
        assert_eq!(escape("end\\", false), "end\\\\");
        assert_eq!(escape("a\nb\tc", false), "a\\ b\\ c");
    }

    #[test]
    fn builds_line() {
        let cfg = config(&[]);
        // Umlaut on purpose: device names are written as UTF-8.
        let d = device(
            "HKT-1OG-Büro",
            "LEQ1",
            vec![
                dp("LOWBAT", "false", 2),
                dp("ACTUAL_TEMPERATURE", "17.200000", 4),
                dp("SET_TEMPERATURE", "12.000000", 4),
            ],
        );
        let f = fields(&d, &cfg.datapoints);
        let l = line(&cfg, &d, &f, 1700000000);
        assert_eq!(
            l,
            "homematic,ccu=ccu1,device=HKT-1OG-Büro,floor=1OG,kind=HKT,room=Büro,serial=LEQ1 \
             lowbat=0i,temp=17.2,set_temp=12 1700000000"
        );
        assert_valid_line(&l, 6);
    }

    fn interface(address: &str, duty: Option<i64>, connected: Option<bool>) -> Interface {
        Interface {
            interface: "HmIP-RF".into(),
            address: address.into(),
            kind: "HMIP_CCU2".into(),
            connected,
            duty_cycle: duty,
        }
    }

    #[test]
    fn builds_interface_line() {
        let cfg = config(&[]);
        let l = interface_line(&cfg, &interface("3014F7", Some(11), Some(true)), 7).unwrap();
        assert_eq!(
            l,
            "homematic_ccu,address=3014F7,ccu=ccu1,interface=HmIP-RF,type=HMIP_CCU2 \
             duty_cycle=11i,connected=1i 7"
        );
        assert_valid_line(&l, 4);
        let l = interface_line(&cfg, &interface("", None, Some(false)), 7).unwrap();
        assert_eq!(
            l,
            "homematic_ccu,ccu=ccu1,interface=HmIP-RF,type=HMIP_CCU2 connected=0i 7"
        );
        assert!(interface_line(&cfg, &interface("a", None, None), 7).is_none());
    }

    #[test]
    fn interface_measurement_follows_the_config() {
        let cfg = config(&[("measurement = \"homematic\"", "measurement = \"hm x\"")]);
        let l = interface_line(&cfg, &interface("a", Some(1), None), 7).unwrap();
        assert!(l.starts_with("hm\\ x_ccu,"), "{l}");
    }

    #[test]
    fn hostile_interface_data_cannot_break_the_line() {
        let cfg = config(&[]);
        for evil in [
            "a b,c=d",
            "trailing\\",
            "x\nhomematic,device=fake temp=1 1",
            "\u{1b}[31m",
        ] {
            let mut i = interface(evil, Some(5), Some(true));
            i.kind = evil.into();
            let l = interface_line(&cfg, &i, 1).unwrap();
            assert_valid_line(&l, 4);
        }
    }

    #[test]
    fn omits_empty_tags() {
        let cfg = config(&[]);
        let d = device("Gartenteichpumpe", "", vec![dp("STATE", "true", 2)]);
        let l = line(&cfg, &d, &fields(&d, &cfg.datapoints), 1);
        assert_eq!(l, "homematic,ccu=ccu1,device=Gartenteichpumpe state=1i 1");
    }

    #[test]
    fn hostile_device_names_cannot_break_the_line() {
        let cfg = config(&[]);
        let names = [
            "a b,c=d",
            "trailing\\",
            "x\\,evil=1",
            "x\\ evil=1 temp=99",
            "new\nhomematic,device=fake temp=1 1",
            "HKT-1OG-\\",
            "= , \\ \r\t",
        ];
        for name in names {
            let d = device(name, "s\\", vec![dp("STATE", "1", 8)]);
            let l = line(&cfg, &d, &fields(&d, &cfg.datapoints), 1);
            assert_valid_line(&l, tags(&cfg, &d).len());
            assert_eq!(l.matches("\ndevice").count(), 0);
        }
    }

    #[test]
    fn fuzz_line_protocol() {
        // Deterministic pseudo-random names from a hostile alphabet.
        let alphabet: Vec<char> = "aZ09-_ ,=\\\"'\n\r\t\u{1b}äß{}[]#".chars().collect();
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let cfg = config(&[]);
        for _ in 0..5000 {
            let len = (next() % 24) as usize;
            let name: String = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let serial: String = (0..(next() % 6))
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let d = device(&name, &serial, vec![dp("POWER", "1.5", 4)]);
            let l = line(&cfg, &d, &fields(&d, &cfg.datapoints), 1);
            let tags = tags(&cfg, &d).len();
            assert_valid_line(&l, tags);
        }
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"admin:pass"), "YWRtaW46cGFzcw==");
        assert_eq!(base64("ü:€".as_bytes()), "w7w64oKs");
    }

    #[test]
    fn request_v1_puts_credentials_in_header_only() {
        let cfg = config(&[
            ("# username = \"h2i\"", "username = \"admin\""),
            ("# password = \"\"", "password = \"s3cr3t\""),
            (
                "# retention_policy = \"autogen\"",
                "retention_policy = \"autogen\"",
            ),
        ]);
        let r = request(&cfg.influxdb).unwrap();
        assert_eq!(r.url, "http://localhost:8086/write");
        assert!(r.query.contains(&("db".into(), "homematic".into())));
        assert!(r.query.contains(&("rp".into(), "autogen".into())));
        assert!(!format!("{}{:?}", r.url, r.query).contains("s3cr3t"));
        assert!(r.headers.contains(&(
            "Authorization",
            format!("Basic {}", base64(b"admin:s3cr3t"))
        )));
    }

    #[test]
    fn request_v1_without_credentials() {
        let cfg = config(&[]);
        let r = request(&cfg.influxdb).unwrap();
        assert!(!r.headers.iter().any(|(k, _)| *k == "Authorization"));
    }

    #[test]
    fn request_v2_and_v3() {
        let cfg = config(&[
            ("version = 1", "version = 2"),
            ("# org = \"\"", "org = \"home\""),
            ("# bucket = \"homematic\"", "bucket = \"homematic\""),
            ("# token = \"\"", "token = \"tok\""),
        ]);
        let r = request(&cfg.influxdb).unwrap();
        assert_eq!(r.url, "http://localhost:8086/api/v2/write");
        assert!(r.query.contains(&("bucket".into(), "homematic".into())));
        assert!(r
            .headers
            .contains(&("Authorization", "Token tok".to_string())));

        let cfg = config(&[
            ("version = 1", "version = 3"),
            (
                "url = \"http://localhost:8086\"",
                "url = \"http://localhost:8181/\"",
            ),
            ("# token = \"\"", "token = \"apiv3_t\""),
        ]);
        let r = request(&cfg.influxdb).unwrap();
        assert_eq!(r.url, "http://localhost:8181/api/v3/write_lp");
        assert_eq!(port_hint(&cfg.influxdb), "");
        assert!(r.query.contains(&("precision".into(), "second".into())));
        assert!(r
            .headers
            .contains(&("Authorization", "Bearer apiv3_t".to_string())));
    }

    #[test]
    fn hints_at_the_default_port_of_another_version() {
        let mut cfg = config(&[]).influxdb;
        for (version, url, hint) in [
            (3, "http://localhost:8086", Some("8181")),
            (3, "http://u:p@[::1]:8086/", Some("8181")),
            (3, "http://localhost:8181", None),
            (3, "http://localhost", None),
            (3, "http://host:18086/x:8086", None),
            (1, "http://localhost:8181", Some("8086")),
            (2, "http://localhost:8181/", Some("8086")),
            (1, "http://localhost:8086", None),
            (2, "http://localhost:8086", None),
        ] {
            cfg.version = version;
            cfg.url = url.to_string();
            let h = port_hint(&cfg);
            match hint {
                Some(port) => assert!(
                    h.contains(&format!("port {port} by default")),
                    "{version} {url}: {h:?}"
                ),
                None => assert_eq!(h, "", "{version} {url}"),
            }
        }
    }
}
