#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    gluhar::tray::run();
}

/// Вне Windows значка нет: программа работает в консоли, этим же гоняются проверки.
#[cfg(not(windows))]
fn main() {
    use gluhar::config;
    use gluhar::engine::{self, Options};
    use gluhar::journal::Journal;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let mut home = config::home_dir();
    let mut ipc_dir: Option<PathBuf> = None;
    let mut seconds: Option<u64> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| panic!("после {a} нужно значение"));
        match a.as_str() {
            "--dir" => home = PathBuf::from(val()),
            "--ipc-dir" => ipc_dir = Some(PathBuf::from(val())),
            "--seconds" => seconds = Some(val().parse().expect("секунды числом")),
            "--help" | "-h" => {
                println!("gluhar [--dir ПАПКА] [--ipc-dir ПАПКА_С_discord-ipc] [--seconds N]");
                println!("\n{}", gluhar::help::SETUP);
                return;
            }
            other => panic!("неизвестный ключ {other}"),
        }
    }
    let _ = std::fs::create_dir_all(&home);
    let (cfg, _) = config::Config::load(&home.join(config::CONFIG_FILE));
    let sh = engine::Shared::new(Journal::file_and_console(home.join(config::JOURNAL_FILE)), cfg.heal);
    if !cfg.has_app() {
        println!("{}\n\nФайл настроек: {}\n", gluhar::help::SETUP, home.join(config::CONFIG_FILE).display());
    }
    let worker = {
        let sh = sh.clone();
        std::thread::spawn(move || engine::run(sh, Options { home, ipc_dir }))
    };
    match seconds {
        Some(n) => std::thread::sleep(Duration::from_secs(n)),
        None => loop {
            std::thread::sleep(Duration::from_secs(3600));
        },
    }
    sh.quit.store(true, Ordering::Relaxed);
    // цикл движка проверяет флаг каждые несколько десятков мс; долгий вход в Discord ждать не будем
    for _ in 0..40 {
        if worker.is_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
