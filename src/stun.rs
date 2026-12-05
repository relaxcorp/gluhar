//! Минимальный STUN (RFC 5389): запрос Binding и разбор ответа, только IPv4.

use std::net::{Ipv4Addr, SocketAddrV4};

pub const MAGIC: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// Так XOR-MAPPED-ADDRESS помечали черновики RFC; часть серверов шлёт до сих пор.
const ATTR_XOR_MAPPED_ADDRESS_OLD: u16 = 0x8020;

pub type TxId = [u8; 12];

pub fn binding_request(tx: &TxId) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // длина атрибутов 0
    out[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    out[8..20].copy_from_slice(tx);
    out
}

/// Номер запроса из ответа, если пакет вообще похож на STUN-ответ.
pub fn tx_of(packet: &[u8]) -> Option<TxId> {
    if packet.len() < 20 || u32::from_be_bytes(packet[4..8].try_into().unwrap()) != MAGIC {
        return None;
    }
    packet[8..20].try_into().ok()
}

#[derive(Debug, PartialEq)]
pub enum ParseError {
    Short,
    NotStun,
    NotSuccess(u16),
    WrongTx,
    BadLength,
    NoAddress,
}

/// Внешний адрес:порт из успешного ответа на наш запрос `tx`.
/// XOR-MAPPED-ADDRESS важнее MAPPED-ADDRESS: его не портят «умные» роутеры.
pub fn parse_binding_response(packet: &[u8], tx: &TxId) -> Result<SocketAddrV4, ParseError> {
    if packet.len() < 20 {
        return Err(ParseError::Short);
    }
    let kind = u16::from_be_bytes([packet[0], packet[1]]);
    let len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if kind & 0xC000 != 0 || u32::from_be_bytes(packet[4..8].try_into().unwrap()) != MAGIC {
        return Err(ParseError::NotStun);
    }
    if kind != BINDING_SUCCESS {
        return Err(ParseError::NotSuccess(kind));
    }
    if &packet[8..20] != tx {
        return Err(ParseError::WrongTx);
    }
    if !len.is_multiple_of(4) || 20 + len > packet.len() {
        return Err(ParseError::BadLength);
    }
    let attrs = &packet[20..20 + len];
    let (mut xor, mut plain) = (None, None);
    let mut at = 0;
    while at + 4 <= attrs.len() {
        let t = u16::from_be_bytes([attrs[at], attrs[at + 1]]);
        let l = u16::from_be_bytes([attrs[at + 2], attrs[at + 3]]) as usize;
        let start = at + 4;
        if start + l > attrs.len() {
            return Err(ParseError::BadLength);
        }
        let value = &attrs[start..start + l];
        match t {
            ATTR_XOR_MAPPED_ADDRESS | ATTR_XOR_MAPPED_ADDRESS_OLD => xor = xor.or_else(|| address(value, true)),
            ATTR_MAPPED_ADDRESS => plain = plain.or_else(|| address(value, false)),
            _ => {}
        }
        at = start + l.div_ceil(4) * 4;
    }
    xor.or(plain).ok_or(ParseError::NoAddress)
}

fn address(v: &[u8], xored: bool) -> Option<SocketAddrV4> {
    // 0x00, семейство (1 = IPv4), порт, адрес
    if v.len() < 8 || v[1] != 0x01 {
        return None;
    }
    let mut port = u16::from_be_bytes([v[2], v[3]]);
    let mut ip = u32::from_be_bytes([v[4], v[5], v[6], v[7]]);
    if xored {
        port ^= (MAGIC >> 16) as u16;
        ip ^= MAGIC;
    }
    Some(SocketAddrV4::new(Ipv4Addr::from(ip), port))
}

/// Ответ, как его собрал бы сервер: для подделки в проверках.
pub fn binding_response(tx: &TxId, mapped: SocketAddrV4, xored: bool) -> Vec<u8> {
    let mut value = vec![0u8, 0x01];
    let (mut port, mut ip) = (mapped.port(), u32::from(*mapped.ip()));
    if xored {
        port ^= (MAGIC >> 16) as u16;
        ip ^= MAGIC;
    }
    value.extend_from_slice(&port.to_be_bytes());
    value.extend_from_slice(&ip.to_be_bytes());
    let attr = if xored { ATTR_XOR_MAPPED_ADDRESS } else { ATTR_MAPPED_ADDRESS };
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
    out.extend_from_slice(&((4 + value.len()) as u16).to_be_bytes());
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.extend_from_slice(tx);
    out.extend_from_slice(&attr.to_be_bytes());
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(&value);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TX: TxId = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

    fn addr(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    #[test]
    fn request_layout() {
        let r = binding_request(&TX);
        assert_eq!(&r[0..4], &[0x00, 0x01, 0x00, 0x00]);
        assert_eq!(&r[4..8], &[0x21, 0x12, 0xA4, 0x42]);
        assert_eq!(&r[8..], &TX);
    }

    #[test]
    fn xor_and_plain_roundtrip() {
        let a = addr("203.0.113.7:54321");
        assert_eq!(parse_binding_response(&binding_response(&TX, a, true), &TX), Ok(a));
        assert_eq!(parse_binding_response(&binding_response(&TX, a, false), &TX), Ok(a));
    }

    #[test]
    fn rfc5769_sample_response() {
        // RFC 5769, 2.2: ответ с XOR-MAPPED-ADDRESS 192.0.2.1:32853, SOFTWARE, MESSAGE-INTEGRITY, FINGERPRINT
        let hex = "0101003c 2112a442 b7e7a701 bc34d686 fa87dfae 8022000b 74657374 20766563 746f7220
                   00200008 0001a147 e112a643 00080014 2b91f599 fd9e90c3 8c7489f9 2af9ba53 f06be7d7 80280004 c07d4c96";
        let bytes: Vec<u8> = {
            let clean: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
            (0..clean.len()).step_by(2).map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap()).collect()
        };
        let tx: TxId = bytes[8..20].try_into().unwrap();
        assert_eq!(parse_binding_response(&bytes, &tx), Ok(addr("192.0.2.1:32853")));
    }

    #[test]
    fn xor_preferred_over_plain() {
        let mut p = binding_response(&TX, addr("10.0.0.1:1000"), false);
        let x = binding_response(&TX, addr("198.51.100.2:2000"), true);
        p.extend_from_slice(&x[20..]);
        let len = (p.len() - 20) as u16;
        p[2..4].copy_from_slice(&len.to_be_bytes());
        assert_eq!(parse_binding_response(&p, &TX), Ok(addr("198.51.100.2:2000")));
    }

    #[test]
    fn broken_packets() {
        let good = binding_response(&TX, addr("1.2.3.4:5"), true);
        assert_eq!(parse_binding_response(&good[..10], &TX), Err(ParseError::Short));
        assert_eq!(parse_binding_response(&[], &TX), Err(ParseError::Short));

        let mut bad = good.clone();
        bad[4] = 0;
        assert_eq!(parse_binding_response(&bad, &TX), Err(ParseError::NotStun));

        let mut bad = good.clone();
        bad[0] = 0x80;
        assert_eq!(parse_binding_response(&bad, &TX), Err(ParseError::NotStun));

        let mut bad = good.clone();
        bad[1] = 0x11; // 0x0111 - ответ с ошибкой
        assert_eq!(parse_binding_response(&bad, &TX), Err(ParseError::NotSuccess(0x0111)));

        assert_eq!(parse_binding_response(&good, &[0; 12]), Err(ParseError::WrongTx));

        // длина атрибутов больше пакета
        let mut bad = good.clone();
        bad[3] = 200;
        assert_eq!(parse_binding_response(&bad, &TX), Err(ParseError::BadLength));

        // длина не кратна 4
        let mut bad = good.clone();
        bad[3] = 11;
        assert_eq!(parse_binding_response(&bad, &TX), Err(ParseError::BadLength));

        // атрибут вылезает за конец
        let mut bad = good.clone();
        bad[23] = 40;
        assert_eq!(parse_binding_response(&bad, &TX), Err(ParseError::BadLength));

        // адрес IPv6 не понимаем - значит, адреса нет
        let mut v6 = good.clone();
        v6[25] = 0x02;
        assert_eq!(parse_binding_response(&v6, &TX), Err(ParseError::NoAddress));

        // атрибутов нет вовсе
        let mut empty = good[..20].to_vec();
        empty[3] = 0;
        assert_eq!(parse_binding_response(&empty, &TX), Err(ParseError::NoAddress));

        // обрезанное значение адреса
        let mut short = good.clone();
        short[23] = 4;
        short[3] = 8;
        short.truncate(28);
        assert_eq!(parse_binding_response(&short, &TX), Err(ParseError::NoAddress));
    }

    #[test]
    fn tx_extraction() {
        let good = binding_response(&TX, addr("1.2.3.4:5"), true);
        assert_eq!(tx_of(&good), Some(TX));
        assert_eq!(tx_of(&good[..19]), None);
        assert_eq!(tx_of(&[0u8; 20]), None);
    }

    #[test]
    fn random_garbage_never_panics() {
        let mut seed = 0x1234_5678u32;
        for n in 0..2000 {
            let len = n % 64;
            let mut p: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as u8
                })
                .collect();
            if len >= 20 {
                p[4..8].copy_from_slice(&MAGIC.to_be_bytes());
                p[8..20].copy_from_slice(&TX);
                p[0] = 0x01;
                p[1] = 0x01;
            }
            let _ = parse_binding_response(&p, &TX);
        }
    }
}

/// Один настоящий запрос к публичному STUN: `cargo test -- --ignored live_stun_probe`.
#[cfg(test)]
mod live {
    #[test]
    #[ignore]
    fn live_stun_probe() {
        use std::net::{ToSocketAddrs, UdpSocket};
        let server = "stun.l.google.com:19302".to_socket_addrs().unwrap().find(|a| a.is_ipv4()).unwrap();
        let sock = UdpSocket::bind("0.0.0.0:0").unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
        let mut tx = [0u8; 12];
        crate::random::fill(&mut tx);
        sock.send_to(&super::binding_request(&tx), server).unwrap();
        let mut buf = [0u8; 1500];
        let (n, from) = sock.recv_from(&mut buf).unwrap();
        let hex: String = buf[..n].iter().map(|b| format!("{b:02x}")).collect();
        println!("ответ {n} байт от {from}: {hex}");
        let mapped = super::parse_binding_response(&buf[..n], &tx).unwrap();
        println!("внешний адрес: {mapped}");
    }
}
