//! Глухарь: замечает, что голос Discord оглох после моргания VPN, и сам перезаходит в канал.

pub mod canary;
pub mod config;
pub mod decide;
#[cfg(windows)]
pub mod elevate;
pub mod engine;
#[cfg(windows)]
pub mod etw;
pub mod frame;
pub mod help;
pub mod hotkey;
pub mod http;
#[cfg(any(windows, test))]
pub mod icon;
pub mod ipc;
pub mod journal;
#[cfg(windows)]
pub mod monitor;
pub mod oauth;
pub mod random;
pub mod recent;
pub mod sha256;
#[cfg(windows)]
pub mod settings;
pub mod stun;
#[cfg(windows)]
pub mod tray;
