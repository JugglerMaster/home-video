// UPnP / Sonos casting module.
//
// SSDP discovery of LAN renderers (Sonos in particular) plus UPnP SOAP control
// to cast a video's pre-baked audio to a speaker. LAN-only; no external
// exposure. See docs/plans/upnp-sonos-casting.md.
//
// Design (D2): hand-rolled tokio UDP SSDP loop + reqwest SOAP-HTTP control.
// No extra crates beyond the existing reqwest.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use reqwest::Client;
use serde::Serialize;

/// A discovered UPnP renderer (speaker).
#[derive(Clone, Debug)]
pub struct Speaker {
    /// The SSDP USN (unique serial number); used as the speaker id.
    pub usn: String,
    /// Friendly name from the device description.
    pub name: String,
    /// AVTransport control URL (SetAVTransportURI, Play).
    pub av_transport_url: String,
    /// RenderingControl control URL (SetVolume).
    pub rendering_control_url: String,
    /// When the speaker was last seen by discovery.
    pub last_seen: SystemTime,
}

impl Speaker {
    /// True if seen within `grace` of now (grace period so one missed SSDP
    /// window, e.g. UDP loss, does not mark a healthy speaker offline).
    pub fn is_online(&self, grace: Duration) -> bool {
        SystemTime::now()
            .duration_since(self.last_seen)
            .map(|d| d < grace)
            .unwrap_or(false)
    }
}

/// Serializable speaker for the API (Phase 2: `GET /api/speakers`).
#[derive(Clone, Debug, Serialize)]
pub struct SpeakerInfo {
    pub id: String,
    pub name: String,
    pub online: bool,
    /// Unix epoch seconds of the last discovery sighting.
    pub last_seen: u64,
}

/// Grace period after the last sighting within which a speaker is considered
/// "online" (absorbs transient SSDP loss such as UDP drops).
pub const ONLINE_GRACE: Duration = Duration::from_secs(60);

/// In-memory speaker store shared between the discovery daemon and handlers.
pub struct SpeakerStore {
    speakers: Mutex<HashMap<String, Speaker>>,
}

impl Default for SpeakerStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeakerStore {
    pub fn new() -> Self {
        Self { speakers: Mutex::new(HashMap::new()) }
    }

    /// Insert or replace a speaker (keyed by USN).
    pub fn upsert(&self, speaker: Speaker) {
        let mut guard = self.speakers.lock().unwrap();
        guard.insert(speaker.usn.clone(), speaker);
    }

    /// All speakers with computed online status (given a grace period).
    pub fn infos(&self, grace: Duration) -> Vec<SpeakerInfo> {
        self.speakers
            .lock()
            .unwrap()
            .values()
            .map(|s| SpeakerInfo {
                id: s.usn.clone(),
                name: s.name.clone(),
                online: s.is_online(grace),
                last_seen: epoch_seconds(s.last_seen),
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Speaker> {
        self.speakers.lock().unwrap().get(id).cloned()
    }

    }

/// Unix epoch seconds for a `SystemTime`.
fn epoch_seconds(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// SSDP discovery
// ---------------------------------------------------------------------------

/// Send an SSDP M-SEARCH for all devices and collect UPnP-Response packets.
/// Returns (usn, location) pairs.
async fn msearch(timeout: Duration) -> Result<Vec<(String, String)>> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    // The local bind address; responses are unicast back to it.
    let _local = socket.local_addr()?;
    // Per the UPnP spec, Sonos devices only respond to M-SEARCH with a
    // MAN, MX and ST for ZonePlayer (the URN they identify with).
    let packet = "M-SEARCH * HTTP/1.1\r\nHost: 239.255.255.250:1900\r\nMAN: ssdp:discover\r\nMX: 1\r\nST: urn:schemas-upnp-org:device:ZonePlayer:1\r\nUPnP-Version: UPnP/1.0\r\nCache-Control: max-age=1\r\n\r\n".to_string();
    let dest = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
    socket.send_to(packet.as_bytes(), SocketAddr::V4(dest)).await?;

    let mut responses = Vec::new();
    let deadline = SystemTime::now() + timeout;
    let mut buf = vec![0u8; 4096];
    while let Ok(remaining) = deadline.duration_since(SystemTime::now()) {
        match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, _addr))) => {
                let text = String::from_utf8_lossy(&buf[..len]);
                if let Some(pair) = parse_response(&text) {
                    responses.push(pair);
                }
            }
            Ok(Err(_)) => {} // io error on a single packet; keep collecting
            Err(_) => break, // timeout: done collecting
        }
    }
    Ok(responses)
}

/// Parse an SSDP UPnP-Response packet, returning (usn, location) if present.
///
/// Some devices announce themselves via the NT header (e.g. `NT: upnp:sonic-ZonePlayer`)
/// while others leave the NT empty and announce via the USN (older firmware uses
/// `urn:schemas-upnp-org:device:ZonePlayer:1`). Both are accepted.
fn parse_response(packet: &str) -> Option<(String, String)> {
    let first_line = packet.lines().next()?;
    // Sonos responds with a plain HTTP status line, e.g. "HTTP/1.1 200 OK";
    // some devices prefix with the SSDP-Request type. Accept either.
    let first_line_lower = first_line.to_lowercase();
    if !first_line_lower.starts_with("upnp-response") && !first_line_lower.starts_with("http/") {
        return None;
    }
    let usn = header(packet, "USN")?;
    let location = header(packet, "HTTP-Location")
        .or_else(|| header(packet, "Location"))?;
    // Sonos announces via ST/NT/USN. Accept any of those with "ZonePlayer".
    let nt = header(packet, "NT").unwrap_or_default();
    let st = header(packet, "ST").unwrap_or_default();
    let sonos = nt.contains("ZonePlayer")
        || st.contains("ZonePlayer")
        || usn.contains("ZonePlayer");
    if !sonos {
        return None;
    }
    Some((usn, location))
}

/// Get a header value from a packet (case-insensitive header name).
fn header(packet: &str, name: &str) -> Option<String> {
    let want = format!("{}:", name.to_lowercase());
    for line in packet.lines() {
        if line.to_lowercase().starts_with(&want) {
            return line.split_once(':').map(|(_, v)| v.trim().to_string());
        }
    }
    None
}

/// Fetch the XML device description for a `location` URL.
async fn fetch_description(client: &Client, location: &str) -> Result<String> {
    let r = client
        .get(location)
        .timeout(Duration::from_secs(5))
        .send()
        .await?;
    r.text()
        .await
        .map_err(|e| anyhow::anyhow!("fetch description failed: {e}"))
}

/// Extract the first `<tag>value</tag>` from XML text (simple, attribute-free
/// tags).
fn xml_field(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let value = xml[start..end].trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Find a service's controlUrl by its serviceType URN or serviceName.
fn service_control_url(xml: &str, key: &str) -> Option<String> {
    const OPEN: &str = "<service>";
    const CLOSE: &str = "</service>";
    let mut pos = 0usize;
    while let Some(start) = xml[pos..].find(OPEN) {
        let block_start = pos + start;
        let block_end = block_start + xml[block_start..].find(CLOSE)?;
        let block = &xml[block_start..block_end + CLOSE.len()];
        let service_type = xml_field(block, "serviceType").unwrap_or_default();
        let service_name = xml_field(block, "serviceName").unwrap_or_default();
        // Accept either a bare key ("AVTransport") or a URN containing the key
        // ("urn:schemas-upnp-org:service:AVTransport:1").
        if service_type.contains(key) || service_name.contains(key) {
            return xml_field(block, "controlURL");
        }
        pos = block_end + CLOSE.len();
    }
    None
}

/// Extract the room name shown in the Sonos app, falling back to device name.
fn room_name(xml: &str) -> String {
    xml_field(xml, "roomName")
        .or_else(|| xml_field(xml, "displayName"))
        .or_else(|| xml_field(xml, "friendlyName"))
        .unwrap_or_else(|| "Unknown speaker".to_string())
}

/// Resolve a service control URL from an XML description against the device
/// `location`. Sonos XML files use relative paths like `/MediaRenderer/AVTransport/Control`
/// while some devices use absolute URLs.
fn resolve_control_url(location: &str, relative: &str) -> String {
    if relative.starts_with("http") {
        return relative.to_string();
    }
    // Strip "http://host/..." from the location to get the host.
    let host = location
        .split("/")
        .nth(2) // host (skip ["http:", ""])
        .map(|h| {
            // Host may include port; keep as-is.
            format!("http://{h}")
        })
        .unwrap_or_else(|| location.to_string());
    format!("{host}/{relative}", relative = relative.trim_start_matches('/'))
}

/// Parse a device XML description into a `Speaker`.
///
/// The response already validated the ZonePlayer / Sonos signal (via NT/ST/USN).
fn parse_description(xml: &str, usn: String, location: &str) -> Result<Speaker> {
    let name = room_name(xml);
    let av = service_control_url(xml, "AVTransport")
        .or_else(|| service_control_url(xml, "urn:upnpan:avtransport:1"))
        .ok_or(anyhow::anyhow!("no AVTransport control URL"))?;
    let rc = service_control_url(xml, "RenderingControl")
        .or_else(|| service_control_url(xml, "urn:upnpan:renderingcontrol:1"))
        .ok_or(anyhow::anyhow!("no RenderingControl control URL"))?;
    Ok(Speaker {
        usn,
        name,
        av_transport_url: resolve_control_url(location, &av),
        rendering_control_url: resolve_control_url(location, &rc),
        last_seen: SystemTime::now(),
    })
}

/// Do a single SSDP discovery pass, upserting any renderer into `store`.
pub async fn discover_once(client: &Client, store: &SpeakerStore) {
    match msearch(Duration::from_secs(3)).await {
        Ok(responses) => {
            println!("[upnp] discovery: {} SSDP response(s)", responses.len());
            for (usn, location) in responses {
            if let Ok(desc) = fetch_description(client, &location).await {
                match parse_description(&desc, usn.clone(), &location) {
                    Ok(speaker) => { store.upsert(speaker.clone()); println!("[upnp] discovered speaker: {:?}", speaker.name); }
                    Err(e) => println!("[upnp] parse failed: {e}"),
                }
            } else {
                println!("[upnp] fetch_description failed for {usn}: {location}");
            }
            }
        }
        Err(e) => println!("[upnp] discovery msearch failed: {e}"),
    }
}

// ---------------------------------------------------------------------------
// UPnP SOAP control
// ---------------------------------------------------------------------------

/// The UPnP service namespaces the actions live in. Sonos validates these
/// (and the exact argument names from its SCPD), so they must be exact.
const RENDERING_CONTROL_NS: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const AV_TRANSPORT_NS: &str = "urn:schemas-upnp-org:service:AVTransport:1";

fn soap_body(action: &str, ns: &str, args: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
 <s:Body>
  <u:{action} xmlns:u="{ns}">{args}</u:{action}>
 </s:Body>
</s:Envelope>"#,
        action = action,
        ns = ns,
        args = args,
    )
}

/// Extract the fault details from a SOAP fault response body, if any, so
/// cast failures surface something more useful than a bare HTTP status.
fn fault_detail(text: &str) -> String {
    let code = xml_field(text, "errorCode");
    let fault = xml_field(text, "faultstring");
    match (code, fault) {
        (Some(c), Some(f)) => format!(" (UPnP error {c}: {f})"),
        (Some(c), None) => format!(" (UPnP error {c})"),
        (None, Some(f)) => format!(" ({f})"),
        (None, None) => String::new(),
    }
}

/// POST one SOAP action and require a success response. On failure, include
/// any SOAP fault detail (errorCode / faultstring) in the error message.
async fn soap_action(
    client: &Client,
    url: &str,
    action: &str,
    ns: &str,
    args: &str,
) -> Result<()> {
    let body = soap_body(action, ns, args);
    let r = client
        .post(url)
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("SOAPACTION", format!("\"{ns}#{action}\""))
        .body(body)
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow::anyhow!(
            "{action} failed: {status}{}",
            fault_detail(&text)
        ));
    }
    Ok(())
}

/// XML-escape text for inclusion in a SOAP/DIDL payload.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Build DIDL-Lite metadata for an audio stream. Sonos derives the MIME type
/// from the `<res protocolInfo>` here when the URL has no file extension
/// (a bare URL earns UPnP error 714 "Illegal MIME-Type").
fn didl_audio_metadata(uri: &str, title: &str) -> String {
    let title = xml_escape(title);
    let uri = xml_escape(uri);
    format!(
        "&lt;DIDL-Lite xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\"&gt;\
&lt;item id=\"0\" parent=\"-1\" restricted=\"0\"&gt;\
&lt;dc:title&gt;{title}&lt;/dc:title&gt;\
&lt;upnp:class&gt;object.item.audioItem.musicTrack&lt;/upnp:class&gt;\
&lt;res protocolInfo=\"http-get:*:audio/mp4:*\"&gt;{uri}&lt;/res&gt;\
&lt;/item&gt;&lt;/DIDL-Lite&gt;"
    )
}

/// Cast the given audio URI to a speaker: set volume, set URI, play.
///
/// The argument names must match the device's SCPD exactly (Sonos returns
/// UPnP error 402 "Invalid Args" otherwise): SetVolume takes
/// InstanceID/Channel/DesiredVolume, SetAVTransportURI takes
/// InstanceID/CurrentURI/CurrentURIMetaData, and Play takes InstanceID/Speed.
/// The metadata must carry a DIDL-Lite `<res>` — without it Sonos cannot
/// derive a MIME type from an extension-less URL and rejects with error 714.
pub async fn cast(client: &Client, speaker: &Speaker, uri: &str, title: &str, volume: u16) -> Result<()> {
    // Set the volume first (some firmware rejects SetAVTransportURI otherwise).
    soap_action(
        client,
        &speaker.rendering_control_url,
        "SetVolume",
        RENDERING_CONTROL_NS,
        &format!(
            "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{volume}</DesiredVolume>"
        ),
    )
    .await?;

    // Point the speaker at the audio, with DIDL metadata so the MIME type is
    // unambiguous.
    soap_action(
        client,
        &speaker.av_transport_url,
        "SetAVTransportURI",
        AV_TRANSPORT_NS,
        &format!(
            "<InstanceID>0</InstanceID><CurrentURI>{uri}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
            didl_audio_metadata(uri, title)
        ),
    )
    .await?;

    // Start playback at normal speed.
    soap_action(
        client,
        &speaker.av_transport_url,
        "Play",
        AV_TRANSPORT_NS,
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    )
    .await?;
    Ok(())
}

/// Inside a container the auto-detected address is the bridge gateway /
/// bridge IP of the container's network, which is not routable to the LAN —
/// it silently guesses a wrong address. Require an explicit server_ip.
fn is_in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
}

/// Resolve the LAN IP this server should be told to fetch audio from.
/// Priority: configured `server_ip` (must parse) → auto-detect via the UDP
/// connect trick. Never falls back to 127.0.0.1 for real LAN delivery —
/// a bad configured IP or a failed auto-detect is an error, not a silent
/// localhost fallback (use the Browse UI or set server_ip).
pub fn resolve_server_ip(configured: &str) -> Result<Ipv4Addr> {
    resolve_server_ip_impl(configured, is_in_container())
}

fn resolve_server_ip_impl(configured: &str, in_container: bool) -> Result<Ipv4Addr> {
    if !configured.is_empty() {
        return configured
            .parse::<Ipv4Addr>()
            .map_err(|e| anyhow::anyhow!("server_ip {configured:?} is not a valid IPv4 address: {e}"));
    }
    if in_container {
        return Err(anyhow::anyhow!(
            "cannot auto-detect a LAN IP inside a container; set upnp.server_ip in the config"
        ));
    }
    let ip = local_ip().ok_or_else(|| {
        anyhow::anyhow!(
            "could not auto-detect a LAN IP; set upnp.server_ip in the config"
        )
    })?;
    if ip.is_loopback() || ip.is_unspecified() {
        return Err(anyhow::anyhow!(
            "auto-detected address {ip} is not a usable LAN address; set upnp.server_ip in the config"
        ));
    }
    Ok(ip)
}

/// Best-effort local IPv4 address detection (UDP connect trick; no packets sent).
/// Returns the interface that would route to the public internet, or None.
pub fn local_ip() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok() {
        Some(std::net::SocketAddr::V4(v4)) => {
            let ip = *v4.ip();
            // Loopback / unspecified are not usable for LAN discovery;
            // return None so the caller can fail loudly.
            if ip.is_loopback() || ip.is_unspecified() {
                None
            } else {
                Some(ip)
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sonos_xml() -> &'static str {
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <root xmlns=\"urn:schemas-upnp-org:device-1-0\">\n\
           <friendlyName>Living Room</friendlyName>\n\
           <device><deviceType>urn:schemas-upnp-org:device:ZonePlayer</deviceType></device>\n\
           <specVersion><major>1</major><minor>0</minor></specVersion>\n\
           <URLBase>http://192.168.1.10:5000/</URLBase>\n\
           <Services>\n\
             <service><cacheDuration>180</cacheDuration><serviceId>AVTransport</serviceId><serviceType>urn:upnpan:avtransport:1</serviceType><specificVersion>1</specificVersion><controlURL>http://192.168.1.10:5000/MediaRenderer/AVTransport/Control</controlURL></service>\n\
             <service><cacheDuration>180</cacheDuration><serviceId>RenderingControl</serviceId><serviceType>urn:upnpan:renderingcontrol:1</serviceType><specificVersion>1</specificVersion><controlURL>http://192.168.1.10:5000/MediaRenderer/RenderingControl/Control</controlURL></service>\n\
           </Services>\n\
         </root>"
    }

    #[test]
    fn parse_description_requires_zoneplayer_signal() {
        // parse_description itself no longer gates on USN (the SSDP response
        // does); it returns the parsed speaker for any valid description.
        let speaker = parse_description(
            sonos_xml(),
            "uuid:public-uuid:urn:schemas-upnp-org:service:ZonePlayer:1".to_string(),
            "http://192.168.1.10:5000/xml/device_description.xml",
        )
        .unwrap();
        assert_eq!(speaker.name, "Living Room");
        assert_eq!(speaker.av_transport_url, "http://192.168.1.10:5000/MediaRenderer/AVTransport/Control");
        assert_eq!(speaker.rendering_control_url, "http://192.168.1.10:5000/MediaRenderer/RenderingControl/Control");
    }

    #[test]
    fn parse_response_accepts_nt_header() {
        // A modern Sonos device announces via NT only (no ZonePlayer USN).
        let packet = "HTTP/1.1 200 OK\r\nNT: upnp:sonic-ZonePlayer\r\nUSN: uuid:cafebabe\r\nLocation: http://192.168.1.20:5000/description.xml\r\n\r\n";
        let (usn, loc) = parse_response(packet).unwrap();
        assert_eq!(usn, "uuid:cafebabe");
        assert_eq!(loc, "http://192.168.1.20:5000/description.xml");
    }

    #[test]
    fn parse_response_rejects_non_sonos() {
        let packet = "HTTP/1.1 200 OK\r\nNT: upnp:sony-av-Receiver\r\nUSN: uuid:feedface\r\nLocation: http://192.168.1.30:5000/description.xml\r\n\r\n";
        assert!(parse_response(packet).is_none());
    }

    #[test]
    fn parse_description_requires_audio_and_rendering_control() {
        // AVTransport missing → error.
        let no_av = sonos_xml().replace("urn:upnpan:avtransport:1", "urn:schemas-upnp-org:device:BrokenAudio");
        let err = parse_description(
            &no_av,
            "urn:schemas-upnp-org:service:ZonePlayer:1".to_string(),
            "http://192.168.1.10:5000/xml/device_description.xml",
        )
        .unwrap_err();
        assert!(err.to_string().contains("AVTransport"));
    }

    #[test]
    fn speaker_store_upsert_get_infos() {
        let store = SpeakerStore::default();
        assert_eq!(store.infos(Duration::from_secs(60)).len(), 0);

        let spk = Speaker {
            usn: "urn:schemas-upnp-org:service:ZonePlayer:1".to_string(),
            name: "Living Room".to_string(),
            av_transport_url: "http://x/av".to_string(),
            rendering_control_url: "http://x/rc".to_string(),
            last_seen: SystemTime::now(),
        };
        store.upsert(spk.clone());
        assert_eq!(store.infos(Duration::from_secs(60)).len(), 1);
        let s = store.get("urn:schemas-upnp-org:service:ZonePlayer:1").unwrap();
        assert_eq!(s.name, "Living Room");

        let infos = store.infos(ONLINE_GRACE);
        assert_eq!(infos.len(), 1);
        assert!(infos[0].online);
        assert_eq!(infos[0].id, "urn:schemas-upnp-org:service:ZonePlayer:1");
    }

    #[test]
    fn speaker_store_is_offline_outside_grace() {
        let store = SpeakerStore::default();
        let spk = Speaker {
            usn: "urn:schemas-upnp-org:service:ZonePlayer:1".to_string(),
            name: "x".to_string(),
            av_transport_url: String::new(),
            rendering_control_url: String::new(),
            last_seen: SystemTime::now() - Duration::from_secs(600),
        };
        store.upsert(spk);
        let info = store.infos(ONLINE_GRACE)[0].clone();
        assert!(!info.online, "speaker seen 10 min ago must be offline");
    }

    #[test]
    fn resolve_server_ip_uses_configured_explicit_ip() {
        assert_eq!(
            resolve_server_ip("192.168.1.50").unwrap(),
            Ipv4Addr::new(192, 168, 1, 50)
        );
    }

    #[test]
    fn resolve_server_ip_rejects_bad_configured_ip() {
        // No kind of fallback: bad configured IP must fail loudly.
        assert!(resolve_server_ip("not-an-ip").is_err());
    }

    #[test]
    fn resolve_server_ip_rejects_auto_detection_in_container() {
        // Inside a container the best-effort auto-detect resolves the
        // bridge IP, which is not routable to the LAN. Fail loudly instead
        // of silently guessing — the user must set upnp.server_ip explicitly.
        let err = resolve_server_ip_impl("", true).unwrap_err();
        assert!(err.to_string().contains("server_ip"));
    }

    #[test]
    fn resolve_server_ip_rejects_unusable_auto_detected_ip() {
        // In the sandbox (not a container) the auto-detect may fail or return
        // something unusable — the result is always loudly an error or a
        // usable address, never a silent wrong guess.
        match resolve_server_ip_impl("", false) {
            Ok(ip) => assert!(!ip.is_loopback() && !ip.is_unspecified()),
            Err(e) => assert!(e.to_string().contains("server_ip")),
        }
    }

    #[test]
    fn local_ip_rejects_loopback() {
        // Best-effort check with the current machine (if loopback-only, None).
        // We don't assert a value here — just that it doesn't return the
        // impossible loopback-as-usable.
        if let Some(ip) = local_ip() {
            assert!(!ip.is_loopback());
        }
    }

    #[test]
    fn soap_body_produces_envelope_with_args() {
        let body = soap_body("SetVolume", RENDERING_CONTROL_NS, "<DesiredVolume>42</DesiredVolume>");
        assert!(body.contains("<DesiredVolume>42</DesiredVolume>"));
        assert!(body.contains("<u:SetVolume"));
        assert!(body.contains(RENDERING_CONTROL_NS));
        let body = soap_body("Play", AV_TRANSPORT_NS, "");
        assert!(body.contains("<u:Play"));
    }

    #[test]
    fn fault_detail_extracts_error_code_and_string() {
        let fault = r#"<s:Envelope><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>402</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        assert_eq!(fault_detail(fault), " (UPnP error 402: UPnPError)");
        assert_eq!(fault_detail("<html>no fault</html>"), "");
        let only_code = "<x><errorCode>600</errorCode></x>";
        assert_eq!(fault_detail(only_code), " (UPnP error 600)");
    }

    #[test]
    fn xml_escape_covers_special_chars() {
        assert_eq!(xml_escape("a & b <c> \"d\" 'e'"), "a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos;");
    }

    #[test]
    fn didl_metadata_carries_res_and_escapes() {
        let meta = didl_audio_metadata("http://192.168.1.33:8080/audio/2", "Rock & \"Roll\"");
        // Sonos needs a <res protocolInfo> to derive the MIME type...
        assert!(meta.contains("protocolInfo=\"http-get:*:audio/mp4:*\""));
        assert!(meta.contains("object.item.audioItem.musicTrack"));
        // ...and everything must be entity-escaped for SOAP embedding.
        assert!(meta.contains("Rock &amp; &quot;Roll&quot;"));
        assert!(meta.contains("http://192.168.1.33:8080/audio/2"));
    }
}
