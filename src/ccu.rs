//! Fetching and parsing the CCU state list (XML-API add-on, statelist.cgi).

use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

/// Upper limit for the downloaded state list.
const MAX_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Datapoint {
    /// Datapoint type, e.g. `ACTUAL_TEMPERATURE`.
    pub kind: String,
    pub value: String,
    /// CCU value type: 2 = bool, 4 = float, 8 = integer, 16 = enum, 20 = string.
    pub valuetype: u8,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub name: String,
    pub ise_id: String,
    /// Interface, e.g. `BidCos-RF` or `HmIP-RF`.
    pub interface: String,
    pub serial: String,
    pub datapoints: Vec<Datapoint>,
}

/// Turns a bare host name or IP into the URL of the statelist.cgi.
pub fn normalize_url(input: &str) -> String {
    let input = input.trim();
    if input.contains("://") {
        input.to_string()
    } else {
        format!(
            "http://{}/addons/xmlapi/statelist.cgi",
            input.trim_end_matches('/')
        )
    }
}

/// Hides user name and password in a URL (`http://user:pass@host/` → `http://***@host/`).
pub fn redact_url(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let rest = &url[scheme_end + 3..];
        let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        if let Some(at) = rest[..host_end].rfind('@') {
            return format!("{}://***@{}", &url[..scheme_end], &rest[at + 1..]);
        }
    }
    url.to_string()
}

/// Describes an HTTP error without the URL, which may contain credentials.
pub fn describe(error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::Status(code, response) => {
            let text = response.into_string().unwrap_or_default();
            let text: String = crate::sanitize(text.trim()).chars().take(300).collect();
            anyhow!("HTTP {code}: {text}")
        }
        ureq::Error::Transport(t) => {
            let mut text = t.kind().to_string();
            if let Some(m) = t.message() {
                text.push_str(": ");
                text.push_str(m);
            }
            if let Some(source) = std::error::Error::source(&t) {
                text.push_str(": ");
                text.push_str(&source.to_string());
            }
            anyhow!(crate::sanitize(&text))
        }
    }
}

pub fn fetch(url: &str, timeout: u64) -> Result<Vec<Device>> {
    let shown = redact_url(url);
    let response = ureq::get(url)
        .timeout(Duration::from_secs(timeout))
        .call()
        .map_err(describe)
        .with_context(|| format!("CCU not reachable: {shown}"))?;
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_SIZE)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading the response from {shown} failed"))?;
    parse(&decode(&buf)).with_context(|| format!("response from {shown} is not a valid state list"))
}

/// The CCU delivers ISO-8859-1. Latin-1 maps byte for byte onto Unicode.
pub fn decode(buf: &[u8]) -> String {
    let head = String::from_utf8_lossy(&buf[..buf.len().min(200)]).to_ascii_lowercase();
    if head.contains("iso-8859-1") || head.contains("latin1") {
        buf.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(buf).into_owned()
    }
}

/// Parses the state list. quick-xml neither loads external entities nor
/// expands entities declared in a DTD (no XXE, no "billion laughs").
pub fn parse(xml: &str) -> Result<Vec<Device>> {
    let mut reader = Reader::from_str(xml);
    let mut devices = Vec::new();
    let mut current: Option<Device> = None;
    let mut saw_root = false;
    // quick-xml does not complain about unclosed elements at the end of the
    // input, so a cut-off answer would silently lose devices.
    let mut complete = false;

    loop {
        match reader.read_event()? {
            Event::Start(ref e) if e.name().as_ref() == "stateList" => saw_root = true,
            Event::Empty(ref e) if e.name().as_ref() == "stateList" => {
                saw_root = true;
                complete = true;
            }
            Event::End(ref e) if e.name().as_ref() == "stateList" => complete = true,
            Event::Start(ref e) if e.name().as_ref() == "device" => {
                if let Some(device) = current.take() {
                    devices.push(device);
                }
                current = Some(new_device(e)?);
            }
            Event::Empty(ref e) if e.name().as_ref() == "device" => {
                devices.push(new_device(e)?);
            }
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref() == "datapoint" => {
                if let Some(device) = current.as_mut() {
                    add_datapoint(device, e)?;
                }
            }
            Event::End(ref e) if e.name().as_ref() == "device" => {
                if let Some(device) = current.take() {
                    devices.push(device);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !saw_root {
        anyhow::bail!("element <stateList> missing (is the XML-API add-on installed?)");
    }
    if !complete {
        anyhow::bail!("state list is incomplete (</stateList> missing)");
    }
    Ok(devices)
}

fn attrs(e: &BytesStart) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    for attr in e.attributes().with_checks(false) {
        let attr = attr?;
        let key = attr.key.as_ref().to_string();
        // Unknown entities (e.g. declared in a DTD) are kept literally, never expanded.
        let value = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| attr.value.to_string());
        map.insert(key, value);
    }
    Ok(map)
}

fn new_device(e: &BytesStart) -> Result<Device> {
    let mut a = attrs(e)?;
    Ok(Device {
        name: a.remove("name").unwrap_or_default(),
        ise_id: a.remove("ise_id").unwrap_or_default(),
        interface: String::new(),
        serial: String::new(),
        datapoints: Vec::new(),
    })
}

fn add_datapoint(device: &mut Device, e: &BytesStart) -> Result<()> {
    let mut a = attrs(e)?;
    let name = a.remove("name").unwrap_or_default();
    // Datapoint names look like "BidCos-RF.LEQ1209336:4.ACTUAL_TEMPERATURE".
    if device.serial.is_empty() {
        if let Some((interface, rest)) = name.split_once('.') {
            if let Some((serial, _)) = rest.split_once(':') {
                device.interface = interface.to_string();
                device.serial = serial.to_string();
            }
        }
    }
    device.datapoints.push(Datapoint {
        kind: a.remove("type").unwrap_or_default(),
        value: a.remove("value").unwrap_or_default(),
        valuetype: a.get("valuetype").and_then(|v| v.parse().ok()).unwrap_or(0),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Contains an umlaut on purpose: the CCU sends ISO-8859-1.
    const XML: &str = "<?xml version='1.0' encoding='ISO-8859-1' ?><stateList>\
        <device name='HKT-1OG-B\u{fc}ro' ise_id='2296' unreach='false'>\
        <channel name='c0' ise_id='2297'>\
        <datapoint name='BidCos-RF.LEQ1209336:0.LOWBAT' type='LOWBAT' ise_id='1' value='false' valuetype='2' />\
        </channel>\
        <channel name='c4' ise_id='2298'>\
        <datapoint name='BidCos-RF.LEQ1209336:4.ACTUAL_TEMPERATURE' type='ACTUAL_TEMPERATURE' ise_id='2' value='23.000000' valuetype='4' />\
        </channel></device>\
        <device name='Empty' ise_id='9' /></stateList>";

    #[test]
    fn parses_devices() {
        let devices = parse(XML).unwrap();
        assert_eq!(devices.len(), 2);
        let d = &devices[0];
        assert_eq!(d.name, "HKT-1OG-Büro");
        assert_eq!(d.ise_id, "2296");
        assert_eq!(d.serial, "LEQ1209336");
        assert_eq!(d.interface, "BidCos-RF");
        assert_eq!(d.datapoints.len(), 2);
        assert_eq!(d.datapoints[0].valuetype, 2);
        assert_eq!(d.datapoints[1].kind, "ACTUAL_TEMPERATURE");
        assert_eq!(d.datapoints[1].value, "23.000000");
        assert_eq!(devices[1].name, "Empty");
        assert!(devices[1].datapoints.is_empty());
    }

    #[test]
    fn parses_empty_state_list() {
        assert!(parse("<stateList></stateList>").unwrap().is_empty());
        assert!(parse("<stateList/>").unwrap().is_empty());
    }

    #[test]
    fn rejects_non_state_lists() {
        assert!(parse("").is_err());
        assert!(parse("<html><body>Login</body></html>").is_err());
        assert!(parse("not xml at all").is_err());
    }

    #[test]
    fn rejects_cut_off_state_lists() {
        let cut = &XML[..XML.find("<device name='Empty'").unwrap()];
        let err = format!("{:#}", parse(cut).unwrap_err());
        assert!(err.contains("incomplete"), "{err}");
        assert!(parse("<stateList><device name='a' ise_id='1'>").is_err());
    }

    #[test]
    fn rejects_broken_xml() {
        assert!(parse("<stateList><device name='a'></channel></stateList>").is_err());
    }

    #[test]
    fn unescapes_entities() {
        let d =
            parse("<stateList><device name='A &amp; B &lt;x&gt; &#10;n' ise_id='1'/></stateList>")
                .unwrap();
        assert_eq!(d[0].name, "A & B <x> \nn");
    }

    #[test]
    fn keeps_unknown_entities_literally() {
        let d = parse("<stateList><device name='a &nbsp; b' ise_id='1'/></stateList>").unwrap();
        assert_eq!(d[0].name, "a &nbsp; b");
    }

    #[test]
    fn does_not_expand_dtd_entities() {
        // XXE and entity expansion: the entities must not be resolved.
        let xml = "<?xml version='1.0'?>\
            <!DOCTYPE s [<!ENTITY xxe SYSTEM 'file:///etc/passwd'>\
            <!ENTITY a 'aaaaaaaaaa'><!ENTITY b '&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;'>]>\
            <stateList><device name='&xxe;&b;' ise_id='1'/></stateList>";
        let d = parse(xml).unwrap();
        assert!(!d[0].name.contains("root:"));
        assert!(!d[0].name.contains("aaaa"));
    }

    #[test]
    fn handles_datapoint_names_without_serial() {
        let d = parse(
            "<stateList><device name='x' ise_id='1'>\
             <datapoint name='odd' type='STATE' value='1' valuetype='8'/>\
             <datapoint name='A.B:1.STATE' type='STATE' value='0' valuetype='x'/>\
             </device></stateList>",
        )
        .unwrap();
        assert_eq!(d[0].serial, "B");
        assert_eq!(d[0].interface, "A");
        assert_eq!(d[0].datapoints[1].valuetype, 0);
    }

    #[test]
    fn ignores_datapoints_outside_devices() {
        let d =
            parse("<stateList><datapoint name='a' type='STATE' value='1'/></stateList>").unwrap();
        assert!(d.is_empty());
    }

    #[test]
    fn decodes_latin1_and_utf8() {
        let latin1 = b"<?xml version='1.0' encoding='ISO-8859-1' ?><a>B\xfcro</a>";
        assert!(decode(latin1).contains("Büro"));
        let utf8 = "<?xml version='1.0' encoding='UTF-8' ?><a>Büro</a>";
        assert!(decode(utf8.as_bytes()).contains("Büro"));
        assert_eq!(decode(b"\xff\xfe"), "\u{fffd}\u{fffd}");
    }

    #[test]
    fn normalizes_url() {
        assert_eq!(
            normalize_url("homematic.exnet"),
            "http://homematic.exnet/addons/xmlapi/statelist.cgi"
        );
        assert_eq!(
            normalize_url(" 192.168.1.10/ "),
            "http://192.168.1.10/addons/xmlapi/statelist.cgi"
        );
        assert_eq!(normalize_url("http://x/y.cgi"), "http://x/y.cgi");
    }

    #[test]
    fn redacts_credentials() {
        assert_eq!(redact_url("http://u:p@ccu/x?a=b"), "http://***@ccu/x?a=b");
        assert_eq!(redact_url("http://ccu/x?mail=a@b"), "http://ccu/x?mail=a@b");
        assert_eq!(redact_url("http://ccu"), "http://ccu");
        assert_eq!(redact_url("no url"), "no url");
    }
}
