//! Значок в трее Windows: состояние, переключатели, журнал, подсказка по настройке.

use crate::config::{self, Config, Loaded};
use crate::engine::{self, Command, LINK_NO_DISCORD, LINK_OK, Options, Shared};
use crate::icon::{self, Look};
use crate::journal::Journal;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HWND};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MB_ICONINFORMATION, MB_OK, MSG, MessageBoxW, PostQuitMessage, SetTimer, TranslateMessage,
    WM_HOTKEY, WM_TIMER,
};

const HOTKEY_ID: i32 = 1;

const NAME: &str = "Глухарь";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "Gluhar";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn message(text: &str) {
    unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide(NAME).as_ptr(), MB_OK | MB_ICONINFORMATION) };
}

pub fn autostart_on() -> bool {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(RUN_VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    rc == ERROR_SUCCESS
}

pub fn set_autostart(on: bool) {
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let value = wide(&format!("\"{}\"", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(RUN_VALUE).as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            );
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), wide(RUN_VALUE).as_ptr());
        }
    }
}

fn notepad(path: &Path) {
    let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
}

/// (Пере)регистрирует аварийный хоткей на окно `target` (оно гарантированно качается циклом).
/// Старая комбинация под тем же id снимается. Пишет в журнал понятный итог с кодом ошибки.
fn register_hotkey(target: HWND, spec: &str, journal: &Journal) {
    unsafe { UnregisterHotKey(target, HOTKEY_ID) };
    let hk = crate::hotkey::pretty(spec);
    match crate::hotkey::parse(spec) {
        Some((mods, vk)) => {
            let ok = unsafe { RegisterHotKey(target, HOTKEY_ID, mods | MOD_NOREPEAT, vk) != 0 };
            if ok {
                journal.line(&format!("аварийный хоткей готов: {hk} - мгновенный перезаход в войс"));
            } else {
                let err = unsafe { GetLastError() };
                journal.line(&format!(
                    "не включился хоткей {hk} (код {err}) - похоже, занят другой программой; смени его в «Настройки» или жми кнопку в меню"
                ));
            }
        }
        None => journal.line(&format!("хоткей «{spec}» не разобран - поправь в «Настройки» (пример: Ctrl+Alt+R)")),
    }
}

/// Подсказка по настройке и файл настроек в Блокноте; после окна - попытка войти заново.
fn setup_hint(sh: &Arc<Shared>, cfg_path: &Path) {
    if !cfg_path.exists() {
        Config::default().save(cfg_path);
    }
    notepad(cfg_path);
    message(crate::help::SETUP);
    sh.command(Command::Relogin);
}

fn look(sh: &Shared) -> Look {
    if !sh.heal.load(Ordering::Relaxed) {
        return Look::Paused;
    }
    match sh.link.load(Ordering::Relaxed) {
        LINK_OK if sh.in_channel.load(Ordering::Relaxed) => Look::Watching,
        LINK_OK => Look::Idle,
        _ => Look::Trouble,
    }
}

fn tooltip(sh: &Shared) -> String {
    let n = sh.rejoins.load(Ordering::Relaxed);
    let state = match sh.link.load(Ordering::Relaxed) {
        LINK_OK if sh.in_channel.load(Ordering::Relaxed) => format!("слежу за голосом · перезаходов {n}"),
        LINK_OK => "жду голосовой канал".to_string(),
        LINK_NO_DISCORD => "Discord не найден".to_string(),
        _ if sh.need_app.load(Ordering::Relaxed) => "нужна «Настройка Discord»".to_string(),
        _ => "вход в Discord не пройден".to_string(),
    };
    if sh.heal.load(Ordering::Relaxed) { format!("{NAME}: {state}") } else { format!("{NAME}: только журнал · {state}") }
}

fn icon_of(l: Look) -> Icon {
    Icon::from_rgba(icon::rgba(l), icon::SIZE, icon::SIZE).expect("значок")
}

pub fn run() {
    let home: PathBuf = config::home_dir();
    let cfg_path = home.join(config::CONFIG_FILE);
    let (cfg, how) = Config::load(&cfg_path);

    // «Турбо» (ETW) работает только с правами администратора. Включён, а прав нет -
    // перезапускаемся через видимый UAC (мьютекс ещё не взят, так что передача чистая).
    // нажали "Нет" в UAC - не выходим, а работаем дальше по пингу (иначе программа не запустится вовсе)
    if cfg.turbo && !crate::elevate::is_elevated() && crate::elevate::relaunch_as_admin() {
        return;
    }

    // второй экземпляр не нужен: два перезаходчика дёргали бы канал наперегонки.
    // при перезапуске с правами старый экземпляр ещё миг держит мьютекс - ждём освобождения.
    let mut guard_ok = false;
    for _ in 0..25 {
        unsafe {
            let h = CreateMutexW(null(), 0, wide("Local\\GluharSingleInstance").as_ptr());
            if GetLastError() != ERROR_ALREADY_EXISTS {
                guard_ok = true;
                break;
            }
            CloseHandle(h);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !guard_ok {
        message("Глухарь уже запущен - ищи значок в трее.");
        return;
    }

    let journal = Journal::file_fresh(home.join(config::JOURNAL_FILE));
    let log_path = journal.path().cloned();
    let sh = Shared::new(journal, cfg.heal);
    {
        let sh = sh.clone();
        let home = home.clone();
        std::thread::spawn(move || engine::run(sh, Options { home, ipc_dir: None }));
    }
    // турбо-сенсор (ETW): только с правами. Без прав оставляем пинг-ветку.
    if cfg.turbo {
        if crate::elevate::is_elevated() {
            crate::etw::start(sh.clone());
        } else {
            sh.journal.line("Турбо включён, но прав администратора нет (UAC отклонён?) - работаю по пингу");
        }
    }
    let mut cur_turbo = cfg.turbo;
    if how != Loaded::Broken && !cfg.has_app() {
        // окно с подсказкой не должно задерживать ни значок, ни работу
        let (sh, p) = (sh.clone(), cfg_path.clone());
        std::thread::spawn(move || setup_hint(&sh, &p));
    }

    let hk = crate::hotkey::pretty(&cfg.hotkey);
    let item_heal = CheckMenuItem::new("Лечить", true, cfg.heal, None);
    let item_broken = MenuItem::new(&format!("Перезайти в войс сейчас  ({hk})"), true, None);
    let item_settings = MenuItem::new("Настройки", true, None);
    let item_mon = MenuItem::new("Показать логи (окно)", true, None);
    let item_log = MenuItem::new("Открыть журнал", true, None);
    let item_setup = MenuItem::new("Настройка Discord", true, None);
    let item_auto = CheckMenuItem::new("Запускать вместе с Windows", true, autostart_on(), None);
    let item_quit = MenuItem::new("Выход", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &item_heal,
        &item_broken,
        &PredefinedMenuItem::separator(),
        &item_settings,
        &item_mon,
        &item_log,
        &item_setup,
        &item_auto,
        &PredefinedMenuItem::separator(),
        &item_quit,
    ])
    .expect("меню");

    // живое окно-монитор: по умолчанию выключено (галка «Показывать окно журнала» в настройках);
    // крестик прячет, пункт меню - вернуть. Окно создаётся всегда (даже скрытым): на него вешаем хоткей.
    let mut monitor = crate::monitor::Monitor::new();
    if cfg.show_monitor && let Some(m) = monitor.as_mut() {
        m.show();
    }
    // окно журнала гарантированно качается нашим циклом - регистрируем хоткей на него (надёжнее потока)
    let hk_target: HWND = monitor.as_ref().map(|m| m.hwnd()).unwrap_or(null_mut());
    // пункт меню шлёт себе сигнал через общий флаг - сам toggle делаем в цикле сообщений
    let toggle_mon = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let (id_heal, id_broken, id_settings) = (item_heal.id().clone(), item_broken.id().clone(), item_settings.id().clone());
    let (id_mon, id_log, id_setup, id_auto, id_quit) =
        (item_mon.id().clone(), item_log.id().clone(), item_setup.id().clone(), item_auto.id().clone(), item_quit.id().clone());
    {
        let (sh, cfg_path, toggle_mon, home_s) = (sh.clone(), cfg_path.clone(), toggle_mon.clone(), home.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
            let id = ev.id();
            if *id == id_settings {
                crate::settings::open(home_s.clone());
            } else if *id == id_mon {
                toggle_mon.store(true, Ordering::Relaxed);
            } else if *id == id_heal {
                let on = !sh.heal.load(Ordering::Relaxed);
                sh.heal.store(on, Ordering::Relaxed);
                let (mut c, how) = Config::load(&cfg_path);
                if how != Loaded::Broken {
                    c.heal = on;
                    c.save(&cfg_path);
                }
            } else if *id == id_broken {
                sh.command(Command::Broken);
            } else if *id == id_log {
                if let Some(p) = &log_path {
                    notepad(p);
                }
            } else if *id == id_setup {
                let (sh, p) = (sh.clone(), cfg_path.clone());
                std::thread::spawn(move || setup_hint(&sh, &p));
            } else if *id == id_auto {
                set_autostart(!autostart_on());
            } else if *id == id_quit {
                sh.quit.store(true, Ordering::Relaxed);
                unsafe { PostQuitMessage(0) };
            }
        })));
    }

    let mut shown = look(&sh);
    let mut tip = tooltip(&sh);
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(&tip)
        .with_icon(icon_of(shown))
        .build()
        .expect("значок в трее");

    // аварийный хоткей из настроек: сам слышишь, что оглох - жмёшь, и перезаход мгновенный.
    // Это штатная регистрация одной комбинации (RegisterHotKey), не перехват клавиатуры.
    register_hotkey(hk_target, &cfg.hotkey, &sh.journal);
    let mut cur_hotkey = cfg.hotkey.clone();

    unsafe {
        SetTimer(null_mut(), 1, 700, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY {
                sh.command(Command::Broken);
                continue;
            }
            if msg.message == WM_TIMER && msg.hwnd.is_null() {
                let now = look(&sh);
                if now != shown {
                    shown = now;
                    let _ = tray.set_icon(Some(icon_of(now)));
                }
                let t = tooltip(&sh);
                if t != tip {
                    tip = t;
                    let _ = tray.set_tooltip(Some(&tip));
                }
                item_heal.set_checked(sh.heal.load(Ordering::Relaxed));
                item_auto.set_checked(autostart_on());
                // хоткей прилетел в окно журнала - исполняем аварийный перезаход
                if crate::monitor::HOTKEY_FIRED.swap(false, Ordering::Relaxed) {
                    sh.command(Command::Broken);
                }
                // настройки сохранены из окна - применяем то, что живёт на этом потоке
                if crate::settings::APPLIED.swap(false, Ordering::Relaxed) {
                    let (c2, how2) = Config::load(&cfg_path);
                    if how2 != Loaded::Broken {
                        if c2.hotkey != cur_hotkey {
                            register_hotkey(hk_target, &c2.hotkey, &sh.journal);
                            cur_hotkey = c2.hotkey.clone();
                        }
                        sh.heal.store(c2.heal, Ordering::Relaxed);
                        if let Some(m) = monitor.as_mut() {
                            m.set_visible(c2.show_monitor);
                        }
                        if c2.turbo != cur_turbo {
                            cur_turbo = c2.turbo;
                            if c2.turbo {
                                if crate::elevate::is_elevated() {
                                    crate::etw::start(sh.clone());
                                } else {
                                    sh.journal.line("Турбо требует прав администратора - перезапускаю с UAC");
                                    if crate::elevate::relaunch_as_admin() {
                                        sh.quit.store(true, Ordering::Relaxed);
                                        PostQuitMessage(0);
                                    } else {
                                        sh.journal.line("права не дали - Турбо не включён, работаю по пингу");
                                    }
                                }
                            } else {
                                crate::etw::stop(&sh);
                            }
                        }
                        sh.journal.line("настройки сохранены из окна");
                    }
                }
                if let Some(m) = monitor.as_mut() {
                    if toggle_mon.swap(false, Ordering::Relaxed) {
                        m.toggle();
                    }
                    m.refresh(sh.journal.seq(), &sh.journal.tail());
                }
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    crate::etw::stop(&sh);
    // дать движку дописать «выход» в журнал
    std::thread::sleep(std::time::Duration::from_millis(150));
}
