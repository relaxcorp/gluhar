//! Локальный канал Discord (RPC через IPC): поиск, рукопожатие, команды, события.

use crate::frame::{self, Decoder, OP_CLOSE, OP_FRAME, OP_HANDSHAKE, OP_PING, OP_PONG};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Одно соединение с Discord. Чтение не блокирует: что пришло - то и отдаёт.
pub trait Pipe: Send {
    /// `Ok(None)` - пока пусто; канал закрыт - ошибка.
    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>>;
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
}

#[derive(Debug)]
pub enum RpcError {
    Io(io::Error),
    /// Discord закрыл канал (opcode CLOSE): код и текст.
    Closed(i64, String),
    /// Ответ на команду с `evt: "ERROR"`.
    Discord(i64, String),
    Timeout(String),
    Protocol(String),
}

impl RpcError {
    /// После такой ошибки соединение уже не годится.
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Io(_) | Self::Closed(..) | Self::Protocol(_))
    }

    pub fn code(&self) -> Option<i64> {
        match self {
            Self::Discord(c, _) | Self::Closed(c, _) => Some(*c),
            _ => None,
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "канал оборвался: {e}"),
            Self::Closed(c, m) => write!(f, "Discord закрыл канал: {c} {m}"),
            Self::Discord(c, m) => write!(f, "ошибка Discord {c}: {m}"),
            Self::Timeout(what) => write!(f, "нет ответа на {what}"),
            Self::Protocol(m) => write!(f, "непонятный ответ: {m}"),
        }
    }
}

impl From<io::Error> for RpcError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub struct Conn {
    pipe: Box<dyn Pipe>,
    dec: Decoder,
    nonce: u64,
    events: VecDeque<Value>,
}

impl Conn {
    pub fn new(pipe: Box<dyn Pipe>) -> Self {
        Self { pipe, dec: Decoder::default(), nonce: 0, events: VecDeque::new() }
    }

    /// Первый живой канал `discord-ipc-0..9`. `dir` - где искать (для проверок).
    pub fn open(dir: Option<&Path>) -> io::Result<(Self, String)> {
        let mut last = io::Error::new(io::ErrorKind::NotFound, "Discord не найден");
        for n in 0..10 {
            let name = pipe_name(dir, n);
            match imp::connect(&name) {
                Ok(p) => return Ok((Self::new(p), name.display().to_string())),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn send(&mut self, op: u32, body: &Value) -> Result<(), RpcError> {
        let bytes = serde_json::to_vec(body).map_err(|e| RpcError::Protocol(e.to_string()))?;
        self.pipe.write_all(&frame::encode(op, &bytes))?;
        Ok(())
    }

    /// Следующее тело кадра FRAME, если оно пришло до `deadline`. PING и CLOSE разбирает сам.
    fn read_frame(&mut self, deadline: Instant) -> Result<Option<Value>, RpcError> {
        let mut buf = [0u8; 16 * 1024];
        loop {
            while let Some((op, body)) = self.dec.next_frame().map_err(|e| RpcError::Protocol(e.to_string()))? {
                match op {
                    OP_FRAME => {
                        let v = serde_json::from_slice(&body).map_err(|e| RpcError::Protocol(format!("не JSON: {e}")))?;
                        return Ok(Some(v));
                    }
                    OP_PING => self.pipe.write_all(&frame::encode(OP_PONG, &body))?,
                    OP_CLOSE => {
                        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        return Err(RpcError::Closed(v["code"].as_i64().unwrap_or(0), v["message"].as_str().unwrap_or("").to_string()));
                    }
                    _ => {}
                }
            }
            match self.pipe.read_now(&mut buf)? {
                Some(n) => self.dec.push(&buf[..n]),
                None if Instant::now() >= deadline => return Ok(None),
                None => {}
            }
        }
    }

    /// Рукопожатие. Ответ - данные события READY (там же `user`).
    pub fn handshake(&mut self, client_id: &str, timeout: Duration) -> Result<Value, RpcError> {
        self.send(OP_HANDSHAKE, &json!({ "v": 1, "client_id": client_id }))?;
        let deadline = Instant::now() + timeout;
        while let Some(v) = self.read_frame(deadline)? {
            if v["evt"] == "READY" {
                return Ok(v["data"].clone());
            }
            self.events.push_back(v);
        }
        Err(RpcError::Timeout("рукопожатие".into()))
    }

    /// Команда с ожиданием ответа. События, пришедшие за это время, не теряются.
    pub fn call(&mut self, cmd: &str, args: Value, evt: Option<&str>, timeout: Duration) -> Result<Value, RpcError> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        let mut msg = json!({ "cmd": cmd, "args": args, "nonce": nonce });
        if let Some(e) = evt {
            msg["evt"] = json!(e);
        }
        self.send(OP_FRAME, &msg)?;
        let deadline = Instant::now() + timeout;
        while let Some(v) = self.read_frame(deadline)? {
            if v["nonce"].as_str() == Some(nonce.as_str()) {
                if v["evt"] == "ERROR" {
                    let d = &v["data"];
                    return Err(RpcError::Discord(d["code"].as_i64().unwrap_or(0), d["message"].as_str().unwrap_or("").to_string()));
                }
                return Ok(v["data"].clone());
            }
            if v["cmd"] == "DISPATCH" {
                self.events.push_back(v);
            }
            // ответы на старые команды, которые мы уже не ждём, выбрасываем
        }
        Err(RpcError::Timeout(cmd.to_string()))
    }

    /// Следующее событие (cmd = DISPATCH), подождав не дольше `wait`.
    pub fn next_event(&mut self, wait: Duration) -> Result<Option<Value>, RpcError> {
        if let Some(v) = self.events.pop_front() {
            return Ok(Some(v));
        }
        let deadline = Instant::now() + wait;
        while let Some(v) = self.read_frame(deadline)? {
            if v["cmd"] == "DISPATCH" {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// Пауза, во время которой канал продолжают читать: события копятся в очереди.
    pub fn pause(&mut self, d: Duration) -> Result<(), RpcError> {
        let deadline = Instant::now() + d;
        while let Some(v) = self.read_frame(deadline)? {
            if v["cmd"] == "DISPATCH" {
                self.events.push_back(v);
            }
        }
        Ok(())
    }
}

/// Где искать канал номер `n`.
pub fn pipe_name(dir: Option<&Path>, n: u32) -> PathBuf {
    let file = format!("discord-ipc-{n}");
    if let Some(d) = dir {
        return d.join(file);
    }
    imp::default_dir().join(file)
}

#[cfg(unix)]
mod imp {
    use super::Pipe;
    use std::io::{self, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// Первая существующая папка из XDG_RUNTIME_DIR, TMPDIR, TMP, TEMP, иначе /tmp.
    pub fn default_dir() -> PathBuf {
        for var in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
            if let Some(v) = std::env::var_os(var) {
                let p = PathBuf::from(v);
                if p.is_dir() {
                    return p;
                }
            }
        }
        PathBuf::from("/tmp")
    }

    struct Unix(UnixStream);

    impl Pipe for Unix {
        fn read_now(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            match self.0.read(buf) {
                Ok(0) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Discord закрыл канал")),
                Ok(n) => Ok(Some(n)),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => Ok(None),
                Err(e) => Err(e),
            }
        }

        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.0.write_all(data)
        }
    }

    pub fn connect(path: &Path) -> io::Result<Box<dyn Pipe>> {
        let s = UnixStream::connect(path)?;
        // короткое ожидание вместо пустого цикла: «нет данных» вернётся через 10 мс
        s.set_read_timeout(Some(Duration::from_millis(10)))?;
        s.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Box::new(Unix(s)))
    }
}

#[cfg(windows)]
mod imp {
    use super::Pipe;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::time::Duration;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    pub fn default_dir() -> PathBuf {
        PathBuf::from(r"\\?\pipe")
    }

    /// Синхронный дескриптор: пока висит чтение, запись ждёт. Поэтому читаем
    /// только то, что уже лежит в канале (PeekNamedPipe), и никогда не блокируемся.
    struct Named(File);

    impl Pipe for Named {
        fn read_now(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            let mut avail: u32 = 0;
            let ok = unsafe { PeekNamedPipe(self.0.as_raw_handle(), null_mut(), 0, null_mut(), &mut avail, null_mut()) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if avail == 0 {
                std::thread::sleep(Duration::from_millis(10));
                return Ok(None);
            }
            let want = (avail as usize).min(buf.len());
            match self.0.read(&mut buf[..want])? {
                0 => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Discord закрыл канал")),
                n => Ok(Some(n)),
            }
        }

        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.0.write_all(data)?;
            self.0.flush()
        }
    }

    pub fn connect(path: &Path) -> io::Result<Box<dyn Pipe>> {
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Box::new(Named(f)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Канал в памяти: что пишем - копится в `sent`, что отдать - лежит в `incoming`.
    #[derive(Clone, Default)]
    struct Mem {
        incoming: Arc<Mutex<VecDeque<u8>>>,
        sent: Arc<Mutex<Vec<u8>>>,
        closed: Arc<Mutex<bool>>,
    }

    impl Pipe for Mem {
        fn read_now(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            let mut q = self.incoming.lock().unwrap();
            if q.is_empty() {
                if *self.closed.lock().unwrap() {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "закрыт"));
                }
                drop(q);
                std::thread::sleep(Duration::from_millis(1));
                return Ok(None);
            }
            let n = q.len().min(buf.len()).min(7); // кусками, чтобы проверить сборку кадров
            for b in buf.iter_mut().take(n) {
                *b = q.pop_front().unwrap();
            }
            Ok(Some(n))
        }
        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.sent.lock().unwrap().extend_from_slice(data);
            Ok(())
        }
    }

    impl Mem {
        fn give(&self, op: u32, v: Value) {
            self.incoming.lock().unwrap().extend(frame::encode(op, &serde_json::to_vec(&v).unwrap()));
        }
        fn sent_frames(&self) -> Vec<(u32, Value)> {
            let mut d = Decoder::default();
            d.push(&self.sent.lock().unwrap());
            let mut out = Vec::new();
            while let Some((op, b)) = d.next_frame().unwrap() {
                out.push((op, serde_json::from_slice(&b).unwrap_or(Value::Null)));
            }
            out
        }
    }

    #[test]
    fn handshake_call_events_ping_close() {
        let m = Mem::default();
        let mut c = Conn::new(Box::new(m.clone()));
        m.give(OP_FRAME, json!({"cmd":"DISPATCH","evt":"READY","data":{"v":1,"user":{"id":"42"}}}));
        let ready = c.handshake("123", Duration::from_secs(1)).unwrap();
        assert_eq!(ready["user"]["id"], "42");
        assert_eq!(m.sent_frames()[0], (OP_HANDSHAKE, json!({"v":1,"client_id":"123"})));

        // пока ждём ответ, приходят PING и событие; ответ на команду - последним
        m.give(OP_PING, json!({"x":1}));
        m.give(OP_FRAME, json!({"cmd":"DISPATCH","evt":"SPEAKING_START","data":{"user_id":"7"}}));
        m.give(OP_FRAME, json!({"cmd":"GET_VOICE_SETTINGS","nonce":"999","data":{}}));
        m.give(OP_FRAME, json!({"cmd":"GET_VOICE_SETTINGS","nonce":"1","data":{"deaf":false}}));
        let got = c.call("GET_VOICE_SETTINGS", json!({}), None, Duration::from_secs(1)).unwrap();
        assert_eq!(got["deaf"], false);
        let sent = m.sent_frames();
        assert_eq!(sent[1].1["cmd"], "GET_VOICE_SETTINGS");
        assert_eq!(sent[1].1["nonce"], "1");
        assert_eq!(sent[2], (OP_PONG, json!({"x":1})));
        let ev = c.next_event(Duration::from_millis(10)).unwrap().unwrap();
        assert_eq!(ev["evt"], "SPEAKING_START");
        assert!(c.next_event(Duration::from_millis(10)).unwrap().is_none());

        m.give(OP_FRAME, json!({"cmd":"SELECT_VOICE_CHANNEL","nonce":"2","evt":"ERROR","data":{"code":5003,"message":"force required"}}));
        let e = c.call("SELECT_VOICE_CHANNEL", json!({"channel_id":"1"}), None, Duration::from_secs(1)).unwrap_err();
        assert_eq!(e.code(), Some(5003));
        assert!(!e.is_fatal());

        let e = c.call("SUBSCRIBE", json!({}), Some("VOICE_CHANNEL_SELECT"), Duration::from_millis(30)).unwrap_err();
        assert!(matches!(e, RpcError::Timeout(_)));
        assert_eq!(m.sent_frames().last().unwrap().1["evt"], "VOICE_CHANNEL_SELECT");

        m.give(OP_CLOSE, json!({"code":4000,"message":"Invalid Client ID"}));
        let e = c.next_event(Duration::from_millis(100)).unwrap_err();
        assert!(matches!(e, RpcError::Closed(4000, _)));
        assert!(e.is_fatal());
    }

    #[test]
    fn eof_is_fatal() {
        let m = Mem::default();
        *m.closed.lock().unwrap() = true;
        let mut c = Conn::new(Box::new(m));
        let e = c.handshake("1", Duration::from_millis(50)).unwrap_err();
        assert!(e.is_fatal());
    }

    #[cfg(unix)]
    #[test]
    fn socket_dir_lookup() {
        let d = PathBuf::from("/x/y");
        assert_eq!(pipe_name(Some(&d), 3), PathBuf::from("/x/y/discord-ipc-3"));
        assert!(pipe_name(None, 0).ends_with("discord-ipc-0"));
    }

    /// Под wine: настоящий именованный канал Windows, сервер - в этом же процессе.
    #[cfg(windows)]
    #[test]
    fn named_pipe_roundtrip() {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT};

        let dir = PathBuf::from(format!(r"\\?\pipe\gluhar-test-{}", std::process::id()));
        let name = pipe_name(Some(&dir), 0);
        let wide: Vec<u16> = name.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
        let h = unsafe {
            CreateNamedPipeW(wide.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, 1, 65536, 65536, 0, std::ptr::null())
        };
        assert_ne!(h, INVALID_HANDLE_VALUE);
        let hv = h as usize;
        let srv = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let h = hv as windows_sys::Win32::Foundation::HANDLE;
            unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) };
            let mut f = unsafe { std::fs::File::from_raw_handle(h) };
            let mut head = [0u8; 8];
            f.read_exact(&mut head).unwrap();
            let len = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
            let mut body = vec![0u8; len];
            f.read_exact(&mut body).unwrap();
            let ready = serde_json::to_vec(&json!({"cmd":"DISPATCH","evt":"READY","data":{"user":{"id":"9"}}})).unwrap();
            f.write_all(&frame::encode(OP_FRAME, &ready)).unwrap();
            // ответ на команду придёт не сразу: проверяем, что запись не ждёт висящего чтения
            f.read_exact(&mut head).unwrap();
            let len = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
            let mut body = vec![0u8; len];
            f.read_exact(&mut body).unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            let reply = serde_json::to_vec(&json!({"cmd": v["cmd"], "nonce": v["nonce"], "data": {"ok": 1}})).unwrap();
            f.write_all(&frame::encode(OP_FRAME, &reply)).unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        std::thread::sleep(Duration::from_millis(100));
        let (mut c, _) = Conn::open(Some(&dir)).unwrap();
        let ready = c.handshake("1", Duration::from_secs(5)).unwrap();
        assert_eq!(ready["user"]["id"], "9");
        let r = c.call("GET_VOICE_SETTINGS", json!({}), None, Duration::from_secs(5)).unwrap();
        assert_eq!(r["ok"], 1);
        srv.join().unwrap();
        let e = c.next_event(Duration::from_secs(2)).unwrap_err();
        assert!(e.is_fatal(), "сервер ушёл - канал мёртв: {e}");
    }
}
