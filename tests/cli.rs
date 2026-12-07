//! End-to-end tests: runs the h2i binary against a fake CCU and a fake InfluxDB.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_h2i");

/// State list as the CCU sends it: ISO-8859-1 encoded.
fn statelist() -> Vec<u8> {
    let xml = "<?xml version='1.0' encoding='ISO-8859-1' ?><stateList>\
        <device name='HKT-1OG-B\u{fc}ro' ise_id='2469' unreach='false'>\
          <channel name='c0' ise_id='1'>\
            <datapoint name='BidCos-RF.LEQ1200379:0.UNREACH' type='UNREACH' ise_id='2' value='false' valuetype='2' />\
            <datapoint name='BidCos-RF.LEQ1200379:0.LOWBAT' type='LOWBAT' ise_id='3' value='false' valuetype='2' />\
          </channel>\
          <channel name='c4' ise_id='4'>\
            <datapoint name='BidCos-RF.LEQ1200379:4.ACTUAL_TEMPERATURE' type='ACTUAL_TEMPERATURE' ise_id='5' value='17.100000' valuetype='4' />\
            <datapoint name='BidCos-RF.LEQ1200379:4.SET_TEMPERATURE' type='SET_TEMPERATURE' ise_id='6' value='12.000000' valuetype='4' />\
            <datapoint name='BidCos-RF.LEQ1200379:4.VALVE_STATE' type='VALVE_STATE' ise_id='7' value='0' valuetype='8' />\
          </channel>\
        </device>\
        <device name='Regenwasserpumpe' ise_id='6185'>\
          <channel name='c1' ise_id='8'>\
            <datapoint name='BidCos-RF.SEQ1233102:1.STATE' type='STATE' ise_id='9' value='true' valuetype='2' />\
          </channel>\
        </device>\
        <device name='CCU' ise_id='1012' />\
        </stateList>";
    xml.chars().map(|c| c as u32 as u8).collect()
}

/// A device name with everything that could break line protocol, TOML or a terminal.
const HOSTILE: &str = "evil x,a=b\\ \u{1b}[31mred&#10;homematic,device=fake temp=1 1";

fn hostile_statelist() -> Vec<u8> {
    format!(
        "<stateList><device name='{HOSTILE}' ise_id='1'>\
         <datapoint name='X.S&#10;[influxdb]:1.STATE' type='STATE' value='1' valuetype='8'/>\
         </device></stateList>"
    )
    .into_bytes()
}

#[derive(Debug)]
struct Request {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Minimal HTTP server: answers the given responses in order, then stops.
struct Server {
    url: String,
    requests: mpsc::Receiver<Request>,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split_whitespace().nth(1)?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// Status code, body and extra headers of a mocked HTTP response.
type Response = (u16, Vec<u8>, Vec<(&'static str, String)>);

fn serve(responses: Vec<Response>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (code, body, extra) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let Some(req) = read_request(&mut stream) else {
                return;
            };
            let _ = tx.send(req);
            let mut head = format!(
                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    Server { url, requests: rx }
}

fn ok(body: Vec<u8>) -> Response {
    (200, body, vec![])
}

fn status(code: u16, body: &str) -> Response {
    (code, body.as_bytes().to_vec(), vec![])
}

/// A port nobody listens on.
fn closed_port_url() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    url
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Temporary directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("h2i-it-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn h2i(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run h2i")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Generates a config via setup into a temporary root and adjusts it.
fn make_config(dir: &TempDir, ccu: &str, influx: &str, edits: &[(&str, &str)]) -> PathBuf {
    let root = dir.path().join("root");
    let o = h2i(&[
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--ccu",
        &format!("{ccu}/addons/xmlapi/statelist.cgi"),
    ]);
    assert!(o.status.success(), "setup failed: {}", stderr(&o));
    let path = root.join("etc/h2i/h2i.toml");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text = text.replace(
        "url = \"http://localhost:8086\"",
        &format!("url = \"{influx}\""),
    );
    for (from, to) in edits {
        assert!(text.contains(from), "config does not contain {from:?}");
        text = text.replace(from, to);
    }
    std::fs::write(&path, text).unwrap();
    path
}

const ENABLE_ALL: (&str, &str) = (
    "enabled = [\n",
    "enabled = [\n\"HKT-1OG-Büro\", \"Regenwasserpumpe\",\n",
);

// ---------------------------------------------------------------------------
// version, help

#[test]
fn version_and_help() {
    let o = h2i(&["version"]);
    assert!(o.status.success());
    assert_eq!(
        stdout(&o).trim(),
        format!("h2i {}", env!("CARGO_PKG_VERSION"))
    );
    let o = h2i(&["--version"]);
    assert!(stdout(&o).contains(env!("CARGO_PKG_VERSION")));
    let o = h2i(&[]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("Usage"));
    let o = h2i(&["--help"]);
    assert!(stdout(&o).contains("--get-devices"));
}

// ---------------------------------------------------------------------------
// get-devices

#[test]
fn get_devices_without_config() {
    let ccu = serve(vec![ok(statelist())]);
    let dir = TempDir::new();
    let o = h2i(&[
        "--get-devices",
        "--root",
        dir.path().to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.starts_with("ISE_ID"));
    assert!(!out.contains("ENABLED"), "no config, no ENABLED column");
    assert!(out.contains("HKT-1OG-Büro"));
    assert!(out.contains("temp=17.1 set_temp=12 valve=0"));
    assert!(out.contains("Regenwasserpumpe"));
    assert!(stderr(&o).contains("3 devices on"));
    assert!(!out.contains("not completely installed"));
}

#[test]
fn get_devices_with_config_shows_enabled_and_all_datapoints() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        "http://127.0.0.1:1",
        &[("enabled = [\n", "enabled = [\n\"Regenwasserpumpe\",\n")],
    );
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "-g",
        "-a",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("ENABLED"));
    let pump = out
        .lines()
        .find(|l| l.contains("Regenwasserpumpe"))
        .unwrap();
    assert!(pump.contains(" yes "), "{pump}");
    let hkt = out.lines().find(|l| l.contains("HKT-1OG-Büro")).unwrap();
    assert!(hkt.contains(" - "), "{hkt}");
    assert!(out.contains("ACTUAL_TEMPERATURE = 17.100000"));
}

#[test]
fn get_devices_needs_ccu_or_config() {
    let dir = TempDir::new();
    let o = h2i(&["get-devices", "--root", dir.path().to_str().unwrap()]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("give the CCU with --ccu"));
}

#[test]
fn get_devices_sanitizes_terminal_output() {
    let ccu = serve(vec![ok(hostile_statelist())]);
    let o = h2i(&[
        "--get-devices",
        "--no-setup",
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        !o.stdout.contains(&0x1b),
        "ANSI escape reached the terminal"
    );
    assert_eq!(
        stdout(&o).lines().count(),
        2,
        "line break from CCU data: {}",
        stdout(&o)
    );
}

// ---------------------------------------------------------------------------
// pull

#[test]
fn pull_dry_run_prints_line_protocol() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    // InfluxDB on a closed port: a dry run must not contact it.
    let cfg = make_config(&dir, &setup_ccu.url, &closed_port_url(), &[ENABLE_ALL]);
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "--dry-run",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with(
        "homematic,ccu=ccu1,device=HKT-1OG-Büro,floor=1OG,kind=HKT,room=Büro,serial=LEQ1200379 \
         unreach=0i,lowbat=0i,temp=17.1,set_temp=12,valve=0 "
    ), "{}", lines[0]);
    assert!(lines[1]
        .starts_with("homematic,ccu=ccu1,device=Regenwasserpumpe,serial=SEQ1233102 state=1i "));
    assert!(stderr(&o).contains("2 devices, 6 values"));
    assert!(stderr(&o).contains("dry run"));
}

#[test]
fn pull_v1_writes_with_basic_auth() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let influx = serve(vec![status(204, "")]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &influx.url,
        &[
            ENABLE_ALL,
            ("# username = \"h2i\"", "username = \"admin\""),
            ("# password = \"\"", "password = \"s3cr3t\""),
        ],
    );
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-v",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!stderr(&o).contains("readable by all users"));
    let req = influx
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(req.path, "/write?db=homematic&precision=s");
    assert_eq!(req.header("authorization"), Some("Basic YWRtaW46czNjcjN0"));
    assert_eq!(
        req.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(req.body.lines().count(), 2);
    assert!(
        req.body.contains("device=HKT-1OG-Büro"),
        "UTF-8 body: {}",
        req.body
    );
}

#[test]
fn pull_v2_writes_with_token() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let influx = serve(vec![status(204, "")]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &influx.url,
        &[
            ENABLE_ALL,
            ("version = 1", "version = 2"),
            ("# org = \"\"", "org = \"home\""),
            ("# bucket = \"homematic\"", "bucket = \"homematic\""),
            ("# token = \"\"", "token = \"v2token\""),
        ],
    );
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "--pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let req = influx
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req.path,
        "/api/v2/write?org=home&bucket=homematic&precision=s"
    );
    assert_eq!(req.header("authorization"), Some("Token v2token"));
}

#[test]
fn pull_v3_writes_with_bearer_token() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let influx = serve(vec![status(204, "")]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &influx.url,
        &[
            ENABLE_ALL,
            ("version = 1", "version = 3"),
            ("# token = \"\"", "token = \"apiv3_secret\""),
        ],
    );
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "-p",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stdout(&o).is_empty() && stderr(&o).is_empty(),
        "a successful run is silent"
    );
    let req = influx
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(req.path, "/api/v3/write_lp?db=homematic&precision=second");
    assert_eq!(req.header("authorization"), Some("Bearer apiv3_secret"));
}

#[test]
fn pull_hints_at_the_influxdb3_port() {
    // Version 3 with the 1.x/2.x default port: the error names port 8181.
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        "http://localhost.invalid:8086",
        &[
            ENABLE_ALL,
            ("version = 1", "version = 3"),
            ("# token = \"\"", "token = \"apiv3_secret\""),
        ],
    );
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(!o.status.success());
    let err = stderr(&o);
    assert!(err.contains("InfluxDB not reachable"), "{err}");
    assert!(err.contains("listens on port 8181 by default"), "{err}");
    assert!(!err.contains("apiv3_secret"), "{err}");
}

#[test]
fn pull_warns_about_missing_devices_and_writes_the_rest() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let influx = serve(vec![status(204, "")]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &influx.url,
        &[(
            "enabled = [\n",
            "enabled = [\n\"Regenwasserpumpe\", \"Gone\", \"CCU\",\n",
        )],
    );
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("device \"Gone\" not found on the CCU"));
    assert!(err.contains("device \"CCU\" has no datapoints"));
    let req = influx
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(req.body.lines().count(), 1);
}

#[test]
fn pull_fails_without_values() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &closed_port_url(),
        &[("enabled = [\n", "enabled = [\n\"Gone\",\n")],
    );
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("no values found"));
}

#[test]
fn pull_fails_without_config_or_devices() {
    let dir = TempDir::new();
    let o = h2i(&["pull", "--root", dir.path().to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("run \"h2i setup\" first"));

    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(&dir, &setup_ccu.url, &closed_port_url(), &[]);
    let o = h2i(&["pull", "-c", cfg.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("no devices enabled"));
}

#[test]
fn pull_reports_invalid_config() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &closed_port_url(),
        &[("measurement = ", "measurment = ")],
    );
    let o = h2i(&["pull", "-c", cfg.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("unknown field"), "{}", stderr(&o));
}

#[test]
fn pull_fails_when_ccu_fails() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(&dir, &setup_ccu.url, &closed_port_url(), &[ENABLE_ALL]);

    let ccu = serve(vec![status(500, "Internal Server Error")]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("CCU not reachable") && stderr(&o).contains("HTTP 500"),
        "{}",
        stderr(&o)
    );

    let ccu = serve(vec![ok(b"<html>login</html>".to_vec())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("not a valid state list"));

    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", closed_port_url()),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("CCU not reachable"));
}

#[test]
fn pull_fails_on_influx_errors_and_sanitizes_them() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let body = format!(
        "{{\"error\":\"partial write\u{1b}[2J{}\"}}",
        "x".repeat(5000)
    );
    let influx = serve(vec![status(400, &body)]);
    let cfg = make_config(&dir, &setup_ccu.url, &influx.url, &[ENABLE_ALL]);
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert_eq!(o.status.code(), Some(1));
    let err = stderr(&o);
    assert!(
        err.contains("InfluxDB rejected the write") && err.contains("HTTP 400"),
        "{err}"
    );
    assert!(
        !o.stderr.contains(&0x1b),
        "escape sequence from InfluxDB reached the terminal"
    );
    assert!(
        err.len() < 1000,
        "error body must be truncated, got {} bytes",
        err.len()
    );
}

#[test]
fn pull_does_not_follow_redirects_with_credentials() {
    // 301/302/303 would be followed as GET, 307/308 as POST with body.
    for code in [301u16, 302, 303, 307, 308] {
        let dir = TempDir::new();
        let setup_ccu = serve(vec![ok(statelist())]);
        let thief = serve(vec![status(204, ""), status(204, "")]);
        let influx = serve(vec![(
            code,
            vec![],
            vec![("Location", format!("{}/steal", thief.url))],
        )]);
        let cfg = make_config(
            &dir,
            &setup_ccu.url,
            &influx.url,
            &[
                ENABLE_ALL,
                ("version = 1", "version = 3"),
                ("# token = \"\"", "token = \"apiv3_secret\""),
            ],
        );
        let ccu = serve(vec![ok(statelist())]);
        let o = h2i(&[
            "pull",
            "-c",
            cfg.to_str().unwrap(),
            "--ccu",
            &format!("{}/s.cgi", ccu.url),
        ]);
        assert_eq!(
            o.status.code(),
            Some(1),
            "HTTP {code}: a redirect must not count as success"
        );
        assert!(
            stderr(&o).contains(&format!("HTTP {code}")),
            "{}",
            stderr(&o)
        );
        assert!(
            thief
                .requests
                .recv_timeout(Duration::from_millis(500))
                .is_err(),
            "HTTP {code}: request was redirected to another host"
        );
    }
}

#[test]
fn errors_do_not_leak_credentials() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &closed_port_url(),
        &[
            ENABLE_ALL,
            ("# username = \"h2i\"", "username = \"admin\""),
            ("# password = \"\"", "password = \"s3cr3t\""),
        ],
    );
    // InfluxDB not reachable.
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("InfluxDB not reachable"),
        "{}",
        stderr(&o)
    );
    assert!(
        !stderr(&o).contains("s3cr3t"),
        "password leaked: {}",
        stderr(&o)
    );

    // CCU with credentials in the URL, not reachable.
    let ccu_url = closed_port_url().replace("http://", "http://ccuuser:ccupass@");
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{ccu_url}/s.cgi"),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("http://***@127.0.0.1"),
        "{}",
        stderr(&o)
    );
    assert!(
        !stderr(&o).contains("ccupass"),
        "CCU password leaked: {}",
        stderr(&o)
    );
}

#[test]
fn pull_warns_about_world_readable_credentials() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(statelist())]);
    let influx = serve(vec![status(204, "")]);
    let cfg = make_config(
        &dir,
        &setup_ccu.url,
        &influx.url,
        &[
            ENABLE_ALL,
            ("version = 1", "version = 3"),
            ("# token = \"\"", "token = \"apiv3_secret\""),
        ],
    );
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success());
    assert!(
        stderr(&o).contains("readable by all users"),
        "{}",
        stderr(&o)
    );
}

#[test]
fn hostile_device_names_produce_valid_line_protocol() {
    let dir = TempDir::new();
    let setup_ccu = serve(vec![ok(hostile_statelist())]);
    let influx = serve(vec![status(204, "")]);
    let root = dir.path().join("root");
    let o = h2i(&[
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", setup_ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let cfg_path = root.join("etc/h2i/h2i.toml");
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    assert_eq!(
        text.lines()
            .filter(|l| l.trim_start().starts_with("[influxdb]"))
            .count(),
        1,
        "CCU data injected a section into the config"
    );
    // Enable the hostile device by uncommenting its line, as a user would.
    let text: String = text
        .lines()
        .map(|l| {
            l.strip_prefix("  # \"")
                .map_or(l.to_string(), |r| format!("  \"{r}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace(
            "url = \"http://localhost:8086\"",
            &format!("url = \"{}\"", influx.url),
        );
    std::fs::write(&cfg_path, text).unwrap();

    let ccu = serve(vec![ok(hostile_statelist())]);
    let o = h2i(&[
        "pull",
        "-c",
        cfg_path.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let req = influx
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req.body.lines().count(),
        1,
        "line break injected: {:?}",
        req.body
    );
    assert!(!req.body.contains('\u{1b}'));
    assert!(
        req.body
            .starts_with("homematic,ccu=ccu1,device=evil\\ x\\,a\\=b\\\\\\ "),
        "{:?}",
        req.body
    );
}

// ---------------------------------------------------------------------------
// setup

#[test]
fn setup_installs_files_with_safe_permissions_and_is_idempotent() {
    let dir = TempDir::new();
    let root = dir.path().join("root");
    let ccu = serve(vec![ok(statelist())]);
    let o = h2i(&[
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", ccu.url),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("1. Binary:      copied to"));
    assert!(out.contains("(3 devices listed, all commented out)"));
    assert!(
        out.contains("as user root"),
        "service user only for the real root: {out}"
    );

    let mode = |p: &str| {
        std::fs::metadata(root.join(p))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("usr/local/bin/h2i"), 0o755);
    assert_eq!(mode("etc/h2i/h2i.toml"), 0o600);
    assert_eq!(mode("etc/cron.d/h2i"), 0o644);
    assert_eq!(
        std::fs::read(root.join("usr/local/bin/h2i")).unwrap(),
        std::fs::read(BIN).unwrap()
    );
    assert!(!root.join("usr/local/bin/.h2i.new").exists());

    let config = std::fs::read_to_string(root.join("etc/h2i/h2i.toml")).unwrap();
    assert!(config.contains("database = \"homematic\""));
    assert!(config.contains("  # \"HKT-1OG-Büro\","));
    assert!(config.contains("  # \"Regenwasserpumpe\","));
    let cron = std::fs::read_to_string(root.join("etc/cron.d/h2i")).unwrap();
    assert!(cron.contains("\n#* * * * * root /usr/local/bin/h2i pull"));

    // Second run: everything stays as it is.
    std::fs::write(root.join("etc/h2i/h2i.toml"), "# edited\n").unwrap();
    let o = h2i(&[
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--ccu",
        "http://127.0.0.1:1/s.cgi",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("is up to date"));
    assert!(out.contains("exists, left unchanged"));
    assert_eq!(
        std::fs::read_to_string(root.join("etc/h2i/h2i.toml")).unwrap(),
        "# edited\n"
    );
}

#[test]
fn setup_replaces_symlink_planted_as_temp_file() {
    let dir = TempDir::new();
    let root = dir.path().join("root");
    let bin_dir = root.join("usr/local/bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let victim = dir.path().join("victim");
    std::fs::write(&victim, "important").unwrap();
    std::os::unix::fs::symlink(&victim, bin_dir.join(".h2i.new")).unwrap();

    let o = h2i(&[
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--ccu",
        "http://127.0.0.1:1/s.cgi",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "important",
        "setup wrote through a symlink"
    );
    assert!(std::fs::symlink_metadata(bin_dir.join("h2i"))
        .unwrap()
        .file_type()
        .is_file());
}

#[test]
fn setup_with_unreachable_ccu_writes_valid_config() {
    let dir = TempDir::new();
    let root = dir.path().join("root");
    let o = h2i(&[
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--ccu",
        &format!("{}/s.cgi", closed_port_url()),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("warning: CCU not reachable"));
    let cfg = root.join("etc/h2i/h2i.toml");
    let o = h2i(&["pull", "-c", cfg.to_str().unwrap()]);
    assert!(
        stderr(&o).contains("no devices enabled"),
        "config must parse: {}",
        stderr(&o)
    );
}

#[test]
fn setup_into_real_root_needs_root_privileges() {
    let uid = std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(2).map(str::to_string))
        .unwrap();
    if uid == "0" {
        eprintln!("skipped: running as root would install for real");
        return;
    }
    let o = h2i(&["setup"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("needs root privileges"));
}
