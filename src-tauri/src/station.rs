//! Yandex Station: shows and controls what plays on the user's smart speaker.
//!
//! Yandex tells the account's speakers and, per speaker, a short-lived token
//! and the certificate it presents. The rest goes over the home network: a
//! WebSocket to the speaker, which reports its state and takes commands. The
//! protocol is unofficial, so every field is treated as optional.
//!
//! The account token never goes to the speaker, only the speaker's own one, and
//! only after it proves it owns the certificate Yandex gave us.

use crate::mdns::{self, Near};
use crate::yandex::{err, safe_id, Yandex, R};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};
use tokio_rustls::rustls::{
    self,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use tokio_tungstenite::tungstenite::Message;

/// The speaker reports several times a second while playing; when idle it's
/// asked this often.
const QUIET: Duration = Duration::from_secs(1);
/// No answer for this long means the connection is dead.
const DEAD: Duration = Duration::from_secs(12);
const MAX_FAILS: u32 = 5;

#[derive(Clone, Debug)]
pub struct Speaker {
    pub id: String,
    pub name: String,
    platform: String,
    addrs: Vec<SocketAddr>,
    cert: Vec<u8>,
}

/// A speaker the player can't connect to, and why.
#[derive(Debug, PartialEq)]
struct Absent {
    id: String,
    name: String,
    why: String,
}

const NO_CERT: &str = "Яндекс не прислал сертификат колонки, без него подключаться небезопасно";
const NOT_OURS: &str = "Есть в домашней сети, но не привязана к этому аккаунту Яндекса";

/// The port speakers listen on unless Yandex names another one.
const PORT: u16 = 1961;

pub const MAC: bool = cfg!(target_os = "macos");
const MAC_ACCESS: &str = "Системные настройки → Конфиденциальность и безопасность → Локальная сеть: \
    включите YandexAmp (если уже включён, выключите и включите снова), затем перезапустите плеер";

/// The way out is in the system settings, so the UI offers to open them.
fn asks_access(why: &str) -> bool {
    why.ends_with(MAC_ACCESS)
}

/// macOS answers "no route to host" (65) for an app it keeps out of the home network.
fn unreachable_because(e: &str, mac: bool) -> String {
    match mac && e.contains("os error 65") {
        true => format!("Похоже, macOS не пускает плеер в домашнюю сеть. {MAC_ACCESS}"),
        false => format!("Колонка недоступна: {e}. Она должна быть в одной сети с компьютером"),
    }
}

/// Connections tried at once. A Mac app may only have 256 files open.
const AT_ONCE: usize = if MAC { 128 } else { 256 };

/// The list also has phones with Yandex apps.
fn is_speaker(d: &Value) -> bool {
    d["platform"].as_str().is_some_and(|p| p.starts_with("yandex") && !p.contains("app"))
}

fn cloud_addrs(d: &Value) -> Vec<SocketAddr> {
    let net = &d["networkInfo"];
    let port = net["external_port"].as_u64().or_else(|| net["external_port"].as_str()?.parse().ok())
        .or(is_speaker(d).then_some(PORT as u64));
    let Some(port) = port.and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0) else { return Vec::new() };
    let ips = net["ip_addresses"].as_array().map(Vec::as_slice).unwrap_or_default();
    ips.iter()
        .filter_map(|a| a.as_str()?.parse::<IpAddr>().ok())
        .filter(at_home)
        .map(|ip| SocketAddr::new(ip, port))
        .collect()
}

/// The account's speakers and those that can't be used. A speaker without
/// addresses still has to be searched for. `near` are the ones that answered in it: Yandex's list may lack an address.
fn sort_out(v: &Value, near: &[Near]) -> (Vec<Speaker>, Vec<Absent>) {
    let (mut found, mut absent) = (Vec::new(), Vec::new());
    let mut listed = Vec::new();
    for d in v["devices"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let text = |k: &str| safe_id(d[k].as_str().unwrap_or("")).ok().map(String::from);
        let (Some(id), Some(platform)) = (text("id"), text("platform")) else { continue };
        listed.push(id.clone());
        let here: Vec<SocketAddr> =
            near.iter().filter(|n| n.id.eq_ignore_ascii_case(&id) && at_home(&n.addr.ip())).map(|n| n.addr).collect();
        let cloud = cloud_addrs(d);
        if here.is_empty() && cloud.is_empty() && !is_speaker(d) {
            continue;
        }
        let name = d["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("Колонка").to_string();
        let mut addrs = here;
        for a in cloud {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
        match d["glagol"]["security"]["server_certificate"].as_str().and_then(pem) {
            None => absent.push(Absent { id, name, why: NO_CERT.into() }),
            Some(cert) => found.push(Speaker { id, name, platform, addrs, cert }),
        }
    }
    for n in near.iter().filter(|n| at_home(&n.addr.ip())) {
        if !listed.iter().any(|id| id.eq_ignore_ascii_case(&n.id)) {
            listed.push(n.id.clone());
            absent.push(Absent { id: n.id.clone(), name: model(&n.platform).into(), why: NOT_OURS.into() });
        }
    }
    (found, absent)
}

fn model(platform: &str) -> &'static str {
    match platform {
        "yandexstation" => "Яндекс Станция",
        "yandexstation_2" => "Станция Макс",
        "yandexmidi" => "Станция 2",
        "yandexmini" => "Станция Мини",
        "yandexmicro" => "Станция Лайт",
        "yandexmodule" => "Яндекс Модуль",
        _ => "Колонка",
    }
}

async fn look(ym: &Yandex) -> R<(Vec<Speaker>, Vec<Absent>)> {
    let v = ym.glagol("device_list").await?;
    let devices = v["devices"].as_array().map(Vec::as_slice).unwrap_or_default();
    let known: Vec<IpAddr> = devices.iter().flat_map(cloud_addrs).map(|a| a.ip()).collect();
    let own = mdns::own_ips(&known);
    let (found, mut absent) = sort_out(&v, &mdns::find(&own).await);
    let (mut found, mut lost): (Vec<_>, Vec<_>) = found.into_iter().partition(|s| !s.addrs.is_empty());
    if !lost.is_empty() {
        let own: Vec<Ipv4Addr> = own.iter().filter_map(|ip| match ip {
            IpAddr::V4(v) if v.is_private() => Some(*v),
            _ => None,
        }).collect();
        search(&mut lost, &own).await;
        for s in lost {
            if s.addrs.is_empty() {
                absent.push(Absent { id: s.id, name: s.name, why: not_found(&own, MAC) });
            } else {
                found.push(s);
            }
        }
    }
    Ok((found, absent))
}

/// Names the network searched, so it can be compared with the speaker's own
/// address in Yandex's app.
fn not_found(own: &[Ipv4Addr], mac: bool) -> String {
    let mut nets: Vec<String> = own.iter().map(|ip| { let o = ip.octets(); format!("{}.{}.{}.x", o[0], o[1], o[2]) }).collect();
    nets.dedup();
    match nets.is_empty() {
        true => "Не найдена: компьютер не подключён к домашней сети".into(),
        false => {
            let why = format!("Не отвечает в сети компьютера ({}). Возможно, колонка в другой или гостевой сети Wi-Fi", nets.join(", "));
            if mac { format!("{why} либо macOS не пускает плеер в сеть. {MAC_ACCESS}") } else { why }
        }
    }
}

/// The other addresses of the home networks (the usual 254 of each).
fn neighbours(own: &[Ipv4Addr]) -> Vec<IpAddr> {
    let mut all: Vec<Ipv4Addr> = own.iter().take(4)
        .flat_map(|ip| { let o = ip.octets(); (1..255).map(move |n| Ipv4Addr::new(o[0], o[1], o[2], n)) })
        .filter(|ip| !own.contains(ip))
        .collect();
    all.sort();
    all.dedup();
    all.into_iter().map(IpAddr::V4).collect()
}

/// Asks every address of the home networks. A speaker asleep on Wi-Fi may miss
/// the first knock, so there's a second, more patient one.
async fn search(lost: &mut [Speaker], own: &[Ipv4Addr]) {
    for wait in [1200, 2500] {
        let open = listening(neighbours(own), PORT, Duration::from_millis(wait)).await;
        recognise(lost, &open).await;
        if lost.iter().all(|s| !s.addrs.is_empty()) {
            return;
        }
    }
}

/// Which of them accept connections on the port. Announcements often get lost
/// between Wi-Fi and cable, a plain connection doesn't.
async fn listening(ips: Vec<IpAddr>, port: u16, wait: Duration) -> Vec<SocketAddr> {
    futures::stream::iter(ips)
        .map(|ip| async move {
            let addr = SocketAddr::new(ip, port);
            matches!(timeout(wait, TcpStream::connect(addr)).await, Ok(Ok(_))).then_some(addr)
        })
        .buffer_unordered(AT_ONCE)
        .filter_map(|a| async move { a })
        .collect()
        .await
}

/// Gives each speaker the address that proves to hold its certificate.
async fn recognise(lost: &mut [Speaker], open: &[SocketAddr]) {
    futures::future::join_all(lost.iter_mut().filter(|s| s.addrs.is_empty()).map(|s| async move {
        let cert = &s.cert;
        let tries = open.iter().map(|a| async move {
            matches!(timeout(Duration::from_secs(3), secure(*a, cert)).await, Ok(Ok(_))).then_some(*a)
        });
        let addrs = futures::future::join_all(tries).await.into_iter().flatten().collect();
        s.addrs = addrs;
    })).await;
}

fn at_home(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => (v.segments()[0] & 0xfe00) == 0xfc00, // unique local
    }
}

fn pem(s: &str) -> Option<Vec<u8>> {
    let body = s.split("-----BEGIN CERTIFICATE-----").nth(1)?.split("-----END").next()?;
    B64.decode(body.split_whitespace().collect::<String>()).ok()
}

// ---------- commands ----------

/// Only these reach the speaker: the UI can't send arbitrary payloads.
fn payload(cmd: &str, value: &Value) -> R<Value> {
    let num = || value.as_f64().filter(|v| v.is_finite()).ok_or_else(|| "Некорректное значение".to_string());
    Ok(match cmd {
        "play" | "stop" | "next" | "prev" => json!({ "command": cmd }),
        "seek" => json!({ "command": "rewind", "position": num()?.max(0.0).round() as u64 }),
        "volume" => json!({ "command": "setVolume", "volume": (num()?.clamp(0.0, 1.0) * 100.0).round() / 100.0 }),
        "track" => json!({ "command": "playMusic", "type": "track", "id": safe_id(value.as_str().unwrap_or(""))? }),
        _ => return Err("Неизвестная команда".into()),
    })
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// The speaker names the command that started a track by this id.
fn command_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("yandexamp-{}-{}", now_ms(), N.fetch_add(1, Relaxed))
}

fn envelope(token: &str, id: &str, payload: &Value) -> Message {
    let ms = now_ms();
    Message::text(json!({ "conversationToken": token, "id": id, "payload": payload, "sentTime": ms }).to_string())
}

/// What the UI needs from the speaker's message; None if it carries no state.
fn state_of(v: &Value) -> Option<Value> {
    let s = v["state"].as_object()?;
    let p = s.get("playerState").filter(|p| p["title"].as_str().is_some_and(|t| !t.is_empty()));
    let track = p.map(|p| {
        let text = |k: &str| p[k].as_str().unwrap_or("");
        // Yandex's own covers only, in the form the player already uses
        let cover = p["extra"]["coverURI"]
            .as_str()
            .map(|c| c.trim_start_matches("https://"))
            .filter(|c| c.starts_with("avatars.yandex.net/") || c.starts_with("avatars.mds.yandex.net/"));
        let id = p["id"].as_str().map(String::from).or_else(|| p["id"].as_u64().map(|n| n.to_string())).unwrap_or_default();
        json!({
            "id": id,
            // Only these exist in Yandex Music: radio and videos have other ids
            "music": p["type"].as_str() == Some("Track") && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()),
            "title": text("title"),
            "artist": text("subtitle"),
            "cover": cover,
            "duration": p["duration"].as_f64().unwrap_or(0.0),
            "progress": p["progress"].as_f64().unwrap_or(0.0),
            "req": p["extra"]["requestID"].as_str(),
            "list": { "type": text("playlistType"), "id": text("playlistId") },
        })
    });
    Some(json!({
        "playing": s.get("playing").and_then(Value::as_bool).unwrap_or(false),
        "volume": s.get("volume").and_then(Value::as_f64),
        "track": track,
    }))
}

// ---------- connection ----------

/// Accepts exactly the certificate Yandex named for this speaker. It's
/// self-signed, so there's no chain or host name to check.
#[derive(Debug)]
struct Pinned {
    cert: Vec<u8>,
    crypto: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self, end: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end.as_ref() == self.cert {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }
    // The signature proves the speaker holds the certificate's key
    fn verify_tls12_signature(
        &self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(m, c, d, &self.crypto.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, c, d, &self.crypto.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto.signature_verification_algorithms.supported_schemes()
    }
}

/// A command and its id.
type Cmd = (String, Value);
type Socket = tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

/// A connection to whoever holds the certificate; nothing is sent over it yet.
async fn secure(addr: SocketAddr, cert: &[u8]) -> R<tokio_rustls::client::TlsStream<TcpStream>> {
    let crypto = Arc::new(ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(crypto.clone())
        .with_safe_default_protocol_versions()
        .map_err(err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { cert: cert.to_vec(), crypto }))
        .with_no_client_auth();
    let tcp = TcpStream::connect(addr).await.map_err(err)?;
    let _ = tcp.set_nodelay(true);
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::IpAddress(addr.ip().into()), tcp)
        .await
        .map_err(err)
}

async fn open(addr: SocketAddr, cert: &[u8]) -> R<Socket> {
    let tls = secure(addr, cert).await?;
    let (ws, _) = tokio_tungstenite::client_async(format!("wss://{addr}/"), tls).await.map_err(err)?;
    Ok(ws)
}

async fn connect(sp: &Speaker) -> R<Socket> {
    let mut why = String::new();
    for addr in &sp.addrs {
        match timeout(Duration::from_secs(5), open(*addr, &sp.cert)).await {
            Ok(Ok(ws)) => return Ok(ws),
            Ok(Err(e)) => why = e,
            Err(_) => why = "не отвечает".into(),
        }
    }
    Err(why)
}

/// One connection's life. Ok: the player let the speaker go. Err: it broke.
async fn talk(
    mut ws: Socket, token: &str, cmds: &mut mpsc::Receiver<Cmd>, fails: &mut u32, emit: &impl Fn(Value),
) -> R<()> {
    let ping = json!({ "command": "ping" });
    ws.send(envelope(token, &command_id(), &ping)).await.map_err(err)?;
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            msg = ws.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    heard = Instant::now();
                    *fails = 0;
                    if let Some(s) = serde_json::from_str::<Value>(&t).ok().as_ref().and_then(state_of) {
                        emit(json!({ "kind": "state", "state": s }));
                    }
                }
                Some(Ok(Message::Close(_))) | None => return Err("соединение закрыто".into()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(err(e)),
            },
            cmd = cmds.recv() => match cmd {
                Some((id, p)) => ws.send(envelope(token, &id, &p)).await.map_err(err)?,
                None => { let _ = ws.close(None).await; return Ok(()) }
            },
            _ = tokio::time::sleep(QUIET) => {
                if heard.elapsed() > DEAD {
                    return Err("не отвечает".into());
                }
                ws.send(envelope(token, &command_id(), &ping)).await.map_err(err)?;
            }
        }
    }
}

/// The speakers found last. One search at a time: each opens many connections.
#[derive(Default)]
struct Known {
    speakers: Mutex<Vec<Speaker>>,
    looking: tokio::sync::Mutex<()>,
}

impl Known {
    fn get(&self, id: &str) -> Option<Speaker> {
        self.speakers.lock().unwrap().iter().find(|s| s.id == id).cloned()
    }

    async fn refresh(&self, ym: &Yandex) -> R<(Vec<Speaker>, Vec<Absent>)> {
        let (found, absent) = look(ym).await?;
        *self.speakers.lock().unwrap() = found.clone();
        Ok((found, absent))
    }

    /// The UI remembers speakers between runs, so one may be chosen before any search.
    async fn find(&self, ym: &Yandex, id: &str) -> R<Speaker> {
        if let Some(s) = self.get(id) {
            return Ok(s);
        }
        let _one = self.looking.lock().await;
        if let Some(s) = self.get(id) {
            return Ok(s); // found by the search we waited for
        }
        let (_, absent) = self.refresh(ym).await?;
        self.get(id).ok_or_else(|| absent.into_iter().find(|a| a.id == id).map_or("Колонка не найдена".into(), |a| a.why))
    }
}

#[derive(Default)]
pub struct Station {
    known: Arc<Known>,
    running: Mutex<Option<(tauri::async_runtime::JoinHandle<()>, mpsc::Sender<Cmd>)>>,
}

impl Station {
    pub async fn list(&self, ym: &Yandex) -> R<Value> {
        let _one = self.known.looking.lock().await;
        let (found, absent) = self.known.refresh(ym).await?;
        let out = found.iter().map(|s| json!({ "id": s.id, "name": s.name }))
            .chain(absent.iter().map(|a| json!({ "id": a.id, "name": a.name, "why": a.why, "access": asks_access(&a.why) })))
            .collect();
        Ok(Value::Array(out))
    }

    /// Signed out: the next account has its own speakers.
    pub fn forget(&self) {
        self.stop();
        self.known.speakers.lock().unwrap().clear();
    }

    /// Connects in the background and keeps the connection up; `emit` gets
    /// `{kind: "state" | "lost" | "closed"}` messages.
    pub fn start(&self, ym: Arc<Yandex>, id: &str, emit: impl Fn(Value) + Send + Sync + 'static) -> R<()> {
        let (known, id) = (self.known.clone(), safe_id(id)?.to_string());
        self.stop();
        let (tx, mut rx) = mpsc::channel::<Cmd>(16);
        let task = tauri::async_runtime::spawn(async move {
            let mut sp = match known.find(&ym, &id).await {
                Ok(sp) => sp,
                Err(why) => return emit(json!({ "kind": "closed", "access": asks_access(&why), "error": why })),
            };
            let mut fails = 0;
            loop {
                let path = format!("token?device_id={}&platform={}", sp.id, sp.platform);
                let got = async {
                    let v = ym.glagol(&path).await?;
                    let token = v["token"].as_str().map(String::from).ok_or("Яндекс не дал доступ к колонке")?;
                    let ws = connect(&sp).await.map_err(|e| unreachable_because(&e, MAC))?;
                    talk(ws, &token, &mut rx, &mut fails, &emit).await
                };
                let Err(why) = got.await else { return };
                fails += 1;
                if fails >= MAX_FAILS {
                    return emit(json!({ "kind": "closed", "access": asks_access(&why), "error": why }));
                }
                emit(json!({ "kind": "lost" }));
                tokio::time::sleep(Duration::from_secs(fails as u64)).await;
                if fails == 2 {
                    // The router may have given it another address
                    let _one = known.looking.lock().await;
                    if known.refresh(&ym).await.is_ok() {
                        sp = known.get(&id).unwrap_or(sp);
                    }
                }
                while rx.try_recv().is_ok() {} // commands from before the break are stale
            }
        });
        *self.running.lock().unwrap() = Some((task, tx));
        Ok(())
    }

    pub fn stop(&self) {
        if let Some((task, _)) = self.running.lock().unwrap().take() {
            task.abort();
        }
    }

    /// Returns the command's id.
    pub fn send(&self, cmd: &str, value: &Value) -> R<String> {
        let (id, p) = (command_id(), payload(cmd, value)?);
        let running = self.running.lock().unwrap();
        let (_, tx) = running.as_ref().ok_or("Колонка не подключена")?;
        tx.try_send((id.clone(), p)).map_err(|_| "Колонка не отвечает".to_string())?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

    #[test]
    fn list_tells_reachable_speakers_from_the_rest() {
        let cert = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let dev = |id: &str, platform: &str, cert: &str, net: Value| json!({ "id": id, "name": "Кухня", "platform": platform,
            "glagol": { "security": { "server_certificate": cert } }, "networkInfo": net });
        let v = json!({ "devices": [
            dev("a", "yandexmini", cert, json!({ "external_port": 1961, "ip_addresses": ["192.168.1.9", "8.8.8.8"] })),
            dev("b", "yandexmini", cert, json!({ "external_port": 1961, "ip_addresses": ["8.8.8.8"] })),
            dev("c", "yandexstation", cert, Value::Null),
            dev("d", "yandexstation", "", json!({ "external_port": 1961, "ip_addresses": ["192.168.1.7"] })),
            dev("e", "iot_app_android", cert, Value::Null),
            dev("f", "iot_app_android", cert, json!({ "ip_addresses": ["192.168.1.30"] })),
            dev("g", "yandexstation", cert, json!({ "ip_addresses": ["192.168.1.31"] })),
        ]});
        let near = |id: &str, addr: &str| Near { id: id.into(), platform: "yandexstation".into(), addr: addr.parse().unwrap() };
        let why = |l: &[Absent]| l.iter().map(|a| (a.id.clone(), a.why.clone())).collect::<Vec<_>>();
        let ids = |l: &[Speaker]| l.iter().map(|s| (s.id.clone(), s.addrs.len())).collect::<Vec<_>>();

        let (found, absent) = sort_out(&v, &[]);
        assert_eq!(ids(&found), [("a".into(), 1), ("b".into(), 0), ("c".into(), 0), ("g".into(), 1)]);
        assert_eq!(found[3].addrs, ["192.168.1.31:1961".parse().unwrap()]);
        assert_eq!((found[0].id.as_str(), found[0].addrs.len(), found[0].cert.as_slice()), ("a", 1, &[1u8, 2, 3][..]));
        assert_eq!(why(&absent), [("d".into(), NO_CERT.into())]);

        // The home network fills in the address; a new one goes before the old one
        let (found, absent) = sort_out(&v, &[near("C", "192.168.1.5:1961"), near("a", "192.168.1.20:1961"),
            near("z", "192.168.1.6:1961"), near("b", "8.8.8.8:1961")]);
        assert_eq!(ids(&found), [("a".into(), 2), ("b".into(), 0), ("c".into(), 1), ("g".into(), 1)]);
        assert_eq!(found[0].addrs, ["192.168.1.20:1961".parse().unwrap(), "192.168.1.9:1961".parse().unwrap()]);
        assert_eq!(found[2].addrs, ["192.168.1.5:1961".parse().unwrap()]);
        assert_eq!(why(&absent), [("d".into(), NO_CERT.into()), ("z".into(), NOT_OURS.into())]);
        assert_eq!(absent[1].name, "Яндекс Станция");
        assert_eq!(sort_out(&json!({}), &[]).0.len(), 0);
    }

    #[test]
    fn searches_only_the_home_network() {
        let own = ["192.168.1.7", "192.168.1.8", "10.0.0.3"].map(|a| a.parse::<Ipv4Addr>().unwrap());
        let all = neighbours(&own);
        assert_eq!(all.len(), 254 * 2 - 3);
        assert!(all.iter().all(at_home) && !all.contains(&own[0].into()));
        assert!(not_found(&own, false).contains("(192.168.1.x, 10.0.0.x)"));
        assert!(!not_found(&own, false).contains("macOS") && not_found(&own, true).contains(MAC_ACCESS));
        assert!(asks_access(&not_found(&own, true)) && !asks_access(&not_found(&own, false)));
        let e = "No route to host (os error 65)";
        assert!(asks_access(&unreachable_because(e, true)) && unreachable_because(e, false).contains(e));
    }

    #[test]
    fn only_known_commands() {
        assert_eq!(payload("volume", &json!(3)).unwrap()["volume"], 1.0);
        assert_eq!(payload("seek", &json!(12.6)).unwrap()["position"], 13);
        assert!(payload("track", &json!("1/../x")).is_err());
        assert!(payload("sendText", &json!("закажи пиццу")).is_err());
    }

    #[test]
    fn state_is_reduced() {
        let s = state_of(&json!({ "state": { "playing": true, "volume": 0.4, "playerState": {
            "id": "123", "type": "Track", "title": "T", "subtitle": "A", "duration": 200.0, "progress": 5.0,
            "playlistType": "Playlist", "playlistId": "1:3",
            "extra": { "coverURI": "avatars.yandex.net/get/1/%%", "requestID": "yandexamp-1-2" } } } })).unwrap();
        assert_eq!(s["track"]["music"], true);
        assert_eq!(s["track"]["cover"], "avatars.yandex.net/get/1/%%");
        assert_eq!(s["track"]["req"], "yandexamp-1-2");
        assert_eq!(s["track"]["list"], json!({ "type": "Playlist", "id": "1:3" }));
        // Nothing on: the speaker sends an empty player
        assert!(state_of(&json!({ "state": { "playing": false, "playerState": { "title": "" } } })).unwrap()["track"].is_null());
        assert!(state_of(&json!({ "status": "SUCCESS" })).is_none());
    }

    /// A fake speaker on this computer: TLS, WebSocket, state and commands.
    #[test]
    fn talks_only_to_the_right_speaker() {
        tauri::async_runtime::block_on(async {
            let made = rcgen::generate_simple_self_signed(vec!["speaker".into()]).unwrap();
            let cert = made.cert.der().to_vec();
            let server = rustls::ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
                .with_safe_default_protocol_versions().unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone().into()], PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()).into())
                .unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let fake = tokio::spawn(async move {
                loop {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let Ok(tls) = acceptor.accept(tcp).await else { continue };
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else { continue };
                    while let Some(Ok(Message::Text(t))) = ws.next().await {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        assert_eq!(v["conversationToken"], "tok");
                        let playing = v["payload"]["command"] == "play";
                        ws.send(Message::text(json!({ "state": { "playing": playing } }).to_string())).await.unwrap();
                    }
                }
            });
            assert!(open(addr, b"another certificate").await.is_err());

            // Searched for by address, only the certificate's owner is recognised
            let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
            assert_eq!(listening(vec![addr.ip()], addr.port(), QUIET).await, [addr]);
            assert!(listening(vec![nobody.ip()], nobody.port(), QUIET).await.is_empty());
            let lost = |cert: &[u8]| Speaker { id: "x".into(), name: "x".into(), platform: "x".into(), addrs: vec![], cert: cert.to_vec() };
            let mut two = [lost(&cert), lost(b"another certificate")];
            recognise(&mut two, &[nobody, addr]).await;
            assert_eq!((two[0].addrs.as_slice(), two[1].addrs.len()), (&[addr][..], 0));

            let ws = open(addr, &cert).await.unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let (out, mut seen) = mpsc::unbounded_channel();
            let mut fails = 3;
            tx.send((command_id(), payload("play", &Value::Null).unwrap())).await.unwrap();
            let emit = move |v: Value| {
                let _ = out.send(v["state"]["playing"].as_bool().unwrap());
            };
            let talking = talk(ws, "tok", &mut rx, &mut fails, &emit);
            let watch = async {
                assert_eq!((seen.recv().await, seen.recv().await), (Some(false), Some(true)));
                drop(tx);
            };
            let (end, _) = timeout(Duration::from_secs(5), async { tokio::join!(talking, watch) }).await.unwrap();
            assert!(end.is_ok());
            assert_eq!(fails, 0);
            fake.abort();
        });
    }

    /// Reads the state of the signed-in user's speakers, sends no commands:
    /// cargo test live_speaker -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_speaker_reports_state() {
        tauri::async_runtime::block_on(async {
            let saved = crate::vault::load().expect("no saved session");
            let ym = Yandex::new();
            ym.set_token(saved.token, saved.uid).await;
            // As if Yandex sent no addresses: the network alone must be enough
            let mut v = ym.glagol("device_list").await.unwrap();
            let own = mdns::own_ips(&[]);
            let near = mdns::find(&own).await;
            for d in v["devices"].as_array_mut().unwrap() {
                d["networkInfo"] = Value::Null;
            }
            let (list, absent) = sort_out(&v, &near);
            println!("{} found by the network alone, {} not reachable", list.len(), absent.len());
            // And without announcements either
            let (mut lost, _) = sort_out(&v, &[]);
            let v4: Vec<Ipv4Addr> = own.iter().filter_map(|i| if let IpAddr::V4(v) = i { Some(*v) } else { None }).collect();
            let t = Instant::now();
            search(&mut lost, &v4).await;
            println!("by address: {} of {} recognised, {} ms",
                lost.iter().filter(|s| !s.addrs.is_empty()).count(), lost.len(), t.elapsed().as_millis());
            let t = Instant::now();
            let (list2, absent2) = look(&ym).await.unwrap();
            println!("{} found in full, {} not reachable, {} ms", list2.len(), absent2.len(), t.elapsed().as_millis());
            for sp in list {
                let v = ym.glagol(&format!("token?device_id={}&platform={}", sp.id, sp.platform)).await.unwrap();
                let ws = match connect(&sp).await {
                    Ok(ws) => ws,
                    Err(e) => { println!("{}: {e}", sp.platform); continue }
                };
                let (_tx, mut rx) = mpsc::channel(1);
                let t0 = Instant::now();
                let emit = |v: Value| println!("{:>5} ms {} {} {}", t0.elapsed().as_millis(), v["state"]["playing"],
                    v["state"]["volume"], v["state"]["track"]["progress"]);
                let _ = timeout(Duration::from_secs(5), talk(ws, v["token"].as_str().unwrap(), &mut rx, &mut 0, &emit)).await;
            }
        });
    }
}
