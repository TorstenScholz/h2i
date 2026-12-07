//! Duty cycle of the CCU radio interfaces via XML-RPC (`listBidcosInterfaces`).
//!
//! The interface processes of the CCU answer XML-RPC on their own ports
//! (2001 = BidCos-RF, 2010 = HmIP-RF). `listBidcosInterfaces` returns one
//! struct per radio interface with, among others, `DUTY_CYCLE` in percent.

use std::io::Read;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;

/// Upper limit for an XML-RPC response.
const MAX_SIZE: u64 = 1024 * 1024;

/// Upper limit for the timeout of one XML-RPC request, so that a run with
/// several ports still ends well before the next cron run.
pub const MAX_RPC_TIMEOUT: u64 = 5;

const REQUEST: &str = "<?xml version=\"1.0\"?>\
    <methodCall><methodName>listBidcosInterfaces</methodName><params/></methodCall>";

/// One radio interface (e.g. the radio module of the CCU or a LAN gateway).
#[derive(Debug, Clone, PartialEq)]
pub struct Interface {
    /// Interface process, derived from the port, e.g. `BidCos-RF`.
    pub interface: String,
    pub address: String,
    /// `TYPE`, e.g. `CCU2` or `HMIP_CCU2`.
    pub kind: String,
    pub connected: Option<bool>,
    /// Used share of the allowed transmission time in percent.
    pub duty_cycle: Option<i64>,
}

/// Name of the interface process behind a port.
pub fn interface_name(port: u16) -> String {
    match port {
        2000 => "BidCos-Wired".into(),
        2001 => "BidCos-RF".into(),
        2010 => "HmIP-RF".into(),
        p => format!("port-{p}"),
    }
}

/// URL of the XML-RPC server on `port`, on the host of the CCU URL.
/// Credentials in the CCU URL are kept (CCU with authentication).
pub fn rpc_url(ccu_url: &str, port: u16) -> Result<String> {
    let (scheme, rest) = ccu_url
        .split_once("://")
        .ok_or_else(|| anyhow!("CCU URL without scheme"))?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let (user, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (format!("{u}@"), h),
        None => (String::new(), authority),
    };
    let host = if hostport.starts_with('[') {
        let end = hostport
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 address in the CCU URL"))?;
        &hostport[..=end]
    } else {
        hostport.split(':').next().unwrap_or_default()
    };
    if host.is_empty() {
        bail!("CCU URL without host");
    }
    Ok(format!("{scheme}://{user}{host}:{port}/"))
}

/// Calls `listBidcosInterfaces` on `port` of the CCU.
pub fn fetch(ccu_url: &str, port: u16, timeout: u64) -> Result<Vec<Interface>> {
    let url = rpc_url(ccu_url, port)?;
    let shown = crate::ccu::redact_url(&url);
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(timeout.clamp(1, MAX_RPC_TIMEOUT)))
        .build();
    let response = match agent
        .post(&url)
        .set("Content-Type", "text/xml")
        .send_string(REQUEST)
    {
        Ok(r) if r.status() < 300 => r,
        Ok(r) => bail!(
            "XML-RPC {shown} answered with HTTP {} (redirects are not followed)",
            r.status()
        ),
        Err(e) => {
            return Err(crate::ccu::describe(e))
                .with_context(|| format!("XML-RPC not reachable: {shown}"))
        }
    };
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_SIZE)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading the response from {shown} failed"))?;
    parse(&crate::ccu::decode(&buf), &interface_name(port))
        .with_context(|| format!("invalid XML-RPC response from {shown}"))
}

/// Parses the response of `listBidcosInterfaces`: an array of structs with
/// scalar members. A `<fault>` becomes an error with the fault string.
pub fn parse(xml: &str, interface: &str) -> Result<Vec<Interface>> {
    let mut reader = Reader::from_str(xml);
    let mut structs: Vec<Vec<(String, String)>> = Vec::new();
    let mut members: Vec<(String, String)> = Vec::new();
    let (mut name, mut value) = (String::new(), String::new());
    let (mut in_member, mut in_name) = (false, false);
    let (mut saw_response, mut fault) = (false, false);
    // quick-xml does not complain about unclosed elements at the end of the
    // input, so a cut-off answer would silently look like "no interfaces".
    let mut complete = false;

    loop {
        let text = match reader.read_event()? {
            Event::Start(e) => {
                match e.name().as_ref() {
                    "methodResponse" => saw_response = true,
                    "fault" => fault = true,
                    "struct" => members.clear(),
                    "member" => {
                        in_member = true;
                        name.clear();
                        value.clear();
                    }
                    "name" => in_name = true,
                    _ => {}
                }
                continue;
            }
            Event::End(e) => {
                match e.name().as_ref() {
                    "name" => in_name = false,
                    "member" => {
                        in_member = false;
                        members.push((name.trim().to_string(), value.trim().to_string()));
                    }
                    "struct" => structs.push(std::mem::take(&mut members)),
                    "methodResponse" => complete = true,
                    _ => {}
                }
                continue;
            }
            Event::Text(t) => t.xml10_content().into_owned(),
            Event::CData(t) => t.into_inner().into_owned(),
            Event::GeneralRef(r) => {
                if let Some(c) = r.resolve_char_ref()? {
                    c.to_string()
                } else {
                    match r.xml10_content().as_ref() {
                        "amp" => "&".into(),
                        "lt" => "<".into(),
                        "gt" => ">".into(),
                        "quot" => "\"".into(),
                        "apos" => "'".into(),
                        // Unknown entities stay literal, never expanded.
                        other => format!("&{other};"),
                    }
                }
            }
            Event::Eof => break,
            _ => continue,
        };
        if in_name {
            name.push_str(&text);
        } else if in_member {
            value.push_str(&text);
        }
    }

    if !saw_response {
        bail!("element <methodResponse> missing");
    }
    if !complete {
        bail!("response is incomplete (</methodResponse> missing)");
    }
    if fault {
        let get = |key: &str| {
            structs
                .iter()
                .flatten()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        bail!(
            "XML-RPC fault {}: {}",
            get("faultCode"),
            crate::sanitize(&get("faultString"))
        );
    }
    Ok(structs
        .into_iter()
        .map(|members| {
            let get = |key: &str| {
                members
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            };
            Interface {
                interface: interface.to_string(),
                address: get("ADDRESS").unwrap_or_default().to_string(),
                kind: get("TYPE").unwrap_or_default().to_string(),
                connected: get("CONNECTED").and_then(parse_bool),
                duty_cycle: get("DUTY_CYCLE").and_then(|v| v.parse().ok()),
            }
        })
        .collect())
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answer of the BidCos-RF process of a CCU3 (port 2001), as captured.
    pub const BIDCOS: &str = "<?xml version=\"1.0\" encoding=\"iso-8859-1\"?>\n\
        <methodResponse><params><param>\n\
        \t<value><array><data><value><struct>\
        <member><name>ADDRESS</name><value>NEQ0230214</value></member>\
        <member><name>CONNECTED</name><value><boolean>1</boolean></value></member>\
        <member><name>DEFAULT</name><value><boolean>1</boolean></value></member>\
        <member><name>DESCRIPTION</name><value></value></member>\
        <member><name>DUTY_CYCLE</name><value><i4>10</i4></value></member>\
        <member><name>FIRMWARE_VERSION</name><value>2.8.6</value></member>\
        <member><name>TYPE</name><value>CCU2</value></member>\
        </struct></value></data></array></value>\n\
        </param></params></methodResponse>\n";

    /// Answer of the HmIP-RF process (port 2010), as captured.
    pub const HMIP: &str =
        "<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><methodResponse><params><param>\
        <value><array><data><value><struct>\
        <member><name>ADDRESS</name><value>3014F711A061A7D5698CEB46</value></member>\
        <member><name>DESCRIPTION</name><value>HMIP_CCU2 3014F711A061A7D5698CEB46</value></member>\
        <member><name>CONNECTED</name><value><boolean>1</boolean></value></member>\
        <member><name>DEFAULT</name><value><boolean>1</boolean></value></member>\
        <member><name>TYPE</name><value>HMIP_CCU2</value></member>\
        <member><name>FIRMWARE_VERSION</name><value>2.8.6</value></member>\
        <member><name>DUTY_CYCLE</name><value><i4>11</i4></value></member>\
        </struct></value></data></array></value></param></params></methodResponse>";

    #[test]
    fn parses_bidcos_answer() {
        let i = parse(BIDCOS, "BidCos-RF").unwrap();
        assert_eq!(
            i,
            vec![Interface {
                interface: "BidCos-RF".into(),
                address: "NEQ0230214".into(),
                kind: "CCU2".into(),
                connected: Some(true),
                duty_cycle: Some(10),
            }]
        );
    }

    #[test]
    fn parses_hmip_answer() {
        let i = parse(HMIP, "HmIP-RF").unwrap();
        assert_eq!(i.len(), 1);
        assert_eq!(i[0].address, "3014F711A061A7D5698CEB46");
        assert_eq!(i[0].kind, "HMIP_CCU2");
        assert_eq!(i[0].duty_cycle, Some(11));
    }

    #[test]
    fn parses_several_interfaces_and_int_variants() {
        let xml = "<methodResponse><params><param><value><array><data>\
            <value><struct><member><name>ADDRESS</name><value><string>A</string></value></member>\
            <member><name>DUTY_CYCLE</name><value><int>3</int></value></member>\
            <member><name>CONNECTED</name><value><boolean>0</boolean></value></member></struct></value>\
            <value><struct><member><name>ADDRESS</name><value>B</value></member>\
            <member><name>DUTY_CYCLE</name><value><i4>x</i4></value></member></struct></value>\
            </data></array></value></param></params></methodResponse>";
        let i = parse(xml, "BidCos-RF").unwrap();
        assert_eq!(i.len(), 2);
        assert_eq!((i[0].address.as_str(), i[0].duty_cycle), ("A", Some(3)));
        assert_eq!(i[0].connected, Some(false));
        assert_eq!((i[1].address.as_str(), i[1].duty_cycle), ("B", None));
        assert_eq!(i[1].connected, None);
    }

    #[test]
    fn empty_array_means_no_interfaces() {
        let xml = "<methodResponse><params><param><value><array><data></data></array>\
                   </value></param></params></methodResponse>";
        assert!(parse(xml, "x").unwrap().is_empty());
    }

    #[test]
    fn reports_faults() {
        let xml = "<?xml version=\"1.0\" encoding=\"iso-8859-1\"?>\n<methodResponse><fault>\n\
            \t<value><struct><member><name>faultCode</name><value><i4>-1</i4></value></member>\
            <member><name>faultString</name><value>noSuchMethod: unknown method name</value></member>\
            </struct></value>\n</fault></methodResponse>";
        let err = format!("{:#}", parse(xml, "x").unwrap_err());
        assert_eq!(err, "XML-RPC fault -1: noSuchMethod: unknown method name");
    }

    #[test]
    fn fault_text_is_sanitized() {
        let xml = "<methodResponse><fault><value><struct>\
            <member><name>faultString</name><value>a&#27;[31mb&#10;c</value></member>\
            </struct></value></fault></methodResponse>";
        let err = format!("{:#}", parse(xml, "x").unwrap_err());
        assert!(!err.contains('\u{1b}') && !err.contains('\n'), "{err:?}");
    }

    #[test]
    fn rejects_cut_off_answers() {
        // Cut at element boundaries: syntactically fine, but incomplete.
        for marker in ["</struct>", "</array>", "</methodResponse>"] {
            let end = BIDCOS.find(marker).unwrap();
            let err = format!("{:#}", parse(&BIDCOS[..end], "x").unwrap_err());
            assert!(err.contains("incomplete"), "{marker}: {err}");
        }
        // Cut in the middle of a tag.
        assert!(parse(&BIDCOS[..BIDCOS.len() / 2], "x").is_err());
    }

    #[test]
    fn rejects_other_documents() {
        assert!(parse("", "x").is_err());
        assert!(parse("<html><body>Login</body></html>", "x").is_err());
        assert!(parse("<methodResponse><params></value></methodResponse>", "x").is_err());
    }

    #[test]
    fn resolves_entities_but_never_expands_dtd_entities() {
        let xml = "<?xml version='1.0'?><!DOCTYPE m [<!ENTITY xxe SYSTEM 'file:///etc/passwd'>]>\
            <methodResponse><params><param><value><array><data><value><struct>\
            <member><name>ADDRESS</name><value>a&amp;b&#65;&xxe;</value></member>\
            </struct></value></data></array></value></param></params></methodResponse>";
        let i = parse(xml, "x").unwrap();
        assert_eq!(i[0].address, "a&bA&xxe;");
    }

    #[test]
    fn builds_rpc_urls() {
        let u = |url, port| rpc_url(url, port).unwrap();
        assert_eq!(
            u("http://homematic/addons/xmlapi/statelist.cgi", 2001),
            "http://homematic:2001/"
        );
        assert_eq!(u("http://10.0.0.5:80/x", 2010), "http://10.0.0.5:2010/");
        assert_eq!(
            u("http://admin:pw@ccu/x", 2001),
            "http://admin:pw@ccu:2001/"
        );
        assert_eq!(u("http://[fd00::5]:8080/x", 2010), "http://[fd00::5]:2010/");
        assert_eq!(u("http://ccu?x=a@b", 2001), "http://ccu:2001/");
        assert!(rpc_url("ccu", 2001).is_err());
        assert!(rpc_url("http:///x", 2001).is_err());
        assert!(rpc_url("http://[fd00::5/x", 2001).is_err());
    }

    #[test]
    fn names_interfaces_by_port() {
        assert_eq!(interface_name(2001), "BidCos-RF");
        assert_eq!(interface_name(2010), "HmIP-RF");
        assert_eq!(interface_name(2000), "BidCos-Wired");
        assert_eq!(interface_name(9292), "port-9292");
    }
}
