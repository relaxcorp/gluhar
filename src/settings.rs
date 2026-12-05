//! Простое окно настроек: чёрный фон, без рамок - хоткей, галки и данные приложения Discord.
//! Живёт в своём потоке с собственным циклом сообщений. По «Сохранить» пишет gluhar.json и
//! взводит флаг APPLIED - главный цикл трея подхватывает (перерегистрирует хоткей, прячет/кажет
//! окно журнала, автозапуск). Движок сам перечитывает файл (лечение, пороги, данные приложения).

#![cfg(windows)]

use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateFontW, CreateSolidBrush, SetBkColor, SetBkMode, SetTextColor, DEFAULT_CHARSET, HDC};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowTextLengthW,
    GetWindowTextW, LoadCursorW, PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CW_USEDEFAULT, ES_AUTOHSCROLL, ES_PASSWORD,
    IDC_ARROW, MSG, SW_SHOW, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_KEYDOWN, WM_KEYUP, WM_SETFONT, WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WNDPROC, WS_CAPTION, WS_CHILD,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const BG: COLORREF = 0x0000_0000; // чёрный
const FG: COLORREF = 0x00D8_D8D8; // светло-серый текст
const DIM: COLORREF = 0x0090_9090; // приглушённые подписи
const FIELD: COLORREF = 0x001A_1A1A; // фон поля - чуть светлее фона, без рамки

const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const IDC_SAVE: isize = 1;

const GWLP_WNDPROC: i32 = -4;
const VK_SHIFT: i32 = 0x10;
const VK_CONTROL: i32 = 0x11;
const VK_MENU: i32 = 0x12; // Alt
const VK_LWIN: i32 = 0x5B;
const VK_RWIN: i32 = 0x5C;

static OPEN: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);
/// Взводится по «Сохранить»: главный цикл трея применяет настройки, которые живут на его потоке.
pub static APPLIED: AtomicBool = AtomicBool::new(false);

static WIN: AtomicIsize = AtomicIsize::new(0);
static HK_EDIT: AtomicIsize = AtomicIsize::new(0);
static ID_EDIT: AtomicIsize = AtomicIsize::new(0);
static SECRET_EDIT: AtomicIsize = AtomicIsize::new(0);
static HEAL_CB: AtomicIsize = AtomicIsize::new(0);
static MON_CB: AtomicIsize = AtomicIsize::new(0);
static AUTO_CB: AtomicIsize = AtomicIsize::new(0);
static TURBO_CB: AtomicIsize = AtomicIsize::new(0);
static STATUS: AtomicIsize = AtomicIsize::new(0);
static BG_BRUSH: AtomicIsize = AtomicIsize::new(0);
static FIELD_BRUSH: AtomicIsize = AtomicIsize::new(0);
/// Прежний обработчик поля хоткея (мы его подменяем, чтобы ловить нажатия клавиш).
static OLD_HK_PROC: AtomicIsize = AtomicIsize::new(0);

static PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_text(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    }
}

fn checked(h: HWND) -> bool {
    unsafe { SendMessageW(h, BM_GETCHECK, 0, 0) == 1 }
}

fn set_status(text: &str) {
    let h = STATUS.load(Ordering::Relaxed) as HWND;
    if !h.is_null() {
        unsafe { SetWindowTextW(h, wide(text).as_ptr()) };
    }
}

/// Клавиша-модификатор сама по себе (ждём основную клавишу, её не записываем).
fn is_mod_vk(vk: u32) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

/// Подменённый обработчик поля хоткея: ловит нажатую комбинацию и вписывает её, а обычный
/// ввод символов глушит. Так клавиша меняется «нажми и он понял», как в нормальном софте.
unsafe extern "system" fn hk_subproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wp as u32;
            if is_mod_vk(vk) {
                return 0;
            }
            let down = |k: i32| unsafe { (GetKeyState(k) as u16) & 0x8000 != 0 };
            let mut mods = 0u32;
            if down(VK_CONTROL) {
                mods |= crate::hotkey::MOD_CONTROL;
            }
            if down(VK_MENU) {
                mods |= crate::hotkey::MOD_ALT;
            }
            if down(VK_SHIFT) {
                mods |= crate::hotkey::MOD_SHIFT;
            }
            if down(VK_LWIN) || down(VK_RWIN) {
                mods |= crate::hotkey::MOD_WIN;
            }
            if let Some(spec) = crate::hotkey::compose(mods, vk) {
                unsafe { SetWindowTextW(hwnd, wide(&spec).as_ptr()) };
                set_status("");
            }
            0
        }
        // символы, звук «бип» и отпускания - глушим, поле только принимает комбинацию
        WM_CHAR | WM_SYSCHAR | WM_KEYUP | WM_SYSKEYUP => 0,
        _ => {
            let old: WNDPROC = unsafe { std::mem::transmute(OLD_HK_PROC.load(Ordering::Relaxed)) };
            unsafe { CallWindowProcW(old, hwnd, msg, wp, lp) }
        }
    }
}

/// Открыть окно (один экземпляр). `home` - папка с gluhar.json.
pub fn open(home: PathBuf) {
    *PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(home.join(crate::config::CONFIG_FILE));
    if OPEN.swap(true, Ordering::SeqCst) {
        let w = WIN.load(Ordering::Relaxed) as HWND;
        if !w.is_null() {
            unsafe { SetForegroundWindow(w) };
        }
        return;
    }
    std::thread::spawn(move || unsafe { run_window() });
}

unsafe fn run_window() {
    let path = PATH.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (cfg, _) = match &path {
        Some(p) => crate::config::Config::load(p),
        None => (crate::config::Config::default(), crate::config::Loaded::Missing),
    };

    let hinst = unsafe { GetModuleHandleW(null()) };
    let cls = wide("GluharSettings");
    if !REGISTERED.swap(true, Ordering::SeqCst) {
        let brush = unsafe { CreateSolidBrush(BG) };
        BG_BRUSH.store(brush as isize, Ordering::Relaxed);
        FIELD_BRUSH.store(unsafe { CreateSolidBrush(FIELD) } as isize, Ordering::Relaxed);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: brush,
            lpszMenuName: null(),
            lpszClassName: cls.as_ptr(),
        };
        unsafe { RegisterClassW(&wc) };
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            cls.as_ptr(),
            wide("Глухарь - настройки").as_ptr(),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            470,
            540,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        )
    };
    if hwnd.is_null() {
        OPEN.store(false, Ordering::SeqCst);
        return;
    }
    WIN.store(hwnd as isize, Ordering::Relaxed);

    let font = unsafe {
        CreateFontW(-16, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, 0, 0, wide("Segoe UI").as_ptr())
    };
    let font_title = unsafe {
        CreateFontW(-26, 0, 0, 0, 600, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, 0, 0, wide("Segoe UI").as_ptr())
    };

    let edit_base = WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32;
    let cb_base = WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32;

    let mk = |class: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: isize| -> HWND {
        let hw = unsafe {
            CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                style,
                x,
                y,
                w,
                h,
                hwnd,
                id as windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
                hinst,
                null(),
            )
        };
        let f = if style == 0 { font_title } else { font };
        if !hw.is_null() {
            unsafe { SendMessageW(hw, WM_SETFONT, f as WPARAM, 1) };
        }
        hw
    };

    // заголовок (style==0 → крупный шрифт)
    mk("STATIC", "Глухарь", 0, 24, 16, 300, 34, -1);

    mk("STATIC", "Горячая клавиша (кликни в поле и нажми комбинацию)", WS_CHILD | WS_VISIBLE, 24, 58, 410, 20, -1);
    let hk = mk("EDIT", &cfg.hotkey, edit_base, 24, 80, 410, 26, -1);
    HK_EDIT.store(hk as isize, Ordering::Relaxed);
    // подменяем обработчик поля, чтобы оно ловило нажатую комбинацию, а не печатало текст
    let old = unsafe { SetWindowLongPtrW(hk, GWLP_WNDPROC, hk_subproc as *const () as isize) };
    OLD_HK_PROC.store(old, Ordering::Relaxed);

    let heal = mk("BUTTON", "Лечить - сам перезаходит в войс", cb_base, 24, 122, 410, 22, -1);
    let mon = mk("BUTTON", "Показывать окно журнала", cb_base, 24, 150, 410, 22, -1);
    let auto = mk("BUTTON", "Запускать вместе с Windows", cb_base, 24, 178, 410, 22, -1);
    let turbo = mk("BUTTON", "Турбо: мгновенный детект (нужен UAC/админ)", cb_base, 24, 206, 410, 22, -1);
    HEAL_CB.store(heal as isize, Ordering::Relaxed);
    MON_CB.store(mon as isize, Ordering::Relaxed);
    AUTO_CB.store(auto as isize, Ordering::Relaxed);
    TURBO_CB.store(turbo as isize, Ordering::Relaxed);
    unsafe {
        SendMessageW(heal, BM_SETCHECK, cfg.heal as WPARAM, 0);
        SendMessageW(mon, BM_SETCHECK, cfg.show_monitor as WPARAM, 0);
        SendMessageW(auto, BM_SETCHECK, crate::tray::autostart_on() as WPARAM, 0);
        SendMessageW(turbo, BM_SETCHECK, cfg.turbo as WPARAM, 0);
    }

    mk("STATIC", "Приложение Discord - обычно менять не нужно", WS_CHILD | WS_VISIBLE, 24, 246, 410, 20, -1);
    mk("STATIC", "client id", WS_CHILD | WS_VISIBLE, 24, 272, 410, 18, -1);
    let idf = mk("EDIT", &cfg.discord.client_id, edit_base, 24, 292, 410, 26, -1);
    ID_EDIT.store(idf as isize, Ordering::Relaxed);
    mk("STATIC", "client secret (пусто = вход без секрета, PKCE)", WS_CHILD | WS_VISIBLE, 24, 326, 410, 18, -1);
    let sec = mk("EDIT", &cfg.discord.client_secret, edit_base | ES_PASSWORD as u32, 24, 346, 410, 26, -1);
    SECRET_EDIT.store(sec as isize, Ordering::Relaxed);

    let st = mk("STATIC", "", WS_CHILD | WS_VISIBLE, 24, 386, 410, 20, -1);
    STATUS.store(st as isize, Ordering::Relaxed);

    mk("BUTTON", "Сохранить", WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32, 160, 418, 150, 34, IDC_SAVE);

    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    OPEN.store(false, Ordering::SeqCst);
    WIN.store(0, Ordering::Relaxed);
}

fn do_save(hwnd: HWND) {
    let hk = get_text(HK_EDIT.load(Ordering::Relaxed) as HWND);
    let hk = hk.trim().to_string();
    if crate::hotkey::parse(&hk).is_none() {
        set_status("Клавиша не разобрана. Пример: Ctrl+Alt+R");
        return;
    }
    let path = { PATH.lock().unwrap_or_else(|e| e.into_inner()).clone() };
    let Some(path) = path else { return };

    let (mut cfg, how) = crate::config::Config::load(&path);
    if how == crate::config::Loaded::Broken {
        set_status("Файл настроек повреждён - почини вручную");
        return;
    }
    cfg.hotkey = hk;
    cfg.heal = checked(HEAL_CB.load(Ordering::Relaxed) as HWND);
    cfg.show_monitor = checked(MON_CB.load(Ordering::Relaxed) as HWND);
    cfg.turbo = checked(TURBO_CB.load(Ordering::Relaxed) as HWND);
    cfg.discord.client_id = get_text(ID_EDIT.load(Ordering::Relaxed) as HWND).trim().to_string();
    cfg.discord.client_secret = get_text(SECRET_EDIT.load(Ordering::Relaxed) as HWND).trim().to_string();

    // автозапуск - реестр, применяем сразу (не зависит от потока)
    crate::tray::set_autostart(checked(AUTO_CB.load(Ordering::Relaxed) as HWND));

    if !cfg.save(&path) {
        set_status("Не удалось сохранить файл настроек");
        return;
    }
    APPLIED.store(true, Ordering::Relaxed);
    unsafe { DestroyWindow(hwnd) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            if (wp & 0xFFFF) as isize == IDC_SAVE {
                do_save(hwnd);
            }
            0
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wp as HDC;
            let dim = lp as HWND == STATUS.load(Ordering::Relaxed) as HWND;
            unsafe {
                SetTextColor(hdc, if dim { DIM } else { FG });
                SetBkColor(hdc, BG);
                SetBkMode(hdc, 1); // TRANSPARENT
            }
            BG_BRUSH.load(Ordering::Relaxed) as LRESULT
        }
        WM_CTLCOLOREDIT => {
            let hdc = wp as HDC;
            unsafe {
                SetTextColor(hdc, FG);
                SetBkColor(hdc, FIELD);
            }
            FIELD_BRUSH.load(Ordering::Relaxed) as LRESULT
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
