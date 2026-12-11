//! Widget for streams: a page for OBS's "Browser" source.
//!
//! Off until the user turns it on. Serves a read-only page on 127.0.0.1 that
//! mirrors the player's display; the player pushes what to draw through
//! `push`, and the page receives it as server-sent events. Nothing here
//! touches the Yandex session, and the page can't control the player.

use serde_json::Value;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{self, error::RecvError};

/// Fixed, so the address saved in OBS keeps working after a restart.
pub const PORT: u16 = 47810;

const HTML: &str = "text/html; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const WOFF2: &str = "font/woff2";

fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    macro_rules! ui {
        ($f:literal) => {
            include_bytes!(concat!("../../ui/", $f)).as_slice()
        };
    }
    Some(match path {
        "/" => (HTML, ui!("overlay.html")),
        "/overlay.css" => (CSS, ui!("overlay.css")),
        "/overlay.js" => (JS, ui!("overlay.js")),
        "/style.css" => (CSS, ui!("style.css")),
        "/viz.js" => (JS, ui!("viz.js")),
        "/fonts/onest-cyrillic-wght-normal.woff2" => (WOFF2, ui!("fonts/onest-cyrillic-wght-normal.woff2")),
        "/fonts/onest-latin-wght-normal.woff2" => (WOFF2, ui!("fonts/onest-latin-wght-normal.woff2")),
        "/fonts/unbounded-cyrillic-wght-normal.woff2" => (WOFF2, ui!("fonts/unbounded-cyrillic-wght-normal.woff2")),
        "/fonts/unbounded-latin-wght-normal.woff2" => (WOFF2, ui!("fonts/unbounded-latin-wght-normal.woff2")),
        "/fonts/doto-latin-wght-normal.woff2" => (WOFF2, ui!("fonts/doto-latin-wght-normal.woff2")),
        _ => return None,
    })
}

type Msg = Arc<str>;

fn event(name: &str, data: &Value) -> Msg {
    // JSON never contains raw newlines, so one data line is always enough
    format!("event: {name}\ndata: {data}\n\n").into()
}

struct Running {
    task: tauri::async_runtime::JoinHandle<()>,
    tx: broadcast::Sender<Msg>,
    addr: SocketAddr,
}

#[derive(Default)]
pub struct Overlay {
    running: Mutex<Option<Running>>,
    /// The latest track/theme, replayed to pages that connect later.
    state: Arc<Mutex<Option<Msg>>>,
}

impl Overlay {
    /// Starts the server (or finds it running) and returns the page's address.
    pub async fn start(&self, port: u16) -> Result<String, String> {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            return Ok(format!("http://{}/", r.addr));
        }
        // Right after a stop the old socket may need a moment to close
        let mut tries = 0;
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)).await {
                Ok(l) => break l,
                Err(_) if tries < 5 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(_) => return Err(format!("Не удалось включить виджет: порт {port} занят другой программой")),
            }
        };
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let url = format!("http://{addr}/");
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            return Ok(url); // a parallel call got here first
        }
        let tx = broadcast::channel::<Msg>(8).0;
        let (out, state) = (tx.clone(), self.state.clone());
        let task = tauri::async_runtime::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let (out, state) = (out.clone(), state.clone());
                tauri::async_runtime::spawn(async move {
                    let _ = connection(sock, addr.port(), out, state).await;
                });
            }
        });
        *running = Some(Running { task, tx, addr });
        Ok(url)
    }

    /// Closes the port; open pages lose their stream and hide themselves.
    pub fn stop(&self) {
        if let Some(r) = self.running.lock().unwrap().take() {
            r.task.abort();
        }
        *self.state.lock().unwrap() = None;
    }

    /// Sends the player's display to open pages; returns how many there are.
    pub fn push(&self, state: Option<Value>, frame: &Value) -> usize {
        let running = self.running.lock().unwrap();
        let Some(r) = running.as_ref() else { return 0 };
        if let Some(s) = state {
            let msg = event("state", &s);
            *self.state.lock().unwrap() = Some(msg.clone());
            let _ = r.tx.send(msg);
        }
        let listeners = r.tx.receiver_count();
        if listeners > 0 {
            let _ = r.tx.send(event("frame", frame));
        }
        listeners
    }
}

/// Only our own address: otherwise a website could point its domain at
/// 127.0.0.1 (DNS rebinding) and read what is playing.
fn host_ok(head: &str, port: u16) -> bool {
    head.split("\r\n").skip(1).filter_map(|l| l.split_once(':')).any(|(k, v)| {
        let v = v.trim();
        k.eq_ignore_ascii_case("host") && (v == format!("127.0.0.1:{port}") || v == format!("localhost:{port}"))
    })
}

async fn reply(sock: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\ncache-control: no-store\r\nx-content-type-options: nosniff\r\nconnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body).await?;
    sock.shutdown().await
}

async fn connection(
    mut sock: TcpStream,
    port: u16,
    out: broadcast::Sender<Msg>,
    state: Arc<Mutex<Option<Msg>>>,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut chunk = [0u8; 2048];
        match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 && buf.len() < 16 * 1024 => buf.extend_from_slice(&chunk[..n]),
            _ => return Ok(()),
        }
    }
    let head = String::from_utf8_lossy(&buf);
    if !host_ok(&head, port) {
        return reply(&mut sock, "403 Forbidden", "text/plain", b"").await;
    }
    let mut first = head.split("\r\n").next().unwrap_or("").split(' ');
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    if method != "GET" {
        return reply(&mut sock, "405 Method Not Allowed", "text/plain", b"").await;
    }
    let path = target.split('?').next().unwrap_or("");
    if path != "/events" {
        return match asset(path) {
            Some((ctype, body)) => reply(&mut sock, "200 OK", ctype, body).await,
            None => reply(&mut sock, "404 Not Found", "text/plain", b"").await,
        };
    }

    // Subscribe before reading the saved state, so no update falls in between.
    // Keeping no sender here lets the stream end when the widget is turned off.
    let mut rx = out.subscribe();
    drop(out);
    sock.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-store\r\nconnection: close\r\n\r\nretry: 1500\n\n",
    )
    .await?;
    let saved = state.lock().unwrap().clone();
    if let Some(m) = saved {
        sock.write_all(m.as_bytes()).await?;
    }
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            Ok(Ok(m)) => sock.write_all(m.as_bytes()).await?,
            // The page fell behind: skip old frames, but never miss the state
            Ok(Err(RecvError::Lagged(_))) => {
                let saved = state.lock().unwrap().clone();
                if let Some(m) = saved {
                    sock.write_all(m.as_bytes()).await?;
                }
            }
            Ok(Err(RecvError::Closed)) => return Ok(()),
            Err(_) => sock.write_all(b": ping\n\n").await?, // notices a closed page
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn ask(port: u16, path: &str, host: &str) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await.unwrap();
        s
    }

    async fn until(s: &mut TcpStream, what: &str) -> String {
        let mut got = String::new();
        let mut chunk = [0u8; 4096];
        while !got.contains(what) {
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut chunk)).await.unwrap().unwrap();
            assert!(n > 0, "closed before {what:?}: {got}");
            got.push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
        got
    }

    #[test]
    fn serves_the_page_and_streams_updates() {
        tauri::async_runtime::block_on(async {
            let o = Overlay::default();
            let url = o.start(0).await.unwrap();
            let port: u16 = url.trim_end_matches('/').rsplit(':').next().unwrap().parse().unwrap();
            let host = format!("127.0.0.1:{port}");

            until(&mut ask(port, "/", &host).await, "200 OK").await;
            until(&mut ask(port, "/viz.js?v=1", &host).await, "200 OK").await;
            until(&mut ask(port, "/app.js", &host).await, "404").await;
            until(&mut ask(port, "/", "evil.example").await, "403").await;

            // State pushed before a page opens reaches it on connect
            assert_eq!(o.push(Some(json!({"title": "a\nb"})), &json!({})), 0);
            let mut s = ask(port, "/events", &host).await;
            until(&mut s, r#"data: {"title":"a\nb"}"#).await;
            assert_eq!(o.push(None, &json!({"t": 5})), 1);
            until(&mut s, "event: frame\ndata: {\"t\":5}\n\n").await;

            // Turning it off ends the stream and frees the port for the next start
            o.stop();
            let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut [0u8; 64])).await.unwrap();
            assert!(matches!(n, Ok(0) | Err(_)));
            o.start(port).await.unwrap();
            o.stop();
        });
    }

    #[test]
    fn every_font_of_the_stylesheet_is_served() {
        let css = std::str::from_utf8(asset("/style.css").unwrap().1).unwrap();
        for f in css.split("url(").skip(1).map(|s| s.split(')').next().unwrap()) {
            assert!(asset(&format!("/{f}")).is_some(), "{f}");
        }
    }
}
