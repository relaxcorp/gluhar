//! Рисунок значка для трея, без файлов: кружок с отметкой.

pub const SIZE: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Look {
    /// Зелёный с галкой: в голосовом канале, слежу.
    Watching,
    /// Синий с галкой: Discord на связи, но не в голосовом канале.
    Idle,
    /// Жёлтый с восклицательным знаком: Discord не найден или вход не пройден.
    Trouble,
    /// Серый с паузой: лечение выключено, только журнал.
    Paused,
}

pub fn rgba(look: Look) -> Vec<u8> {
    const N: usize = SIZE as usize;
    const SS: usize = 4;
    let (r, g, b) = match look {
        Look::Watching => (34u8, 170u8, 92u8),
        Look::Idle => (52, 120, 210),
        Look::Trouble => (224, 160, 30),
        Look::Paused => (120, 126, 134),
    };
    let seg = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, w: f32| -> bool {
        let (dx, dy) = (bx - ax, by - ay);
        let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (cx, cy) = (ax + t * dx, ay + t * dy);
        (px - cx).powi(2) + (py - cy).powi(2) <= w * w
    };
    let mark = |px: f32, py: f32| match look {
        Look::Watching | Look::Idle => seg(px, py, 9.0, 16.5, 14.0, 21.5, 1.9) || seg(px, py, 14.0, 21.5, 23.5, 11.0, 1.9),
        Look::Trouble => seg(px, py, 16.0, 8.5, 16.0, 18.0, 2.0) || (px - 16.0).powi(2) + (py - 23.0).powi(2) <= 2.3 * 2.3,
        Look::Paused => seg(px, py, 12.5, 10.5, 12.5, 21.5, 1.9) || seg(px, py, 19.5, 10.5, 19.5, 21.5, 1.9),
    };
    let mut out = vec![0u8; N * N * 4];
    for y in 0..N {
        for x in 0..N {
            let (mut disc, mut hits) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = x as f32 + (sx as f32 + 0.5) / SS as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SS as f32;
                    if (px - 16.0).powi(2) + (py - 16.0).powi(2) <= 15.0 * 15.0 {
                        disc += 1;
                        if mark(px, py) {
                            hits += 1;
                        }
                    }
                }
            }
            let total = (SS * SS) as u32;
            let i = (y * N + x) * 4;
            let mix = |base: u8| ((base as u32 * (disc - hits) + 255 * hits) / disc.max(1)) as u8;
            out[i] = mix(r);
            out[i + 1] = mix(g);
            out[i + 2] = mix(b);
            out[i + 3] = (255 * disc / total) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_and_states() {
        let all = [Look::Watching, Look::Idle, Look::Trouble, Look::Paused];
        for look in all {
            let px = rgba(look);
            assert_eq!(px.len(), (SIZE * SIZE * 4) as usize);
            assert_eq!(px[3], 0, "угол прозрачный");
            let mid = ((16 * SIZE + 4) * 4) as usize;
            assert_eq!(px[mid + 3], 255, "внутри круга непрозрачно");
        }
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(rgba(*a), rgba(*b));
            }
        }
    }
}
