//! Случайные байты от системы: для PKCE и номеров запросов STUN.

pub fn fill(buf: &mut [u8]) {
    if !from_os(buf) {
        fallback(buf);
    }
}

#[cfg(windows)]
fn from_os(buf: &mut [u8]) -> bool {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let rc = unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    rc >= 0
}

#[cfg(not(windows))]
fn from_os(buf: &mut [u8]) -> bool {
    use std::io::Read;
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
}

/// На случай, если система отказала: ключи `RandomState` тоже берутся у системы при старте.
fn fallback(buf: &mut [u8]) {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    for (i, chunk) in buf.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(nanos ^ i as u64);
        chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn differs_between_calls() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        super::fill(&mut a);
        super::fill(&mut b);
        assert_ne!(a, b);
        assert_ne!(a, [0u8; 32]);
        let mut c = [0u8; 13];
        super::fallback(&mut c);
        assert_ne!(c, [0u8; 13]);
    }
}
