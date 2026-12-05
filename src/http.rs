//! Один POST с формой - всё, что нужно для обмена кода на токен.
//!
//! В Windows его делает системный WinHTTP: системные сертификаты и прокси, ноль
//! крейтов. Вне Windows - голый HTTP без TLS, только для подделок в проверках.

use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// Путь вместе с запросом, всегда с ведущим `/`.
    pub path: String,
}

pub fn parse_url(s: &str) -> Result<Url, String> {
    let s = s.trim();
    let (https, rest) = if let Some(r) = s.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = s.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("адрес должен начинаться с http:// или https://: {s}"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| format!("кривой порт в адресе: {s}"))?),
        None => (hostport, if https { 443 } else { 80 }),
    };
    if host.is_empty() || host.contains(['@', ' ']) {
        return Err(format!("кривой адрес: {s}"));
    }
    Ok(Url { https, host: host.to_string(), port, path: path.to_string() })
}

/// `application/x-www-form-urlencoded`.
pub fn encode_form(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    };
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// Обратное к `encode_form`: для подделки сервера в проверках.
pub fn decode_form(body: &str) -> Vec<(String, String)> {
    let dec = |s: &str| {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < b.len() => {
                    match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                        Ok(x) => {
                            out.push(x);
                            i += 2;
                        }
                        Err(_) => out.push(b'%'),
                    }
                }
                x => out.push(x),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    body.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (dec(k), dec(v)),
            None => (dec(p), String::new()),
        })
        .collect()
}

pub const USER_AGENT: &str = concat!("Gluhar/", env!("CARGO_PKG_VERSION"));

/// POST формы. Ответ: код HTTP и тело.
pub fn post_form(url: &str, pairs: &[(&str, &str)], timeout: Duration) -> Result<(u16, String), String> {
    let u = parse_url(url)?;
    let body = encode_form(pairs);
    imp::post(&u, body.as_bytes(), timeout)
}

#[cfg(not(windows))]
mod imp {
    use super::{USER_AGENT, Url};
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    pub fn post(u: &Url, body: &[u8], timeout: Duration) -> Result<(u16, String), String> {
        if u.https {
            return Err("https вне Windows не поддерживается: эта сборка только для проверок".into());
        }
        let addr = (u.host.as_str(), u.port)
            .to_socket_addrs()
            .map_err(|e| format!("не нашёл {}: {e}", u.host))?
            .next()
            .ok_or_else(|| format!("не нашёл {}", u.host))?;
        let mut s = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("не подключился к {addr}: {e}"))?;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        let head = format!(
            "POST {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: {USER_AGENT}\r\nAccept: application/json\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            u.path,
            u.host,
            u.port,
            body.len()
        );
        s.write_all(head.as_bytes()).and_then(|_| s.write_all(body)).map_err(|e| format!("не отправил запрос: {e}"))?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).map_err(|e| format!("не дочитал ответ: {e}"))?;
        let text = String::from_utf8_lossy(&raw);
        let (head, body) = text.split_once("\r\n\r\n").ok_or("ответ без заголовков")?;
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .ok_or("ответ без кода")?;
        Ok((status, body.to_string()))
    }
}

#[cfg(windows)]
mod imp {
    use super::{USER_AGENT, Url};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::time::Duration;
    use windows_sys::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Закрывает дескриптор WinHTTP при выходе из области видимости.
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { WinHttpCloseHandle(self.0) };
            }
        }
    }

    fn last_error(what: &str) -> String {
        format!("{what}: {}", std::io::Error::last_os_error())
    }

    pub fn post(u: &Url, body: &[u8], timeout: Duration) -> Result<(u16, String), String> {
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        unsafe {
            let agent = wide(USER_AGENT);
            // системный прокси (Windows 8.1+), а если не вышло - настройки по умолчанию
            let mut session = Handle(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0));
            if session.0.is_null() {
                session = Handle(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, null(), null(), 0));
            }
            if session.0.is_null() {
                return Err(last_error("WinHttpOpen"));
            }
            WinHttpSetTimeouts(session.0, ms, ms, ms, ms);
            let connect = Handle(WinHttpConnect(session.0, wide(&u.host).as_ptr(), u.port, 0));
            if connect.0.is_null() {
                return Err(last_error("WinHttpConnect"));
            }
            let flags = if u.https { WINHTTP_FLAG_SECURE } else { 0 };
            let request = Handle(WinHttpOpenRequest(
                connect.0,
                wide("POST").as_ptr(),
                wide(&u.path).as_ptr(),
                null(),
                null(),
                null(),
                flags,
            ));
            if request.0.is_null() {
                return Err(last_error("WinHttpOpenRequest"));
            }
            let headers = wide("Content-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\n");
            if WinHttpSendRequest(
                request.0,
                headers.as_ptr(),
                u32::MAX,
                body.as_ptr().cast(),
                body.len() as u32,
                body.len() as u32,
                0,
            ) == 0
            {
                return Err(last_error("не отправил запрос"));
            }
            if WinHttpReceiveResponse(request.0, null_mut()) == 0 {
                return Err(last_error("нет ответа"));
            }
            let mut status: u32 = 0;
            let mut size = std::mem::size_of::<u32>() as u32;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&mut status as *mut u32).cast(),
                &mut size,
                null_mut(),
            ) == 0
            {
                return Err(last_error("ответ без кода"));
            }
            let mut out = Vec::new();
            loop {
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(request.0, &mut avail) == 0 {
                    return Err(last_error("не дочитал ответ"));
                }
                if avail == 0 {
                    break;
                }
                let start = out.len();
                out.resize(start + avail as usize, 0);
                let mut read: u32 = 0;
                if WinHttpReadData(request.0, out[start..].as_mut_ptr().cast(), avail, &mut read) == 0 {
                    return Err(last_error("не дочитал ответ"));
                }
                out.truncate(start + read as usize);
                if read == 0 {
                    break;
                }
            }
            Ok((status as u16, String::from_utf8_lossy(&out).into_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = parse_url("https://discord.com/api/oauth2/token").unwrap();
        assert_eq!(u, Url { https: true, host: "discord.com".into(), port: 443, path: "/api/oauth2/token".into() });
        let u = parse_url("http://127.0.0.1:8123/x?y=1").unwrap();
        assert_eq!((u.https, u.host.as_str(), u.port, u.path.as_str()), (false, "127.0.0.1", 8123, "/x?y=1"));
        assert_eq!(parse_url("http://localhost").unwrap().path, "/");
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("http://:80/").is_err());
        assert!(parse_url("http://h:99999/").is_err());
        assert!(parse_url("http://user@h/").is_err());
    }

    #[test]
    fn form_roundtrip() {
        let pairs = [("grant_type", "authorization_code"), ("redirect_uri", "http://localhost/cb?a=1&b=2"), ("x", "пробел и+плюс")];
        let enc = encode_form(&pairs);
        assert!(enc.contains("redirect_uri=http%3A%2F%2Flocalhost%2Fcb%3Fa%3D1%26b%3D2"));
        let dec = decode_form(&enc);
        let want: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(dec, want);
        assert_eq!(decode_form("a=%ZZ&b=%4"), vec![("a".into(), "%ZZ".into()), ("b".into(), "%4".into())]);
    }

    /// Настоящий запрос на локальную подделку: вне Windows - свой клиент, под wine - WinHTTP.
    #[test]
    fn post_to_local_server() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let t = String::from_utf8_lossy(&got).to_string();
                if let Some((h, b)) = t.split_once("\r\n\r\n") {
                    let len: usize = h
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                        .unwrap_or(0);
                    if b.len() >= len {
                        break;
                    }
                }
            }
            let reply = "{\"ok\":true}";
            write!(s, "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
                .unwrap();
            String::from_utf8_lossy(&got).to_string()
        });
        let (code, body) = post_form(&format!("http://127.0.0.1:{port}/api/oauth2/token"), &[("a", "1"), ("b", "x y")], Duration::from_secs(5)).unwrap();
        assert_eq!(code, 201);
        assert_eq!(body, "{\"ok\":true}");
        let req = srv.join().unwrap();
        assert!(req.starts_with("POST /api/oauth2/token HTTP/1.1\r\n"), "{req}");
        assert!(req.to_ascii_lowercase().contains("content-type: application/x-www-form-urlencoded"));
        assert!(req.ends_with("\r\n\r\na=1&b=x+y"), "{req}");
    }
}
