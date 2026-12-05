//! Разбор горячей клавиши из настроек: "Ctrl+Alt+R" → (модификаторы, код клавиши).
//! Значения - стандартные Win32 (MOD_* и виртуальные коды), но модуль чистый и тестируется везде.

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

pub const DEFAULT: &str = "Ctrl+Alt+R";

/// "Ctrl+Alt+R" → (MOD_CONTROL|MOD_ALT, 0x52). Нужен хотя бы один модификатор и ровно одна клавиша,
/// иначе None (глобальный хоткей без модификатора перехватил бы обычную клавишу).
pub fn parse(s: &str) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut key: Option<u32> = None;
    for part in s.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "ctl" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" | "cmd" => mods |= MOD_WIN,
            _ => {
                let vk = vk_of(p)?;
                if key.is_some() {
                    return None; // две клавиши в одном хоткее
                }
                key = Some(vk);
            }
        }
    }
    let vk = key?;
    // без модификатора разрешаем только F-клавиши: обычную букву глобальный хоткей
    // перехватил бы везде, а F1..F24 для этого и держат
    if mods == 0 && !is_fkey(vk) {
        return None;
    }
    Some((mods, vk))
}

/// F1..F24 - их можно вешать без модификатора.
fn is_fkey(vk: u32) -> bool {
    (0x70..=0x87).contains(&vk)
}

/// Имя клавиши по её коду: A..Z, 0..9, F1..F24. Нужен для «нажми комбинацию».
pub fn name_of_vk(vk: u32) -> Option<String> {
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return Some((vk as u8 as char).to_string());
    }
    if is_fkey(vk) {
        return Some(format!("F{}", vk - 0x70 + 1));
    }
    None
}

/// Собрать подпись комбинации из модификаторов и кода клавиши (для окна «нажми клавишу»).
/// Те же правила, что и у parse: без модификатора проходят только F-клавиши.
pub fn compose(mods: u32, vk: u32) -> Option<String> {
    let key = name_of_vk(vk)?;
    if mods == 0 && !is_fkey(vk) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    if mods & MOD_CONTROL != 0 {
        parts.push("Ctrl");
    }
    if mods & MOD_ALT != 0 {
        parts.push("Alt");
    }
    if mods & MOD_SHIFT != 0 {
        parts.push("Shift");
    }
    if mods & MOD_WIN != 0 {
        parts.push("Win");
    }
    let mut s = parts.join("+");
    if !s.is_empty() {
        s.push('+');
    }
    s.push_str(&key);
    Some(s)
}

/// Человеку: привести к единому виду для журнала/подписи.
pub fn pretty(s: &str) -> String {
    match parse(s) {
        Some(_) => {
            let mut out: Vec<String> = Vec::new();
            for part in s.split('+') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                out.push(match p.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" | "ctl" => "Ctrl".into(),
                    "alt" => "Alt".into(),
                    "shift" => "Shift".into(),
                    "win" | "super" | "meta" | "cmd" => "Win".into(),
                    _ => p.to_ascii_uppercase(),
                });
            }
            out.join("+")
        }
        None => s.to_string(),
    }
}

fn vk_of(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.len() == 1 {
        let c = b[0];
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_uppercase() as u32); // A..Z = 0x41..0x5A
        }
        if c.is_ascii_digit() {
            return Some(c as u32); // 0..9 = 0x30..0x39
        }
    }
    // F1..F24
    if let Some(n) = s.strip_prefix(['F', 'f']) {
        if let Ok(num) = n.parse::<u32>() {
            if (1..=24).contains(&num) {
                return Some(0x70 + num - 1); // VK_F1 = 0x70
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_combos() {
        assert_eq!(parse("Ctrl+Alt+R"), Some((MOD_CONTROL | MOD_ALT, 0x52)));
        assert_eq!(parse("ctrl+shift+f5"), Some((MOD_CONTROL | MOD_SHIFT, 0x74)));
        assert_eq!(parse("  Win + 9 "), Some((MOD_WIN, 0x39)));
        assert_eq!(parse("ALT+A"), Some((MOD_ALT, 0x41)));
    }

    #[test]
    fn rejects_bad() {
        assert_eq!(parse("R"), None, "буква без модификатора нельзя");
        assert_eq!(parse("Ctrl+Alt"), None, "нет клавиши");
        assert_eq!(parse("Ctrl+A+B"), None, "две клавиши");
        assert_eq!(parse(""), None);
        assert_eq!(parse("Ctrl+F99"), None, "нет такой F-клавиши");
        assert!(parse("Ctrl+Я").is_none(), "нелатинская клавиша не поддержана");
    }

    #[test]
    fn f_keys_allowed_without_modifier() {
        assert_eq!(parse("F9"), Some((0, 0x78)), "F-клавишу можно без модификатора");
        assert_eq!(parse("f1"), Some((0, 0x70)));
    }

    #[test]
    fn composes_from_codes() {
        assert_eq!(compose(MOD_CONTROL | MOD_ALT, 0x52).as_deref(), Some("Ctrl+Alt+R"));
        assert_eq!(compose(0, 0x78).as_deref(), Some("F9"), "F-клавиша без модификатора");
        assert_eq!(compose(0, 0x52), None, "буква без модификатора - нет");
        assert_eq!(compose(MOD_SHIFT, 0x31).as_deref(), Some("Shift+1"));
    }

    #[test]
    fn pretty_normalizes() {
        assert_eq!(pretty("ctrl+alt+r"), "Ctrl+Alt+R");
        assert_eq!(pretty("WIN+f1"), "Win+F1");
        assert_eq!(pretty("ерунда"), "ерунда");
    }
}
