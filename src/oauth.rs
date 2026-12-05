//! Вход в Discord: обмен кода на токен, обновление токена, хранение рядом с программой.
//!
//! Основной путь, как у всех живых плагинов StreamDeck: `client_id` + `client_secret`.
//! Без секрета - PKCE (S256); по доке OAuth2 обмен кода так разрешён любому
//! приложению, а обновление токена без секрета - только при «Public Client».

use crate::config::Discord;
use crate::http;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix-время в секундах, когда токен истечёт. 0 - неизвестно.
    pub expires_at: u64,
    /// Для какого приложения выдан: сменили приложение - токен в мусор.
    pub client_id: String,
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Token {
    pub fn expired(&self, now: u64) -> bool {
        self.expires_at != 0 && now + 60 >= self.expires_at
    }

    /// Пора обновить заранее, пока он ещё жив.
    pub fn stale(&self, now: u64) -> bool {
        self.expires_at != 0 && now + 24 * 3600 >= self.expires_at
    }

    pub fn load(path: &Path, client_id: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
        let t = Self {
            access_token: v["access_token"].as_str()?.to_string(),
            refresh_token: v["refresh_token"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
            expires_at: v["expires_at"].as_u64().unwrap_or(0),
            client_id: v["client_id"].as_str().unwrap_or_default().to_string(),
        };
        (!t.access_token.is_empty() && t.client_id == client_id).then_some(t)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let v = json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "expires_at": self.expires_at,
            "client_id": self.client_id,
        });
        fs::write(path, serde_json::to_string_pretty(&v).unwrap_or_default())
    }
}

/// Пара для PKCE: `verifier` остаётся у нас, `challenge` уходит в AUTHORIZE.
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn new() -> Self {
        let mut raw = [0u8; 48];
        crate::random::fill(&mut raw);
        Self::from_verifier(base64url(&raw))
    }

    pub fn from_verifier(verifier: String) -> Self {
        let challenge = base64url(&crate::sha256::digest(verifier.as_bytes()));
        Self { verifier, challenge }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

/// base64url без `=` в конце (RFC 4648, §5).
pub fn base64url(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Поля запроса обмена кода. Секрет - если он задан, иначе `code_verifier`.
pub fn code_form(app: &Discord, code: &str, verifier: Option<&str>) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("redirect_uri", app.redirect_uri.clone()),
        ("client_id", app.client_id.clone()),
    ];
    if !app.client_secret.is_empty() {
        f.push(("client_secret", app.client_secret.clone()));
    }
    if let Some(v) = verifier {
        f.push(("code_verifier", v.to_string()));
    }
    f
}

pub fn refresh_form(app: &Discord, refresh_token: &str) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
        ("client_id", app.client_id.clone()),
    ];
    if !app.client_secret.is_empty() {
        f.push(("client_secret", app.client_secret.clone()));
    }
    f
}

/// Разбор ответа токен-сервера. Ошибку отдаём понятной строкой без секретов.
pub fn parse_token_reply(status: u16, body: &str, client_id: &str, now: u64) -> Result<Token, String> {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let err = v["error"].as_str().unwrap_or("?");
        let desc = v["error_description"].as_str().unwrap_or("");
        let hint = match err {
            "invalid_client" => " - проверь client_id и client_secret",
            "invalid_grant" => " - код или токен не подошёл; частая причина: redirect URI в настройках не совпадает с прописанным на портале",
            "invalid_request" if desc.contains("code_verifier") => " - для входа без секрета нужен PKCE и «Public Client»",
            _ => "",
        };
        return Err(format!("сервер токенов ответил {status}: {err} {desc}{hint}").trim_end().to_string());
    }
    let access = v["access_token"].as_str().filter(|s| !s.is_empty()).ok_or("в ответе нет access_token")?;
    Ok(Token {
        access_token: access.to_string(),
        refresh_token: v["refresh_token"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
        expires_at: v["expires_in"].as_u64().map(|s| now + s).unwrap_or(0),
        client_id: client_id.to_string(),
    })
}

fn post(app: &Discord, form: &[(&'static str, String)]) -> Result<Token, String> {
    let pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (status, body) = http::post_form(&app.token_url, &pairs, HTTP_TIMEOUT)?;
    parse_token_reply(status, &body, &app.client_id, now_unix())
}

pub fn exchange_code(app: &Discord, code: &str, verifier: Option<&str>) -> Result<Token, String> {
    post(app, &code_form(app, code, verifier))
}

pub fn refresh(app: &Discord, refresh_token: &str) -> Result<Token, String> {
    post(app, &refresh_form(app, refresh_token))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(secret: &str) -> Discord {
        Discord {
            client_id: "111".into(),
            client_secret: secret.into(),
            redirect_uri: "http://localhost".into(),
            scopes: vec!["rpc".into()],
            token_url: "http://127.0.0.1:1/".into(),
        }
    }

    #[test]
    fn base64url_vectors() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(b"foob"), "Zm9vYg");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn pkce_rfc7636_example() {
        // RFC 7636, приложение B
        let p = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
        assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let fresh = Pkce::new();
        assert_eq!(fresh.verifier.len(), 64, "в пределах 43..128 из RFC");
        assert!(fresh.verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }

    #[test]
    fn forms() {
        let with_secret = code_form(&app("s3"), "c0de", None);
        assert!(with_secret.contains(&("client_secret", "s3".into())));
        assert!(with_secret.contains(&("redirect_uri", "http://localhost".into())));
        assert!(!with_secret.iter().any(|(k, _)| *k == "code_verifier"));

        let pkce = code_form(&app(""), "c0de", Some("ver"));
        assert!(!pkce.iter().any(|(k, _)| *k == "client_secret"));
        assert!(pkce.contains(&("code_verifier", "ver".into())));
        assert!(pkce.contains(&("client_id", "111".into())));

        let r = refresh_form(&app("s3"), "rt");
        assert_eq!(r[0], ("grant_type", "refresh_token".into()));
        assert!(r.contains(&("refresh_token", "rt".into())));
        assert!(r.contains(&("client_secret", "s3".into())));
    }

    #[test]
    fn replies() {
        let ok = parse_token_reply(200, r#"{"access_token":"A","refresh_token":"R","expires_in":604800,"token_type":"Bearer"}"#, "111", 1000)
            .unwrap();
        assert_eq!(ok, Token { access_token: "A".into(), refresh_token: Some("R".into()), expires_at: 605_800, client_id: "111".into() });
        assert!(!ok.expired(1000));
        assert!(ok.expired(605_800 - 30));
        assert!(ok.stale(605_800 - 3600));

        let e = parse_token_reply(401, r#"{"error":"invalid_client"}"#, "111", 0).unwrap_err();
        assert!(e.contains("invalid_client") && e.contains("client_secret"), "{e}");
        let e = parse_token_reply(400, r#"{"error":"invalid_grant","error_description":"Invalid \"redirect_uri\" in request."}"#, "111", 0)
            .unwrap_err();
        assert!(e.contains("redirect URI"), "{e}");
        assert!(parse_token_reply(200, "<html>", "111", 0).is_err());
        assert!(parse_token_reply(200, r#"{"access_token":""}"#, "111", 0).is_err());
    }

    #[test]
    fn storage() {
        let d = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/token");
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = d.join("t.json");
        assert_eq!(Token::load(&p, "111"), None);
        let t = Token { access_token: "A".into(), refresh_token: None, expires_at: 5, client_id: "111".into() };
        t.save(&p).unwrap();
        assert_eq!(Token::load(&p, "111"), Some(t));
        assert_eq!(Token::load(&p, "222"), None, "чужое приложение - токен не годится");
        fs::write(&p, "мусор").unwrap();
        assert_eq!(Token::load(&p, "111"), None);
    }
}
