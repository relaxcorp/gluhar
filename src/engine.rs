//! Главный цикл: связь с Discord, канарейка, решения, перезаходы, журнал.

use crate::canary::{self, Event as CanaryEvent};
use crate::config::{self, Config, Loaded};
use crate::decide::{Brain, Input, Output, Settings};
use crate::ipc::{Conn, RpcError};
use crate::journal::Journal;
use crate::oauth::{self, Pkce, Token};
use crate::recent::Recent;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const LINK_NO_DISCORD: u8 = 0;
pub const LINK_NO_AUTH: u8 = 1;
pub const LINK_OK: u8 = 2;

const GLOBAL_EVENTS: [&str; 3] = ["VOICE_CHANNEL_SELECT", "VOICE_CONNECTION_STATUS", "VOICE_SETTINGS_UPDATE"];
const CHANNEL_EVENTS: [&str; 5] = ["SPEAKING_START", "SPEAKING_STOP", "VOICE_STATE_CREATE", "VOICE_STATE_UPDATE", "VOICE_STATE_DELETE"];

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Сколько ждать, пока пользователь нажмёт «Авторизовать» в окне Discord.
const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(300);
/// После отказа во входе не дёргаем пользователя окнами раньше этого.
const AUTH_HOLD: Duration = Duration::from_secs(600);
/// Показания за столько мс дописываются к меткам промаха.
const RECENT_MS: u64 = 15_000;

pub enum Command {
    /// Кнопка «Сейчас сломалось» или аварийный хоткей: немедленный перезаход без проверок.
    Broken,
    /// Турбо-сенсор: входящий голос пропал. Перезаход, если мы в канале (иначе молча пропускаем).
    TurboDeaf,
    /// Войти заново (после правки настроек).
    Relogin,
}

pub struct Options {
    /// Папка с настройками, токеном и журналом.
    pub home: PathBuf,
    /// Где искать `discord-ipc-N`. Пусто - по правилам Discord.
    pub ipc_dir: Option<PathBuf>,
}

/// Общее состояние для значка в трее.
pub struct Shared {
    pub heal: AtomicBool,
    pub quit: AtomicBool,
    pub link: AtomicU8,
    pub in_channel: AtomicBool,
    pub rejoins: AtomicU64,
    pub need_app: AtomicBool,
    pub journal: Journal,
    commands: Mutex<Vec<Command>>,
}

impl Shared {
    pub fn new(journal: Journal, heal: bool) -> Arc<Self> {
        Arc::new(Self {
            heal: AtomicBool::new(heal),
            quit: AtomicBool::new(false),
            link: AtomicU8::new(LINK_NO_DISCORD),
            in_channel: AtomicBool::new(false),
            rejoins: AtomicU64::new(0),
            need_app: AtomicBool::new(false),
            journal,
            commands: Mutex::new(Vec::new()),
        })
    }

    pub fn command(&self, c: Command) {
        self.commands.lock().unwrap_or_else(|e| e.into_inner()).push(c);
    }
}

/// Долг перед пользователем: перезаход не удался, и он остался вне канала по нашей вине.
struct Owed {
    channel: String,
    next: Instant,
    delay: Duration,
    left: u64,
}

struct Engine {
    sh: Arc<Shared>,
    opt: Options,
    cfg: Config,
    cfg_stamp: Option<SystemTime>,
    start: Instant,
    brain: Brain,
    recent: Recent,

    conn: Option<Conn>,
    link_text: String,
    next_try: Instant,
    auth_hold_until: Option<Instant>,
    channel: Option<String>,
    members: HashSet<String>,
    conn_state: Option<String>,
    last_ping: Option<f64>,
    deaf: Option<bool>,
    owed: Option<Owed>,

    canary_rx: Option<Receiver<(u64, CanaryEvent)>>,
    canary_stop: Arc<AtomicBool>,
    canary_addrs: BTreeMap<String, String>,
    canary_last_reply: Option<u64>,
    /// Ответы канарейки за текущую секунду: в буфер меток идёт одна строка в секунду.
    canary_second: BTreeMap<String, (u32, String, u64)>,
    canary_second_start: u64,

    speech_starts: u64,
    last_summary: Instant,
    /// Когда турбо-сенсор последний раз дёргал перезаход (кулдаун, чтоб не частить).
    last_turbo: Option<Instant>,
}

fn canary_key(c: &Config) -> (bool, Vec<String>, u64, u64, u64) {
    (c.canary_enabled, c.stun_servers.clone(), c.canary_interval_ms, c.canary_gap_ms, c.canary_no_network_ms)
}

fn short(id: &Option<String>) -> &str {
    id.as_deref().unwrap_or("-")
}

impl Engine {
    fn new(sh: Arc<Shared>, opt: Options) -> Self {
        let path = opt.home.join(config::CONFIG_FILE);
        let (cfg, how) = Config::load(&path);
        match how {
            Loaded::Broken => sh.journal.line("настройки не читаются (битый JSON) - работаю на умолчаниях, файл не трогаю"),
            _ => {
                cfg.save(&path);
            }
        }
        sh.heal.store(cfg.heal, Ordering::Relaxed);
        let now = Instant::now();
        Self {
            brain: Brain::new(Settings::from_config(&cfg)),
            cfg_stamp: config::stamp(&path),
            cfg,
            sh,
            opt,
            start: now,
            recent: Recent::new(RECENT_MS, 4000),
            conn: None,
            link_text: String::new(),
            next_try: now,
            auth_hold_until: None,
            channel: None,
            members: HashSet::new(),
            conn_state: None,
            last_ping: None,
            deaf: None,
            owed: None,
            canary_rx: None,
            canary_stop: Arc::new(AtomicBool::new(false)),
            canary_addrs: BTreeMap::new(),
            canary_last_reply: None,
            canary_second: BTreeMap::new(),
            canary_second_start: 0,
            speech_starts: 0,
            last_summary: now,
            last_turbo: None,
        }
    }

    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn log(&self, text: &str) {
        self.sh.journal.line(text);
    }

    fn token_path(&self) -> PathBuf {
        self.opt.home.join(config::TOKEN_FILE)
    }

    fn set_link(&mut self, state: u8, text: &str) {
        self.sh.link.store(state, Ordering::Relaxed);
        if self.link_text != text {
            self.link_text = text.to_string();
            self.log(text);
        }
    }

    // ---------- настройки ----------

    fn reload_config(&mut self) {
        let path = self.opt.home.join(config::CONFIG_FILE);
        let st = config::stamp(&path);
        if st == self.cfg_stamp {
            return;
        }
        self.cfg_stamp = st;
        let (cfg, how) = Config::load(&path);
        if how == Loaded::Broken {
            self.log("настройки не читаются (битый JSON) - оставляю прежние");
            return;
        }
        if cfg == self.cfg {
            return;
        }
        let app_changed = cfg.discord != self.cfg.discord;
        let canary_changed = canary_key(&cfg) != canary_key(&self.cfg);
        if cfg.heal != self.cfg.heal {
            self.log(if cfg.heal { "лечение: включено" } else { "лечение: выключено, только журнал" });
        }
        self.sh.heal.store(cfg.heal, Ordering::Relaxed);
        self.brain.set_settings(Settings::from_config(&cfg));
        self.cfg = cfg;
        self.log("настройки перечитаны");
        if app_changed {
            self.log("данные приложения Discord изменились - вхожу заново");
            self.auth_hold_until = None;
            self.drop_conn("смена приложения");
            self.next_try = Instant::now();
        }
        if canary_changed {
            self.start_canary();
        }
    }

    /// Галка «Лечить» в меню меняет флаг сразу, не дожидаясь перечитывания файла.
    fn sync_heal(&mut self) {
        let heal = self.sh.heal.load(Ordering::Relaxed);
        if heal != self.cfg.heal {
            self.cfg.heal = heal;
            self.brain.set_settings(Settings::from_config(&self.cfg));
            self.log(if heal { "лечение: включено" } else { "лечение: выключено, только журнал" });
        }
    }

    fn commands(&mut self) {
        let list: Vec<Command> = std::mem::take(&mut *self.sh.commands.lock().unwrap_or_else(|e| e.into_inner()));
        for c in list {
            match c {
                Command::Broken => {
                    self.mark("МЕТКА: «сейчас сломалось» - аварийный перезаход");
                    match self.channel.clone() {
                        Some(ch) if self.conn.is_some() => self.rejoin(&ch, "аварийный перезаход (кнопка/хоткей)"),
                        Some(_) => self.log("аварийный перезаход невозможен: нет связи с Discord"),
                        None => self.log("аварийный перезаход не нужен: ты не в голосовом канале"),
                    }
                }
                Command::TurboDeaf => {
                    // мгновенный сигнал от ETW: входящий голос пропал. Лечим, только если мы в
                    // канале и лечение включено; не в канале (вышел сам/не в войсе) - молча мимо.
                    if self.sh.heal.load(Ordering::Relaxed)
                        && self.conn.is_some()
                        && let Some(ch) = self.channel.clone()
                        && self.last_turbo.map(|t| t.elapsed() >= Duration::from_secs(5)).unwrap_or(true)
                    {
                        self.last_turbo = Some(Instant::now());
                        self.mark("МЕТКА: турбо-детект - входящий голос пропал");
                        self.rejoin(&ch, "турбо: входящий голос пропал (ETW)");
                    }
                }
                Command::Relogin => {
                    self.auth_hold_until = None;
                    self.next_try = Instant::now();
                    if self.conn.is_none() {
                        self.log("пробую войти в Discord заново");
                    }
                }
            }
        }
    }

    // ---------- канарейка ----------

    fn start_canary(&mut self) {
        self.canary_stop.store(true, Ordering::Relaxed);
        self.canary_stop = Arc::new(AtomicBool::new(false));
        self.canary_rx = None;
        self.canary_addrs.clear();
        self.canary_last_reply = None;
        self.canary_second.clear();
        self.brain.canary_restarted();
        if !self.cfg.canary_enabled {
            self.log("канарейка выключена в настройках - перезаходов не будет");
            return;
        }
        let (tx, rx) = mpsc::channel();
        let s = canary::Settings {
            servers: self.cfg.stun_servers.clone(),
            interval: Duration::from_millis(self.cfg.canary_interval_ms),
            gap_ms: self.cfg.canary_gap_ms,
            no_network_ms: self.cfg.canary_no_network_ms,
        };
        match canary::spawn(s, self.start, tx, self.canary_stop.clone()) {
            Ok(_) => {
                self.canary_rx = Some(rx);
                self.log(&format!(
                    "канарейка: {} каждые {} мс, пропуск от {} мс, «сети нет» от {} мс",
                    self.cfg.stun_servers.join(", "),
                    self.cfg.canary_interval_ms,
                    self.cfg.canary_gap_ms,
                    self.cfg.canary_no_network_ms
                ));
            }
            Err(e) => self.log(&format!("канарейка не запустилась: {e}")),
        }
    }

    fn pump_canary(&mut self) {
        let Some(rx) = &self.canary_rx else { return };
        let got: Vec<(u64, CanaryEvent)> = rx.try_iter().collect();
        for (t, ev) in got {
            match &ev {
                CanaryEvent::Reply { server, addr, rtt_ms } => {
                    let slot = self.canary_second.entry(server.clone()).or_insert((0, String::new(), 0));
                    slot.0 += 1;
                    slot.1 = addr.to_string();
                    slot.2 = slot.2.max(*rtt_ms);
                    self.canary_addrs.insert(server.clone(), addr.to_string());
                    self.canary_last_reply = Some(t);
                    continue;
                }
                CanaryEvent::First { server, addr } | CanaryEvent::Changed { server, new: addr, .. } => {
                    self.canary_addrs.insert(server.clone(), addr.to_string());
                }
                _ => {}
            }
            let outs = self.brain.feed(t, Input::Canary(ev));
            self.apply(outs);
        }
    }

    /// Раз в секунду: сколько ответов канарейки было и что они показали.
    fn canary_tick(&mut self) {
        let now = self.ms();
        if self.canary_rx.is_none() || now < self.canary_second_start + 1000 {
            return;
        }
        let row = if self.canary_second.is_empty() {
            "канарейка за 1 с: ответов нет".to_string()
        } else {
            let parts: Vec<String> =
                self.canary_second.iter().map(|(s, (n, a, rtt))| format!("{s} {n} отв. → {a}, до {rtt} мс")).collect();
            format!("канарейка за 1 с: {}", parts.join("; "))
        };
        self.recent.push(now, row);
        self.canary_second.clear();
        self.canary_second_start = now;
    }

    // ---------- Discord ----------

    fn drop_conn(&mut self, reason: &str) {
        if self.conn.take().is_some() {
            self.log(&format!("связь с Discord потеряна: {reason}"));
        }
        if self.channel.take().is_some() {
            self.sh.in_channel.store(false, Ordering::Relaxed);
        }
        self.members.clear();
        self.conn_state = None;
        self.last_ping = None;
        self.sh.link.store(LINK_NO_DISCORD, Ordering::Relaxed);
        self.link_text.clear();
        self.next_try = Instant::now() + Duration::from_secs(1);
        let outs = self.brain.feed(self.ms(), Input::DiscordGone);
        self.apply(outs);
    }

    /// Команда Discord. Если канал умер - соединение сбрасывается.
    fn call(&mut self, cmd: &str, args: Value, evt: Option<&str>, timeout: Duration) -> Result<Value, RpcError> {
        let Some(conn) = self.conn.as_mut() else {
            return Err(RpcError::Io(std::io::Error::new(std::io::ErrorKind::NotConnected, "нет связи с Discord")));
        };
        let r = conn.call(cmd, args, evt, timeout);
        if let Err(e) = &r
            && e.is_fatal()
        {
            let text = e.to_string();
            self.drop_conn(&text);
        }
        r
    }

    fn subscribe(&mut self, evt: &str, args: Value) {
        if let Err(e) = self.call("SUBSCRIBE", args, Some(evt), CALL_TIMEOUT) {
            self.log(&format!("подписка на {evt} не прошла: {e}"));
        }
    }

    fn connect(&mut self) {
        let now = Instant::now();
        if now < self.next_try {
            return;
        }
        self.next_try = now + Duration::from_secs(3);
        if !self.cfg.has_app() {
            self.sh.need_app.store(true, Ordering::Relaxed);
            self.set_link(LINK_NO_AUTH, "нет данных приложения Discord - открой «Настройка Discord» в меню");
            return;
        }
        self.sh.need_app.store(false, Ordering::Relaxed);
        if self.auth_hold_until.is_some_and(|t| now < t) {
            return;
        }
        let (mut conn, place) = match Conn::open(self.opt.ipc_dir.as_deref()) {
            Ok(x) => x,
            Err(_) => {
                self.set_link(LINK_NO_DISCORD, "Discord не найден: нет локального канала discord-ipc (Discord закрыт?)");
                return;
            }
        };
        match self.login(&mut conn) {
            Ok(user) => {
                self.conn = Some(conn);
                self.set_link(LINK_OK, &format!("вошёл в Discord через {place}, свой id {user}"));
                let outs = self.brain.feed(self.ms(), Input::Me(user));
                self.apply(outs);
                self.after_login();
            }
            Err((text, hold)) => {
                self.set_link(LINK_NO_AUTH, &format!("вход в Discord не пройден: {text}"));
                if hold {
                    self.auth_hold_until = Some(Instant::now() + AUTH_HOLD);
                    self.log("повторю вход через 10 минут или после «Настройка Discord»");
                }
            }
        }
    }

    /// Рукопожатие и вход. Ошибка: текст и «не дёргать пользователя какое-то время».
    fn login(&mut self, conn: &mut Conn) -> Result<String, (String, bool)> {
        let app = self.cfg.discord.clone();
        let fail = |e: RpcError| (e.to_string(), false);
        let ready = conn.handshake(&app.client_id, CALL_TIMEOUT).map_err(|e| match e {
            RpcError::Closed(code, msg) => (format!("Discord не принял client_id ({code} {msg})"), true),
            e => (e.to_string(), false),
        })?;
        let user_of = |d: &Value| d["user"]["id"].as_str().map(str::to_string);
        let token_path = self.token_path();
        let now = oauth::now_unix();
        let authenticate = |conn: &mut Conn, tok: &Token| conn.call("AUTHENTICATE", json!({ "access_token": tok.access_token }), None, CALL_TIMEOUT);

        if let Some(mut tok) = Token::load(&token_path, &app.client_id) {
            let mut refreshed = false;
            if tok.stale(now)
                && let Some(rt) = tok.refresh_token.clone()
            {
                refreshed = true;
                match oauth::refresh(&app, &rt) {
                    Ok(t) => {
                        let _ = t.save(&token_path);
                        self.log("токен обновлён заранее");
                        tok = t;
                    }
                    Err(e) => self.log(&format!("не обновил токен: {e}")),
                }
            }
            if !tok.expired(now) {
                match authenticate(conn, &tok) {
                    Ok(d) => return Ok(user_of(&d).or_else(|| user_of(&ready)).unwrap_or_default()),
                    Err(e) if e.is_fatal() => return Err(fail(e)),
                    Err(e) => self.log(&format!("сохранённый токен не принят: {e}")),
                }
            }
            if !refreshed && let Some(rt) = tok.refresh_token.clone() {
                match oauth::refresh(&app, &rt) {
                    Ok(t) => {
                        let _ = t.save(&token_path);
                        self.log("токен обновлён");
                        match authenticate(conn, &t) {
                            Ok(d) => return Ok(user_of(&d).or_else(|| user_of(&ready)).unwrap_or_default()),
                            Err(e) if e.is_fatal() => return Err(fail(e)),
                            Err(e) => self.log(&format!("обновлённый токен не принят: {e}")),
                        }
                    }
                    Err(e) => self.log(&format!("не обновил токен: {e}")),
                }
            }
        }

        // вход с нуля: окно «Авторизовать» в самом Discord
        let pkce = app.client_secret.is_empty().then(Pkce::new);
        let mut args = json!({ "client_id": app.client_id, "scopes": app.scopes });
        if let Some(p) = &pkce {
            args["code_challenge"] = json!(p.challenge);
            args["code_challenge_method"] = json!("S256");
        }
        self.sh.link.store(LINK_NO_AUTH, Ordering::Relaxed);
        self.log(&format!(
            "прошу доступ: в Discord появится окно - нажми «Авторизовать»{}",
            if pkce.is_some() { " (вход без секрета, PKCE)" } else { "" }
        ));
        let data = conn.call("AUTHORIZE", args, None, AUTHORIZE_TIMEOUT).map_err(|e| {
            let hold = !e.is_fatal();
            (format!("доступ не выдан: {e}"), hold)
        })?;
        let code = data["code"].as_str().filter(|c| !c.is_empty()).ok_or(("Discord не прислал код".to_string(), true))?;
        let tok = oauth::exchange_code(&app, code, pkce.as_ref().map(|p| p.verifier.as_str())).map_err(|e| (e, true))?;
        if let Err(e) = tok.save(&token_path) {
            self.log(&format!("не смог сохранить токен: {e}"));
        }
        self.log("токен получен и сохранён рядом с программой");
        match authenticate(conn, &tok) {
            Ok(d) => Ok(user_of(&d).or_else(|| user_of(&ready)).unwrap_or_default()),
            Err(e) => Err((e.to_string(), !e.is_fatal())),
        }
    }

    fn after_login(&mut self) {
        for evt in GLOBAL_EVENTS {
            self.subscribe(evt, json!({}));
        }
        if let Ok(v) = self.call("GET_VOICE_SETTINGS", json!({}), None, CALL_TIMEOUT) {
            self.deaf = v["deaf"].as_bool();
            if self.deaf == Some(true) {
                self.log("звук у себя выключен (deaf)");
            }
        }
        if let Ok(v) = self.call("GET_SELECTED_VOICE_CHANNEL", json!({}), None, CALL_TIMEOUT) {
            let ch = v["id"].as_str().map(str::to_string);
            self.set_channel(ch);
        }
    }

    fn set_channel(&mut self, new: Option<String>) {
        if new == self.channel {
            return;
        }
        let old = std::mem::replace(&mut self.channel, new.clone());
        self.log(&format!("голосовой канал: {} → {}", short(&old), short(&new)));
        self.sh.in_channel.store(new.is_some(), Ordering::Relaxed);
        self.members.clear();
        if let Some(o) = &old {
            for evt in CHANNEL_EVENTS {
                let _ = self.call("UNSUBSCRIBE", json!({ "channel_id": o }), Some(evt), CALL_TIMEOUT);
            }
        }
        if let Some(n) = &new {
            for evt in CHANNEL_EVENTS {
                self.subscribe(evt, json!({ "channel_id": n }));
            }
            if let Ok(v) = self.call("GET_SELECTED_VOICE_CHANNEL", json!({}), None, CALL_TIMEOUT)
                && let Some(states) = v["voice_states"].as_array()
            {
                self.members = states.iter().filter_map(|s| s["user"]["id"].as_str().map(str::to_string)).collect();
            }
        }
        let outs = self.brain.feed(self.ms(), Input::Channel(new));
        self.apply(outs);
    }

    fn pump_discord(&mut self) {
        let mut got = Vec::new();
        let mut wait = Duration::from_millis(20);
        while let Some(conn) = self.conn.as_mut() {
            match conn.next_event(wait) {
                Ok(Some(v)) => got.push(v),
                Ok(None) => break,
                Err(e) => {
                    let text = e.to_string();
                    self.drop_conn(&text);
                    break;
                }
            }
            wait = Duration::ZERO;
            if got.len() > 200 {
                break;
            }
        }
        for v in got {
            self.on_event(&v);
        }
    }

    fn on_event(&mut self, v: &Value) {
        let d = &v["data"];
        let now = self.ms();
        let id = |x: &Value| x.as_str().unwrap_or("?").to_string();
        match v["evt"].as_str().unwrap_or("") {
            "VOICE_CHANNEL_SELECT" => self.set_channel(d["channel_id"].as_str().map(str::to_string)),
            "VOICE_CONNECTION_STATUS" => {
                let state = d["state"].as_str().unwrap_or("?").to_string();
                let ping = d["last_ping"].as_f64();
                if self.conn_state.as_deref() != Some(state.as_str()) {
                    self.log(&format!("связь Discord: {} → {state}", self.conn_state.as_deref().unwrap_or("?")));
                }
                self.recent.push(
                    now,
                    format!(
                        "связь {state}, пинг {} мс, средний {}",
                        ping.map(|p| format!("{p:.0}")).unwrap_or("?".into()),
                        d["average_ping"].as_f64().map(|p| format!("{p:.0}")).unwrap_or("?".into())
                    ),
                );
                self.conn_state = Some(state.clone());
                self.last_ping = ping;
                let outs = self.brain.feed(now, Input::Link { state, last_ping: ping });
                self.apply(outs);
            }
            "SPEAKING_START" => {
                let u = id(&d["user_id"]);
                self.recent.push(now, format!("заговорил {u}"));
                self.speech_starts += 1;
                let outs = self.brain.feed(now, Input::Speaking(u));
                self.apply(outs);
            }
            "SPEAKING_STOP" => self.recent.push(now, format!("замолчал {}", id(&d["user_id"]))),
            "VOICE_STATE_CREATE" => {
                let u = id(&d["user"]["id"]);
                self.recent.push(now, format!("в канал вошёл {u}"));
                self.members.insert(u);
            }
            "VOICE_STATE_UPDATE" => {
                let u = id(&d["user"]["id"]);
                let vs = &d["voice_state"];
                self.recent.push(
                    now,
                    format!(
                        "состояние {u}: заглушён у меня {}, громкость {}, сам выкл. микрофон {}, сам выкл. звук {}",
                        d["mute"].as_bool().unwrap_or(false),
                        d["volume"].as_f64().map(|x| format!("{x:.0}")).unwrap_or("?".into()),
                        vs["self_mute"].as_bool().unwrap_or(false),
                        vs["self_deaf"].as_bool().unwrap_or(false)
                    ),
                );
                self.members.insert(u);
            }
            "VOICE_STATE_DELETE" => {
                let u = id(&d["user"]["id"]);
                self.recent.push(now, format!("из канала вышел {u}"));
                self.members.remove(&u);
            }
            "VOICE_SETTINGS_UPDATE" => {
                if let Some(deaf) = d["deaf"].as_bool()
                    && Some(deaf) != self.deaf
                {
                    self.deaf = Some(deaf);
                    self.log(if deaf { "звук у себя выключен (deaf)" } else { "звук у себя включён" });
                }
            }
            "ERROR" => self.log(&format!("Discord прислал ошибку: {} {}", d["code"], d["message"].as_str().unwrap_or(""))),
            _ => {}
        }
    }

    // ---------- решения ----------

    fn apply(&mut self, outs: Vec<Output>) {
        for o in outs {
            match o {
                Output::Note(t) => self.log(&t),
                Output::Rejoin { channel_id, reason } => self.rejoin(&channel_id, &reason),
                Output::Manual { channel_id, away_ms } => {
                    self.mark(&format!("МЕТКА: перезашёл руками (канал {channel_id}, вне канала {away_ms} мс, программа перед этим не перезаходила)"))
                }
            }
        }
    }

    fn pause(&mut self, d: Duration) {
        if let Some(conn) = self.conn.as_mut()
            && let Err(e) = conn.pause(d)
        {
            let text = e.to_string();
            self.drop_conn(&text);
        }
    }

    fn rejoin(&mut self, channel: &str, reason: &str) {
        self.log(&format!("ПЕРЕЗАХОД в канал {channel}: {reason}"));
        let t0 = Instant::now();
        let (mut ok, mut attempts) = (false, 0);
        if self.conn.is_none() {
            self.log("перезаход невозможен: нет связи с Discord");
        } else {
            if let Err(e) = self.call("SELECT_VOICE_CHANNEL", json!({ "channel_id": null }), None, CALL_TIMEOUT) {
                self.log(&format!("выход из канала: {e}"));
            }
            self.pause(Duration::from_millis(self.cfg.rejoin_pause_ms));
            let tries = 1 + self.cfg.rejoin_retries;
            while attempts < tries && self.conn.is_some() {
                attempts += 1;
                match self.call("SELECT_VOICE_CHANNEL", json!({ "channel_id": channel, "force": true, "timeout": 10 }), None, Duration::from_secs(15)) {
                    Ok(_) => {
                        ok = true;
                        break;
                    }
                    Err(e) => {
                        self.log(&format!("вход в канал не удался (попытка {attempts} из {tries}): {e}"));
                        if attempts < tries {
                            self.pause(Duration::from_millis(self.cfg.rejoin_retry_pause_ms));
                        }
                    }
                }
            }
        }
        let ms = t0.elapsed().as_millis();
        if ok {
            self.owed = None;
            self.sh.rejoins.fetch_add(1, Ordering::Relaxed);
            self.log(&format!("перезаход готов за {ms} мс (попыток входа: {attempts})"));
        } else if self.cfg.rejoin_late_tries > 0 {
            let delay = Duration::from_millis(self.cfg.rejoin_late_first_ms);
            self.owed = Some(Owed { channel: channel.to_string(), next: Instant::now() + delay, delay, left: self.cfg.rejoin_late_tries });
            self.log(&format!("перезаход НЕ удался за {ms} мс (попыток входа: {attempts}) - буду пробовать вернуть в канал ещё"));
        } else {
            self.log(&format!("перезаход НЕ удался за {ms} мс (попыток входа: {attempts}) - зайди в канал руками"));
        }
        let outs = self.brain.feed(self.ms(), Input::RejoinDone { ok });
        self.apply(outs);
    }

    /// Возвращает человека в канал, из которого мы его вывели и не смогли завести обратно.
    /// Пауза между попытками растёт вдвое, но не больше 30 с.
    fn late_return(&mut self) {
        let Some(o) = &self.owed else { return };
        // раньше срока не смотрим даже на канал: событие о нашем же выходе может ещё не дойти
        if self.conn.is_none() || Instant::now() < o.next {
            return;
        }
        if self.channel.is_some() {
            self.owed = None;
            self.log("человек уже в канале - возвращать не нужно");
            return;
        }
        let channel = o.channel.clone();
        match self.call("SELECT_VOICE_CHANNEL", json!({ "channel_id": channel, "force": true, "timeout": 10 }), None, Duration::from_secs(15)) {
            Ok(_) => {
                self.owed = None;
                self.sh.rejoins.fetch_add(1, Ordering::Relaxed);
                self.log(&format!("вернул в канал {channel} с опозданием"));
                let outs = self.brain.feed(self.ms(), Input::RejoinDone { ok: true });
                self.apply(outs);
            }
            Err(e) => {
                let Some(o) = self.owed.as_mut() else { return };
                o.left -= 1;
                if o.left == 0 {
                    self.owed = None;
                    self.log(&format!("вернуть в канал {channel} не вышло: {e} - зайди руками"));
                } else {
                    o.delay = (o.delay * 2).min(Duration::from_secs(30));
                    o.next = Instant::now() + o.delay;
                    let (left, secs) = (o.left, o.delay.as_millis());
                    self.log(&format!("вернуть в канал пока не вышло: {e}; ещё попыток {left}, следующая через {secs} мс"));
                }
            }
        }
    }

    // ---------- журнал ----------

    fn state_line(&self) -> String {
        let canary = if self.canary_addrs.is_empty() {
            "нет ответов".to_string()
        } else {
            self.canary_addrs.iter().map(|(s, a)| format!("{s} → {a}")).collect::<Vec<_>>().join(", ")
        };
        let last = self.canary_last_reply.map(|t| format!(", последний ответ {} мс назад", self.ms().saturating_sub(t))).unwrap_or_default();
        format!(
            "канал {}, людей {}, связь {} пинг {} мс, звук у себя {}, канарейка: {canary}{last}, перезаходов {}, лечение {}",
            short(&self.channel),
            self.members.len(),
            self.conn_state.as_deref().unwrap_or("?"),
            self.last_ping.map(|p| format!("{p:.0}")).unwrap_or("?".into()),
            match self.deaf {
                Some(true) => "выкл",
                Some(false) => "вкл",
                None => "?",
            },
            self.sh.rejoins.load(Ordering::Relaxed),
            if self.cfg.heal { "вкл" } else { "выкл" }
        )
    }

    fn summary(&mut self) {
        if self.last_summary.elapsed() < Duration::from_secs(self.cfg.summary_s) {
            return;
        }
        self.last_summary = Instant::now();
        let link = match self.sh.link.load(Ordering::Relaxed) {
            LINK_OK => "Discord на связи",
            LINK_NO_AUTH => "вход не пройден",
            _ => "Discord не найден",
        };
        let line = format!("сводка: {link}, {}, речь: начал {} раз", self.state_line(), self.speech_starts);
        self.speech_starts = 0;
        self.log(&line);
    }

    fn mark(&mut self, title: &str) {
        self.log(title);
        self.log(&format!("  сейчас: {}", self.state_line()));
        let now = self.ms();
        let rows = self.recent.dump(now);
        if rows.is_empty() {
            self.log("  за 15 с показаний нет");
        }
        for r in rows {
            self.log(&r);
        }
    }
}

/// Работает, пока не выставлен `quit`.
pub fn run(sh: Arc<Shared>, opt: Options) {
    let mut e = Engine::new(sh, opt);
    e.log(&format!(
        "запуск Глухаря {}, папка {}{}",
        env!("CARGO_PKG_VERSION"),
        e.opt.home.display(),
        if e.cfg.heal { "" } else { ", лечение выключено" }
    ));
    e.start_canary();
    while !e.sh.quit.load(Ordering::Relaxed) {
        e.commands();
        e.sync_heal();
        e.reload_config();
        if e.conn.is_none() {
            e.connect();
        }
        e.pump_discord();
        e.pump_canary();
        e.canary_tick();
        let outs = e.brain.tick(e.ms());
        e.apply(outs);
        e.late_return();
        e.summary();
        if e.conn.is_none() {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    e.canary_stop.store(true, Ordering::Relaxed);
    e.log("выход");
}
