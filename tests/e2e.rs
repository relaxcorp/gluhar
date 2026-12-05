//! Сквозные прогоны настоящего движка против подделок Discord, сервера токенов и STUN.
//! Подделка Discord слушает unix-сокет, поэтому прогоны - только вне Windows.
#![cfg(unix)]

mod common;

use common::*;
use gluhar::ipc::Conn;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

struct World {
    dir: std::path::PathBuf,
    auth: Arc<Mutex<Auth>>,
    oauth: FakeOAuth,
    discord: FakeDiscord,
    stun: FakeStun,
}

fn world(name: &str, channel: Option<&str>, secret: &str, extra: serde_json::Value) -> World {
    let dir = test_dir(name);
    let auth = Arc::new(Mutex::new(Auth { secret: SECRET.into(), redirect: "http://localhost".into(), ..Default::default() }));
    let oauth = FakeOAuth::start(auth.clone());
    let discord = FakeDiscord::start(&dir, auth.clone(), channel);
    let stun = FakeStun::start("203.0.113.5:40000");
    write_config(&dir, &oauth.url, &[&stun.addr], secret, extra);
    World { dir, auth, oauth, discord, stun }
}

fn logged_in(w: &World, r: &Running) {
    wait_until("вход и подписки", T, || w.discord.subscribed("VOICE_CHANNEL_SELECT", None) && r.logged("вошёл в Discord"));
}

#[test]
fn login_from_scratch_then_with_saved_token() {
    let w = world("login", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));

    let auth = &w.discord.cmds("AUTHORIZE")[0].args;
    assert_eq!(auth["client_id"], CLIENT_ID);
    assert_eq!(auth["scopes"], json!(["rpc"]));
    assert!(auth.get("code_challenge").is_none(), "с секретом PKCE не шлём");
    let req = w.auth.lock().unwrap().requests[0].clone();
    assert_eq!(req["grant_type"], "authorization_code");
    assert_eq!(req["client_secret"], SECRET);
    assert_eq!(req["redirect_uri"], "http://localhost");
    assert!(req["code"].starts_with("code-"));
    let tok: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(w.dir.join("gluhar-token.json")).unwrap()).unwrap();
    assert_eq!(tok["access_token"], "at-2");
    assert!(tok["expires_at"].as_u64().unwrap() > gluhar::oauth::now_unix() + 600_000);
    for evt in ["VOICE_CHANNEL_SELECT", "VOICE_CONNECTION_STATUS", "VOICE_SETTINGS_UPDATE"] {
        assert!(w.discord.subscribed(evt, None), "{evt}");
    }
    for evt in ["SPEAKING_START", "SPEAKING_STOP", "VOICE_STATE_CREATE", "VOICE_STATE_UPDATE", "VOICE_STATE_DELETE"] {
        assert!(w.discord.subscribed(evt, Some("vc1")), "{evt}");
    }
    let text = r.text();
    assert!(!text.contains("at-2") && !text.contains(SECRET), "токены и секрет в журнал не попадают");
    r.stop();

    // второй запуск: сохранённый токен, без окна «Авторизовать» и без сервера токенов
    w.discord.clear_log();
    let mut r = Running::start(&w.dir);
    wait_until("второй вход", T, || w.discord.has("AUTHENTICATE") && w.discord.has("SUBSCRIBE"));
    assert!(!w.discord.has("AUTHORIZE"));
    assert_eq!(w.discord.cmds("AUTHENTICATE")[0].args["access_token"], "at-2");
    assert_eq!(w.oauth.grants(), vec!["authorization_code"]);
    r.stop();
}

#[test]
fn expired_token_is_refreshed() {
    let w = world("refresh", None, SECRET, json!({}));
    w.auth.lock().unwrap().valid_refresh.insert("rt-old".into());
    std::fs::write(
        w.dir.join("gluhar-token.json"),
        json!({"access_token": "at-old", "refresh_token": "rt-old", "expires_at": 1000, "client_id": CLIENT_ID}).to_string(),
    )
    .unwrap();
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    assert!(!w.discord.has("AUTHORIZE"));
    assert_eq!(w.oauth.grants(), vec!["refresh_token"]);
    let req = w.auth.lock().unwrap().requests[0].clone();
    assert_eq!(req["refresh_token"], "rt-old");
    assert_eq!(req["client_secret"], SECRET);
    let new = w.discord.cmds("AUTHENTICATE")[0].args["access_token"].as_str().unwrap().to_string();
    assert!(new.starts_with("at-") && new != "at-old");
    r.stop();
}

#[test]
fn rejected_token_falls_back_to_authorize() {
    let w = world("rejected", None, SECRET, json!({}));
    let far = gluhar::oauth::now_unix() + 100_000;
    std::fs::write(
        w.dir.join("gluhar-token.json"),
        json!({"access_token": "at-revoked", "refresh_token": null, "expires_at": far, "client_id": CLIENT_ID}).to_string(),
    )
    .unwrap();
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    let auths = w.discord.cmds("AUTHENTICATE");
    assert_eq!(auths[0].args["access_token"], "at-revoked");
    assert!(r.logged("сохранённый токен не принят: ошибка Discord 4009"));
    assert!(w.discord.has("AUTHORIZE"));
    assert_eq!(w.oauth.grants(), vec!["authorization_code"]);
    r.stop();
}

#[test]
fn pkce_without_secret() {
    let w = world("pkce", None, "", json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    let a = &w.discord.cmds("AUTHORIZE")[0].args;
    assert_eq!(a["code_challenge_method"], "S256");
    assert_eq!(a["code_challenge"].as_str().unwrap().len(), 43);
    let req = w.auth.lock().unwrap().requests[0].clone();
    assert!(!req.contains_key("client_secret"));
    assert_eq!(req["code_verifier"].len(), 64);
    assert!(r.logged("вход без секрета, PKCE"));
    r.stop();
}

#[test]
fn declined_authorize_waits_instead_of_nagging() {
    let w = world("declined", None, SECRET, json!({}));
    w.discord.set_deny_authorize(true);
    let mut r = Running::start(&w.dir);
    wait_until("отказ", T, || r.logged("доступ не выдан: ошибка Discord 5000"));
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(w.discord.cmds("AUTHORIZE").len(), 1, "окно «Авторизовать» не повторяется каждые 3 с");
    assert!(r.logged("повторю вход через 10 минут"));
    r.stop();
}

#[test]
fn fake_follows_docs_4006_and_5003() {
    // сама подделка: без входа команды дают 4006, вход без force в занятый голос - 5003
    let w = world("errors", Some("vc1"), SECRET, json!({}));
    let (mut c, _) = Conn::open(Some(&w.dir)).unwrap();
    c.handshake(CLIENT_ID, T).unwrap();
    let e = c.call("GET_VOICE_SETTINGS", json!({}), None, T).unwrap_err();
    assert_eq!(e.code(), Some(4006));
    w.auth.lock().unwrap().valid_access.insert("at-x".into());
    c.call("AUTHENTICATE", json!({"access_token": "at-x"}), None, T).unwrap();
    let e = c.call("SELECT_VOICE_CHANNEL", json!({"channel_id": "vc2"}), None, T).unwrap_err();
    assert_eq!(e.code(), Some(5003));
    c.call("SELECT_VOICE_CHANNEL", json!({"channel_id": "vc2", "force": true}), None, T).unwrap();
    // неверный client_id: Discord закрывает канал
    let (mut c, _) = Conn::open(Some(&w.dir)).unwrap();
    let e = c.handshake("999", T).unwrap_err();
    assert_eq!(e.code(), Some(4000));
}

#[test]
fn discord_closed_and_reopened() {
    let w = world("reopen", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.discord.kill();
    wait_until("обрыв замечен", T, || r.logged("связь с Discord потеряна"));
    wait_until("Discord не найден", T, || r.logged("Discord не найден"));
    assert!(!r.sh.in_channel.load(std::sync::atomic::Ordering::SeqCst));
    w.discord.clear_log();
    w.discord.revive();
    wait_until("снова в канале", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    assert!(!w.discord.has("AUTHORIZE"), "вход сохранённым токеном");
    assert!(w.discord.has("AUTHENTICATE"));
    assert!(w.discord.connections() >= 2);
    assert!(r.sh.in_channel.load(std::sync::atomic::Ordering::SeqCst));
    r.stop();
}

/// Полный цикл: канарейка видит новый порт → пауза → выход → вход с force.
#[test]
fn canary_change_rejoins_with_force() {
    let w = world("cycle", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как 203.0.113.5:40000"));
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.discord.clear_log();
    let changed = std::time::Instant::now();
    w.stun.set_mapped("203.0.113.5:40001");
    wait_until("перезаход", T, || r.logged("перезаход готов"));

    let sel = w.discord.cmds("SELECT_VOICE_CHANNEL");
    assert_eq!(sel.len(), 2, "{sel:?}");
    assert_eq!(sel[0].args, json!({"channel_id": null}));
    assert_eq!(sel[1].args, json!({"channel_id": "vc1", "force": true, "timeout": 10}));
    assert!(sel[1].at >= sel[0].at + Duration::from_millis(100), "пауза между выходом и входом");
    assert!(sel[0].at >= changed + Duration::from_millis(400), "пауза после события канарейки");
    assert!(r.logged("адрес сменился 203.0.113.5:40000 → 203.0.113.5:40001"));
    assert!(r.logged("ПЕРЕЗАХОД в канал vc1"));
    wait_until("переподписка после перезахода", T, || {
        w.discord.cmds("SUBSCRIBE").iter().any(|c| c.evt.as_deref() == Some("SPEAKING_START") && c.args["channel_id"] == "vc1")
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(!r.logged("перезашёл руками"), "свой перезаход - не ручной");
    r.stop();
}

#[test]
fn others_speech_in_pause_cancels_rejoin() {
    let w = world("speech", Some("vc1"), SECRET, json!({"canary": {"rejoin_after_ms": 1500}}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как"));
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.stun.set_mapped("203.0.113.5:40001");
    wait_until("событие канарейки", T, || r.logged("перезаход через 1500 мс"));
    assert!(w.discord.emit("SPEAKING_START", json!({"user_id": "222"})));
    std::thread::sleep(Duration::from_secs(3));
    assert!(r.logged("звук идёт: 222 заговорил"));
    assert!(!w.discord.has("SELECT_VOICE_CHANNEL"));
    r.stop();
}

#[test]
fn stun_silence_then_back_rejoins() {
    let w = world("gap", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как"));
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.stun.set_silent(true);
    wait_until("тишина замечена", T, || r.logged("канарейка: нет ответов уже"));
    std::thread::sleep(Duration::from_millis(500));
    w.stun.set_silent(false);
    wait_until("перезаход после пропуска", T, || r.logged("перезаход готов"));
    assert!(r.logged("канарейка: ответы вернулись, пропуск"));
    assert!(!r.logged("адрес сменился"));
    r.stop();
}

#[test]
fn join_fails_then_retries() {
    let w = world("retries", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как"));
    w.discord.set_fail_joins(2);
    w.discord.clear_log();
    w.stun.set_mapped("203.0.113.5:40001");
    wait_until("перезаход", T, || r.logged("перезаход готов"));
    let sel = w.discord.cmds("SELECT_VOICE_CHANNEL");
    assert_eq!(sel.len(), 4, "выход и три попытки входа");
    assert!(sel[1..].iter().all(|c| c.args["channel_id"] == "vc1" && c.args["force"] == true));
    assert!(r.logged("вход в канал не удался (попытка 1 из 3): ошибка Discord 5001"));
    assert!(r.logged("попыток входа: 3"));

    // все попытки мимо: честно пишем, что не вышло
    std::thread::sleep(Duration::from_millis(1200));
    w.discord.set_fail_joins(10);
    w.discord.clear_log();
    w.stun.set_mapped("203.0.113.5:40002");
    wait_until("неудачный перезаход", T, || r.logged("перезаход НЕ удался"));
    assert_eq!(w.discord.cmds("SELECT_VOICE_CHANNEL").len(), 4);
    r.stop();
}

#[test]
fn failed_rejoin_is_repaid_later() {
    // выход прошёл, три входа подряд не удались: человек снаружи по нашей вине, возвращаем его позже
    let w = world("late", Some("vc1"), SECRET, json!({ "rejoin": { "pause_ms": 100, "retry_pause_ms": 100, "min_gap_ms": 1000, "late_first_ms": 300 } }));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как"));
    w.discord.set_fail_joins(4);
    w.discord.clear_log();
    w.stun.set_mapped("203.0.113.5:40003");
    wait_until("перезаход не удался", T, || r.logged("буду пробовать вернуть в канал ещё"));
    wait_until("первая поздняя попытка мимо", T, || r.logged("вернуть в канал пока не вышло"));
    wait_until("вернул с опозданием", T, || r.logged("вернул в канал vc1 с опозданием"));
    let sel = w.discord.cmds("SELECT_VOICE_CHANNEL");
    assert_eq!(sel.len(), 6, "выход, три входа, две поздние попытки");
    assert!(sel[1..].iter().all(|c| c.args["channel_id"] == "vc1" && c.args["force"] == true));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(w.discord.cmds("SELECT_VOICE_CHANNEL").len(), 6, "после возврата больше не дёргаем");
    assert!(!r.logged("МЕТКА: перезашёл руками"), "свой поздний возврат не считается ручным");
    r.stop();
}

#[test]
fn channel_switch_resubscribes() {
    let w = world("switch", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.discord.user_select(Some("vc2"));
    wait_until("подписки нового канала", T, || {
        ["SPEAKING_START", "SPEAKING_STOP", "VOICE_STATE_CREATE", "VOICE_STATE_UPDATE", "VOICE_STATE_DELETE"]
            .iter()
            .all(|e| w.discord.subscribed(e, Some("vc2")) && !w.discord.subscribed(e, Some("vc1")))
    });
    assert!(r.logged("голосовой канал: vc1 → vc2"));
    let unsub = w.discord.cmds("UNSUBSCRIBE");
    assert_eq!(unsub.len(), 5);
    assert!(unsub.iter().all(|c| c.args["channel_id"] == "vc1"));
    r.stop();
}

#[test]
fn manual_rejoin_and_broken_button_are_marked() {
    let w = world("manual", Some("vc1"), SECRET, json!({}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как"));
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.discord.emit("SPEAKING_START", json!({"user_id": "222"}));
    w.discord.user_select(None);
    std::thread::sleep(Duration::from_millis(1500));
    w.discord.user_select(Some("vc1"));
    wait_until("метка «руками»", T, || r.logged("МЕТКА: перезашёл руками (канал vc1"));
    let text = r.text();
    assert!(text.contains("канарейка за 1 с: 127.0.0.1:"), "к метке дописаны показания канарейки");
    assert!(text.contains("заговорил 222"), "и события Discord");
    assert!(!w.discord.has("SELECT_VOICE_CHANNEL"));

    r.sh.command(gluhar::engine::Command::Broken);
    wait_until("метка кнопкой", T, || r.logged("МЕТКА: «сейчас сломалось»"));
    assert!(r.logged("  сейчас: канал vc1, людей 2"));
    r.stop();
}

#[test]
fn heal_off_only_logs() {
    let w = world("heal-off", Some("vc1"), SECRET, json!({"heal": false}));
    let mut r = Running::start(&w.dir);
    logged_in(&w, &r);
    wait_until("канарейка видит адрес", T, || r.logged("видит нас как"));
    w.stun.set_mapped("203.0.113.5:40001");
    wait_until("решение в журнале", T, || r.logged("лечение выключено, только журнал: здесь был бы перезаход"));
    assert!(!w.discord.has("SELECT_VOICE_CHANNEL"));
    r.stop();
}

#[test]
fn edited_config_is_picked_up() {
    let w = world("reload", None, SECRET, json!({}));
    std::fs::write(w.dir.join("gluhar.json"), "{}").unwrap();
    let mut r = Running::start(&w.dir);
    wait_until("просьба настроить", T, || r.logged("нет данных приложения Discord"));
    assert!(r.sh.need_app.load(std::sync::atomic::Ordering::SeqCst));
    std::thread::sleep(Duration::from_millis(1100)); // время изменения файла должно отличаться
    write_config(&w.dir, &w.oauth.url, &[&w.stun.addr], SECRET, json!({}));
    logged_in(&w, &r);
    assert!(r.logged("настройки перечитаны"));
    r.stop();
}

/// Тот же цикл, но настоящим исполняемым файлом в консольном режиме.
#[test]
fn binary_full_cycle() {
    let w = world("binary", Some("vc1"), SECRET, json!({}));
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_gluhar"))
        .args(["--dir", w.dir.to_str().unwrap(), "--ipc-dir", w.dir.to_str().unwrap(), "--seconds", "30"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let journal = w.dir.join("gluhar.log");
    let logged = |p: &str| std::fs::read_to_string(&journal).unwrap_or_default().contains(p);
    wait_until("вход", T, || logged("вошёл в Discord"));
    wait_until("канарейка", T, || logged("видит нас как"));
    wait_until("подписки канала", T, || w.discord.subscribed("SPEAKING_START", Some("vc1")));
    w.stun.set_mapped("198.51.100.7:5555");
    wait_until("перезаход", T, || logged("перезаход готов"));
    let sel = w.discord.cmds("SELECT_VOICE_CHANNEL");
    assert_eq!(sel[0].args["channel_id"], serde_json::Value::Null);
    assert_eq!(sel[1].args["force"], true);
    child.kill().unwrap(); // по номеру процесса, который мы же и запустили
    child.wait().unwrap();
}

/// Канарейка сама по себе против поддельного STUN: смена адреса, тишина, возврат, «сети нет».
#[test]
fn canary_thread_events() {
    use gluhar::canary::{self, Event};
    use std::sync::atomic::AtomicBool;
    let stun = FakeStun::start("192.0.2.10:1000");
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let s = canary::Settings { servers: vec![stun.addr.clone()], interval: Duration::from_millis(100), gap_ms: 500, no_network_ms: 2000 };
    canary::spawn(s, std::time::Instant::now(), tx, stop.clone()).unwrap();
    let mut seen: Vec<(u64, Event)> = Vec::new();
    let mut collect = |d: Duration| {
        let end = std::time::Instant::now() + d;
        while std::time::Instant::now() < end {
            if let Ok(e) = rx.recv_timeout(Duration::from_millis(20)) {
                seen.push(e);
            }
        }
    };
    collect(Duration::from_millis(400));
    stun.set_mapped("192.0.2.10:1001");
    collect(Duration::from_millis(400));
    stun.set_silent(true);
    collect(Duration::from_millis(900)); // пропуск ~1 с: выше порога, ниже «сети нет»
    stun.set_silent(false);
    collect(Duration::from_millis(400));
    stun.set_silent(true);
    collect(Duration::from_millis(2600)); // дольше «сети нет»
    stun.set_silent(false);
    collect(Duration::from_millis(400));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);

    let events: Vec<&Event> = seen.iter().map(|(_, e)| e).filter(|e| !matches!(e, Event::Reply { .. })).collect();
    let replies = seen.iter().filter(|(_, e)| matches!(e, Event::Reply { .. })).count();
    assert!(replies >= 10, "ответов {replies}");
    assert!(matches!(events[0], Event::First { addr, .. } if addr.to_string() == "192.0.2.10:1000"), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, Event::Changed { old, new, .. }
        if old.to_string() == "192.0.2.10:1000" && new.to_string() == "192.0.2.10:1001")), "{events:?}");
    let silent = events.iter().filter(|e| matches!(e, Event::Silent { .. })).count();
    assert_eq!(silent, 2, "{events:?}");
    let backs: Vec<(u64, bool)> = events
        .iter()
        .filter_map(|e| match e {
            Event::Back { gap_ms, after_no_network } => Some((*gap_ms, *after_no_network)),
            _ => None,
        })
        .collect();
    assert_eq!(backs.len(), 2, "{events:?}");
    assert!(backs[0].0 > 500 && backs[0].0 < 2000 && !backs[0].1, "{backs:?}");
    assert!(backs[1].0 > 2000 && backs[1].1, "{backs:?}");
    assert_eq!(events.iter().filter(|e| matches!(e, Event::NoNetwork { .. })).count(), 1, "{events:?}");
}
