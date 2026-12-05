//! Журнал: строка на событие, время с миллисекундами. Пишет в файл рядом с программой.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Больше - старый файл уезжает в `.old.log`, новый начинается с нуля.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Сколько последних строк держим в памяти для живого окна-монитора.
pub const TAIL_LINES: usize = 500;

pub struct Journal {
    path: Option<PathBuf>,
    echo: bool,
    lock: Mutex<()>,
    /// Последние строки для живого монитора + счётчик, по которому окно замечает новое.
    tail: Mutex<VecDeque<String>>,
    seq: AtomicU64,
}

impl Journal {
    pub fn file(path: PathBuf) -> Self {
        Self::make(Some(path), false)
    }

    /// Как `file`, но каждый запуск начинает журнал с чистого листа: прошлый уезжает в
    /// `.old.log`, чтобы файл не копился от сессии к сессии. Внутри сессии работает обрезка.
    pub fn file_fresh(path: PathBuf) -> Self {
        if fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
            let _ = fs::rename(&path, path.with_extension("old.log"));
        }
        Self::make(Some(path), false)
    }

    /// Файл и вдобавок консоль: так работает режим без значка.
    pub fn file_and_console(path: PathBuf) -> Self {
        Self::make(Some(path), true)
    }

    fn make(path: Option<PathBuf>, echo: bool) -> Self {
        Self { path, echo, lock: Mutex::new(()), tail: Mutex::new(VecDeque::with_capacity(TAIL_LINES)), seq: AtomicU64::new(0) }
    }

    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    /// Счётчик строк: вырос - в журнале появилось новое.
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    /// Снимок последних строк для окна-монитора.
    pub fn tail(&self) -> Vec<String> {
        self.tail.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    pub fn line(&self, text: &str) {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let stamped = format!("{} {}", stamp(), text);
        {
            let mut tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
            if tail.len() == TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(stamped.clone());
        }
        self.seq.fetch_add(1, Ordering::Relaxed);
        let row = format!("{stamped}\n");
        if self.echo || self.path.is_none() {
            print!("{row}");
        }
        if let Some(p) = &self.path {
            if fs::metadata(p).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
                let _ = fs::rename(p, p.with_extension("old.log"));
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = f.write_all(row.as_bytes());
            }
        }
    }
}

#[cfg(windows)]
fn stamp() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut t = unsafe { std::mem::zeroed::<windows_sys::Win32::Foundation::SYSTEMTIME>() };
    unsafe { GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Вне Windows часового пояса без лишних крейтов не узнать: пишем UTC и помечаем это.
#[cfg(not(windows))]
fn stamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let (days, rest) = (ms / 86_400_000, ms % 86_400_000);
    let (y, m, d) = civil(days as i64);
    let s = rest / 1000;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{:03}Z", s / 3600, s / 60 % 60, s % 60, rest % 1000)
}

/// Дни от 1970-01-01 в дату (алгоритм Говарда Хиннанта).
#[cfg(not(windows))]
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_723), (2024, 1, 1));
        assert_eq!(civil(20_515), (2026, 3, 3));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn rotates_when_big() {
        let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/journal");
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = d.join("j.log");
        fs::write(&p, vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        let j = Journal::file(p.clone());
        j.line("первая после переезда");
        assert!(d.join("j.old.log").exists());
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.ends_with(" первая после переезда\n"));
        // время с миллисекундами: «.123»
        let time = text.split(' ').nth(1).unwrap();
        assert_eq!(time.split('.').nth(1).unwrap().trim_end_matches('Z').len(), 3);
    }
}
