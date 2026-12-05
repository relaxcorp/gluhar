//! Канарейка: свой UDP-сокет на всё время работы и частые запросы STUN.
//!
//! Discord один раз за сессию сообщает серверу свой внешний адрес:порт. Если VPN
//! моргнул и порт на выходе сменился, звук уходит в пустоту. Наш сокет живёт так
//! же долго и идёт через тот же туннель, поэтому смену видит одновременно с Discord.

use crate::stun::{self, TxId};
use std::collections::HashMap;
use std::net::{SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Каждый ответ: для кольцевого буфера, решений не вызывает.
    Reply { server: String, addr: SocketAddrV4, rtt_ms: u64 },
    First { server: String, addr: SocketAddrV4 },
    Changed { server: String, old: SocketAddrV4, new: SocketAddrV4 },
    /// Ни один сервер не отвечает дольше порога пропуска.
    Silent { ms: u64 },
    /// Тишина дольше порога «сети нет».
    NoNetwork { ms: u64 },
    /// Ответы вернулись после тишины дольше порога.
    Back { gap_ms: u64, after_no_network: bool },
    /// С самого запуска ни одного ответа.
    Blind { ms: u64 },
    Problem(String),
}

/// Логика канарейки без сети: что считать событием. Время - миллисекунды.
///
/// Пропуск считается по времени без ответов от всех серверов сразу: потерянный
/// ответ одного сервера при живом втором - не событие.
pub struct Tracker {
    gap_ms: u64,
    no_network_ms: u64,
    addrs: HashMap<String, SocketAddrV4>,
    started: u64,
    last: Option<u64>,
    silent: bool,
    no_network: bool,
    blind: bool,
}

impl Tracker {
    pub fn new(now: u64, gap_ms: u64, no_network_ms: u64) -> Self {
        Self { gap_ms, no_network_ms, addrs: HashMap::new(), started: now, last: None, silent: false, no_network: false, blind: false }
    }

    pub fn reply(&mut self, now: u64, server: &str, addr: SocketAddrV4) -> Vec<Event> {
        let mut out = Vec::new();
        if let Some(prev) = self.last {
            let gap = now.saturating_sub(prev);
            if gap > self.gap_ms {
                out.push(Event::Back { gap_ms: gap, after_no_network: self.no_network });
            }
        }
        match self.addrs.insert(server.to_string(), addr) {
            None => out.push(Event::First { server: server.to_string(), addr }),
            Some(old) if old != addr => out.push(Event::Changed { server: server.to_string(), old, new: addr }),
            _ => {}
        }
        self.last = Some(now);
        self.silent = false;
        self.no_network = false;
        out
    }

    pub fn tick(&mut self, now: u64) -> Vec<Event> {
        let mut out = Vec::new();
        match self.last {
            Some(prev) => {
                let quiet = now.saturating_sub(prev);
                if quiet > self.gap_ms && !self.silent {
                    self.silent = true;
                    out.push(Event::Silent { ms: quiet });
                }
                if quiet > self.no_network_ms && !self.no_network {
                    self.no_network = true;
                    out.push(Event::NoNetwork { ms: quiet });
                }
            }
            None => {
                let quiet = now.saturating_sub(self.started);
                if quiet > self.no_network_ms && !self.blind {
                    self.blind = true;
                    out.push(Event::Blind { ms: quiet });
                }
            }
        }
        out
    }

    /// Сервер сменил свой IP: старый адрес сравнивать не с чем.
    pub fn forget(&mut self, server: &str) {
        self.addrs.remove(server);
    }
}

pub struct Settings {
    pub servers: Vec<String>,
    pub interval: Duration,
    pub gap_ms: u64,
    pub no_network_ms: u64,
}

struct Server {
    name: String,
    addr: Option<SocketAddr>,
    resolved_at: Option<Instant>,
    replied_at: Option<Instant>,
}

/// Запускает канарейку в своём потоке. События уходят с отметкой времени в мс от `epoch`.
pub fn spawn(s: Settings, epoch: Instant, tx: Sender<(u64, Event)>, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    std::thread::Builder::new().name("canary".into()).spawn(move || run(sock, s, epoch, tx, stop))
}

fn resolve(name: &str) -> Option<SocketAddr> {
    name.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)
}

fn run(sock: UdpSocket, s: Settings, epoch: Instant, tx: Sender<(u64, Event)>, stop: Arc<AtomicBool>) {
    let ms = |t: Instant| t.saturating_duration_since(epoch).as_millis() as u64;
    let send = |t: Instant, e: Event| tx.send((ms(t), e)).is_ok();
    let mut tracker = Tracker::new(ms(Instant::now()), s.gap_ms, s.no_network_ms);
    let mut servers: Vec<Server> =
        s.servers.iter().map(|n| Server { name: n.clone(), addr: None, resolved_at: None, replied_at: None }).collect();
    let mut waiting: HashMap<TxId, (usize, Instant)> = HashMap::new();
    let mut buf = [0u8; 1500];
    let mut next = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next {
            next = now + s.interval;
            for (i, srv) in servers.iter_mut().enumerate() {
                // имя переспрашиваем, только если сервер не найден или долго молчит при живых соседях
                let stale = srv.replied_at.is_none_or(|t| now.duration_since(t) > Duration::from_secs(30));
                let due = srv.resolved_at.is_none_or(|t| now.duration_since(t) > Duration::from_secs(if srv.addr.is_some() { 30 } else { 5 }));
                if (srv.addr.is_none() || stale) && due {
                    srv.resolved_at = Some(now);
                    match resolve(&srv.name) {
                        Some(a) if Some(a) != srv.addr => {
                            if srv.addr.is_some() {
                                tracker.forget(&srv.name);
                                send(now, Event::Problem(format!("{} сменил IP на {}, адрес запоминаю заново", srv.name, a.ip())));
                            }
                            srv.addr = Some(a);
                        }
                        Some(_) => {}
                        None if srv.addr.is_none() => {
                            send(now, Event::Problem(format!("не нашёл STUN-сервер {}", srv.name)));
                        }
                        None => {}
                    }
                }
                let Some(addr) = srv.addr else { continue };
                let mut id: TxId = [0; 12];
                crate::random::fill(&mut id);
                // ошибки отправки в момент моргания VPN - обычное дело: это просто «нет ответа»
                if sock.send_to(&stun::binding_request(&id), addr).is_ok() {
                    waiting.insert(id, (i, now));
                }
            }
            waiting.retain(|_, (_, sent)| now.duration_since(*sent) < Duration::from_secs(10));
        }

        for e in tracker.tick(ms(Instant::now())) {
            if !send(Instant::now(), e) {
                return;
            }
        }

        let wait = next.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(1), Duration::from_millis(50));
        let _ = sock.set_read_timeout(Some(wait));
        // ошибка - это таймаут до следующего круга; в Windows сюда же падает
        // «порт недоступен» от прошлой отправки: его просто пропускаем
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            let got = Instant::now();
            let packet = &buf[..n];
            let Some(id) = stun::tx_of(packet) else { continue };
            let Some(&(i, sent)) = waiting.get(&id) else { continue };
            if servers[i].addr != Some(from) {
                continue;
            }
            let Ok(mapped) = stun::parse_binding_response(packet, &id) else { continue };
            waiting.remove(&id);
            servers[i].replied_at = Some(got);
            let name = servers[i].name.clone();
            let rtt_ms = got.duration_since(sent).as_millis() as u64;
            if !send(got, Event::Reply { server: name.clone(), addr: mapped, rtt_ms }) {
                return;
            }
            for e in tracker.reply(ms(got), &name, mapped) {
                send(got, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    #[test]
    fn first_change_and_same() {
        let mut t = Tracker::new(0, 1200, 10_000);
        assert_eq!(t.reply(100, "g", a("1.1.1.1:5")), vec![Event::First { server: "g".into(), addr: a("1.1.1.1:5") }]);
        assert_eq!(t.reply(500, "g", a("1.1.1.1:5")), vec![]);
        assert_eq!(t.reply(900, "g", a("1.1.1.1:6")), vec![Event::Changed { server: "g".into(), old: a("1.1.1.1:5"), new: a("1.1.1.1:6") }]);
        t.forget("g");
        assert!(matches!(t.reply(1300, "g", a("9.9.9.9:1"))[0], Event::First { .. }));
    }

    #[test]
    fn one_server_lost_other_alive_is_not_event() {
        let mut t = Tracker::new(0, 1200, 10_000);
        t.reply(0, "g", a("1.1.1.1:5"));
        t.reply(0, "c", a("1.1.1.1:7"));
        // «g» молчит 3 с, «c» отвечает как часы
        let mut ev = Vec::new();
        for k in 1..=8 {
            let now = k * 400;
            ev.extend(t.tick(now));
            ev.extend(t.reply(now, "c", a("1.1.1.1:7")));
        }
        ev.extend(t.reply(3300, "g", a("1.1.1.1:5")));
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn gap_silent_back_and_no_network() {
        let mut t = Tracker::new(0, 1200, 10_000);
        t.reply(0, "g", a("1.1.1.1:5"));
        assert_eq!(t.tick(1200), vec![]);
        assert_eq!(t.tick(1250), vec![Event::Silent { ms: 1250 }]);
        assert_eq!(t.tick(1300), vec![]);
        assert_eq!(t.reply(1600, "g", a("1.1.1.1:5")), vec![Event::Back { gap_ms: 1600, after_no_network: false }]);
        // пропуск ниже порога - ничего
        assert_eq!(t.reply(2700, "g", a("1.1.1.1:5")), vec![]);
        // долгая тишина
        assert_eq!(t.tick(4000), vec![Event::Silent { ms: 1300 }]);
        assert_eq!(t.tick(12_800), vec![Event::NoNetwork { ms: 10_100 }]);
        assert_eq!(t.tick(20_000), vec![]);
        let back = t.reply(20_100, "g", a("2.2.2.2:9"));
        assert_eq!(back[0], Event::Back { gap_ms: 17_400, after_no_network: true });
        assert!(matches!(back[1], Event::Changed { .. }));
    }

    #[test]
    fn gap_counted_even_if_tick_missed_it() {
        // поток был занят и не тикал: пропуск всё равно виден по времени ответов
        let mut t = Tracker::new(0, 1200, 10_000);
        t.reply(0, "g", a("1.1.1.1:5"));
        assert_eq!(t.reply(1500, "g", a("1.1.1.1:5")), vec![Event::Back { gap_ms: 1500, after_no_network: false }]);
    }

    #[test]
    fn blind_from_start() {
        let mut t = Tracker::new(0, 1200, 10_000);
        assert_eq!(t.tick(5000), vec![]);
        assert_eq!(t.tick(10_001), vec![Event::Blind { ms: 10_001 }]);
        assert_eq!(t.tick(20_000), vec![]);
        assert!(matches!(t.reply(20_100, "g", a("1.1.1.1:5"))[0], Event::First { .. }));
    }
}
