//! Yandex Station: shows and controls what plays on the user's smart speaker.
//!
//! Yandex tells the account's speakers and, per speaker, a short-lived token
//! and the certificate it presents. The rest goes over the home network: a
//! WebSocket to the speaker, which reports its state and takes commands. The
//! protocol is unofficial, so every field is treated as optional.
//!
//! The account token never goes to the speaker, only the speaker's own one, and
//! only after it proves it owns the certificate Yandex gave us.

use crate::yandex::{err, safe_id, Yandex, R};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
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

/// Speakers from Yandex's list that can be reached over the home network.
fn parse_list(v: &Value) -> Vec<Speaker> {
    let list = v["devices"].as_array().map(Vec::as_slice).unwrap_or_default();
    list.iter()
        .filter_map(|d| {
            let port = d["networkInfo"]["external_port"].as_u64().and_then(|p| u16::try_from(p).ok())?;
            let addrs: Vec<SocketAddr> = d["networkInfo"]["ip_addresses"]
                .as_array()?
                .iter()
                .filter_map(|a| a.as_str()?.parse::<IpAddr>().ok())
                .filter(at_home)
                .map(|ip| SocketAddr::new(ip, port))
                .collect();
            let id = safe_id(d["id"].as_str()?).ok()?.to_string();
            let platform = safe_id(d["platform"].as_str()?).ok()?.to_string();
            let cert = pem(d["glagol"]["security"]["server_certificate"].as_str()?)?;
            (!addrs.is_empty()).then(|| Speaker {
                name: d["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("Колонка").to_string(),
                id, platform, addrs, cert,
            })
        })
        .collect()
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

async fn open(addr: SocketAddr, cert: &[u8]) -> R<Socket> {
    let crypto = Arc::new(ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(crypto.clone())
        .with_safe_default_protocol_versions()
        .map_err(err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { cert: cert.to_vec(), crypto }))
        .with_no_client_auth();
    let tcp = TcpStream::connect(addr).await.map_err(err)?;
    let _ = tcp.set_nodelay(true);
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::IpAddress(addr.ip().into()), tcp)
        .await
        .map_err(err)?;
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

#[derive(Default)]
pub struct Station {
    speakers: Mutex<Vec<Speaker>>,
    running: Mutex<Option<(tauri::async_runtime::JoinHandle<()>, mpsc::Sender<Cmd>)>>,
}

impl Station {
    pub async fn list(&self, ym: &Yandex) -> R<Value> {
        let found = parse_list(&ym.glagol("device_list").await?);
        let out = found.iter().map(|s| json!({ "id": s.id, "name": s.name })).collect();
        *self.speakers.lock().unwrap() = found;
        Ok(Value::Array(out))
    }

    /// Connects in the background and keeps the connection up; `emit` gets
    /// `{kind: "state" | "lost" | "closed"}` messages.
    pub fn start(&self, ym: Arc<Yandex>, id: &str, emit: impl Fn(Value) + Send + Sync + 'static) -> R<()> {
        let sp = self.speakers.lock().unwrap().iter().find(|s| s.id == id).cloned().ok_or("Колонка не найдена")?;
        self.stop();
        let (tx, mut rx) = mpsc::channel::<Cmd>(16);
        let task = tauri::async_runtime::spawn(async move {
            let mut fails = 0;
            loop {
                let path = format!("token?device_id={}&platform={}", sp.id, sp.platform);
                let got = async {
                    let v = ym.glagol(&path).await?;
                    let token = v["token"].as_str().map(String::from).ok_or("Яндекс не дал доступ к колонке")?;
                    let ws = connect(&sp).await.map_err(|e| format!("Колонка недоступна: {e}. Она должна быть в одной сети с компьютером"))?;
                    talk(ws, &token, &mut rx, &mut fails, &emit).await
                };
                let Err(why) = got.await else { return };
                fails += 1;
                if fails >= MAX_FAILS {
                    return emit(json!({ "kind": "closed", "error": why }));
                }
                emit(json!({ "kind": "lost" }));
                tokio::time::sleep(Duration::from_secs(fails as u64)).await;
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
    fn list_keeps_only_reachable_speakers() {
        let cert = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let dev = |id: &str, net: Value| json!({ "id": id, "name": "Кухня", "platform": "yandexmini",
            "glagol": { "security": { "server_certificate": cert } }, "networkInfo": net });
        let got = parse_list(&json!({ "devices": [
            dev("a", json!({ "external_port": 1961, "ip_addresses": ["192.168.1.9", "8.8.8.8"] })),
            dev("b", json!({ "external_port": 1961, "ip_addresses": ["8.8.8.8"] })),
            dev("c", Value::Null),
        ]}));
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].id.as_str(), got[0].addrs.len(), got[0].cert.as_slice()), ("a", 1, &[1u8, 2, 3][..]));
        assert!(parse_list(&json!({})).is_empty());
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
                    let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
                    while let Some(Ok(Message::Text(t))) = ws.next().await {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        assert_eq!(v["conversationToken"], "tok");
                        let playing = v["payload"]["command"] == "play";
                        ws.send(Message::text(json!({ "state": { "playing": playing } }).to_string())).await.unwrap();
                    }
                }
            });
            assert!(open(addr, b"another certificate").await.is_err());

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
            let list = parse_list(&ym.glagol("device_list").await.unwrap());
            println!("{} reachable by address", list.len());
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
