//! Кольцевой буфер показаний за последние секунды: его дописываем к меткам промаха.

use std::collections::VecDeque;

pub struct Recent {
    keep_ms: u64,
    cap: usize,
    rows: VecDeque<(u64, String)>,
}

impl Recent {
    pub fn new(keep_ms: u64, cap: usize) -> Self {
        Self { keep_ms, cap, rows: VecDeque::new() }
    }

    pub fn push(&mut self, now: u64, text: String) {
        self.rows.push_back((now, text));
        while self.rows.len() > self.cap {
            self.rows.pop_front();
        }
        self.trim(now);
    }

    fn trim(&mut self, now: u64) {
        while self.rows.front().is_some_and(|(t, _)| now.saturating_sub(*t) > self.keep_ms) {
            self.rows.pop_front();
        }
    }

    /// Строки за окно, с отметкой «сколько секунд назад».
    pub fn dump(&mut self, now: u64) -> Vec<String> {
        self.trim(now);
        self.rows.iter().map(|(t, s)| format!("  -{:>5.1} с  {s}", now.saturating_sub(*t) as f64 / 1000.0)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_window_and_cap() {
        let mut r = Recent::new(15_000, 3);
        r.push(0, "старое".into());
        r.push(10_000, "a".into());
        r.push(14_000, "b".into());
        r.push(16_000, "c".into());
        assert_eq!(r.dump(16_000), vec!["  -  6.0 с  a", "  -  2.0 с  b", "  -  0.0 с  c"]);
        r.push(16_500, "d".into());
        assert_eq!(r.dump(16_500).len(), 3, "не больше cap строк");
        assert_eq!(r.dump(40_000), Vec::<String>::new());
    }
}
