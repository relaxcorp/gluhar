//! «Турбо»: мгновенный детект глухоты. Слушаем ETW-провайдер Microsoft-Windows-Kernel-Network и
//! считаем ВХОДЯЩИЕ UDP-пакеты (события 43 v4 / 59 v6) в процессы Discord. Живой голос - поток идёт
//! (речь ~50 пкт/с). Оглох (VPN моргнул, сервер шлёт на мёртвый адрес) - входящие в Discord падают
//! в ноль и ДЕРЖАТСЯ там. Паузу в разговоре (1-2 с тишины) пропускаем; бьём, когда голоса нет 4 с
//! подряд - реальная глухота держится ~15 с, так мы опережаем её в разы и не ловим ложные паузы.
//! После перезахода пауза 8 с (связь восстанавливается), перевзвод - только по возврату живого потока.
//!
//! Требует прав администратора (kernel-ETW сессия). Пинг-ветка остаётся как фоллбек.

#![cfg(windows)]

use std::mem::{size_of, zeroed};
use std::ptr::null;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE,
    OpenTraceW, ProcessTrace, PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, StartTraceW,
    TRACE_LEVEL_VERBOSE, WNODE_FLAG_TRACED_GUID, CONTROLTRACE_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::core::GUID;

use crate::engine::{Command, Shared};

const SESSION_NAME: &str = "GluharNetSensor";
/// Microsoft-Windows-Kernel-Network.
const KERNEL_NETWORK: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
/// Ключевые слова адресных семейств: 0x10 = IPv4, 0x20 = IPv6 (покрывают UDP recv 43/59).
const KW_IPV4_IPV6: u64 = 0x10 | 0x20;
const MAXPIDS: usize = 64;

static DISCORD_PIDS: [AtomicU32; MAXPIDS] = [const { AtomicU32::new(0) }; MAXPIDS];
static RECV_PKTS: AtomicU64 = AtomicU64::new(0);
static RECV_BYTES: AtomicU64 = AtomicU64::new(0);
/// Замер: входящие пакеты в Discord с разбивкой по размеру.
/// Мелкие (<= SMALL_MAX Б) = служебный пульс/keepalive, идёт даже в тишине.
/// Крупные (> SMALL_MAX Б) = голосовой звук (RTP), пропадает когда все молчат - это НОРМА.
/// Ключевой сигнал глухоты - когда пропадает именно МЕЛКИЙ пульс. Пороги меряем по живому логу.
static SMALL_IN: AtomicU64 = AtomicU64::new(0);
static LARGE_IN: AtomicU64 = AtomicU64::new(0);
/// Исходящий keepalive (мы -> сервер): клиент шлёт его всегда; нужен для картины «кто ещё жив».
static SMALL_OUT: AtomicU64 = AtomicU64::new(0);
const SMALL_MAX: u32 = 150;
/// Диагностика (для слепой отладки): сколько всего сетевых событий пришло и какие id мелькали
/// (битовая маска id < 64). По ней сразу видно, летят ли вообще события и есть ли среди них 43/59.
static ALL_EVENTS: AtomicU64 = AtomicU64::new(0);
static ID_SEEN: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static SESSION_HANDLE: AtomicU64 = AtomicU64::new(0);

pub fn running() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pid_is_discord(pid: u32) -> bool {
    pid != 0 && DISCORD_PIDS.iter().any(|p| p.load(Ordering::Relaxed) == pid)
}

/// Callback ETW: на каждое событие. Фильтруем «входящий UDP в процесс Discord» и копим счётчики.
unsafe extern "system" fn on_event(rec: *mut EVENT_RECORD) {
    if rec.is_null() {
        return;
    }
    let r = unsafe { &*rec };
    let id = r.EventHeader.EventDescriptor.Id;
    ALL_EVENTS.fetch_add(1, Ordering::Relaxed);
    if id < 64 {
        ID_SEEN.fetch_or(1u64 << id, Ordering::Relaxed);
    }
    // 43/59 = UDP recv (v4/v6), 42/58 = UDP send (v4/v6)
    let is_recv = id == 43 || id == 59;
    let is_send = id == 42 || id == 58;
    if !is_recv && !is_send {
        return;
    }
    if r.UserData.is_null() || (r.UserDataLength as usize) < 8 {
        return;
    }
    let base = r.UserData as *const u8;
    let pid = unsafe { (base as *const u32).read_unaligned() };
    if !pid_is_discord(pid) {
        return;
    }
    let size = unsafe { (base.add(4) as *const u32).read_unaligned() };
    if is_recv {
        RECV_PKTS.fetch_add(1, Ordering::Relaxed);
        RECV_BYTES.fetch_add(size as u64, Ordering::Relaxed);
        if size <= SMALL_MAX {
            SMALL_IN.fetch_add(1, Ordering::Relaxed);
        } else {
            LARGE_IN.fetch_add(1, Ordering::Relaxed);
        }
    } else if size <= SMALL_MAX {
        SMALL_OUT.fetch_add(1, Ordering::Relaxed);
    }
}

fn exe_name(buf: &[u16; 260]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Обновить список PID процессов Discord (их несколько: главный + служебные, голос в одном из них).
fn refresh_discord_pids() {
    let mut found: Vec<u32> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let mut pe: PROCESSENTRY32W = zeroed();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                if exe_name(&pe.szExeFile).eq_ignore_ascii_case("discord.exe") {
                    found.push(pe.th32ProcessID);
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    for (i, slot) in DISCORD_PIDS.iter().enumerate() {
        slot.store(found.get(i).copied().unwrap_or(0), Ordering::Relaxed);
    }
}

/// Готовит буфер свойств сессии (структура + место под имя в хвосте).
fn props_buffer(name_units: usize) -> Vec<u8> {
    let total = size_of::<EVENT_TRACE_PROPERTIES>() + name_units * 2;
    let mut buf = vec![0u8; total];
    let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        (*props).Wnode.BufferSize = total as u32;
        (*props).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        (*props).LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    }
    buf
}

/// Поднимает real-time сессию и включает провайдер. Возвращает (хендл, код ошибки WIN32).
unsafe fn start_session(name: &[u16]) -> (CONTROLTRACE_HANDLE, u32) {
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
    let mut buf = props_buffer(name.len());
    let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe { (*props).LogFileMode = EVENT_TRACE_REAL_TIME_MODE };
    let mut err = unsafe { StartTraceW(&mut handle, name.as_ptr(), props) };
    if err == ERROR_ALREADY_EXISTS {
        // осталась сессия с прошлого раза - гасим и пробуем снова
        let mut stop = props_buffer(name.len());
        let sp = stop.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
        unsafe { ControlTraceW(CONTROLTRACE_HANDLE { Value: 0 }, name.as_ptr(), sp, EVENT_TRACE_CONTROL_STOP) };
        let mut buf2 = props_buffer(name.len());
        let props2 = buf2.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
        unsafe { (*props2).LogFileMode = EVENT_TRACE_REAL_TIME_MODE };
        handle = CONTROLTRACE_HANDLE { Value: 0 };
        err = unsafe { StartTraceW(&mut handle, name.as_ptr(), props2) };
    }
    if err != ERROR_SUCCESS {
        return (handle, err);
    }
    let e = unsafe {
        EnableTraceEx2(
            handle,
            &KERNEL_NETWORK,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER as u32,
            TRACE_LEVEL_VERBOSE as u8,
            KW_IPV4_IPV6,
            0,
            0,
            null(),
        )
    };
    (handle, e)
}

/// Поток обработки событий: блокируется в ProcessTrace до остановки сессии.
unsafe fn process_loop(name: Vec<u16>) {
    let mut lf: EVENT_TRACE_LOGFILEW = unsafe { zeroed() };
    lf.LoggerName = name.as_ptr() as *mut u16;
    lf.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
    lf.Anonymous2.EventRecordCallback = Some(on_event);
    let h = unsafe { OpenTraceW(&mut lf) };
    if h.Value == u64::MAX {
        return;
    }
    unsafe { ProcessTrace(&h, 1, null(), null()) };
    unsafe { CloseTrace(h) };
}

/// Поток детекта: раз в 200 мс смотрит поток входящих пакетов, ловит провал и логирует темп.
fn detect_loop(sh: Arc<Shared>) {
    const STEP: Duration = Duration::from_millis(200);
    const WINDOW: usize = 8; // 8 * 200 мс = 1.6 с, окно для перевзвода по входящему
    // Боевой сигнал глухоты, выверен по живому логу 05.12:
    //  - живая тишина (все молчат, связь ОК): входящее в Discord падает в ноль максимум на ~4 с,
    //    и МЫ при этом сами тоже молчим (keepalive исх = 0);
    //  - реальный обрыв (VPN моргнул): входящее держится в нуле 10-17 с, НО мы продолжаем слать
    //    keepalive в мёртвую сеть (исх > 0). Вот это «ору, а в ответ тишина» - и есть глухота.
    const DEAF_IN: Duration = Duration::from_millis(4000); // входящего ноль столько = подозрение на обрыв
    const OUT_FRESH: Duration = Duration::from_millis(2500); // ...и мы слали keepalive в последние 2.5 с
    const LOCKOUT: Duration = Duration::from_secs(8); // после перезахода пауза, пока связь восстанавливается
    const REARM_PKTS: u64 = 12; // «живой входящий поток вернулся» - порог перевзвода (всплеск реконнекта меньше)
    const VERBOSE: bool = true; // подробный замер в лог раз в 2 с; выключим, когда добьём до релиза
    let mut ring = [0u64; WINDOW];
    let mut idx = 0usize;
    let mut last_pkts = RECV_PKTS.load(Ordering::Relaxed);
    let mut last_sin = SMALL_IN.load(Ordering::Relaxed);
    let mut last_lin = LARGE_IN.load(Ordering::Relaxed);
    let mut last_sout = SMALL_OUT.load(Ordering::Relaxed);
    let mut out_mark = SMALL_OUT.load(Ordering::Relaxed);
    let mut last_split = Instant::now();
    let long_ago = Instant::now() - Duration::from_secs(3600);
    let mut last_recv = long_ago; // когда последний раз пришёл ХОТЬ ОДИН входящий пакет
    let mut last_sent = long_ago; // когда мы последний раз слали keepalive (исходящий)
    let mut last_fire = long_ago;
    let mut last_beat = Instant::now();
    let mut last_pids = long_ago;
    let mut fired = false;

    while !STOP.load(Ordering::Relaxed) {
        std::thread::sleep(STEP);
        let now = Instant::now();
        if now.duration_since(last_pids) >= Duration::from_secs(3) {
            refresh_discord_pids();
            last_pids = now;
        }
        let pkts = RECV_PKTS.load(Ordering::Relaxed);
        let dp = pkts.wrapping_sub(last_pkts);
        last_pkts = pkts;
        ring[idx] = dp;
        idx = (idx + 1) % WINDOW;
        let window_pkts: u64 = ring.iter().sum();
        if dp > 0 {
            last_recv = now; // пришло хоть что-то входящее (речь ИЛИ служебный пульс)
        }
        let sout = SMALL_OUT.load(Ordering::Relaxed);
        if sout.wrapping_sub(out_mark) > 0 {
            last_sent = now; // мы только что слали keepalive - значит клиент жив и долбится в сеть
        }
        out_mark = sout;

        let in_silent = now.duration_since(last_recv);
        let out_fresh = now.duration_since(last_sent) < OUT_FRESH;

        // перевзвод ТОЛЬКО по возврату живого ВХОДЯЩЕГО потока, а не по всплеску самого реконнекта
        if window_pkts >= REARM_PKTS {
            fired = false;
        }
        // ОГЛОХ = входящего нет DEAF_IN, но мы всё ещё шлём keepalive (out_fresh).
        // Живую тишину отсекает именно out_fresh: там и мы молчим, перезахода не будет.
        if in_silent >= DEAF_IN && out_fresh && !fired && now.duration_since(last_fire) > LOCKOUT {
            fired = true;
            last_fire = now;
            sh.journal.line(&format!(
                "турбо: ОГЛОХ - входящего нет {:.1} с, а keepalive ещё шлём (сеть умерла) - перезаход",
                in_silent.as_secs_f64()
            ));
            sh.command(Command::TurboDeaf);
        }

        // Замер считаем раз в 2 с, но в лог пишем ТОЛЬКО когда входящее начало проседать (>=1.5с тишины) -
        // чтобы при обрыве видеть всю картину, а в обычной болтовне лог не засорять.
        if VERBOSE && now.duration_since(last_split) >= Duration::from_secs(2) {
            last_split = now;
            let sin = SMALL_IN.load(Ordering::Relaxed);
            let lin = LARGE_IN.load(Ordering::Relaxed);
            let dsin = sin.wrapping_sub(last_sin);
            let dlin = lin.wrapping_sub(last_lin);
            let dsout = sout.wrapping_sub(last_sout);
            last_sin = sin;
            last_lin = lin;
            last_sout = sout;
            if in_silent >= Duration::from_millis(1500) {
                sh.journal.line(&format!(
                    "замер: пульс вх {dsin}, голос вх {dlin}, пульс исх {dsout} (за 2с); входящего нет {:.1} с",
                    in_silent.as_secs_f64()
                ));
            }
        }
        // пульс раз в 10 с (даже вне войса): видно, что сенсор жив и ловит ли вообще пакеты.
        if now.duration_since(last_beat) >= Duration::from_secs(10) {
            last_beat = now;
            let pids = DISCORD_PIDS.iter().filter(|p| p.load(Ordering::Relaxed) != 0).count();
            let mask = ID_SEEN.load(Ordering::Relaxed);
            let ids: Vec<u32> = (0u32..64).filter(|i| mask & (1u64 << i) != 0).collect();
            let all = ALL_EVENTS.load(Ordering::Relaxed);
            sh.journal.line(&format!(
                "турбо жив: процессов Discord {pids}, входящих голосовых пакетов {pkts}, всего сетевых событий {all}, id событий {ids:?}"
            ));
        }
    }
}

/// Запускает сенсор (сессия + два потока). Требует прав администратора. true - запущен.
pub fn start(sh: Arc<Shared>) -> bool {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return true; // уже работает
    }
    STOP.store(false, Ordering::Relaxed);
    refresh_discord_pids();
    let name = wide(SESSION_NAME);
    let (handle, err) = unsafe { start_session(&name) };
    if err != ERROR_SUCCESS {
        RUNNING.store(false, Ordering::SeqCst);
        sh.journal.line(&format!("турбо-сенсор не запустился (ETW код {err}) - нужны права администратора"));
        return false;
    }
    SESSION_HANDLE.store(handle.Value, Ordering::Relaxed);
    {
        let name2 = name.clone();
        std::thread::spawn(move || unsafe { process_loop(name2) });
    }
    {
        let sh = sh.clone();
        std::thread::spawn(move || detect_loop(sh));
    }
    sh.journal.line("турбо-сенсор запущен: слежу за входящим голосовым трафиком Discord (ETW)");
    true
}

/// Останавливает сенсор: гасит сессию (ProcessTrace выходит сам).
pub fn stop(sh: &Shared) {
    if !RUNNING.swap(false, Ordering::SeqCst) {
        return;
    }
    STOP.store(true, Ordering::Relaxed);
    let name = wide(SESSION_NAME);
    let mut buf = props_buffer(name.len());
    let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    let h = CONTROLTRACE_HANDLE { Value: SESSION_HANDLE.load(Ordering::Relaxed) };
    unsafe { ControlTraceW(h, name.as_ptr(), props, EVENT_TRACE_CONTROL_STOP) };
    sh.journal.line("турбо-сенсор остановлен");
}
