use base64::{engine::general_purpose::STANDARD as B64, Engine};
use roxmltree::{Document, Node};
use sha1::{Digest, Sha1};
use std::{collections::BTreeSet, time::Duration};
use tokio::{net::UdpSocket, time};

pub type R<T> = Result<T, String>;
fn err<E: std::fmt::Display>(e: E) -> String { e.to_string() }

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// WS-Discovery: kirim Probe multicast, kumpulkan alamat device service.
pub async fn discover() -> R<Vec<String>> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.map_err(err)?;
    let probe = format!(r#"<?xml version="1.0"?><e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:dn="http://www.onvif.org/ver10/network/wsdl"><e:Header><w:MessageID>uuid:{}</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>"#, uuid::Uuid::new_v4());
    sock.send_to(probe.as_bytes(), "239.255.255.250:3702").await.map_err(err)?;
    let mut found = BTreeSet::new();
    let mut buf = vec![0u8; 65535];
    let end = time::Instant::now() + Duration::from_secs(3);
    while let Ok(Ok((n, _))) = time::timeout_at(end, sock.recv_from(&mut buf)).await {
        let text = String::from_utf8_lossy(&buf[..n]);
        if let Ok(doc) = Document::parse(&text) {
            if let Some(x) = find(doc.root(), "XAddrs").and_then(|x| x.text()) {
                // utamakan IPv4
                if let Some(a) = x.split_whitespace().find(|a| !a.contains('[')) {
                    found.insert(a.to_string());
                }
            }
        }
    }
    Ok(found.into_iter().collect())
}

fn find<'a>(n: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    n.descendants().find(|c| c.tag_name().name() == name)
}

async fn call(url: &str, user: &str, pass: &str, body: &str) -> R<String> {
    let nonce: [u8; 16] = rand::random();
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut h = Sha1::new();
    h.update(nonce);
    h.update(created.as_bytes());
    h.update(pass.as_bytes());
    let env = format!(r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema" xmlns:ptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:img="http://www.onvif.org/ver20/imaging/wsdl"><s:Header><Security xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd"><UsernameToken><Username>{}</Username><Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{}</Password><Nonce>{}</Nonce><Created xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">{}</Created></UsernameToken></Security></s:Header><s:Body>{}</s:Body></s:Envelope>"#,
        esc(user), B64.encode(h.finalize()), B64.encode(nonce), created, body);
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().map_err(err)?;
    let res = client.post(url).header("content-type", "application/soap+xml; charset=utf-8")
        .body(env).send().await.map_err(err)?;
    let status = res.status();
    let text = res.text().await.map_err(err)?;
    if !status.is_success() {
        return Err(format!("Kamera menolak ({status}). Cek user ONVIF, password, dan jam kamera."));
    }
    Ok(text)
}

fn first_text(xml: &str, name: &str) -> Option<String> {
    let d = Document::parse(xml).ok()?;
    let t = find(d.root(), name)?.text().map(str::to_string);
    t
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Info {
    pub rtsp: String,
    pub profile: String,
    pub video_source: String,
    pub ptz: Option<String>,
    pub imaging: Option<String>,
}

pub async fn probe(device: &str, user: &str, pass: &str) -> R<Info> {
    let caps = call(device, user, pass, "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>").await?;
    let (media, ptz, imaging) = {
        let d = Document::parse(&caps).map_err(err)?;
        let x = |s: &str| find(d.root(), s).and_then(|n| find(n, "XAddr")).and_then(|n| n.text()).map(str::to_string);
        (x("Media").ok_or("Kamera tidak punya layanan media")?, x("PTZ"), x("Imaging"))
    };
    let profiles = call(&media, user, pass, "<trt:GetProfiles/>").await?;
    let (profile, video_source, has_ptz) = {
        let d = Document::parse(&profiles).map_err(err)?;
        let p = find(d.root(), "Profiles").ok_or("Tidak ada profil video")?;
        (p.attribute("token").ok_or("Profil tanpa token")?.to_string(),
         find(p, "SourceToken").and_then(|n| n.text()).unwrap_or("").to_string(),
         find(p, "PTZConfiguration").is_some())
    };
    let uri = call(&media, user, pass, &format!("<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream><tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup><trt:ProfileToken>{}</trt:ProfileToken></trt:GetStreamUri>", esc(&profile))).await?;
    let rtsp = first_text(&uri, "Uri").ok_or("Kamera tidak memberi URL RTSP")?;
    let auth = format!("rtsp://{}:{}@", urlencoding::encode(user), urlencoding::encode(pass));
    Ok(Info { rtsp: rtsp.replacen("rtsp://", &auth, 1), profile, video_source,
        ptz: ptz.filter(|_| has_ptz), imaging })
}

pub async fn ptz(i: &Info, user: &str, pass: &str, x: f32, y: f32, z: f32) -> R<()> {
    let url = i.ptz.as_ref().ok_or("Kamera ini tidak mendukung PTZ")?;
    let t = esc(&i.profile);
    let body = if x == 0.0 && y == 0.0 && z == 0.0 {
        format!("<ptz:Stop><ptz:ProfileToken>{t}</ptz:ProfileToken></ptz:Stop>")
    } else {
        format!(r#"<ptz:ContinuousMove><ptz:ProfileToken>{t}</ptz:ProfileToken><ptz:Velocity><tt:PanTilt x="{x}" y="{y}"/><tt:Zoom x="{z}"/></ptz:Velocity><ptz:Timeout>PT2S</ptz:Timeout></ptz:ContinuousMove>"#)
    };
    call(url, user, pass, &body).await.map(|_| ())
}

/// mode: ON (siang, filter IR aktif), OFF (malam), AUTO
pub async fn ir_cut(i: &Info, user: &str, pass: &str, mode: &str) -> R<()> {
    if !["ON", "OFF", "AUTO"].contains(&mode) { return Err("Mode IR tidak dikenal".into()); }
    let url = i.imaging.as_ref().ok_or("Kamera ini tidak punya layanan imaging")?;
    let body = format!("<img:SetImagingSettings><img:VideoSourceToken>{}</img:VideoSourceToken><img:ImagingSettings><tt:IrCutFilter>{mode}</tt:IrCutFilter></img:ImagingSettings><img:ForcePersistence>true</img:ForcePersistence></img:SetImagingSettings>", esc(&i.video_source));
    call(url, user, pass, &body).await.map(|_| ())
}

/// Cari lewat unicast ke .1-.254: jalan walau multicast diblokir (Docker Desktop).
pub async fn sweep(net: &str) -> R<Vec<String>> {
    let ip: std::net::Ipv4Addr = format!("{net}.1").parse().map_err(|_| "Isi subnet seperti 192.168.1")?;
    if !ip.is_private() { return Err("Hanya jaringan lokal".into()); }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build().map_err(err)?;
    let mut set = tokio::task::JoinSet::new();
    let [a, b, c, _] = ip.octets();
    for d in 1..=254u8 {
        let client = client.clone();
        set.spawn(async move {
            let url = format!("http://{a}.{b}.{c}.{d}/onvif/device_service");
            let body = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><GetSystemDateAndTime xmlns="http://www.onvif.org/ver10/device/wsdl"/></s:Body></s:Envelope>"#;
            let res = client.post(&url).header("content-type", "application/soap+xml").body(body).send().await.ok()?;
            res.text().await.ok()?.contains("GetSystemDateAndTimeResponse").then_some(url)
        });
    }
    let mut found = vec![];
    while let Some(r) = set.join_next().await {
        if let Ok(Some(u)) = r { found.push(u); }
    }
    found.sort();
    Ok(found)
}

/// Simpan (set) atau kembali ke posisi awal PTZ.
pub async fn home(i: &Info, user: &str, pass: &str, set: bool) -> R<()> {
    let url = i.ptz.as_ref().ok_or("Kamera ini tidak mendukung PTZ")?;
    let op = if set { "SetHomePosition" } else { "GotoHomePosition" };
    let body = format!("<ptz:{op}><ptz:ProfileToken>{}</ptz:ProfileToken></ptz:{op}>", esc(&i.profile));
    call(url, user, pass, &body).await.map(|_| ())
}
