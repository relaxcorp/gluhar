//! Настройки: `gluhar.json` рядом с программой.
//!
//! Читаем терпимо: незнакомые поля не трогаем и сохраняем как были, пропущенные
//! и кривые берём по умолчанию, битый файл не перезаписываем.

use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_FILE: &str = "gluhar.json";
pub const TOKEN_FILE: &str = "gluhar-token.json";
pub const JOURNAL_FILE: &str = "gluhar.log";

pub const DEFAULT_REDIRECT: &str = "http://localhost";
pub const DEFAULT_TOKEN_URL: &str = "https://discord.com/api/oauth2/token";

#[derive(Debug, Clone, PartialEq)]
pub struct Discord {
    pub client_id: String,
    /// Пусто - входим по PKCE без секрета (нужен «Public Client» в настройках приложения).
    pub client_secret: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub token_url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub discord: Discord,
    /// Лечить (перезаходить) или только писать журнал.
    pub heal: bool,

    pub canary_enabled: bool,
    pub stun_servers: Vec<String>,
    pub canary_interval_ms: u64,
    /// Перезаходить, если сменился внешний адрес или порт.
    pub canary_on_change: bool,
    /// Перезаходить, если ответов не было дольше `canary_gap_ms`, а потом они вернулись.
    /// Замер на живом стенде 03.12: Discord сам переживает смену порта/обрыв на одном IP
    /// за 2-4 с (keepalive пробивает новый NAT-порт). Поэтому порог с запасом - иначе
    /// дёргаем реконнект посреди живого разговора на моргании, которое зажило бы само.
    pub canary_on_gap: bool,
    pub canary_gap_ms: u64,
    /// Столько без ответов - «сети нет»: ждём возврата, потом один перезаход.
    pub canary_no_network_ms: u64,
    /// Пауза между событием канарейки и перезаходом: туннель встаёт, а чужая речь
    /// за это время доказывает, что звук жив.
    pub canary_rejoin_after_ms: u64,

    pub link_heals: bool,
    pub link_bad_state_ms: u64,
    pub link_ping_ms: u64,
    pub link_ping_hold_ms: u64,
    pub link_ping_fast_ms: u64,

    pub rejoin_pause_ms: u64,
    pub rejoin_retries: u64,
    pub rejoin_retry_pause_ms: u64,
    /// Поздние попытки вернуть в канал, если перезаход не удался и человек остался снаружи.
    pub rejoin_late_tries: u64,
    pub rejoin_late_first_ms: u64,
    pub rejoin_min_gap_ms: u64,
    pub rejoin_max_per_window: u64,
    pub rejoin_window_ms: u64,

    pub manual_rejoin_ms: u64,
    pub summary_s: u64,
    /// Аварийный хоткей, например "Ctrl+Alt+R". Нажал - немедленный перезаход в войс.
    pub hotkey: String,
    /// Показывать живое окно журнала при запуске. По умолчанию выкл (включается в настройках).
    pub show_monitor: bool,
    /// Турбо: мгновенный детект глухоты по входящему голосовому трафику (ETW). Требует прав
    /// администратора (один UAC). По умолчанию выкл; без него работает пинг-ветка.
    pub turbo: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            discord: Discord {
                client_id: String::new(),
                client_secret: String::new(),
                redirect_uri: DEFAULT_REDIRECT.into(),
                scopes: vec!["rpc".into()],
                token_url: DEFAULT_TOKEN_URL.into(),
            },
            heal: true,
            canary_enabled: true,
            stun_servers: vec!["stun.l.google.com:19302".into(), "stun.cloudflare.com:3478".into()],
            canary_interval_ms: 400,
            canary_on_change: true,
            canary_on_gap: true,
            canary_gap_ms: 6000,
            canary_no_network_ms: 10_000,
            canary_rejoin_after_ms: 1500,
            // Живой прогон у босса (AdGuard VPN, 04.12): при обрыве звука Discord держит
            // VOICE_CONNECTED, адрес (канарейка) стабилен - молчат оба прежних повода. Срабатывал
            // только датчик пинга (голосовой RTT в VOICE_CONNECTION_STATUS взлетает до таймаута),
            // но стоял в режиме «только журнал». Поэтому лечение по пингу включено по умолчанию,
            // а удержание укорочено с 10 до 3 с: 10 с глухоты - это уже сорванный разговор.
            link_heals: true,
            link_bad_state_ms: 8000,
            link_ping_ms: 500,
            // серая зона (пинг 500..fast) - короткое удержание, чтоб не дёргаться на случайном лаге
            link_ping_hold_ms: 1500,
            // явный таймаут голосового пинга: лечим мгновенно, без удержания
            link_ping_fast_ms: 2000,
            rejoin_pause_ms: 700,
            rejoin_retries: 2,
            rejoin_retry_pause_ms: 1500,
            rejoin_late_tries: 8,
            rejoin_late_first_ms: 5000,
            rejoin_min_gap_ms: 20_000,
            rejoin_max_per_window: 3,
            rejoin_window_ms: 300_000,
            manual_rejoin_ms: 20_000,
            summary_s: 45,
            hotkey: crate::hotkey::DEFAULT.to_string(),
            show_monitor: false,
            turbo: false,
        }
    }
}

/// Что получилось при чтении файла.
#[derive(Debug, PartialEq)]
pub enum Loaded {
    Missing,
    Ok,
    /// Файл есть, но это не JSON-объект: работаем на умолчаниях и файл не трогаем.
    Broken,
}

fn num(v: &Value, key: &str, d: u64, min: u64, max: u64) -> u64 {
    v.get(key).and_then(Value::as_u64).map(|x| x.clamp(min, max)).unwrap_or(d)
}

fn flag(v: &Value, key: &str, d: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(d)
}

fn text(v: &Value, key: &str, d: &str) -> String {
    match v.get(key).and_then(Value::as_str) {
        Some(s) => s.trim().trim_matches('"').trim().to_string(),
        None => d.to_string(),
    }
}

fn list(v: &Value, key: &str, d: &[String]) -> Vec<String> {
    let got: Vec<String> = v
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    if got.is_empty() { d.to_vec() } else { got }
}

impl Config {
    pub fn from_value(v: &Value) -> Self {
        let d = Self::default();
        let empty = json!({});
        let dc = v.get("discord").filter(|x| x.is_object()).unwrap_or(&empty);
        let cn = v.get("canary").filter(|x| x.is_object()).unwrap_or(&empty);
        let li = v.get("link").filter(|x| x.is_object()).unwrap_or(&empty);
        let rj = v.get("rejoin").filter(|x| x.is_object()).unwrap_or(&empty);
        let redirect = text(dc, "redirect_uri", &d.discord.redirect_uri);
        let token_url = text(dc, "token_url", &d.discord.token_url);
        Self {
            discord: Discord {
                client_id: text(dc, "client_id", ""),
                client_secret: text(dc, "client_secret", ""),
                redirect_uri: if redirect.is_empty() { d.discord.redirect_uri.clone() } else { redirect },
                scopes: list(dc, "scopes", &d.discord.scopes),
                token_url: if token_url.is_empty() { d.discord.token_url.clone() } else { token_url },
            },
            heal: flag(v, "heal", d.heal),
            canary_enabled: flag(cn, "enabled", d.canary_enabled),
            stun_servers: list(cn, "servers", &d.stun_servers),
            canary_interval_ms: num(cn, "interval_ms", d.canary_interval_ms, 100, 60_000),
            canary_on_change: flag(cn, "on_address_change", d.canary_on_change),
            canary_on_gap: flag(cn, "on_gap", d.canary_on_gap),
            canary_gap_ms: num(cn, "gap_ms", d.canary_gap_ms, 200, 600_000),
            canary_no_network_ms: num(cn, "no_network_ms", d.canary_no_network_ms, 1000, 3_600_000),
            canary_rejoin_after_ms: num(cn, "rejoin_after_ms", d.canary_rejoin_after_ms, 0, 60_000),
            link_heals: flag(li, "heals", d.link_heals),
            link_bad_state_ms: num(li, "bad_state_ms", d.link_bad_state_ms, 500, 600_000),
            link_ping_ms: num(li, "ping_ms", d.link_ping_ms, 50, 60_000),
            link_ping_hold_ms: num(li, "ping_hold_ms", d.link_ping_hold_ms, 100, 600_000),
            link_ping_fast_ms: num(li, "ping_fast_ms", d.link_ping_fast_ms, 600, 100_000),
            rejoin_pause_ms: num(rj, "pause_ms", d.rejoin_pause_ms, 0, 30_000),
            rejoin_retries: num(rj, "retries", d.rejoin_retries, 0, 10),
            rejoin_retry_pause_ms: num(rj, "retry_pause_ms", d.rejoin_retry_pause_ms, 0, 60_000),
            rejoin_late_tries: num(rj, "late_tries", d.rejoin_late_tries, 0, 50),
            rejoin_late_first_ms: num(rj, "late_first_ms", d.rejoin_late_first_ms, 100, 600_000),
            rejoin_min_gap_ms: num(rj, "min_gap_ms", d.rejoin_min_gap_ms, 0, 3_600_000),
            rejoin_max_per_window: num(rj, "max_per_window", d.rejoin_max_per_window, 1, 100),
            rejoin_window_ms: num(rj, "window_ms", d.rejoin_window_ms, 1000, 86_400_000),
            manual_rejoin_ms: num(v, "manual_rejoin_ms", d.manual_rejoin_ms, 1000, 600_000),
            summary_s: num(v, "summary_s", d.summary_s, 5, 3600),
            hotkey: {
                let h = text(v, "hotkey", &d.hotkey);
                if crate::hotkey::parse(&h).is_some() { h } else { d.hotkey.clone() }
            },
            show_monitor: flag(v, "show_monitor", d.show_monitor),
            turbo: flag(v, "turbo", d.turbo),
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "discord": {
                "client_id": self.discord.client_id,
                "client_secret": self.discord.client_secret,
                "redirect_uri": self.discord.redirect_uri,
                "scopes": self.discord.scopes,
                "token_url": self.discord.token_url,
            },
            "heal": self.heal,
            "canary": {
                "enabled": self.canary_enabled,
                "servers": self.stun_servers,
                "interval_ms": self.canary_interval_ms,
                "on_address_change": self.canary_on_change,
                "on_gap": self.canary_on_gap,
                "gap_ms": self.canary_gap_ms,
                "no_network_ms": self.canary_no_network_ms,
                "rejoin_after_ms": self.canary_rejoin_after_ms,
            },
            "link": {
                "heals": self.link_heals,
                "bad_state_ms": self.link_bad_state_ms,
                "ping_ms": self.link_ping_ms,
                "ping_hold_ms": self.link_ping_hold_ms,
                "ping_fast_ms": self.link_ping_fast_ms,
            },
            "rejoin": {
                "pause_ms": self.rejoin_pause_ms,
                "retries": self.rejoin_retries,
                "retry_pause_ms": self.rejoin_retry_pause_ms,
                "late_tries": self.rejoin_late_tries,
                "late_first_ms": self.rejoin_late_first_ms,
                "min_gap_ms": self.rejoin_min_gap_ms,
                "max_per_window": self.rejoin_max_per_window,
                "window_ms": self.rejoin_window_ms,
            },
            "manual_rejoin_ms": self.manual_rejoin_ms,
            "summary_s": self.summary_s,
            "hotkey": self.hotkey,
            "show_monitor": self.show_monitor,
            "turbo": self.turbo,
        })
    }

    pub fn load(path: &Path) -> (Self, Loaded) {
        let Ok(text) = fs::read_to_string(path) else { return (Self::default(), Loaded::Missing) };
        match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
            Ok(v) if v.is_object() => (Self::from_value(&v), Loaded::Ok),
            _ => (Self::default(), Loaded::Broken),
        }
    }

    /// Пишет свои поля поверх того, что уже лежит в файле: чужие поля остаются.
    /// Битый файл не трогаем - там могли быть данные приложения, набранные руками.
    pub fn save(&self, path: &Path) -> bool {
        let mut base = match fs::read_to_string(path) {
            Ok(t) => match serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')) {
                Ok(v) if v.is_object() => v,
                _ => return false,
            },
            Err(_) => Value::Object(Map::new()),
        };
        merge(&mut base, self.to_value());
        let text = serde_json::to_string_pretty(&base).unwrap_or_default();
        fs::write(path, text + "\n").is_ok()
    }

    pub fn has_app(&self) -> bool {
        !self.discord.client_id.is_empty()
    }
}

fn merge(base: &mut Value, ours: Value) {
    match (base, ours) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(slot) if slot.is_object() && v.is_object() => merge(slot, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

/// Папка рядом с программой: там настройки, токен и журнал.
pub fn home_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

/// Время изменения файла: по нему замечаем правки в Блокноте.
pub fn stamp(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(name);
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn defaults_roundtrip_and_unknown_fields() {
        let d = dir("cfg-roundtrip");
        let p = d.join("c.json");
        assert_eq!(Config::load(&p), (Config::default(), Loaded::Missing));

        fs::write(&p, r#"{"mine": {"keep": 1}, "discord": {"client_id": " 123 ", "extra": true}, "canary": {"interval_ms": 5}}"#).unwrap();
        let (c, how) = Config::load(&p);
        assert_eq!(how, Loaded::Ok);
        assert_eq!(c.discord.client_id, "123");
        assert_eq!(c.canary_interval_ms, 100, "слишком частый опрос подрезается");
        assert!(c.save(&p));
        let v: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["mine"]["keep"], 1, "чужое поле на месте");
        assert_eq!(v["discord"]["extra"], true, "чужое поле внутри раздела на месте");
        assert_eq!(v["rejoin"]["min_gap_ms"], 20_000, "недостающее дописано");
        assert_eq!(Config::load(&p).0, c);
    }

    #[test]
    fn wrong_types_fall_back() {
        let v: Value = serde_json::from_str(
            r#"{"heal": "да", "discord": [1,2], "canary": {"servers": [1, "", "  "], "gap_ms": -3, "on_gap": "нет"},
                "link": {"ping_ms": "много"}, "rejoin": {"retries": 1e9, "max_per_window": 0}}"#,
        )
        .unwrap();
        let c = Config::from_value(&v);
        let d = Config::default();
        assert_eq!(c.heal, d.heal);
        assert_eq!(c.discord, d.discord);
        assert_eq!(c.stun_servers, d.stun_servers);
        assert_eq!(c.canary_gap_ms, d.canary_gap_ms);
        assert_eq!(c.canary_on_gap, d.canary_on_gap);
        assert_eq!(c.link_ping_ms, d.link_ping_ms);
        assert_eq!(c.rejoin_retries, d.rejoin_retries, "1e9 - число с плавающей точкой, не целое: берём умолчание");
        assert_eq!(c.rejoin_max_per_window, 1, "ноль подрезан до единицы");
    }

    #[test]
    fn broken_file_is_not_overwritten() {
        let d = dir("cfg-broken");
        let p = d.join("c.json");
        fs::write(&p, "{\"discord\": {\"client_id\": \"1\",").unwrap();
        let (c, how) = Config::load(&p);
        assert_eq!(how, Loaded::Broken);
        assert_eq!(c, Config::default());
        assert!(!c.save(&p));
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"discord\": {\"client_id\": \"1\",");
        fs::write(&p, "[1,2,3]").unwrap();
        assert_eq!(Config::load(&p).1, Loaded::Broken);
        fs::write(&p, "\u{feff}{\"heal\": false}").unwrap();
        let (c, how) = Config::load(&p);
        assert_eq!(how, Loaded::Ok, "Блокнот иногда ставит BOM");
        assert!(!c.heal);
    }
}
