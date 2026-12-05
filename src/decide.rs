//! Решение «перезайти или нет». Без ввода-вывода: на вход события и время в мс,
//! на выход - команда перезайти и строки для журнала.
//!
//! Правила:
//! - перезаход вызывает только канарейка: сменился внешний адрес или порт, либо
//!   ответов не было дольше порога и они вернулись;
//! - после события ждём паузу: туннель встаёт, а чужая речь (`SPEAKING_START`) за
//!   это время доказывает, что звук идёт - тогда перезаход отменяется;
//! - пока ответов нет вовсе, перезаходить бессмысленно: ждём возврата сети, потом
//!   один перезаход;
//! - только в голосовом канале, не чаще раза в `min_gap_ms`, не больше
//!   `max_per_window` за `window_ms`, при выключенном лечении - только журнал;
//! - датчик связи Discord (голосовой пинг из `VOICE_CONNECTION_STATUS`) лечит: пинг выше
//!   порога, удержанный `link_ping_hold_ms`, - повод перезайти. Это единственный сигнал,
//!   что сработал на живом обрыве у босса, когда канарейка и состояние канала молчали.

use crate::canary::Event as Canary;
use crate::config::Config;
use std::collections::VecDeque;

/// После своего перезахода столько мс события канала считаем своими, а не руками.
const OWN_GRACE_MS: u64 = 5000;
/// Если исполнитель не ответил за это время, считаем перезаход законченным.
const REJOIN_STUCK_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub heal: bool,
    pub on_change: bool,
    pub on_gap: bool,
    pub rejoin_after_ms: u64,
    pub min_gap_ms: u64,
    pub max_per_window: usize,
    pub window_ms: u64,
    pub link_heals: bool,
    pub link_bad_state_ms: u64,
    pub link_ping_ms: f64,
    pub link_ping_hold_ms: u64,
    /// Пинг от этого значка и выше - явный обрыв звука: лечим сразу, не ждём удержания.
    pub link_ping_fast_ms: f64,
    pub manual_ms: u64,
}

impl Settings {
    pub fn from_config(c: &Config) -> Self {
        Self {
            heal: c.heal,
            on_change: c.canary_on_change,
            on_gap: c.canary_on_gap,
            rejoin_after_ms: c.canary_rejoin_after_ms,
            min_gap_ms: c.rejoin_min_gap_ms,
            max_per_window: c.rejoin_max_per_window as usize,
            window_ms: c.rejoin_window_ms,
            link_heals: c.link_heals,
            link_bad_state_ms: c.link_bad_state_ms,
            link_ping_ms: c.link_ping_ms as f64,
            link_ping_hold_ms: c.link_ping_hold_ms,
            link_ping_fast_ms: c.link_ping_fast_ms as f64,
            manual_ms: c.manual_rejoin_ms,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// Свой id из ответа AUTHENTICATE: своя речь ничего не доказывает.
    Me(String),
    /// Текущий голосовой канал (`VOICE_CHANNEL_SELECT`, `GET_SELECTED_VOICE_CHANNEL`).
    Channel(Option<String>),
    /// `SPEAKING_START`: кто-то заговорил, значит входящий звук до нас доходит.
    Speaking(String),
    Canary(Canary),
    /// `VOICE_CONNECTION_STATUS`.
    Link { state: String, last_ping: Option<f64> },
    RejoinDone { ok: bool },
    DiscordGone,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Rejoin { channel_id: String, reason: String },
    Note(String),
    /// Пользователь вышел и вернулся в тот же канал сам: наш промах.
    Manual { channel_id: String, away_ms: u64 },
}

#[derive(Debug, Clone)]
struct Pending {
    since: u64,
    due: u64,
    reason: String,
}

pub struct Brain {
    s: Settings,
    me: Option<String>,
    channel: Option<String>,

    /// Канарейка сейчас молчит дольше порога пропуска.
    silent: bool,
    no_network: bool,

    pending: Option<Pending>,
    rejoining: Option<u64>,
    history: VecDeque<u64>,
    cap_noted: Option<u64>,
    own_until: u64,
    away: Option<(String, u64)>,

    link_state: String,
    bad_since: Option<u64>,
    bad_fired: bool,
    high_since: Option<u64>,
    high_fired: bool,
    high_ping: f64,
}

fn note(out: &mut Vec<Output>, text: String) {
    out.push(Output::Note(text));
}

impl Brain {
    pub fn new(s: Settings) -> Self {
        Self {
            s,
            me: None,
            channel: None,
            silent: false,
            no_network: false,
            pending: None,
            rejoining: None,
            history: VecDeque::new(),
            cap_noted: None,
            own_until: 0,
            away: None,
            link_state: String::new(),
            bad_since: None,
            bad_fired: false,
            high_since: None,
            high_fired: false,
            high_ping: 0.0,
        }
    }

    pub fn set_settings(&mut self, s: Settings) {
        self.s = s;
    }

    /// Канарейку перезапустили: её прежние «тишина» и «сети нет» больше не в силе.
    pub fn canary_restarted(&mut self) {
        self.silent = false;
        self.no_network = false;
    }

    pub fn channel(&self) -> Option<&str> {
        self.channel.as_deref()
    }

    pub fn feed(&mut self, now: u64, input: Input) -> Vec<Output> {
        let mut out = Vec::new();
        match input {
            Input::Me(id) => self.me = Some(id),
            Input::Channel(ch) => self.channel_changed(now, ch, &mut out),
            Input::Speaking(user) => self.speaking(now, &user, &mut out),
            Input::Canary(ev) => self.canary(now, ev, &mut out),
            Input::Link { state, last_ping } => self.link(now, state, last_ping),
            Input::RejoinDone { .. } => {
                self.rejoining = None;
                self.own_until = now + OWN_GRACE_MS;
            }
            Input::DiscordGone => {
                self.channel = None;
                self.away = None;
                self.rejoining = None;
                if self.pending.take().is_some() {
                    note(&mut out, "Discord пропал - отложенный перезаход снят".into());
                }
                self.reset_link();
            }
        }
        out
    }

    pub fn tick(&mut self, now: u64) -> Vec<Output> {
        let mut out = Vec::new();
        if self.rejoining.is_some_and(|t| now.saturating_sub(t) > REJOIN_STUCK_MS) {
            self.rejoining = None;
        }
        self.link_tick(now, &mut out);
        if self.pending.as_ref().is_some_and(|p| now >= p.due) && !self.silent {
            let p = self.pending.take().unwrap();
            self.try_rejoin(now, p, true, false, &mut out);
        }
        out
    }

    fn canary(&mut self, now: u64, ev: Canary, out: &mut Vec<Output>) {
        match ev {
            Canary::Reply { .. } => {}
            Canary::First { server, addr } => note(out, format!("канарейка: {server} видит нас как {addr}")),
            Canary::Changed { server, old, new } => {
                note(out, format!("канарейка: адрес сменился {old} → {new} ({server})"));
                if self.s.on_change {
                    self.schedule(now, format!("адрес сменился {old} → {new}"), out);
                } else {
                    note(out, "смена адреса как повод выключена (canary.on_address_change) - только журнал".into());
                }
            }
            Canary::Silent { ms } => {
                self.silent = true;
                note(out, format!("канарейка: нет ответов уже {ms} мс"));
            }
            Canary::NoNetwork { ms } => {
                self.silent = true;
                self.no_network = true;
                note(out, format!("канарейка: сети нет - {ms} мс без ответов; перезаходов не будет, пока ответы не вернутся"));
                if self.pending.take().is_some() {
                    note(out, "отложенный перезаход снят: сети нет, перезайду после её возврата".into());
                }
            }
            Canary::Back { gap_ms, after_no_network } => {
                self.silent = false;
                self.no_network = false;
                note(out, format!("канарейка: ответы вернулись, пропуск {gap_ms} мс"));
                if after_no_network {
                    self.schedule(now, format!("сеть вернулась после {gap_ms} мс тишины"), out);
                } else if self.s.on_gap {
                    self.schedule(now, format!("пропуск ответов {gap_ms} мс"), out);
                } else {
                    note(out, "пропуск как повод выключен (canary.on_gap) - только журнал".into());
                }
            }
            Canary::Blind { ms } => {
                note(out, format!("канарейка: за {ms} мс ни одного ответа от STUN - датчик слеп; проверь сеть и адреса серверов"))
            }
            Canary::Problem(text) => note(out, format!("канарейка: {text}")),
        }
    }

    fn schedule(&mut self, now: u64, reason: String, out: &mut Vec<Output>) {
        if self.channel.is_none() {
            note(out, format!("не в голосовом канале - перезаход не нужен ({reason})"));
            return;
        }
        let due = now + self.s.rejoin_after_ms;
        match &mut self.pending {
            Some(p) => {
                p.due = p.due.max(due);
                if !p.reason.contains(&reason) && p.reason.matches("; ").count() < 3 {
                    p.reason = format!("{}; {reason}", p.reason);
                }
            }
            None => {
                note(out, format!("перезаход через {} мс, если за это время никто не заговорит", self.s.rejoin_after_ms));
                self.pending = Some(Pending { since: now, due, reason });
            }
        }
    }

    fn speaking(&mut self, now: u64, user: &str, out: &mut Vec<Output>) {
        match &self.me {
            Some(me) if me == user => return,
            None => {
                if self.pending.is_some() {
                    note(out, format!("{user} заговорил, но свой id ещё неизвестен - перезаход не отменяю"));
                }
                return;
            }
            Some(_) => {}
        }
        if let Some(p) = self.pending.take() {
            note(
                out,
                format!(
                    "звук идёт: {user} заговорил через {} мс после события - перезаход не нужен (было: {})",
                    now.saturating_sub(p.since),
                    p.reason
                ),
            );
        }
    }

    /// `deferrable`: если рано, отложить до конца паузы между перезаходами, а не выбросить.
    /// `bypass_net`: лечить, даже если канарейка молчит. Датчик голосового пинга - прямой сигнал
    /// от самого Discord, что звук оглох; он надёжнее канарейки и не должен ею глушиться.
    /// Живой прогон у босса 04.12: его AdGuard рубит UDP к STUN, канарейка встала в «сети нет»
    /// навсегда и задушила сработавший датчик пинга - звук был мёртв, а перезахода не было.
    fn try_rejoin(&mut self, now: u64, p: Pending, deferrable: bool, bypass_net: bool, out: &mut Vec<Output>) {
        let reason = p.reason.clone();
        let Some(ch) = self.channel.clone() else {
            note(out, format!("не в голосовом канале - перезаход отменён ({reason})"));
            return;
        };
        if self.rejoining.is_some() {
            return;
        }
        if (self.silent || self.no_network) && !bypass_net {
            note(out, format!("сеть молчит - перезаход не сейчас ({reason})"));
            return;
        }
        if (self.silent || self.no_network) && bypass_net {
            note(out, format!("канарейка молчит, но Discord сам жалуется на звук - лечу по его сигналу ({reason})"));
        }
        if !self.s.heal {
            note(out, format!("лечение выключено, только журнал: здесь был бы перезаход ({reason})"));
            return;
        }
        let window = self.s.window_ms;
        self.history.retain(|&t| now.saturating_sub(t) < window);
        if self.history.len() >= self.s.max_per_window {
            let until = self.history[0] + window;
            if self.cap_noted != Some(until) {
                self.cap_noted = Some(until);
                note(
                    out,
                    format!(
                        "потолок: {} перезахода за {} с - до конца окна (ещё {} с) только журнал",
                        self.s.max_per_window,
                        window / 1000,
                        until.saturating_sub(now).div_ceil(1000)
                    ),
                );
            }
            note(out, format!("не перезахожу из-за потолка ({reason})"));
            return;
        }
        if let Some(&last) = self.history.back() {
            let ready = last + self.s.min_gap_ms;
            if now < ready {
                if deferrable {
                    note(out, format!("рано: прошлый перезаход {} мс назад - откладываю на {} мс ({reason})", now - last, ready - now));
                    self.pending = Some(Pending { due: ready, ..p });
                } else {
                    note(out, format!("рано: прошлый перезаход {} мс назад - пропускаю ({reason})", now - last));
                }
                return;
            }
        }
        self.history.push_back(now);
        self.rejoining = Some(now);
        out.push(Output::Rejoin { channel_id: ch, reason });
    }

    fn channel_changed(&mut self, now: u64, new: Option<String>, out: &mut Vec<Output>) {
        if new == self.channel {
            return;
        }
        let old = std::mem::replace(&mut self.channel, new.clone());
        let own = self.rejoining.is_some() || now <= self.own_until;
        if let (Some(n), Some((was, left))) = (&new, self.away.take()) {
            let away_ms = now.saturating_sub(left);
            if &was == n && away_ms <= self.s.manual_ms && !own {
                out.push(Output::Manual { channel_id: n.clone(), away_ms });
            }
        }
        if let Some(o) = old
            && !own
            && new.as_ref() != Some(&o)
        {
            self.away = Some((o, now));
        }
        if new.is_none() && !own && self.pending.take().is_some() {
            note(out, "вышел из голосового канала - отложенный перезаход снят".into());
        }
        self.reset_link();
    }

    fn reset_link(&mut self) {
        self.bad_since = None;
        self.bad_fired = false;
        self.high_since = None;
        self.high_fired = false;
    }

    fn link(&mut self, now: u64, state: String, last_ping: Option<f64>) {
        if self.channel.is_none() {
            self.reset_link();
            return;
        }
        if state == "VOICE_CONNECTED" {
            self.bad_since = None;
            self.bad_fired = false;
        } else {
            self.bad_since.get_or_insert(now);
        }
        self.link_state = state;
        match last_ping {
            Some(p) if p > self.s.link_ping_ms => {
                self.high_since.get_or_insert(now);
                self.high_ping = p;
            }
            _ => {
                self.high_since = None;
                self.high_fired = false;
                self.high_ping = 0.0;
            }
        }
    }

    fn link_tick(&mut self, now: u64, out: &mut Vec<Output>) {
        let mut fired = Vec::new();
        if let Some(t) = self.bad_since
            && !self.bad_fired
            && now.saturating_sub(t) >= self.s.link_bad_state_ms
        {
            self.bad_fired = true;
            fired.push(format!("связь Discord в состоянии {} уже {} мс", self.link_state, now - t));
        }
        if let Some(t) = self.high_since
            && !self.high_fired
        {
            let held = now.saturating_sub(t);
            let fast = self.high_ping >= self.s.link_ping_fast_ms;
            if fast || held >= self.s.link_ping_hold_ms {
                self.high_fired = true;
                if fast {
                    fired.push(format!("пинг Discord подскочил до {:.0} мс - звук оборвался", self.high_ping));
                } else {
                    fired.push(format!("пинг Discord выше {} мс уже {} мс", self.s.link_ping_ms, held));
                }
            }
        }
        for what in fired {
            note(out, format!("датчик связи: {what}"));
            if self.s.link_heals {
                self.try_rejoin(now, Pending { since: now, due: now, reason: what }, false, true, out);
            } else {
                note(out, "перезаход по датчику связи выключен (link.heals) - только журнал".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canary::Tracker;
    use std::net::SocketAddrV4;

    const STEP: u64 = 50;
    const EVERY: u64 = 400;

    /// Прогон сценария: канарейка с двумя серверами отвечает каждые 400 мс, пока сеть есть;
    /// перезаход «исполняется» мгновенно, с теми же событиями канала, что шлёт Discord.
    struct Sim {
        b: Brain,
        t: Tracker,
        now: u64,
        online: bool,
        port: u16,
        out: Vec<(u64, Output)>,
    }

    impl Sim {
        fn new(s: Settings) -> Self {
            let mut sim = Self { b: Brain::new(s), t: Tracker::new(0, 1200, 10_000), now: 0, online: true, port: 40_000, out: Vec::new() };
            sim.feed(Input::Me("me".into()));
            sim.feed(Input::Channel(Some("vc".into())));
            sim
        }

        fn feed(&mut self, i: Input) {
            let got = self.b.feed(self.now, i);
            self.take(got);
        }

        fn take(&mut self, got: Vec<Output>) {
            for o in got {
                self.out.push((self.now, o.clone()));
                if let Output::Rejoin { channel_id, .. } = o {
                    let done = self.b.feed(self.now, Input::RejoinDone { ok: true });
                    let left = self.b.feed(self.now, Input::Channel(None));
                    let back = self.b.feed(self.now, Input::Channel(Some(channel_id)));
                    for x in done.into_iter().chain(left).chain(back) {
                        self.out.push((self.now, x));
                    }
                }
            }
        }

        fn canary(&mut self, evs: Vec<Canary>) {
            for e in evs {
                let got = self.b.feed(self.now, Input::Canary(e));
                self.take(got);
            }
        }

        fn run_until(&mut self, end: u64) {
            while self.now < end {
                self.now += STEP;
                let evs = self.t.tick(self.now);
                self.canary(evs);
                if self.online && self.now.is_multiple_of(EVERY) {
                    for (name, base) in [("google", 0u16), ("cloudflare", 7)] {
                        let addr = SocketAddrV4::new([198, 51, 100, 9].into(), self.port + base);
                        let evs = self.t.reply(self.now, name, addr);
                        self.canary(evs);
                    }
                }
                let got = self.b.tick(self.now);
                self.take(got);
            }
        }

        fn rejoins(&self) -> Vec<u64> {
            self.out.iter().filter(|(_, o)| matches!(o, Output::Rejoin { .. })).map(|(t, _)| *t).collect()
        }

        fn noted(&self, part: &str) -> bool {
            self.out.iter().any(|(_, o)| matches!(o, Output::Note(n) if n.contains(part)))
        }

        fn reasons(&self) -> Vec<&str> {
            self.out
                .iter()
                .filter_map(|(_, o)| match o {
                    Output::Rejoin { reason, .. } => Some(reason.as_str()),
                    _ => None,
                })
                .collect()
        }

        fn manual(&self) -> Vec<&Output> {
            self.out.iter().filter(|(_, o)| matches!(o, Output::Manual { .. })).map(|(_, o)| o).collect()
        }
    }

    #[test]
    fn blink_in_silent_one_on_one_rejoins() {
        // в канале двое, собеседник молчит: никаких сигналов от Discord, только сеть
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        assert!(s.rejoins().is_empty());
        s.port += 1; // VPN моргнул: внешний порт новый
        s.run_until(20_000);
        assert_eq!(s.rejoins(), vec![10_400 + 1500], "событие на ответе в 10 400, перезаход через 1,5 с");
        assert!(s.noted("адрес сменился 198.51.100.9:40000 → 198.51.100.9:40001"));
        assert!(s.manual().is_empty(), "свой перезаход не считается ручным");
        assert!(matches!(&s.out.iter().find(|(_, o)| matches!(o, Output::Rejoin { .. })).unwrap().1,
            Output::Rejoin { channel_id, .. } if channel_id == "vc"));
    }

    #[test]
    fn others_speech_in_pause_cancels() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.port += 1;
        s.run_until(11_000);
        s.feed(Input::Speaking("friend".into()));
        s.run_until(30_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("звук идёт: friend заговорил через 600 мс"));
    }

    #[test]
    fn own_speech_in_pause_does_not_cancel() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.port += 1;
        s.run_until(11_000);
        s.feed(Input::Speaking("me".into()));
        s.run_until(30_000);
        assert_eq!(s.rejoins(), vec![11_900]);
    }

    #[test]
    fn speech_when_own_id_unknown_does_not_cancel() {
        let mut s = Sim::new(Settings::default());
        s.b.me = None;
        s.run_until(10_000);
        s.port += 1;
        s.run_until(11_000);
        s.feed(Input::Speaking("someone".into()));
        s.run_until(20_000);
        assert_eq!(s.rejoins().len(), 1);
    }

    #[test]
    fn short_gap_below_threshold_does_nothing() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.online = false;
        s.run_until(10_750); // ответ на 10 400 пропал, следующий на 10 800 - пропуск 800 мс
        s.online = true;
        s.run_until(30_000);
        assert!(s.rejoins().is_empty());
        assert!(!s.noted("пропуск"));
        assert!(!s.noted("нет ответов"));
    }

    #[test]
    fn gap_above_threshold_without_address_change_rejoins() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.online = false;
        s.run_until(11_950);
        s.online = true;
        s.run_until(30_000);
        assert!(s.noted("канарейка: ответы вернулись, пропуск 2000 мс"));
        assert!(!s.noted("адрес сменился"));
        assert_eq!(s.rejoins(), vec![12_000 + 1500]);
    }

    #[test]
    fn gap_trigger_can_be_switched_off() {
        let mut s = Sim::new(Settings { on_gap: false, ..Settings::default() });
        s.run_until(10_000);
        s.online = false;
        s.run_until(11_950);
        s.online = true;
        s.run_until(30_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("пропуск как повод выключен"));
    }

    #[test]
    fn address_trigger_can_be_switched_off() {
        let mut s = Sim::new(Settings { on_change: false, ..Settings::default() });
        s.run_until(10_000);
        s.port += 1;
        s.run_until(30_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("смена адреса как повод выключена"));
    }

    #[test]
    fn no_network_15s_then_exactly_one_rejoin_after_return() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.online = false;
        s.run_until(25_000);
        assert!(s.rejoins().is_empty(), "пока сети нет - ни одного перезахода");
        assert!(s.noted("сети нет"));
        // вернулась уже с другим портом: оба повода сразу, перезаход всё равно один
        s.port += 1;
        s.online = true;
        s.run_until(60_000);
        assert_eq!(s.rejoins(), vec![25_200 + 1500]);
        assert!(s.noted("канарейка: ответы вернулись, пропуск 15200 мс"));
        let why = s.reasons()[0];
        assert!(why.contains("сеть вернулась после 15200 мс тишины") && why.contains("адрес сменился"), "{why}");
    }

    #[test]
    fn blink_outside_channel_does_nothing() {
        let mut s = Sim::new(Settings::default());
        s.feed(Input::Channel(None));
        s.run_until(10_000);
        s.port += 1;
        s.run_until(12_000);
        s.online = false;
        s.run_until(14_000);
        s.online = true;
        s.run_until(30_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("не в голосовом канале - перезаход не нужен"));
    }

    #[test]
    fn three_blinks_in_a_row() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        for _ in 0..3 {
            s.port += 1;
            let t = s.now + 2000;
            s.run_until(t);
        }
        s.run_until(60_000);
        // первый - сразу после паузы, остальные склеены и ждут конца 20 с между перезаходами
        assert_eq!(s.rejoins(), vec![11_900, 11_900 + 20_000]);
        assert!(s.noted("рано: прошлый перезаход"));
    }

    #[test]
    fn heal_off_only_logs() {
        let mut s = Sim::new(Settings { heal: false, ..Settings::default() });
        s.run_until(10_000);
        s.port += 1;
        s.run_until(20_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("лечение выключено, только журнал"));
    }

    #[test]
    fn cap_per_window() {
        let mut s = Sim::new(Settings::default());
        // моргание каждые 25 с: три перезахода, четвёртый упирается в потолок 3 за 5 минут
        for k in 1..=5 {
            s.run_until(k * 25_000);
            s.port += 1;
        }
        s.run_until(130_000);
        let r = s.rejoins();
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(s.noted("потолок: 3 перезахода за 300 с"));
        assert!(s.noted("не перезахожу из-за потолка"));
        // окно отсчитывается от первого перезахода: после него снова можно
        let first = r[0];
        s.run_until(first + 300_000);
        s.port += 1;
        s.run_until(first + 310_000);
        assert_eq!(s.rejoins().len(), 4);
    }

    #[test]
    fn manual_rejoin_is_marked() {
        let mut s = Sim::new(Settings::default());
        s.run_until(5_000);
        s.feed(Input::Channel(None));
        s.run_until(8_000);
        s.feed(Input::Channel(Some("vc".into())));
        assert_eq!(s.manual(), vec![&Output::Manual { channel_id: "vc".into(), away_ms: 3000 }]);

        // ушёл надолго - это не перезаход руками
        s.feed(Input::Channel(None));
        s.run_until(40_000);
        s.feed(Input::Channel(Some("vc".into())));
        assert_eq!(s.manual().len(), 1);

        // перескочил через другой канал и вернулся - тоже руками
        s.run_until(50_000);
        s.feed(Input::Channel(Some("other".into())));
        s.run_until(52_000);
        s.feed(Input::Channel(Some("vc".into())));
        assert_eq!(s.manual().len(), 2);
    }

    #[test]
    fn link_sensor_only_logs_when_heals_off() {
        let mut s = Sim::new(Settings { link_heals: false, ..Settings::default() });
        s.feed(Input::Link { state: "VOICE_CONNECTING".into(), last_ping: Some(40.0) });
        s.run_until(20_000);
        assert!(s.noted("датчик связи: связь Discord в состоянии VOICE_CONNECTING уже 8000 мс"));
        assert!(s.noted("только журнал"));
        assert!(s.rejoins().is_empty());
    }

    #[test]
    fn link_high_ping_heals_by_default() {
        // случай босса: канал жив (VOICE_CONNECTED), но голосовой пинг взлетел и держится -
        // датчик связи лечит сам, по умолчанию, без канарейки.
        let mut s = Sim::new(Settings::default());
        assert!(s.b.s.link_heals, "лечение по датчику связи включено по умолчанию");
        s.feed(Input::Link { state: "VOICE_CONNECTED".into(), last_ping: Some(900.0) });
        s.run_until(20_000);
        assert!(s.noted("пинг Discord выше 500 мс уже 1500 мс"));
        assert_eq!(s.rejoins(), vec![1_500]);
    }

    #[test]
    fn link_ping_timeout_heals_instantly() {
        // явный таймаут пинга (>= fast) - лечим сразу, без ожидания удержания
        let mut s = Sim::new(Settings::default());
        s.run_until(5_000);
        s.feed(Input::Link { state: "VOICE_CONNECTED".into(), last_ping: Some(5000.0) });
        s.run_until(5_200);
        assert!(s.noted("подскочил до 5000 мс"));
        assert_eq!(s.rejoins(), vec![5_050], "сработал в первый же тик после события, без удержания");
    }

    #[test]
    fn link_heals_even_when_canary_says_no_network() {
        // случай босса 04.12: STUN зарезан, канарейка встала в «сети нет» навсегда,
        // но голосовой пинг Discord взлетел - лечим по прямому сигналу, не глушимся канарейкой.
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.online = false; // STUN больше не отвечает
        s.run_until(25_000);
        assert!(s.b.no_network, "канарейка объявила «сети нет»");
        assert!(s.rejoins().is_empty(), "по канарейке перезахода нет - и не должно быть");
        // Discord жалуется на звук - явный таймаут, лечим мгновенно
        s.feed(Input::Link { state: "VOICE_CONNECTED".into(), last_ping: Some(5000.0) });
        s.run_until(25_500);
        assert!(s.noted("лечу по его сигналу"));
        assert_eq!(s.rejoins().len(), 1, "перезаход по датчику пинга прошёл несмотря на молчащую канарейку");
    }

    #[test]
    fn link_high_ping_reset_by_good_reply() {
        // один нормальный пинг сбрасывает счётчик удержания - короткий чих не лечим
        let mut s = Sim::new(Settings::default());
        s.feed(Input::Link { state: "VOICE_CONNECTED".into(), last_ping: Some(900.0) });
        s.run_until(1_000);
        s.feed(Input::Link { state: "VOICE_CONNECTED".into(), last_ping: Some(30.0) });
        s.run_until(20_000);
        assert!(s.rejoins().is_empty());
    }

    #[test]
    fn canary_restart_clears_silence() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.online = false;
        s.run_until(12_000);
        assert!(s.b.silent);
        s.b.canary_restarted();
        assert!(!s.b.silent && !s.b.no_network);
    }

    #[test]
    fn leaving_channel_drops_pending_and_discord_gone_resets() {
        let mut s = Sim::new(Settings::default());
        s.run_until(10_000);
        s.port += 1;
        s.run_until(10_500);
        s.feed(Input::Channel(None));
        s.run_until(20_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("отложенный перезаход снят"));

        s.feed(Input::Channel(Some("vc".into())));
        s.port += 1;
        s.run_until(20_500);
        s.feed(Input::DiscordGone);
        s.run_until(30_000);
        assert!(s.rejoins().is_empty());
        assert!(s.noted("Discord пропал"));
    }
}
