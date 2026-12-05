//! Живое окно с журналом поверх всех окон - для тестов: видно строки в реальном времени,
//! не нужно переоткрывать txt. Только Windows. Читает хвост журнала из памяти (Journal::tail).

#![cfg(windows)]

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateFontW, CreateSolidBrush, SetBkColor, SetTextColor, DEFAULT_CHARSET, FIXED_PITCH};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, IsWindowVisible, LoadCursorW, MoveWindow, RegisterClassW, SendMessageW,
    SetWindowTextW, ShowWindow, CW_USEDEFAULT, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, IDC_ARROW, SW_HIDE,
    SW_SHOW, WM_CLOSE, WM_CTLCOLOREDIT, WM_HOTKEY, WM_SETFONT, WM_SIZE, WNDCLASSW, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL,
};

const BG: COLORREF = 0x0020_1510; // тёмный сине-серый (0x00BBGGRR)
const FG: COLORREF = 0x00E8E8E8; // почти белый
const EM_SETSEL: u32 = 0x00B1;
const EM_SCROLLCARET: u32 = 0x00B7;

static EDIT: AtomicIsize = AtomicIsize::new(0);
static BRUSH: AtomicIsize = AtomicIsize::new(0);

/// Аварийный хоткей зарегистрирован на это окно; WM_HOTKEY приходит сюда и взводит флаг,
/// который главный цикл трея подхватывает и шлёт «перезаход». Так надёжнее, чем на поток:
/// это окно мы гарантированно прокачиваем через DispatchMessage.
pub static HOTKEY_FIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // аварийный хоткей зарегистрирован на это окно - взводим флаг для цикла трея
        WM_HOTKEY => {
            HOTKEY_FIRED.store(true, Ordering::Relaxed);
            0
        }
        WM_SIZE => {
            let edit = EDIT.load(Ordering::Relaxed) as HWND;
            if !edit.is_null() {
                let mut r: RECT = unsafe { std::mem::zeroed() };
                unsafe { GetClientRect(hwnd, &mut r) };
                unsafe { MoveWindow(edit, 0, 0, r.right, r.bottom, 1) };
            }
            0
        }
        WM_CTLCOLOREDIT => {
            let hdc = wp as windows_sys::Win32::Graphics::Gdi::HDC;
            unsafe {
                SetTextColor(hdc, FG);
                SetBkColor(hdc, BG);
            }
            BRUSH.load(Ordering::Relaxed) as LRESULT
        }
        // крестик только прячет окно - работа продолжается, открыть снова можно из трея
        WM_CLOSE => {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

pub struct Monitor {
    hwnd: HWND,
    last_seq: u64,
}

// Окно живёт в GUI-потоке; указатель не покидает его, но поля структуры держим как есть.
impl Monitor {
    /// Создаёт окно (скрытое). Вызывать из GUI-потока с циклом сообщений.
    pub fn new() -> Option<Self> {
        unsafe {
            let hinst = GetModuleHandleW(null());
            let cls = wide("GluharMon");
            let brush = CreateSolidBrush(BG);
            BRUSH.store(brush as isize, Ordering::Relaxed);
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: null_mut(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: brush,
                lpszMenuName: null(),
                lpszClassName: cls.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                cls.as_ptr(),
                wide("Глухарь - живой журнал").as_ptr(),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                780,
                460,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            );
            if hwnd.is_null() {
                return None;
            }
            let edit = CreateWindowExW(
                0,
                wide("EDIT").as_ptr(),
                null(),
                WS_CHILD | WS_VISIBLE | WS_VSCROLL | ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32,
                0,
                0,
                780,
                460,
                hwnd,
                null_mut(),
                hinst,
                null(),
            );
            if edit.is_null() {
                return None;
            }
            EDIT.store(edit as isize, Ordering::Relaxed);
            let font = CreateFontW(
                -18, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, 0, FIXED_PITCH as u32, wide("Consolas").as_ptr(),
            );
            if !font.is_null() {
                SendMessageW(edit, WM_SETFONT, font as WPARAM, 1);
            }
            Some(Self { hwnd, last_seq: u64::MAX })
        }
    }

    /// Окно для регистрации аварийного хоткея (живёт даже скрытым).
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    /// Показать/спрятать окно по кнопке в трее.
    pub fn toggle(&mut self) {
        unsafe {
            if self.visible() {
                ShowWindow(self.hwnd, SW_HIDE);
            } else {
                ShowWindow(self.hwnd, SW_SHOW);
                self.last_seq = u64::MAX; // заставить перерисовать при следующем обновлении
            }
        }
    }

    pub fn show(&mut self) {
        unsafe { ShowWindow(self.hwnd, SW_SHOW) };
        self.last_seq = u64::MAX;
    }

    /// Привести видимость к нужной (по галке в настройках).
    pub fn set_visible(&mut self, on: bool) {
        if on == self.visible() {
            return;
        }
        if on {
            self.show();
        } else {
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    /// Обновить текст, если журнал вырос и окно видно. Прокрутка - вниз.
    pub fn refresh(&mut self, seq: u64, lines: &[String]) {
        if seq == self.last_seq || !self.visible() {
            return;
        }
        self.last_seq = seq;
        let edit = EDIT.load(Ordering::Relaxed) as HWND;
        if edit.is_null() {
            return;
        }
        let text = lines.join("\r\n");
        let w = wide(&text);
        unsafe {
            SetWindowTextW(edit, w.as_ptr());
            // курсор в конец и прокрутка к нему
            let len = w.len().saturating_sub(1) as WPARAM;
            SendMessageW(edit, EM_SETSEL, len, len as LPARAM);
            SendMessageW(edit, EM_SCROLLCARET, 0, 0);
        }
    }
}
