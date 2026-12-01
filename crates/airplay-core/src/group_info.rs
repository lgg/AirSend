//! Read-only HomePod group observations from the plain RTSP /info endpoint.
//! No pairing, session setup, audio, persistent credentials or packet logging.
use crate::{discovery::normalize_hardware_id, Device, DeviceKind};
use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

pub const GROUP_KEYS: &[&str] = &["gid", "pgid", "gpn", "tsid", "igl", "gcgl",
    "pgcgl", "psgid", "psgtp", "pgmid", "pgms"];
// Internal snapshot markers. They are never published as DNS-SD or serialized TXT.
pub const UNAVAILABLE: &str = "airsend-local-group-probe-unavailable";
pub const CONFLICT: &str = "airsend-local-conflicting-tsid";
pub const TXT_CONFLICT: &str = "airsend-local-conflicting-advertisement";
/// Normalized leading UUIDs from contradictory gid/pgid TXT advertisements.
pub const GROUP_ROOT_CONFLICT: &str = "airsend-local-conflicting-group-roots";
/// Raw mDNS group roots retained alongside a successful direct observation.
/// These are only negative evidence against grouping other receivers, never
/// positive evidence for the observed device's current membership.
pub const RAW_GROUP_ROOTS: &str = "airsend-local-raw-group-roots";
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const REQUEST: &[u8] = b"GET /info RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: AirPlay/950.7.1\r\nX-Apple-ProtocolVersion: 1\r\nAccept: application/x-apple-binary-plist\r\n\r\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupInfo {
    hardware_id: String,
    model: String,
    fields: HashMap<String, String>,
}

pub fn eligible(device: &Device) -> bool {
    device.available && !device.manual && device.kind == DeviceKind::HomePod
        && device.id.to_ascii_lowercase().contains("._airplay._tcp.")
        && device.hardware_id.is_some() && device.model.is_some()
        && !device.addresses.is_empty() && device.port != 0
}

/// Check the identity, endpoint and original group advertisement before using
/// an observation. A newer mDNS change invalidates the older /info result.
pub fn preferred_ip(device: &Device) -> Option<std::net::IpAddr> {
    // Stable across DNS-SD address ordering, and shared by the /info probe and
    // group connection selection. Do not silently probe a different endpoint.
    device.addresses.iter().copied().filter(|ip| ip.is_ipv4()).min()
        .or_else(|| device.addresses.iter().copied().min())
}

pub fn same_route(a: &Device, b: &Device) -> bool {
    eligible(a) && eligible(b) && same_topology(a,b)
}

pub fn same_topology(a: &Device, b: &Device) -> bool {
    a.available == b.available && a.manual == b.manual && a.kind == b.kind
        && a.id == b.id && a.hardware_id == b.hardware_id
        && a.model == b.model && a.port == b.port && a.supports_airplay2 == b.supports_airplay2
        // Treat addresses as a set, including duplicate announcements.
        && a.addresses.iter().all(|ip| b.addresses.contains(ip))
        && b.addresses.iter().all(|ip| a.addresses.contains(ip))
        && GROUP_KEYS.iter().all(|key| a.txt.get(*key) == b.txt.get(*key))
        && a.txt.get(TXT_CONFLICT) == b.txt.get(TXT_CONFLICT)
        && a.txt.get(GROUP_ROOT_CONFLICT) == b.txt.get(GROUP_ROOT_CONFLICT)
        && a.group_id == b.group_id && a.tight_sync_id == b.tight_sync_id
        && a.group_name == b.group_name && a.is_group_leader == b.is_group_leader
}

fn decode_info(body: &[u8]) -> Option<GroupInfo> {
    let value = plist::Value::from_reader(Cursor::new(body)).ok()?;
    let dict = value.as_dictionary()?;
    let raw = match dict.get("txtAirPlay")? {
        plist::Value::Data(bytes) => bytes.as_slice(),
        _ => return None,
    };
    let mut fields = HashMap::new();
    let mut pos = 0;
    while pos < raw.len() {
        let n = raw[pos] as usize;
        pos += 1;
        let item = raw.get(pos..pos.checked_add(n)?)?;
        pos += n;
        let Some(sep) = item.iter().position(|b| *b == b'=') else { continue; };
        let key = std::str::from_utf8(&item[..sep]).ok()?.to_ascii_lowercase();
        if key != "deviceid" && key != "model" && !GROUP_KEYS.contains(&key.as_str()) {
            continue;
        }
        let value = std::str::from_utf8(&item[sep + 1..]).ok()?.to_owned();
        if let Some(previous) = fields.insert(key, value.clone()) {
            if previous != value { return None; }
        }
    }
    let hardware_id = normalize_hardware_id(&fields.remove("deviceid")?)?;
    let model = fields.remove("model")?;
    if !model.starts_with("AudioAccessory") { return None; }
    Some(GroupInfo { hardware_id, model, fields })
}

impl GroupInfo {
    pub fn matches(&self, device: &Device) -> bool {
        eligible(device) && device.hardware_id.as_deref() == Some(self.hardware_id.as_str())
            && device.model.as_deref() == Some(self.model.as_str())
    }

    /// Apply only to a snapshot; never overwrite the original DNS-SD cache.
    /// A complete fresh TXT response replaces the group fields, including
    /// absent fields. If explicit TSIDs disagree, suppress pair inference.
    pub fn apply(&self, device: &mut Device) -> bool {
        if !self.matches(device) { return false; }
        // The direct response replaces membership fields for this device,
        // but must not erase a raw third-device claim that blocks another
        // locally inferred pair. Keep only the normalized leading UUIDs.
        let mut raw_roots: std::collections::BTreeSet<String> = device.txt.get(RAW_GROUP_ROOTS)
            .into_iter().flat_map(|roots| roots.split(',')).map(str::to_owned).collect();
        for claim in [device.group_id.as_ref(), device.txt.get("pgid")].into_iter().flatten() {
            if let Some(root) = claim.split('+').next()
                .and_then(|v| uuid::Uuid::parse_str(v.trim()).ok()).filter(|u| !u.is_nil()) {
                raw_roots.insert(root.to_string());
            }
        }
        if !raw_roots.is_empty() {
            device.txt.insert(RAW_GROUP_ROOTS.into(), raw_roots.into_iter().collect::<Vec<_>>().join(","));
        }
        let explicit = device.tight_sync_id.clone();
        let raw_tsid = device.txt.get("tsid").cloned();
        let direct = self.fields.get("tsid").and_then(|v| uuid::Uuid::parse_str(v.trim()).ok())
            .filter(|id| !id.is_nil()).map(|v| v.to_string());
        for key in GROUP_KEYS {
            if *key != "tsid" { device.txt.remove(*key); }
        }
        device.txt.extend(self.fields.clone());
        device.group_id = self.fields.get("gid").cloned();
        device.group_name = self.fields.get("gpn").cloned();
        device.is_group_leader = self.fields.get("igl").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let invalid_raw = raw_tsid.is_some() && explicit.is_none();
        let invalid_direct = self.fields.contains_key("tsid") && direct.is_none();
        if invalid_raw || invalid_direct || (explicit.is_some() && direct.is_some() && explicit != direct) {
            // Preserve the original and new claims, even on a second pass of
            // the resolver. Malformed explicit evidence must not become a
            // valid inferred pair after merging with another route.
            if let Some(raw) = raw_tsid { device.txt.insert("tsid".into(),raw); }
            device.txt.insert(CONFLICT.into(), direct.clone().unwrap_or_default());
            device.tight_sync_id = explicit.or(direct);
        } else {
            // Some receivers expose TSID in mDNS but omit it in /info.
            // Keep explicit discovery evidence; /info group IDs never replace it.
            device.tight_sync_id = direct.or(explicit);
        }
        true
    }
}

async fn request_info(addr: SocketAddr) -> Option<GroupInfo> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    stream.write_all(REQUEST).await.ok()?;
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            if i > MAX_HEADER { return None; }
            break i;
        }
        if data.len() > MAX_HEADER { return None; }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 { return None; }
        data.extend_from_slice(&chunk[..n]);
    };
    let header = std::str::from_utf8(&data[..end]).ok()?;
    let mut lines = header.split("\r\n");
    let mut status = lines.next()?.split_ascii_whitespace();
    if !matches!(status.next()?, "RTSP/1.0" | "HTTP/1.1") || status.next()? != "200" {
        return None;
    }
    let mut length = None;
    let mut cseq_seen = false;
    for line in lines {
        let (key, value) = line.split_once(':')?;
        // A field name is a nonempty ASCII token. Reject whitespace before
        // the colon and folded lines rather than silently ignoring a second
        // Content-Length or an alternate framing header.
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()
            || b"!#$%&'*+-.^`_|~".contains(&b)) {
            return None;
        }
        if key.eq_ignore_ascii_case("CSeq") {
            if cseq_seen || value.trim() != "1" { return None; }
            cseq_seen = true;
        }
        if key.eq_ignore_ascii_case("Transfer-Encoding") {
            // This small read-only RTSP client deliberately supports only a
            // single bounded Content-Length body, never alternate framing.
            return None;
        }
        if key.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() { return None; }
            let value = value.trim();
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) { return None; }
            length = Some(value.parse::<usize>().ok()?);
        }
    }
    let length = length?;
    if length == 0 || length > MAX_BODY { return None; }
    let mut body = data.split_off(end + 4);
    if body.len() > length { return None; }
    let received = body.len();
    body.resize(length, 0);
    stream.read_exact(&mut body[received..]).await.ok()?;
    decode_info(&body)
}

pub async fn probe(device: &Device) -> Option<GroupInfo> {
    if !eligible(device) { return None; }
    let ip = preferred_ip(device)?;
    let info = timeout(Duration::from_secs(4), request_info(SocketAddr::new(ip, device.port)))
        .await.ok().flatten()?;
    info.matches(device).then_some(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plist_body(entries: &[&str]) -> Vec<u8> {
        let mut txt = Vec::new();
        for entry in entries {
            txt.push(entry.len() as u8);
            txt.extend_from_slice(entry.as_bytes());
        }
        let mut dict = plist::Dictionary::new();
        dict.insert("txtAirPlay".into(), plist::Value::Data(txt));
        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, &dict).unwrap();
        body
    }

    fn device(port: u16) -> Device {
        Device::from_txt("speaker._airplay._tcp.local.".into(), "Example speaker".into(),
            "speaker.local.".into(), vec!["127.0.0.1".parse().unwrap()], port, HashMap::from([
                ("deviceid".into(),"02:00:00:00:00:01".into()),
                ("model".into(),"AudioAccessory5,1".into()),
                ("gid".into(),"old-group".into()), ("pgid".into(),"old-parent".into()),
                ("gpn".into(),"Old name".into()), ("igl".into(),"0".into()),
            ]))
    }

    #[test]
    fn complete_response_replaces_stale_group_fields_and_keeps_raw_snapshot() {
        let raw = device(7000);
        let mut observed = raw.clone();
        let info = decode_info(&plist_body(&["deviceid=02:00:00:00:00:01","model=AudioAccessory5,1",
            "gid=new-group","igl=1","gcgl=1","pk=not-retained"])).unwrap();
        assert!(info.apply(&mut observed));
        assert_eq!(observed.group_id.as_deref(),Some("new-group"));
        assert!(observed.is_group_leader);
        assert!(observed.group_name.is_none() && !observed.txt.contains_key("pgid"));
        assert!(!observed.txt.contains_key("pk"));
        assert_eq!(raw.group_id.as_deref(),Some("old-group"));
        assert!(!same_route(&raw,&observed));
        let mut other = raw.clone(); other.hardware_id=Some("020000000002".into());
        assert!(!info.apply(&mut other));
    }

    #[test]
    fn successful_direct_response_does_not_erase_raw_third_member_claims() {
        let root = "11111111-1111-4111-8111-111111111111";
        let parent = "22222222-2222-4222-8222-222222222222";
        let mut d = device(7000);
        d.group_id = Some(format!("{root}+malformed"));
        d.txt.insert("pgid".into(), parent.into());
        let info = decode_info(&plist_body(&["deviceid=02:00:00:00:00:01", "model=AudioAccessory5,1"])).unwrap();
        assert!(info.apply(&mut d));
        assert!(d.group_id.is_none());
        assert!(!d.txt.contains_key("pgid"));
        assert_eq!(d.txt[RAW_GROUP_ROOTS], format!("{root},{parent}"));
        // Applying again cannot silently lose the evidence.
        assert!(info.apply(&mut d));
        assert_eq!(d.txt[RAW_GROUP_ROOTS], format!("{root},{parent}"));
    }

    #[test]
    fn route_comparison_uses_address_sets_and_rejects_port_zero() {
        let mut a = device(7000);
        let mut b = a.clone();
        a.addresses.push(a.addresses[0]);
        assert!(same_route(&a, &b));
        b.addresses.push("192.0.2.10".parse().unwrap());
        assert!(!same_route(&a, &b));
        assert!(!same_route(&b, &a));
        a.port = 0;
        assert!(!eligible(&a));
        assert!(!same_route(&a, &a));
    }

    #[test]
    fn malformed_direct_tsid_cannot_be_masked_by_valid_mdns_tsid() {
        let mut d=device(7000);
        let id="11111111-1111-4111-8111-111111111111";
        d.tight_sync_id=Some(id.into());
        d.txt.insert("tsid".into(),id.into());
        let info=decode_info(&plist_body(&["deviceid=02:00:00:00:00:01","model=AudioAccessory5,1",
            "tsid=malformed"])).unwrap();
        assert!(info.apply(&mut d));
        assert!(d.txt.contains_key(CONFLICT));
        assert_eq!(d.txt.get("tsid").map(String::as_str),Some(id));
        assert!(crate::groups::resolve_stereo_routes(vec![d])[0].tight_sync_id.is_none());
    }

    #[test]
    fn rejects_conflicting_duplicate_or_wrong_model() {
        assert!(decode_info(&plist_body(&["deviceid=02:00:00:00:00:01","model=AudioAccessory5,1",
            "gid=A","GID=B"])).is_none());
        assert!(decode_info(&plist_body(&["deviceid=02:00:00:00:00:01","model=AppleTV1,1"])).is_none());
        assert!(decode_info(b"truncated").is_none());
    }

    #[tokio::test]
    async fn rejects_failed_malformed_oversized_and_truncated_info_responses() {
        let responses: &[&[u8]] = &[
            b"RTSP/1.0 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            b"RTSP/1.0 200 OK\r\n\r\n",
            b"RTSP/1.0 200 OK\r\nContent-Length: 999999999\r\n\r\n",
            b"RTSP/1.0 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello",
            b"RTSP/1.0 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\nhello",
            b"RTSP/1.0 200 OK\r\nContent-Length: 50\r\n\r\nshort",
            b"RTSP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nhello",
            b"RTSP/1.0 200 OK\r\nContent-Length: -1\r\n\r\n",
        ];
        for response in responses {
            let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port=listener.local_addr().unwrap().port();
            let response=response.to_vec();
            let server=tokio::spawn(async move {
                let (mut socket,_)=listener.accept().await.unwrap();
                let mut request=vec![0;REQUEST.len()];
                socket.read_exact(&mut request).await.unwrap();
                socket.write_all(&response).await.unwrap();
            });
            assert!(probe(&device(port)).await.is_none());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn malformed_header_framing_is_rejected_even_with_a_valid_plist() {
        let body = plist_body(&["deviceid=02:00:00:00:00:01", "model=AudioAccessory5,1", "gid=example"]);
        for extra in ["Content-Length : 10\r\n", "Transfer-Encoding : chunked\r\n",
            " Transfer-Encoding: chunked\r\n", "CSeq: 2\r\n", "CSeq: 1\r\nCSeq: 1\r\n",
            "Bad Header: value\r\n", ": value\r\n"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut response = format!("RTSP/1.0 200 OK\r\nContent-Length: {}\r\n{extra}\r\n", body.len()).into_bytes();
            response.extend_from_slice(&body);
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0; REQUEST.len()];
                socket.read_exact(&mut request).await.unwrap();
                socket.write_all(&response).await.unwrap();
            });
            assert!(probe(&device(port)).await.is_none(), "accepted {extra:?}");
            server.await.unwrap();
        }
    }

    #[test]
    fn address_preference_is_stable_and_changed_routes_invalidate_observations() {
        let mut a=device(7000);
        a.addresses=vec!["192.0.2.20".parse().unwrap(),"192.0.2.10".parse().unwrap(),
            "2001:db8::1".parse().unwrap()];
        let mut b=a.clone();
        b.addresses.reverse();
        assert_eq!(preferred_ip(&a),preferred_ip(&b));
        assert_eq!(preferred_ip(&a),Some("192.0.2.10".parse().unwrap()));
        assert!(same_route(&a,&b));
        b.port=7001;
        assert!(!same_route(&a,&b));
        b=a.clone();
        b.available=false;
        assert!(!same_route(&a,&b));
        b=a.clone();
        b.txt.insert("pgid".into(),"new-parent".into());
        assert!(!same_route(&a,&b));
    }

    #[test]
    fn malformed_txt_length_and_identity_mismatch_are_not_accepted() {
        let mut dict=plist::Dictionary::new();
        dict.insert("txtAirPlay".into(),plist::Value::Data(vec![9,b'a',b'=']));
        let mut bytes=Vec::new();
        plist::to_writer_binary(&mut bytes,&dict).unwrap();
        assert!(decode_info(&bytes).is_none());
        let info=decode_info(&plist_body(&["deviceid=02:00:00:00:00:02","model=AudioAccessory5,1","gid=example"])).unwrap();
        assert!(!info.matches(&device(7000)));
    }

    #[tokio::test]
    async fn queries_only_info_with_modern_agent_and_accepts_fragmented_body() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port=listener.local_addr().unwrap().port();
        let server=tokio::spawn(async move {
            let (mut socket,_)=listener.accept().await.unwrap();
            let mut request=vec![0;REQUEST.len()];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(request,REQUEST);
            let body=plist_body(&["deviceid=02:00:00:00:00:01","model=AudioAccessory5,1",
                "gid=example","igl=1"]);
            socket.write_all(format!("RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",body.len()).as_bytes()).await.unwrap();
            let middle=body.len()/2;
            socket.write_all(&body[..middle]).await.unwrap();
            tokio::task::yield_now().await;
            socket.write_all(&body[middle..]).await.unwrap();
        });
        let result=probe(&device(port)).await.unwrap();
        assert_eq!(result.fields.get("gid").map(String::as_str),Some("example"));
        server.await.unwrap();
    }
}
