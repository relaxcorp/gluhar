//! Подделки для сквозных проверок: Discord (локальный канал по доке RPC), сервер
//! токенов OAuth2 и STUN-сервер. Всё живёт на 127.0.0.1 и в папке target.

#![allow(dead_code)]

use gluhar::frame::{self, Decoder, OP_CLOSE, OP_FRAME, OP_HANDSHAKE, OP_PING, OP_PONG};
use gluhar::stun;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddrV4, TcpListener, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CLIENT_ID: &str = "100200300";
pub const SECRET: &str = "s3cr3t";
pub const ME: &str = "111";

pub fn test_dir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{name}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Ждёт, пока условие станет истинным.
pub fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("не дождался: {what}");
}

// ---------------- OAuth2 ----------------

/// Общий для подделок учёт кодов и токенов.
#[derive(Default)]
pub struct Auth {
    pub secret: String,
    pub redirect: String,
    /// код → code_challenge, если был PKCE
    pub codes: HashMap<String, Option<String>>,
    pub valid_access: HashSet<String>,
    pub valid_refresh: HashSet<String>,
    pub n: u64,
    /// Все запросы к серверу токенов: поля формы.
    pub requests: Vec<HashMap<String, String>>,
}

impl Auth {
    fn issue(&mut self) -> Value {
        self.n += 1;
        let (a, r) = (format!("at-{}", self.n), format!("rt-{}", self.n));
        self.valid_access.insert(a.clone());
        self.valid_refresh.insert(r.clone());
        json!({ "access_token": a, "token_type": "Bearer", "expires_in": 604800, "refresh_token": r, "scope": "rpc" })
    }
}

pub struct FakeOAuth {
    pub url: String,
    pub auth: Arc<Mutex<Auth>>,
}

fn http_reply(s: &mut std::net::TcpStream, code: u16, body: &Value) {
    let text = body.to_string();
    let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
}

impl FakeOAuth {
    pub fn start(auth: Arc<Mutex<Auth>>) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/api/oauth2/token", l.local_addr().unwrap().port());
        let a = auth.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let a = a.clone();
                std::thread::spawn(move || {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut got = Vec::new();
                    let mut buf = [0u8; 4096];
                    let body = loop {
                        let Ok(n) = s.read(&mut buf) else { return };
                        if n == 0 {
                            return;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let t = String::from_utf8_lossy(&got).to_string();
                        if let Some((h, b)) = t.split_once("\r\n\r\n") {
                            let len: usize = h
                                .lines()
                                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                                .unwrap_or(0);
                            if b.len() >= len {
                                break b.to_string();
                            }
                        }
                    };
                    let form: HashMap<String, String> = gluhar::http::decode_form(&body).into_iter().collect();
                    let mut a = a.lock().unwrap();
                    a.requests.push(form.clone());
                    let f = |k: &str| form.get(k).cloned().unwrap_or_default();
                    if f("client_id") != CLIENT_ID {
                        return http_reply(&mut s, 401, &json!({"error": "invalid_client"}));
                    }
                    let with_secret = !f("client_secret").is_empty();
                    if with_secret && f("client_secret") != a.secret {
                        return http_reply(&mut s, 401, &json!({"error": "invalid_client"}));
                    }
                    match f("grant_type").as_str() {
                        "authorization_code" => {
                            let Some(challenge) = a.codes.remove(&f("code")) else {
                                return http_reply(&mut s, 400, &json!({"error": "invalid_grant", "error_description": "Invalid \"code\" in request."}));
                            };
                            if f("redirect_uri") != a.redirect {
                                return http_reply(
                                    &mut s,
                                    400,
                                    &json!({"error": "invalid_grant", "error_description": "Invalid \"redirect_uri\" in request."}),
                                );
                            }
                            let verifier = f("code_verifier");
                            match (&challenge, with_secret) {
                                (Some(ch), _) => {
                                    let want = gluhar::oauth::base64url(&gluhar::sha256::digest(verifier.as_bytes()));
                                    if &want != ch {
                                        return http_reply(&mut s, 400, &json!({"error": "invalid_grant", "error_description": "Invalid code_verifier"}));
                                    }
                                }
                                (None, false) => {
                                    return http_reply(&mut s, 400, &json!({"error": "invalid_request", "error_description": "Missing code_verifier"}));
                                }
                                (None, true) => {}
                            }
                            let r = a.issue();
                            http_reply(&mut s, 200, &r)
                        }
                        "refresh_token" => {
                            if !a.valid_refresh.remove(&f("refresh_token")) {
                                return http_reply(&mut s, 400, &json!({"error": "invalid_grant"}));
                            }
                            let r = a.issue();
                            http_reply(&mut s, 200, &r)
                        }
                        _ => http_reply(&mut s, 400, &json!({"error": "unsupported_grant_type"})),
                    }
                });
            }
        });
        Self { url, auth }
    }

    pub fn grants(&self) -> Vec<String> {
        self.auth.lock().unwrap().requests.iter().map(|r| r.get("grant_type").cloned().unwrap_or_default()).collect()
    }
}

// ---------------- Discord ----------------

#[derive(Debug, Clone)]
pub struct Cmd {
    pub cmd: String,
    pub evt: Option<String>,
    pub args: Value,
    pub at: Instant,
}

struct State {
    auth: Arc<Mutex<Auth>>,
    log: Vec<Cmd>,
    writer: Option<UnixStream>,
    authed: bool,
    channel: Option<String>,
    subs: HashSet<(String, Option<String>)>,
    fail_joins: u32,
    deny_authorize: bool,
    connections: u32,
}

pub struct FakeDiscord {
    pub dir: PathBuf,
    st: Arc<Mutex<State>>,
    listening: Arc<AtomicBool>,
}

fn send(w: &mut UnixStream, op: u32, v: &Value) {
    let _ = w.write_all(&frame::encode(op, v.to_string().as_bytes()));
}

fn channel_obj(id: &str) -> Value {
    json!({
        "id": id, "guild_id": "g1", "name": format!("канал {id}"), "type": 2, "bitrate": 64000, "user_limit": 0, "position": 0,
        "voice_states": [
            { "nick": null, "mute": false, "volume": 100, "pan": {"left": 1.0, "right": 1.0},
              "voice_state": {"mute": false, "deaf": false, "self_mute": false, "self_deaf": false, "suppress": false},
              "user": {"id": ME, "username": "me"} },
            { "nick": null, "mute": false, "volume": 100, "pan": {"left": 1.0, "right": 1.0},
              "voice_state": {"mute": false, "deaf": false, "self_mute": false, "self_deaf": false, "suppress": false},
              "user": {"id": "222", "username": "friend"} }
        ]
    })
}

impl FakeDiscord {
    pub fn start(dir: &Path, auth: Arc<Mutex<Auth>>, channel: Option<&str>) -> Self {
        let st = Arc::new(Mutex::new(State {
            auth,
            log: Vec::new(),
            writer: None,
            authed: false,
            channel: channel.map(str::to_string),
            subs: HashSet::new(),
            fail_joins: 0,
            deny_authorize: false,
            connections: 0,
        }));
        let f = Self { dir: dir.to_path_buf(), st, listening: Arc::new(AtomicBool::new(false)) };
        f.revive();
        f
    }

    fn sock(&self) -> PathBuf {
        self.dir.join("discord-ipc-0")
    }

    /// Discord открыт: слушаем канал.
    pub fn revive(&self) {
        let _ = std::fs::remove_file(self.sock());
        let l = UnixListener::bind(self.sock()).unwrap();
        l.set_nonblocking(true).unwrap();
        self.listening.store(true, Ordering::SeqCst);
        let (st, listening) = (self.st.clone(), self.listening.clone());
        std::thread::spawn(move || {
            while listening.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((s, _)) => {
                        s.set_nonblocking(false).unwrap();
                        let st = st.clone();
                        std::thread::spawn(move || serve(st, s));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
    }

    /// Discord закрыли: канал пропал, соединение оборвано.
    pub fn kill(&self) {
        self.listening.store(false, Ordering::SeqCst);
        let _ = std::fs::remove_file(self.sock());
        let mut st = self.st.lock().unwrap();
        if let Some(w) = st.writer.take() {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
        st.authed = false;
        st.subs.clear();
    }

    pub fn log(&self) -> Vec<Cmd> {
        self.st.lock().unwrap().log.clone()
    }

    pub fn clear_log(&self) {
        self.st.lock().unwrap().log.clear();
    }

    pub fn cmds(&self, name: &str) -> Vec<Cmd> {
        self.log().into_iter().filter(|c| c.cmd == name).collect()
    }

    pub fn has(&self, name: &str) -> bool {
        !self.cmds(name).is_empty()
    }

    pub fn subscribed(&self, evt: &str, channel: Option<&str>) -> bool {
        self.st.lock().unwrap().subs.contains(&(evt.to_string(), channel.map(str::to_string)))
    }

    pub fn connections(&self) -> u32 {
        self.st.lock().unwrap().connections
    }

    pub fn set_fail_joins(&self, n: u32) {
        self.st.lock().unwrap().fail_joins = n;
    }

    pub fn set_deny_authorize(&self, on: bool) {
        self.st.lock().unwrap().deny_authorize = on;
    }

    /// Событие, как его шлёт Discord, - только если на него подписались.
    pub fn emit(&self, evt: &str, data: Value) -> bool {
        let mut st = self.st.lock().unwrap();
        emit_locked(&mut st, evt, data)
    }

    /// Пользователь сам сменил голосовой канал в окне Discord.
    pub fn user_select(&self, channel: Option<&str>) {
        let mut st = self.st.lock().unwrap();
        st.channel = channel.map(str::to_string);
        let data = json!({ "channel_id": channel, "guild_id": channel.map(|_| "g1") });
        emit_locked(&mut st, "VOICE_CHANNEL_SELECT", data);
    }
}

fn emit_locked(st: &mut State, evt: &str, data: Value) -> bool {
    let key_channel = data["channel_id"].as_str().map(str::to_string);
    let global = st.subs.contains(&(evt.to_string(), None));
    let per_channel = key_channel.is_some() && st.subs.contains(&(evt.to_string(), key_channel.clone()));
    let for_current = st.channel.is_some() && st.subs.contains(&(evt.to_string(), st.channel.clone()));
    if !(global || per_channel || for_current) {
        return false;
    }
    if let Some(w) = st.writer.as_mut() {
        send(w, OP_FRAME, &json!({ "cmd": "DISPATCH", "evt": evt, "data": data, "nonce": null }));
        return true;
    }
    false
}

fn serve(st: Arc<Mutex<State>>, mut s: UnixStream) {
    {
        let mut g = st.lock().unwrap();
        g.writer = Some(s.try_clone().unwrap());
        g.authed = false;
        g.subs.clear();
        g.connections += 1;
    }
    let mut dec = Decoder::default();
    let mut buf = [0u8; 8192];
    loop {
        let n = match s.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        dec.push(&buf[..n]);
        while let Ok(Some((op, body))) = dec.next_frame() {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let mut g = st.lock().unwrap();
            let Some(w) = g.writer.as_mut().map(|w| w.try_clone().unwrap()) else { return };
            let mut w = w;
            match op {
                OP_HANDSHAKE => {
                    if v["client_id"].as_str() != Some(CLIENT_ID) || v["v"] != 1 {
                        send(&mut w, OP_CLOSE, &json!({"code": 4000, "message": "Invalid Client ID"}));
                        return;
                    }
                    send(
                        &mut w,
                        OP_FRAME,
                        &json!({"cmd": "DISPATCH", "evt": "READY", "nonce": null,
                                "data": {"v": 1, "config": {"cdn_host": "cdn.discordapp.com", "api_endpoint": "//discord.com/api", "environment": "production"},
                                         "user": {"id": ME, "username": "me"}}}),
                    );
                }
                OP_PING => send(&mut w, OP_PONG, &v),
                OP_CLOSE => return,
                OP_FRAME => {
                    let cmd = v["cmd"].as_str().unwrap_or("").to_string();
                    let evt = v["evt"].as_str().map(str::to_string);
                    let args = v["args"].clone();
                    g.log.push(Cmd { cmd: cmd.clone(), evt: evt.clone(), args: args.clone(), at: Instant::now() });
                    let nonce = v["nonce"].clone();
                    let ok = |w: &mut UnixStream, data: Value| send(w, OP_FRAME, &json!({"cmd": cmd, "nonce": nonce, "evt": null, "data": data}));
                    let err = |w: &mut UnixStream, code: i64, msg: &str| {
                        send(w, OP_FRAME, &json!({"cmd": cmd, "nonce": nonce, "evt": "ERROR", "data": {"code": code, "message": msg}}))
                    };
                    match cmd.as_str() {
                        "AUTHORIZE" => {
                            if g.deny_authorize {
                                err(&mut w, 5000, "OAuth2 Error: access_denied: The resource owner or authorization server denied the request");
                                continue;
                            }
                            let mut a = g.auth.lock().unwrap();
                            a.n += 1;
                            let code = format!("code-{}", a.n);
                            a.codes.insert(code.clone(), args["code_challenge"].as_str().map(str::to_string));
                            drop(a);
                            ok(&mut w, json!({ "code": code }));
                        }
                        "AUTHENTICATE" => {
                            let token = args["access_token"].as_str().unwrap_or("");
                            if g.auth.lock().unwrap().valid_access.contains(token) {
                                g.authed = true;
                                ok(
                                    &mut w,
                                    json!({"user": {"id": ME, "username": "me"}, "scopes": ["rpc"], "expires": "2030-01-01T00:00:00.000Z",
                                           "application": {"id": CLIENT_ID, "name": "Gluhar", "description": "", "icon": null, "rpc_origins": []}}),
                                );
                            } else {
                                err(&mut w, 4009, "Invalid access token");
                            }
                        }
                        _ if !g.authed => err(&mut w, 4006, "Not authenticated or invalid scope"),
                        "SUBSCRIBE" | "UNSUBSCRIBE" => {
                            let Some(e) = evt.clone() else {
                                err(&mut w, 4004, "Invalid event");
                                continue;
                            };
                            let key = (e.clone(), args["channel_id"].as_str().map(str::to_string));
                            if cmd == "SUBSCRIBE" {
                                g.subs.insert(key);
                            } else {
                                g.subs.remove(&key);
                            }
                            ok(&mut w, json!({ "evt": e }));
                        }
                        "GET_SELECTED_VOICE_CHANNEL" => {
                            let data = g.channel.as_deref().map(channel_obj).unwrap_or(Value::Null);
                            ok(&mut w, data);
                        }
                        "GET_VOICE_SETTINGS" => ok(&mut w, json!({"deaf": false, "mute": false, "input": {}, "output": {}})),
                        "SELECT_VOICE_CHANNEL" => match args["channel_id"].as_str() {
                            None => {
                                g.channel = None;
                                ok(&mut w, Value::Null);
                                emit_locked(&mut g, "VOICE_CHANNEL_SELECT", json!({"channel_id": null, "guild_id": null}));
                            }
                            Some(id) => {
                                if g.channel.is_some() && args["force"] != true {
                                    err(&mut w, 5003, "Already in a voice channel; use force");
                                } else if g.fail_joins > 0 {
                                    g.fail_joins -= 1;
                                    err(&mut w, 5001, "Request to select voice channel timed out");
                                } else {
                                    g.channel = Some(id.to_string());
                                    ok(&mut w, channel_obj(id));
                                    emit_locked(&mut g, "VOICE_CHANNEL_SELECT", json!({"channel_id": id, "guild_id": "g1"}));
                                }
                            }
                        },
                        _ => err(&mut w, 4002, "Invalid command"),
                    }
                }
                _ => return,
            }
        }
    }
}

// ---------------- STUN ----------------

pub struct FakeStun {
    pub addr: String,
    mapped: Arc<Mutex<SocketAddrV4>>,
    silent: Arc<AtomicBool>,
}

impl FakeStun {
    pub fn start(mapped: &str) -> Self {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = s.local_addr().unwrap().to_string();
        let mapped = Arc::new(Mutex::new(mapped.parse().unwrap()));
        let silent = Arc::new(AtomicBool::new(false));
        let (m, q) = (mapped.clone(), silent.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = s.recv_from(&mut buf) {
                if q.load(Ordering::SeqCst) || n < 20 {
                    continue;
                }
                let tx: stun::TxId = buf[8..20].try_into().unwrap();
                let reply = stun::binding_response(&tx, *m.lock().unwrap(), true);
                let _ = s.send_to(&reply, from);
            }
        });
        Self { addr, mapped, silent }
    }

    pub fn set_mapped(&self, a: &str) {
        *self.mapped.lock().unwrap() = a.parse().unwrap();
    }

    pub fn set_silent(&self, on: bool) {
        self.silent.store(on, Ordering::SeqCst);
    }
}

// ---------------- запуск движка ----------------

/// Настройки с короткими паузами, чтобы прогоны шли секунды, а не минуты.
pub fn write_config(dir: &Path, token_url: &str, stun: &[&str], secret: &str, extra: Value) {
    let mut v = json!({
        "discord": { "client_id": CLIENT_ID, "client_secret": secret, "redirect_uri": "http://localhost", "scopes": ["rpc"], "token_url": token_url },
        "heal": true,
        "canary": { "servers": stun, "interval_ms": 100, "gap_ms": 600, "no_network_ms": 3000, "rejoin_after_ms": 400 },
        "rejoin": { "pause_ms": 100, "retry_pause_ms": 100, "min_gap_ms": 1000 },
        "summary_s": 5
    });
    merge(&mut v, extra);
    std::fs::write(dir.join("gluhar.json"), serde_json::to_string_pretty(&v).unwrap()).unwrap();
}

fn merge(a: &mut Value, b: Value) {
    if let (Value::Object(a), Value::Object(b)) = (a, b) {
        for (k, v) in b {
            match a.get_mut(&k) {
                Some(slot) if slot.is_object() && v.is_object() => merge(slot, v),
                _ => {
                    a.insert(k, v);
                }
            }
        }
    }
}

pub struct Running {
    pub sh: Arc<gluhar::engine::Shared>,
    worker: Option<std::thread::JoinHandle<()>>,
    pub journal: PathBuf,
}

impl Running {
    pub fn start(dir: &Path) -> Self {
        let journal = dir.join("gluhar.log");
        let sh = gluhar::engine::Shared::new(gluhar::journal::Journal::file(journal.clone()), true);
        let opt = gluhar::engine::Options { home: dir.to_path_buf(), ipc_dir: Some(dir.to_path_buf()) };
        let s = sh.clone();
        let worker = std::thread::spawn(move || gluhar::engine::run(s, opt));
        Self { sh, worker: Some(worker), journal }
    }

    pub fn text(&self) -> String {
        std::fs::read_to_string(&self.journal).unwrap_or_default()
    }

    pub fn logged(&self, part: &str) -> bool {
        self.text().contains(part)
    }

    pub fn stop(&mut self) {
        self.sh.quit.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            w.join().unwrap();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.sh.quit.store(true, Ordering::SeqCst);
    }
}
