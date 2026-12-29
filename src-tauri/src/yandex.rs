//! Yandex Music API client.
//!
//! The OAuth token lives only here, in Rust memory (zeroized on drop). The
//! WebView never receives it: every request is made from this side, so even a
//! script injected through API content (a crafted track title, lyrics…) has
//! nothing to steal.

use aes_gcm::aead::{rand_core::RngCore, OsRng};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use zeroize::Zeroizing;

const GLAGOL: &str = "https://quasar.yandex.net/glagol";
const API: &str = "https://api.music.yandex.net";
const OAUTH: &str = "https://oauth.yandex.ru";
const MAGIC: &str = "XGRlBW9FXlekgbPrRHuSiA";
const LYRICS_KEY: &[u8] = b"p93jhgh689SBReK6ghtw62";
// Public client id of the official Yandex Music mobile app (embedded in its APK)
const CLIENT_ID: &str = "23cabbbdc6cd418abb4b39c32c41195d";
const CLIENT_SECRET: &str = "53bc75238f0c4d08a118e51fe9203300";
const CLIENT_WP: &str = "WindowsPhone/3.17";
const CLIENT_ANDROID: &str = "YandexMusicAndroid/24023621";
const STREAM_TTL: Duration = Duration::from_secs(600);
pub const CODE_EXPIRED: &str = "Код устарел — получите новый";
const EXPIRED: &str = "Сессия истекла — войдите заново";

pub type R<T> = Result<T, String>;

pub fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn net(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "Сервер не ответил вовремя".into()
    } else {
        // without_url: never echo request URLs (signed stream links) into the UI
        format!("Сетевая ошибка: {}", e.without_url())
    }
}

/// Network hiccups worth another try: VPN reconnects, dropped or stalled sockets.
fn transient(e: &reqwest::Error) -> bool {
    e.is_timeout() || e.is_connect() || e.is_request() || e.is_body() || e.is_decode()
}

const TRIES: u32 = 3;

/// Sends a request up to TRIES times with growing timeouts and pauses, and
/// reads the whole body inside the same attempt, so a VPN that drops the
/// socket mid-response is retried as well. `make` rebuilds the request.
pub async fn send_text(make: impl Fn() -> reqwest::RequestBuilder) -> R<(u16, String)> {
    let mut last = None;
    for attempt in 0..TRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(400 * 3u64.pow(attempt - 1))).await;
        }
        let res = make().timeout(Duration::from_secs(12 + 9 * attempt as u64)).send().await;
        match res {
            Ok(res) => {
                let status = res.status().as_u16();
                if status >= 500 && attempt + 1 < TRIES {
                    continue;
                }
                match res.text().await {
                    Ok(body) => return Ok((status, body)),
                    Err(e) if transient(&e) => last = Some(e),
                    Err(e) => return Err(net(e)),
                }
            }
            Err(e) if transient(&e) => last = Some(e),
            Err(e) => return Err(net(e)),
        }
    }
    Err(last.map(net).unwrap_or_else(|| "Сервер Яндекса временно недоступен".into()))
}

fn need<T>(o: Option<T>, msg: &str) -> R<T> {
    o.ok_or_else(|| msg.to_string())
}

/// Ids coming from the UI end up in API paths — allow only id-shaped strings
/// so the frontend can't steer the authenticated client to other endpoints.
pub fn safe_id(s: &str) -> R<&str> {
    let ok = !s.is_empty()
        && s.len() <= 80
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.'));
    if ok { Ok(s) } else { Err("Некорректный идентификатор".into()) }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn str_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

const EMPTY: &[Value] = &[];
fn arr(v: &Value) -> std::slice::Iter<'_, Value> {
    match v.as_array() {
        Some(a) => a.iter(),
        None => EMPTY.iter(),
    }
}

fn is_track(t: &Value) -> bool {
    t.is_object() && t.get("error").is_none()
}

pub fn is_yandex_host(u: &str) -> bool {
    url::Url::parse(u)
        .ok()
        .filter(|p| p.scheme() == "https")
        .and_then(|p| p.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|h| {
            ["yandex.net", "yandex.ru"]
                .iter()
                .any(|d| h == *d || h.ends_with(&format!(".{d}")))
        })
        .unwrap_or(false)
}

pub fn map_track(t: &Value) -> Value {
    let artists: Vec<&Value> = arr(&t["artists"]).collect();
    let names: Vec<&str> = artists.iter().filter_map(|a| a["name"].as_str()).collect();
    let list: Vec<Value> = artists
        .iter()
        .filter_map(|a| Some(json!({ "id": str_of(&a["id"])?, "name": a["name"].as_str()? })))
        .collect();
    // Short looping clip some tracks carry (the "vertical video" of the mobile app)
    let video = t["backgroundVideoUri"].as_str().filter(|u| is_yandex_host(u));
    let color = t["derivedColors"]["accent"]
        .as_str()
        .filter(|c| c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|h| h.is_ascii_hexdigit()));
    json!({
        "id": str_of(&t["id"]).unwrap_or_default(),
        "title": t["title"].as_str().unwrap_or("Unknown"),
        "artist": if names.is_empty() { "Unknown".to_string() } else { names.join(", ") },
        "artistId": artists.first().and_then(|a| str_of(&a["id"])),
        "album": t.pointer("/albums/0/title").and_then(Value::as_str).unwrap_or(""),
        "duration": t["durationMs"].as_u64().unwrap_or(0),
        "coverUri": t["coverUri"].as_str(),
        "artists": list,
        "video": video,
        "color": color,
    })
}

/// Pull the text of `<tag>…</tag>` out of the tiny download-info XML.
pub fn xml_tag(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open) {
        let at = from + i + open.len();
        match xml[at..].chars().next() {
            Some('>') | Some(' ') => {
                let Some(gt) = xml[at..].find('>') else { return String::new() };
                let start = at + gt + 1;
                return match xml[start..].find(&close) {
                    Some(j) => xml[start..start + j].trim().to_string(),
                    None => String::new(),
                };
            }
            _ => from = at,
        }
    }
    String::new()
}

fn map_playlist(p: &Value, me: &str) -> Value {
    let uid = str_of(&p["uid"]).unwrap_or_else(|| me.into());
    json!({
        "kind": p["kind"],
        "own": uid == me,
        "uid": uid,
        "title": p["title"].as_str().unwrap_or("Без названия"),
        "trackCount": p["trackCount"].as_u64().unwrap_or(0),
    })
}

fn playlist_title(s: &str) -> R<&str> {
    let s = s.trim();
    match s.chars().count() {
        0 => Err("Введите название плейлиста".into()),
        n if n > 200 => Err("Слишком длинное название".into()),
        _ => Ok(s),
    }
}

/// The `result` of an answer, or Yandex's own explanation why not.
fn accepted(mut v: Value) -> R<Value> {
    let e = if v["error"].is_null() { &v["result"]["error"] } else { &v["error"] };
    if !e.is_null() {
        let why = e["message"].as_str().or(e["name"].as_str()).or(e.as_str()).unwrap_or("без объяснения");
        return Err(format!("Яндекс отказал: {why}"));
    }
    match v["result"].take() {
        Value::Null => Err("Яндекс не выполнил запрос".into()),
        r => Ok(r),
    }
}

/// Which of `ids` the playlist doesn't have, each once.
fn missing(ids: &[String], tracks: &[Value]) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = tracks.iter().filter_map(|t| str_of(&t["id"])).collect();
    ids.iter().filter(|id| seen.insert(id.to_string())).cloned().collect()
}

/// The same for references: Yandex may answer with another version of a track.
fn missing_refs(refs: Vec<Value>, tracks: &[Value]) -> Vec<Value> {
    let mut seen: std::collections::HashSet<String> = tracks.iter().filter_map(|t| str_of(&t["id"])).collect();
    refs.into_iter().filter(|r| str_of(&r["id"]).is_some_and(|id| seen.insert(id))).collect()
}

fn track_ref(t: &Value) -> Option<Value> {
    let id = str_of(&t["id"])?;
    Some(match t.pointer("/albums/0/id").and_then(str_of) {
        Some(album) => json!({ "id": id, "albumId": album }),
        None => json!({ "id": id }), // the user's own upload
    })
}

fn parse(status: u16, body: &str) -> R<Value> {
    if status == 401 {
        return Err(EXPIRED.into());
    }
    serde_json::from_str(body).map_err(|_| format!("Сервер вернул некорректный ответ (HTTP {status})"))
}

#[derive(Default)]
struct Session {
    token: Option<Zeroizing<String>>,
    uid: Option<String>,
}

/// A sign-in waiting for the user to confirm its code in the browser.
#[derive(Clone)]
pub struct DeviceLogin {
    pub device_code: Zeroizing<String>,
    pub user_code: String,
    pub url: String,
    pub interval: Duration,
    pub lifetime: Duration,
}

impl DeviceLogin {
    fn parse(v: &Value) -> R<Self> {
        let msg = "Яндекс не выдал код — попробуйте ещё раз";
        // Opened in the user's browser, so accept only Yandex's own https pages
        let url = v["verification_url"]
            .as_str()
            .and_then(|u| url::Url::parse(u).ok())
            .filter(|u| u.scheme() == "https")
            .filter(|u| {
                u.host_str().is_some_and(|h| ["ya.ru", "yandex.ru"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}"))))
            })
            .map(String::from)
            .unwrap_or_else(|| "https://ya.ru/device".into());
        Ok(Self {
            device_code: Zeroizing::new(need(str_of(&v["device_code"]), msg)?),
            user_code: need(str_of(&v["user_code"]), msg)?,
            url,
            interval: Duration::from_secs(v["interval"].as_u64().unwrap_or(5).clamp(2, 30)),
            lifetime: Duration::from_secs(v["expires_in"].as_u64().unwrap_or(300).clamp(30, 1800)),
        })
    }
}

/// Reads the token endpoint's answer during the device flow.
fn device_token(body: &str) -> R<Option<Zeroizing<String>>> {
    let v: Value = serde_json::from_str(body).map_err(|_| "Некорректный ответ сервера авторизации".to_string())?;
    if let Some(t) = str_of(&v["access_token"]) {
        return Ok(Some(Zeroizing::new(t)));
    }
    match v["error"].as_str() {
        Some("authorization_pending" | "slow_down") => Ok(None),
        Some("invalid_grant" | "expired_token" | "bad_verification_code") => Err(CODE_EXPIRED.into()),
        Some("access_denied") => Err("Вход отклонён на странице Яндекса".into()),
        Some(e) => Err(v["error_description"].as_str().unwrap_or(e).to_string()),
        None => Err("Сервер не выдал токен".into()),
    }
}

#[derive(Default)]
struct Wave {
    queue: String,
    batch_id: Option<String>,
}

pub struct Yandex {
    http: reqwest::Client,
    stream_http: reqwest::Client,
    session: RwLock<Session>,
    wave: Mutex<Wave>,
    streams: Mutex<HashMap<String, (String, Instant)>>,
}

impl Yandex {
    pub fn new() -> Self {
        // Short idle pool + keepalive: after a VPN reconnect the old sockets are
        // dead, and reusing one would hang the request until it times out.
        let http = reqwest::Client::builder()
            .user_agent("YandexAmp/2.0")
            .connect_timeout(Duration::from_secs(8))
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(15))
            .build()
            .expect("HTTP client");
        // Audio downloads may take minutes on a slow link: no total timeout,
        // only a stall timeout between received bytes.
        let stream_http = reqwest::Client::builder()
            .user_agent("YandexAmp/2.0")
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(15))
            .build()
            .expect("HTTP client");
        Self {
            http,
            stream_http,
            session: Default::default(),
            wave: Default::default(),
            streams: Default::default(),
        }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn stream_http(&self) -> &reqwest::Client {
        &self.stream_http
    }

    // ---------- session ----------

    pub async fn set_token(&self, token: Zeroizing<String>, uid: Option<String>) {
        let mut s = self.session.write().await;
        s.token = Some(token);
        s.uid = uid;
    }

    pub async fn session(&self) -> Option<(Zeroizing<String>, Option<String>)> {
        let s = self.session.read().await;
        s.token.clone().map(|t| (t, s.uid.clone()))
    }

    pub async fn clear(&self) {
        *self.session.write().await = Session::default();
        *self.wave.lock().await = Wave::default();
        self.streams.lock().await.clear();
    }

    async fn auth_header(&self) -> R<HeaderValue> {
        let s = self.session.read().await;
        let t = need(s.token.as_ref(), "Не выполнен вход")?;
        let value = Zeroizing::new(format!("OAuth {}", t.as_str()));
        let mut hv = HeaderValue::from_str(&value).map_err(|_| "Некорректный токен".to_string())?;
        hv.set_sensitive(true); // never shown in debug output
        Ok(hv)
    }

    async fn get_raw(&self, path: &str, client: &str) -> R<(u16, String)> {
        let (auth, url) = (self.auth_header().await?, format!("{API}{path}"));
        send_text(|| self.http.get(&url).header(AUTHORIZATION, auth.clone()).header("X-Yandex-Music-Client", client)).await
    }

    async fn get(&self, path: &str) -> R<Value> {
        let (status, body) = self.get_raw(path, CLIENT_WP).await?;
        parse(status, &body)
    }

    /// Smart speakers live on another Yandex service, behind the same sign-in.
    pub async fn glagol(&self, path: &str) -> R<Value> {
        let (auth, url) = (self.auth_header().await?, format!("{GLAGOL}/{path}"));
        let (status, body) = send_text(|| self.http.get(&url).header(AUTHORIZATION, auth.clone())).await?;
        // Not "session expired": the music itself may well work
        if status == 401 || status == 403 {
            return Err("Яндекс не дал доступ к колонкам этого аккаунта".into());
        }
        parse(status, &body)
    }

    async fn post_form(&self, path: &str, form: &[(&str, &str)]) -> R<Value> {
        let (auth, url) = (self.auth_header().await?, format!("{API}{path}"));
        let (status, body) = send_text(|| {
            self.http.post(&url).header(AUTHORIZATION, auth.clone()).header("X-Yandex-Music-Client", CLIENT_WP).form(form)
        })
        .await?;
        parse(status, &body)
    }

    /// For what must not happen twice: a lost answer isn't asked for again.
    async fn post_once(&self, path: &str, form: &[(&str, &str)]) -> R<Value> {
        let (auth, url) = (self.auth_header().await?, format!("{API}{path}"));
        let res = self.http.post(&url).header(AUTHORIZATION, auth).header("X-Yandex-Music-Client", CLIENT_WP)
            .timeout(Duration::from_secs(20)).form(form).send().await.map_err(net)?;
        let status = res.status().as_u16();
        parse(status, &res.text().await.map_err(net)?)
    }

    async fn post_json(&self, path: &str, body: &Value) -> R<()> {
        let (auth, url) = (self.auth_header().await?, format!("{API}{path}"));
        let (status, _) = send_text(|| {
            self.http.post(&url).header(AUTHORIZATION, auth.clone()).header("X-Yandex-Music-Client", CLIENT_WP).json(body)
        })
        .await?;
        if (200..300).contains(&status) { Ok(()) } else { Err(format!("HTTP {status}")) }
    }

    async fn uid(&self) -> R<String> {
        if let Some(u) = self.session.read().await.uid.clone() {
            return Ok(u);
        }
        self.account_status().await?;
        need(self.session.read().await.uid.clone(), "Не удалось получить UID — войдите заново")
    }

    /// Ok(Some) — token accepted; Ok(None) — rejected by Yandex; Err — network trouble.
    pub async fn account_status(&self) -> R<Option<Value>> {
        let (status, body) = self.get_raw("/account/status", CLIENT_WP).await?;
        if status == 401 || status == 403 {
            return Ok(None);
        }
        let v: Value = serde_json::from_str(&body).map_err(|_| "Некорректный ответ сервера".to_string())?;
        let Some(acc) = v.pointer("/result/account").cloned() else { return Ok(None) };
        let Some(uid) = str_of(&acc["uid"]) else { return Ok(None) };
        self.session.write().await.uid = Some(uid);
        Ok(Some(acc))
    }

    // ---------- auth ----------

    // Yandex OAuth device flow: the user types a short code on Yandex's own page
    // in their browser, and we poll until they confirm it.

    pub async fn start_device_login(&self) -> R<DeviceLogin> {
        // /revoke_token only works for tokens bound to a device id. A fresh one
        // per login keeps sign-out on one computer from affecting another.
        let mut id = [0u8; 16];
        OsRng.fill_bytes(&mut id);
        let device_id: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let form = [("client_id", CLIENT_ID), ("device_id", device_id.as_str()), ("device_name", "YandexAmp")];
        let url = format!("{OAUTH}/device/code");
        let (_, body) = send_text(|| self.http.post(&url).form(&form)).await?;
        let v: Value =
            serde_json::from_str(&body).map_err(|_| "Некорректный ответ сервера авторизации".to_string())?;
        DeviceLogin::parse(&v)
    }

    /// One poll of the device flow: Ok(None) — not confirmed yet, keep waiting.
    pub async fn poll_device_login(&self, device_code: &str) -> R<Option<Zeroizing<String>>> {
        // Not send_text: the code is single-use, so a blind retry could spend it twice
        let res = self
            .http
            .post(format!("{OAUTH}/token"))
            .timeout(Duration::from_secs(12))
            .form(&[
                ("grant_type", "device_code"),
                ("code", device_code),
                ("client_id", CLIENT_ID),
                ("client_secret", CLIENT_SECRET),
            ])
            .send()
            .await;
        let body = match res {
            Ok(r) if r.status().is_server_error() => return Ok(None),
            Ok(r) => r.text().await,
            Err(e) => Err(e),
        };
        match body {
            Ok(b) => device_token(&b),
            Err(e) if transient(&e) => Ok(None), // network hiccup: ask again next time
            Err(e) => Err(net(e)),
        }
    }

    /// Best effort: ask Yandex to invalidate the token, so a copy stolen
    /// earlier stops working once the user signs out.
    pub async fn revoke(&self) {
        let Some((token, _)) = self.session().await else { return };
        let _ = self
            .http
            .post(format!("{OAUTH}/revoke_token"))
            .form(&[
                ("access_token", token.as_str()),
                ("client_id", CLIENT_ID),
                ("client_secret", CLIENT_SECRET),
            ])
            .send()
            .await;
    }

    // ---------- library ----------

    pub async fn user_playlists(&self) -> R<Value> {
        let uid = self.uid().await?;
        let v = self.get(&format!("/users/{uid}/playlists/list")).await?;
        let list: Vec<Value> = arr(&v["result"])
            .map(|p| map_playlist(p, &uid))
            .collect();
        Ok(Value::Array(list))
    }

    pub async fn create_playlist(&self, title: &str) -> R<Value> {
        let (title, uid) = (playlist_title(title)?, self.uid().await?);
        let form = [("title", title), ("visibility", "private")];
        let v = accepted(self.post_once(&format!("/users/{uid}/playlists/create"), &form).await?)?;
        if v["kind"].is_null() {
            return Err("Яндекс не создал плейлист".into());
        }
        Ok(map_playlist(&v, &uid))
    }

    pub async fn rename_playlist(&self, kind: i64, title: &str) -> R<()> {
        let (title, uid) = (playlist_title(title)?, self.uid().await?);
        accepted(self.post_form(&format!("/users/{uid}/playlists/{kind}/name"), &[("value", title)]).await?).map(|_| ())
    }

    pub async fn delete_playlist(&self, kind: i64) -> R<()> {
        let uid = self.uid().await?;
        accepted(self.post_once(&format!("/users/{uid}/playlists/{kind}/delete"), &[]).await?).map(|_| ())
    }

    /// The user's own playlist: its revision and tracks.
    async fn own_playlist(&self, kind: i64) -> R<(u64, Vec<Value>)> {
        let uid = self.uid().await?;
        let v = accepted(self.get(&format!("/users/{uid}/playlists/{kind}")).await?)?;
        let revision = need(v["revision"].as_u64(), "Плейлист не найден")?;
        Ok((revision, arr(&v["tracks"]).cloned().collect()))
    }

    /// Yandex takes a change only against the current revision; returns the new one.
    async fn change_playlist(&self, kind: i64, revision: u64, op: Value) -> R<u64> {
        let uid = self.uid().await?;
        let (kind_s, rev, diff) = (kind.to_string(), revision.to_string(), json!([op]).to_string());
        let form = [("kind", kind_s.as_str()), ("revision", rev.as_str()), ("diff", diff.as_str())];
        let v = accepted(self.post_form(&format!("/users/{uid}/playlists/{kind}/change"), &form).await?)?;
        need(v["revision"].as_u64(), "Яндекс не изменил плейлист")
    }

    /// Puts the tracks at the end, skipping those already there.
    pub async fn add_to_playlist(&self, kind: i64, ids: &[String]) -> R<Value> {
        for id in ids {
            safe_id(id)?;
        }
        let (mut added, mut last) = (0, String::new());
        // The playlist may change meanwhile (phone, another click): look again then
        for _ in 0..3 {
            let (mut revision, tracks) = self.own_playlist(kind).await?;
            let mut count = tracks.len();
            let new = missing(ids, &tracks);
            let refs = missing_refs(self.track_refs(&new).await?, &tracks);
            if refs.is_empty() {
                if !new.is_empty() && added == 0 && last.is_empty() && ids.len() == new.len() {
                    return Err("Яндекс не нашёл эти треки".into());
                }
                return Ok(json!({ "added": added, "trackCount": count }));
            }
            last.clear();
            for part in refs.chunks(300) {
                match self.change_playlist(kind, revision, json!({ "op": "insert", "at": count, "tracks": part })).await {
                    Ok(r) => revision = r,
                    Err(e) => { last = e; break }
                }
                count += part.len();
                added += part.len();
            }
            if last.is_empty() {
                return Ok(json!({ "added": added, "trackCount": count }));
            }
        }
        Err(last)
    }

    /// Ok(false): it wasn't there.
    pub async fn remove_from_playlist(&self, kind: i64, track_id: &str) -> R<Value> {
        safe_id(track_id)?;
        let mut last = String::new();
        for _ in 0..3 {
            let (revision, tracks) = self.own_playlist(kind).await?;
            let Some(at) = tracks.iter().position(|t| str_of(&t["id"]).as_deref() == Some(track_id)) else {
                return Ok(json!({ "removed": !last.is_empty(), "trackCount": tracks.len() }));
            };
            match self.change_playlist(kind, revision, json!({ "op": "delete", "from": at, "to": at + 1 })).await {
                Ok(_) => return Ok(json!({ "removed": true, "trackCount": tracks.len() - 1 })),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Playlists refer to a track together with its album.
    async fn track_refs(&self, ids: &[String]) -> R<Vec<Value>> {
        let mut refs = vec![];
        for chunk in ids.chunks(250) {
            let joined = chunk.join(",");
            let full = self.post_form("/tracks", &[("track-ids", joined.as_str())]).await?;
            refs.extend(arr(&full["result"]).filter(|t| is_track(t)).filter_map(track_ref));
        }
        Ok(refs)
    }

    pub async fn playlist_tracks(&self, uid: &str, kind: i64) -> R<Value> {
        safe_id(uid)?;
        let v = self.get(&format!("/users/{uid}/playlists/{kind}?rich-tracks=true")).await?;
        let pl = &v["result"];
        if !pl.is_object() {
            return Err("Плейлист не найден".into());
        }
        let tracks: Vec<Value> =
            arr(&pl["tracks"]).filter(|t| is_track(&t["track"])).map(|t| map_track(&t["track"])).collect();
        Ok(json!({ "title": pl["title"].as_str().unwrap_or("Плейлист"), "tracks": tracks }))
    }

    pub async fn smart_playlists(&self) -> R<Value> {
        let v = self.get("/landing3?blocks=personalplaylists").await?;
        let mut out = vec![];
        for block in arr(&v["result"]["blocks"]) {
            for e in arr(&block["entities"]) {
                let p = if e["data"]["data"].is_object() { &e["data"]["data"] } else { &e["data"] };
                if p["kind"].is_null() {
                    continue;
                }
                if let Some(uid) = str_of(&p["uid"]).or_else(|| str_of(&p["owner"]["uid"])) {
                    out.push(json!({
                        "kind": p["kind"],
                        "uid": uid,
                        "title": p["title"].as_str().unwrap_or("Плейлист"),
                        "trackCount": p["trackCount"].as_u64().unwrap_or(0),
                    }));
                }
            }
        }
        Ok(Value::Array(out))
    }

    async fn tracks_by_ids(&self, ids: &[String]) -> R<Vec<Value>> {
        let mut tracks = vec![];
        // The /tracks endpoint chokes on huge lists — go in chunks
        for chunk in ids.chunks(250) {
            let joined = chunk.join(",");
            let full = self.post_form("/tracks", &[("track-ids", joined.as_str())]).await?;
            tracks.extend(arr(&full["result"]).filter(|t| is_track(t)).map(map_track));
        }
        Ok(tracks)
    }

    /// Fresh metadata for tracks saved by an older version (artists list, clip, colour).
    pub async fn refresh_tracks(&self, ids: &[String]) -> R<Value> {
        let ids: Vec<String> = ids.iter().filter(|i| safe_id(i).is_ok()).take(3000).cloned().collect();
        Ok(Value::Array(self.tracks_by_ids(&ids).await?))
    }

    pub async fn liked_tracks(&self) -> R<Value> {
        let uid = self.uid().await?;
        let v = self.get(&format!("/users/{uid}/likes/tracks")).await?;
        let ids: Vec<String> = arr(&v["result"]["library"]["tracks"])
            .filter_map(|r| {
                let id = str_of(&r["id"])?;
                Some(match str_of(&r["albumId"]) {
                    Some(a) => format!("{id}:{a}"),
                    None => id,
                })
            })
            .collect();
        let tracks = self.tracks_by_ids(&ids).await?;
        Ok(json!({ "title": "Мне нравится", "tracks": tracks }))
    }

    pub async fn liked_ids(&self) -> R<Value> {
        let uid = self.uid().await?;
        let v = self.get(&format!("/users/{uid}/likes/tracks")).await?;
        let ids: Vec<String> = arr(&v["result"]["library"]["tracks"]).filter_map(|r| str_of(&r["id"])).collect();
        Ok(json!(ids))
    }

    /// action: "likes/tracks/add-multiple" | "likes/tracks/remove" | "dislikes/tracks/add-multiple"
    pub async fn rate(&self, track_id: &str, action: &str) -> R<()> {
        safe_id(track_id)?;
        let uid = self.uid().await?;
        self.post_form(&format!("/users/{uid}/{action}"), &[("track-ids", track_id)]).await.map(|_| ())
    }

    async fn lyrics_in(&self, track_id: &str, format: &str) -> R<Option<String>> {
        let ts = chrono::Utc::now().timestamp().to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(LYRICS_KEY).map_err(err)?;
        mac.update(format!("{track_id}{ts}").as_bytes());
        let sign = B64.encode(mac.finalize().into_bytes());
        // The server checks the signature against the Android client header
        let path = format!("/tracks/{track_id}/lyrics?format={format}&timeStamp={ts}&sign={}", enc(&sign));
        let (status, body) = self.get_raw(&path, CLIENT_ANDROID).await?;
        if status != 200 {
            return Ok(None);
        }
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let Some(url) = v["result"]["downloadUrl"].as_str().filter(|u| u.starts_with("https://")) else {
            return Ok(None);
        };
        let (_, text) = send_text(|| self.http.get(url)).await?;
        let text = text.trim().to_string();
        Ok((!text.is_empty()).then_some(text))
    }

    /// Time-synced (LRC) lyrics when Yandex has them, plain text otherwise.
    pub async fn lyrics(&self, track_id: &str) -> R<Value> {
        safe_id(track_id)?;
        if let Some(lrc) = self.lyrics_in(track_id, "LRC").await? {
            if lrc.contains("[0") {
                return Ok(json!({ "text": lrc, "synced": true }));
            }
        }
        let text = self.lyrics_in(track_id, "TEXT").await?.unwrap_or_default();
        Ok(json!({ "text": text, "synced": false }))
    }

    // ---------- My Wave / rotor ----------

    pub async fn set_wave_settings(&self, mood: &str, diversity: &str, language: &str) {
        let body = json!({ "moodEnergy": mood, "diversity": diversity, "language": language, "type": "rotor" });
        // Nice-to-have: never let a failure here block the wave itself
        if self.post_json("/rotor/station/user:onyourwave/settings3", &body).await.is_err() {
            let _ = self.post_json("/rotor/station/user:onyourwave/settings2", &body).await;
        }
    }

    pub async fn wave_tracks(&self, more: bool) -> R<Value> {
        let mut queue = if more { self.wave.lock().await.queue.clone() } else { String::new() };
        let mut tracks = vec![];
        for i in 0..4 {
            let q = if queue.is_empty() { String::new() } else { format!("&queue={}", enc(&queue)) };
            let (status, body) =
                self.get_raw(&format!("/rotor/station/user:onyourwave/tracks?settings2=true{q}"), CLIENT_WP).await?;
            if i == 0 && (status == 401 || status == 403) {
                return Err("Волна недоступна — проверьте вход и подписку Яндекс Плюс".into());
            }
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            if let Some(b) = str_of(&v["result"]["batchId"]) {
                self.wave.lock().await.batch_id = Some(b);
            }
            let seq: Vec<&Value> = arr(&v["result"]["sequence"]).collect();
            if seq.is_empty() {
                break;
            }
            tracks.extend(seq.iter().filter(|s| s["track"].is_object()).map(|s| map_track(&s["track"])));
            queue = seq.last().and_then(|s| str_of(&s["track"]["id"])).unwrap_or_default();
            if queue.is_empty() {
                break;
            }
            if i == 0 && !more {
                // Fresh start — tell the rotor the station is playing
                let _ = self.wave_feedback("radioStarted", None, None).await;
            }
        }
        self.wave.lock().await.queue = queue;
        let mut seen = HashSet::new();
        let unique: Vec<Value> = tracks
            .into_iter()
            .filter(|t| seen.insert(t["id"].as_str().unwrap_or_default().to_string()))
            .collect();
        Ok(json!({ "title": "Моя волна", "tracks": unique }))
    }

    pub async fn wave_feedback(&self, kind: &str, track_id: Option<String>, played: Option<f64>) -> R<()> {
        if !matches!(kind, "radioStarted" | "trackStarted" | "trackFinished" | "skip") {
            return Err("Неизвестное событие волны".into());
        }
        let mut body = json!({
            "type": kind,
            "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "from": "desktop_win-radio-user-onyourwave",
        });
        if let Some(t) = track_id {
            body["trackId"] = json!(safe_id(&t)?);
        }
        if let Some(p) = played {
            body["totalPlayedSeconds"] = json!(p.max(0.0).round() as i64);
        }
        let path = match self.wave.lock().await.batch_id.clone() {
            Some(b) => format!("/rotor/station/user:onyourwave/feedback?batch-id={}", enc(&b)),
            None => "/rotor/station/user:onyourwave/feedback".to_string(),
        };
        self.post_json(&path, &body).await
    }

    pub async fn stations_list(&self) -> R<Value> {
        let v = self.get("/rotor/stations/list").await?;
        let out: Vec<Value> = arr(&v["result"])
            .filter_map(|s| {
                let kind = s["station"]["id"]["type"].as_str()?;
                let tag = str_of(&s["station"]["id"]["tag"])?;
                Some(json!({ "id": format!("{kind}:{tag}"), "type": kind, "title": s["station"]["name"].as_str().unwrap_or("Станция") }))
            })
            .collect();
        Ok(Value::Array(out))
    }

    pub async fn station_tracks(&self, station: &str) -> R<Value> {
        safe_id(station)?;
        let v = self.get(&format!("/rotor/station/{station}/tracks?settings2=true")).await?;
        let tracks: Vec<Value> =
            arr(&v["result"]["sequence"]).filter(|s| s["track"].is_object()).map(|s| map_track(&s["track"])).collect();
        Ok(json!({ "title": v["result"]["station"]["name"].as_str().unwrap_or("Радио"), "tracks": tracks }))
    }

    // ---------- discovery ----------

    pub async fn chart(&self) -> R<Value> {
        let v = self.get("/landing3/chart").await?;
        let list = if v["result"]["chart"]["tracks"].is_array() {
            &v["result"]["chart"]["tracks"]
        } else {
            &v["result"]["chart"]["chart"]["tracks"]
        };
        let tracks: Vec<Value> = arr(list).filter(|t| is_track(&t["track"])).map(|t| map_track(&t["track"])).collect();
        Ok(json!({ "title": "Чарт", "tracks": tracks }))
    }

    pub async fn new_releases(&self) -> R<Value> {
        let v = self.get("/landing3?blocks=new-releases").await?;
        let ids: Vec<String> = arr(&v["result"]["blocks"])
            .flat_map(|b| arr(&b["entities"]))
            // entity.id is a block-local key; the album id sits in entity.data.id
            .filter_map(|e| str_of(&e["data"]["id"]))
            .filter(|id| safe_id(id).is_ok())
            .take(30)
            .collect();
        // Albums are fetched in parallel — sequentially this took ~30 round trips
        let albums = futures::future::join_all(
            ids.iter().map(|id| async move { self.get(&format!("/albums/{id}/with-tracks")).await }),
        )
        .await;
        let tracks: Vec<Value> = albums
            .into_iter()
            .filter_map(Result::ok)
            .filter_map(|a| {
                let first = &a["result"]["volumes"][0][0];
                is_track(first).then(|| map_track(first))
            })
            .collect();
        Ok(json!({ "title": "Новинки", "tracks": tracks }))
    }

    /// "Recently played": Yandex keeps it as contexts (playlists, albums,
    /// artists), not single tracks — the same list as in its own apps.
    pub async fn play_history(&self) -> R<Value> {
        let v = self.get("/landing3?blocks=play_contexts").await?;
        let mut out = vec![];
        for block in arr(&v["result"]["blocks"]) {
            for e in arr(&block["entities"]) {
                let (d, p) = (&e["data"], &e["data"]["payload"]);
                let Some(id) = str_of(&d["contextItem"]) else { continue };
                let cover = p["cover"]["uri"].as_str()
                    .or(p["cover"]["itemsUri"][0].as_str())
                    .or(p["coverUri"].as_str())
                    .or(p["ogImage"].as_str());
                let (kind, title, subtitle) = match d["context"].as_str() {
                    Some("playlist") => ("playlist", p["title"].as_str(), p["owner"]["name"].as_str().map(|n| format!("Плейлист · {n}"))),
                    Some("album") => {
                        let names: Vec<&str> = arr(&p["artists"]).filter_map(|a| a["name"].as_str()).collect();
                        ("album", p["title"].as_str(), Some(format!("Альбом · {}", names.join(", "))))
                    }
                    Some("artist") => ("artist", p["name"].as_str(), Some("Исполнитель".to_string())),
                    _ => continue,
                };
                let Some(title) = title else { continue };
                if safe_id(&id).is_ok() {
                    out.push(json!({ "kind": kind, "id": id, "title": title, "subtitle": subtitle, "cover": cover }));
                }
            }
        }
        Ok(json!({ "title": "История", "contexts": out }))
    }

    pub async fn artist(&self, id: &str) -> R<Value> {
        safe_id(id)?;
        let v = self.get(&format!("/artists/{id}/brief-info")).await?;
        let r = &v["result"];
        let popular: Vec<Value> = arr(&r["popularTracks"]).filter(|t| is_track(t)).map(map_track).collect();
        let albums: Vec<Value> = arr(&r["albums"])
            .map(|a| {
                json!({
                    "id": str_of(&a["id"]).unwrap_or_default(),
                    "title": a["title"].as_str().unwrap_or("Альбом"),
                    "year": a["year"],
                    "coverUri": a["coverUri"].as_str(),
                })
            })
            .collect();
        Ok(json!({
            "name": r["artist"]["name"].as_str().unwrap_or("Исполнитель"),
            "cover": r["artist"]["cover"]["uri"].as_str().or(r["artist"]["ogImage"].as_str()),
            "albums": albums,
            "popular": popular,
        }))
    }

    pub async fn album_tracks(&self, id: &str) -> R<Value> {
        safe_id(id)?;
        let v = self.get(&format!("/albums/{id}/with-tracks")).await?;
        let r = &v["result"];
        let tracks: Vec<Value> = arr(&r["volumes"]).flat_map(arr).filter(|t| is_track(t)).map(map_track).collect();
        Ok(json!({ "title": r["title"].as_str().unwrap_or("Альбом"), "tracks": tracks }))
    }

    pub async fn search(&self, query: &str) -> R<Value> {
        let v = self.get(&format!("/search?type=track&text={}&page=0&nococrrect=false", enc(query))).await?;
        Ok(Value::Array(arr(&v["result"]["tracks"]["results"]).map(map_track).collect()))
    }

    // ---------- audio stream ----------

    /// Resolves the signed CDN link of a track (cached for a few minutes).
    pub async fn resolve_stream(&self, track_id: &str) -> R<String> {
        safe_id(track_id)?;
        if let Some((u, at)) = self.streams.lock().await.get(track_id).cloned() {
            if at.elapsed() < STREAM_TTL {
                return Ok(u);
            }
        }
        let v = self.get(&format!("/tracks/{track_id}/download-info")).await?;
        let mut mp3: Vec<&Value> = arr(&v["result"])
            .filter(|i| i["codec"] == "mp3" && !i["preview"].as_bool().unwrap_or(false))
            .collect();
        mp3.sort_by_key(|i| std::cmp::Reverse(i["bitrateInKbps"].as_u64().unwrap_or(0)));
        let info_url = need(
            mp3.first().and_then(|i| i["downloadInfoUrl"].as_str()),
            "Для этого трека нет полного MP3-потока (нужна подписка Яндекс Плюс)",
        )?;
        if !is_yandex_host(info_url) {
            return Err("Неожиданный адрес потока".into());
        }
        let (_, xml) = send_text(|| self.http.get(info_url)).await?;
        let (host, path, ts, s) = (xml_tag(&xml, "host"), xml_tag(&xml, "path"), xml_tag(&xml, "ts"), xml_tag(&xml, "s"));
        if host.is_empty() || path.len() < 2 || !path.is_ascii() {
            return Err("Не удалось разобрать ссылку на поток".into());
        }
        let sign = format!("{:x}", Md5::digest(format!("{MAGIC}{}{s}", &path[1..]).as_bytes()));
        let url = format!("https://{host}/get-mp3/{sign}/{ts}{path}");
        // The stream proxy fetches whatever we cache here — only Yandex hosts
        if !is_yandex_host(&url) {
            return Err("Неожиданный адрес потока".into());
        }
        self.streams.lock().await.insert(track_id.to_string(), (url.clone(), Instant::now()));
        Ok(url)
    }

    pub async fn forget_stream(&self, track_id: &str) {
        self.streams.lock().await.remove(track_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_changes() {
        let s = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let there = [json!({ "id": 1, "albumId": 5 }), json!({ "id": "2" })];
        assert_eq!(missing(&s(&["3", "1", "3", "2", "4"]), &there), s(&["3", "4"]));
        let r = |id: &str| json!({ "id": id, "albumId": "9" });
        assert_eq!(missing_refs(vec![r("2"), r("7"), r("7")], &there), [r("7")]);
        assert_eq!(track_ref(&json!({ "id": 3, "albums": [{ "id": 9 }] })), Some(r("3")));
        assert_eq!(track_ref(&json!({ "id": "a-b" })), Some(json!({ "id": "a-b" })));

        assert_eq!(accepted(json!({ "result": "ok" })).unwrap(), "ok");
        assert_eq!(accepted(json!({ "error": { "name": "wrong-revision" } })).unwrap_err(), "Яндекс отказал: wrong-revision");
        assert!(accepted(json!({ "result": { "error": "no" } })).is_err());
        assert!(accepted(json!({})).is_err());
        assert_eq!(playlist_title("  Дорога ").unwrap(), "Дорога");
        assert!(playlist_title(" ").is_err() && playlist_title(&"я".repeat(201)).is_err());
        assert_eq!(map_playlist(&json!({ "kind": 3, "uid": 8 }), "7")["own"], false);
        assert_eq!(map_playlist(&json!({ "kind": 3, "uid": 7 }), "7")["own"], true);
    }

    /// Changes nothing: cargo test live_playlists -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_playlists_can_be_read() {
        tauri::async_runtime::block_on(async {
            let saved = crate::vault::load().expect("no saved session");
            let ym = Yandex::new();
            ym.set_token(saved.token, saved.uid).await;
            let list = ym.user_playlists().await.unwrap();
            println!("{} playlists, own {}", arr(&list).count(), arr(&list).filter(|p| p["own"] == true).count());
            let p = arr(&list).find(|p| p["own"] == true && p["trackCount"].as_u64() > Some(0)).expect("no own playlist");
            let (_, tracks) = ym.own_playlist(p["kind"].as_i64().unwrap()).await.unwrap();
            let ids: Vec<String> = tracks.iter().filter_map(|t| str_of(&t["id"])).collect();
            let refs = ym.track_refs(&ids).await.unwrap();
            println!("{} tracks, {} with an album; refs {}, with an album {}", tracks.len(),
                tracks.iter().filter(|t| !t["albumId"].is_null()).count(), refs.len(), refs.iter().filter(|t| !t["albumId"].is_null()).count());
            assert_eq!(tracks.len() as u64, p["trackCount"].as_u64().unwrap());
        });
    }

    /// Makes a private playlist in the signed-in account, edits and deletes it:
    /// cargo test live_playlist_edit -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_playlist_edit() {
        async fn steps(ym: &Yandex, kind: i64, ids: &[String]) -> R<()> {
            let read = || async { Ok::<_, String>(ym.own_playlist(kind).await?.1.iter().filter_map(|t| str_of(&t["id"])).collect::<Vec<_>>()) };
            println!("add 2: {}", ym.add_to_playlist(kind, &ids[..2]).await?);
            println!("add 3, two are there: {}", ym.add_to_playlist(kind, ids).await?);
            println!("order kept: {}", read().await? == ids);
            println!("remove the middle one: {}", ym.remove_from_playlist(kind, &ids[1]).await?);
            println!("the right one is gone: {}", read().await? == [ids[0].clone(), ids[2].clone()]);
            println!("remove it again: {}", ym.remove_from_playlist(kind, &ids[1]).await?);
            ym.rename_playlist(kind, "YandexAmp тест 2").await?;
            let list = ym.user_playlists().await?;
            println!("in the list: {:?}", arr(&list).find(|p| p["kind"] == kind).map(|p| (p["title"].clone(), p["trackCount"].clone(), p["own"].clone())));
            Ok(())
        }
        tauri::async_runtime::block_on(async {
            let saved = crate::vault::load().expect("no saved session");
            let ym = Yandex::new();
            ym.set_token(saved.token, saved.uid).await;
            let chart = ym.chart().await.unwrap();
            let ids: Vec<String> = arr(&chart["tracks"]).filter_map(|t| str_of(&t["id"])).take(3).collect();
            assert_eq!(ids.len(), 3);
            let before = arr(&ym.user_playlists().await.unwrap()).count();
            let p = ym.create_playlist("YandexAmp тест").await.unwrap();
            println!("created: {} own {}", p["title"], p["own"]);
            let kind = p["kind"].as_i64().unwrap();
            let done = steps(&ym, kind, &ids).await;
            let gone = ym.delete_playlist(kind).await;
            let after = ym.user_playlists().await.unwrap();
            println!("steps {done:?}, delete {gone:?}, playlists before {before}, after {}", arr(&after).count());
            assert!(done.is_ok() && gone.is_ok() && arr(&after).all(|p| p["kind"] != kind));
        });
    }

    #[test]
    fn device_token_answers() {
        assert!(device_token(r#"{"error":"authorization_pending"}"#).unwrap().is_none());
        assert_eq!(device_token(r#"{"error":"invalid_grant"}"#).unwrap_err(), CODE_EXPIRED);
        assert!(device_token("<html>").is_err());
        assert!(device_token("{}").is_err());
        let t = device_token(r#"{"access_token":"y0_x","expires_in":1}"#).unwrap().unwrap();
        assert_eq!(t.as_str(), "y0_x");
    }

    #[test]
    fn device_login_opens_only_yandex() {
        let url = |u: &str| DeviceLogin::parse(&json!({"device_code":"d","user_code":"u","verification_url":u})).unwrap().url;
        assert_eq!(url("https://oauth.yandex.ru/device"), "https://oauth.yandex.ru/device");
        for bad in ["http://ya.ru/device", "https://evilya.ru/device", "file:///c:/x.exe"] {
            assert_eq!(url(bad), "https://ya.ru/device");
        }
        assert!(DeviceLogin::parse(&json!({"error":"x"})).is_err());
    }

    /// Talks to Yandex: cargo test -- --ignored
    #[test]
    #[ignore]
    fn live_device_code_is_pending() {
        tauri::async_runtime::block_on(async {
            let ym = Yandex::new();
            let d = ym.start_device_login().await.unwrap();
            assert!(ym.poll_device_login(&d.device_code).await.unwrap().is_none());
        });
    }

    #[test]
    fn ids_are_validated() {
        assert!(safe_id("12345:678").is_ok());
        assert!(safe_id("genre:rock").is_ok());
        assert!(safe_id("activity:wake-up").is_ok());
        assert!(safe_id("../account").is_err());
        assert!(safe_id("1?x=1").is_err());
        assert!(safe_id("").is_err());
    }

    #[test]
    fn xml_tags_are_parsed() {
        let xml = "<?xml version=\"1.0\"?><download-info><host>s1.storage.yandex.net</host>\
                   <path>/rmusic/abc</path><ts>0005f</ts><region>-1</region><s>deadbeef</s></download-info>";
        assert_eq!(xml_tag(xml, "host"), "s1.storage.yandex.net");
        assert_eq!(xml_tag(xml, "path"), "/rmusic/abc");
        assert_eq!(xml_tag(xml, "ts"), "0005f");
        assert_eq!(xml_tag(xml, "s"), "deadbeef");
        assert_eq!(xml_tag(xml, "missing"), "");
    }

    #[test]
    fn only_yandex_hosts_pass() {
        assert!(is_yandex_host("https://s1.storage.yandex.net/get-mp3/x"));
        assert!(is_yandex_host("https://storage.mds.yandex.net/x"));
        assert!(!is_yandex_host("http://s1.storage.yandex.net/x"));
        assert!(!is_yandex_host("https://yandex.net.evil.com/x"));
        assert!(!is_yandex_host("https://evilyandex.net/x"));
    }

    #[test]
    fn tracks_are_mapped() {
        let t = json!({ "id": 42, "title": "Журавли", "artists": [{ "id": 7, "name": "Mujuice" }],
                        "albums": [{ "title": "Downshifting" }], "durationMs": 268000, "coverUri": "avatars.yandex.net/x/%%" });
        let m = map_track(&t);
        assert_eq!(m["id"], "42");
        assert_eq!(m["artist"], "Mujuice");
        assert_eq!(m["artistId"], "7");
        assert_eq!(m["duration"], 268000);
    }
}


