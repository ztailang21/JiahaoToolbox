use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    io,
    os::windows::process::CommandExt,
    path::Path,
    process::Command,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::*,
    System::{LibraryLoader::{GetProcAddress, LoadLibraryW}, Threading::*},
    UI::WindowsAndMessaging::*,
};

use crate::{
    eco::{self, Candidate},
    win::{self, Handle, from_wide, wide},
};

const HIGH_PERF_SCHEME_GUID: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const MAX_SANE_VRAM_BYTES: f64 = 64.0 * 1024.0 * 1024.0 * 1024.0;

// Hardware control, GPU overlays, audio, and network proxy/accelerator processes that should not be
// auto-selected by "Select Heavy Apps" (user may still check them manually if desired).
const GAME_PROTECTED_EXES: &[&str] = &[
    "ghelper.exe",
    "asmonitorcontrol.exe",
    "ashotplugctrl.exe",
    "atk-hub-service.exe",
    "armourycrate.exe",
    "nvcontainer.exe",
    "nvidia overlay.exe",
    "nvdisplay.container.exe",
    "radeonsoftware.exe",
    "amdrsserv.exe",
    "msiafterburner.exe",
    "rtss.exe",
    "rtsshooksloader64.exe",
    "clash-verge.exe",
    "flclash.exe",
    "clash.exe",
    "mihomo.exe",
    "v2rayn.exe",
    "nekoray.exe",
    "nekobox.exe",
    "nekodrop-flclash-link.exe",
    "uu.exe",
    "gameviewer.exe",
    "lghub.exe",
    "lghub_agent.exe",
    "razercentral.exe",
    "audiodg.exe",
    "windhawk.exe",
];

pub fn is_game_protected(exe: &str) -> bool {
    GAME_PROTECTED_EXES
        .iter()
        .any(|&p| p.eq_ignore_ascii_case(exe))
}

pub fn candidate_key(c: &Candidate) -> String {
    if let Some((pkg, pub_id)) = eco::msix_package_family(&c.app.install_dir) {
        format!("msix:{pkg}__{pub_id}")
    } else if !c.app.install_dir.is_empty() {
        eco::normalize(&c.app.install_dir).to_lowercase()
    } else {
        format!("exe:{}", c.app.primary_exe.to_ascii_lowercase())
    }
}

#[derive(Clone, Debug)]
pub struct GameAppItem {
    pub key: String,
    pub display_name: String,
    pub primary_exe: String,
    pub exe_path: String,
    pub window_title: String,
    pub pids: Vec<u32>,
    pub ram_mb: f64,
    pub vram_mb: f64,
    pub protected: bool,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub struct SuspendedApp {
    pub key: String,
    pub display_name: String,
    pub primary_exe: String,
    pub exe_path: String,
    pub ram_mb: f64,
    pub vram_mb: f64,
}

#[derive(Clone, Debug, Default)]
pub struct GameSession {
    pub active: bool,
    pub suspended_apps: Vec<SuspendedApp>,
    pub freed_ram_mb: f64,
    pub freed_vram_mb: f64,
    pub previous_power_guid: Option<String>,
    pub paused_eco_watcher: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct GameModeOptions {
    pub graceful_close: bool,
    pub switch_power_plan: bool,
}

#[derive(Clone, Debug)]
pub struct EnterGameResult {
    pub session: GameSession,
    pub failed_apps: usize,
    pub logs: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ExitGameResult {
    pub logs: Vec<String>,
}

// ========================
// Native PDH GPU Local Usage (Dedicated VRAM) per PID
// ========================

const PDH_FMT_DOUBLE: u32 = 0x0000_0200;
const PDH_MORE_DATA: i32 = 0x8000_07D2u32 as i32;

#[repr(C)]
struct PdhFmtCounterValue {
    c_status: u32,
    double_value: f64,
}

#[repr(C)]
struct PdhFmtCounterValueItemW {
    sz_name: *mut u16,
    fmt_value: PdhFmtCounterValue,
}

type FnPdhOpenQueryW = unsafe extern "system" fn(*const u16, usize, *mut *mut c_void) -> i32;
type FnPdhAddEnglishCounterW = unsafe extern "system" fn(*mut c_void, *const u16, usize, *mut *mut c_void) -> i32;
type FnPdhCollectQueryData = unsafe extern "system" fn(*mut c_void) -> i32;
type FnPdhGetFormattedCounterArrayW = unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut u32, *mut PdhFmtCounterValueItemW) -> i32;
type FnPdhCloseQuery = unsafe extern "system" fn(*mut c_void) -> i32;

struct PdhLib(HMODULE);
impl Drop for PdhLib {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { FreeLibrary(self.0) };
        }
    }
}

struct PdhQuery {
    handle: *mut c_void,
    close: FnPdhCloseQuery,
}
impl Drop for PdhQuery {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.close)(self.handle) };
        }
    }
}

pub fn parse_gpu_instance_pid(instance_name: &str) -> Option<u32> {
    let rest = instance_name.strip_prefix("pid_")?;
    let pid_part = rest.split('_').next()?;
    pid_part.parse::<u32>().ok().filter(|&pid| pid > 4)
}

/// Reads per-PID dedicated GPU memory (Local Usage, matching Task Manager Dedicated GPU memory) in MB.
/// Dynamically loads pdh.dll so missing performance DLLs on stripped Windows never block startup.
pub fn query_gpu_vram_by_pid() -> HashMap<u32, f64> {
    let mut map: HashMap<u32, f64> = HashMap::new();
    unsafe {
        let lib = LoadLibraryW(wide("pdh.dll").as_ptr());
        if lib.is_null() {
            return map;
        }
        let _lib_guard = PdhLib(lib);

        let (Some(open_p), Some(add_p), Some(collect_p), Some(array_p), Some(close_p)) = (
            GetProcAddress(lib, b"PdhOpenQueryW\0".as_ptr()),
            GetProcAddress(lib, b"PdhAddEnglishCounterW\0".as_ptr()),
            GetProcAddress(lib, b"PdhCollectQueryData\0".as_ptr()),
            GetProcAddress(lib, b"PdhGetFormattedCounterArrayW\0".as_ptr()),
            GetProcAddress(lib, b"PdhCloseQuery\0".as_ptr()),
        ) else {
            return map;
        };

        let open_query: FnPdhOpenQueryW = std::mem::transmute(open_p);
        let add_counter: FnPdhAddEnglishCounterW = std::mem::transmute(add_p);
        let collect: FnPdhCollectQueryData = std::mem::transmute(collect_p);
        let get_array: FnPdhGetFormattedCounterArrayW = std::mem::transmute(array_p);
        let close_query: FnPdhCloseQuery = std::mem::transmute(close_p);

        let mut raw_query: *mut c_void = null_mut();
        if open_query(null(), 0, &mut raw_query) != 0 || raw_query.is_null() {
            return map;
        }
        let query = PdhQuery { handle: raw_query, close: close_query };

        let mut counter: *mut c_void = null_mut();
        let path = wide(r"\GPU Process Memory(*)\Local Usage");
        if add_counter(query.handle, path.as_ptr(), 0, &mut counter) != 0 || counter.is_null() {
            return map;
        }
        if collect(query.handle) != 0 {
            return map;
        }

        let mut buf_size = 0u32;
        let mut item_count = 0u32;
        let status = get_array(counter, PDH_FMT_DOUBLE, &mut buf_size, &mut item_count, null_mut());
        if status != PDH_MORE_DATA || buf_size == 0 || item_count == 0 {
            return map;
        }

        let mut buffer = vec![0u8; buf_size as usize];
        let ptr = buffer.as_mut_ptr().cast::<PdhFmtCounterValueItemW>();
        if get_array(counter, PDH_FMT_DOUBLE, &mut buf_size, &mut item_count, ptr) != 0 {
            return map;
        }

        let items = std::slice::from_raw_parts(ptr, item_count as usize);
        for item in items {
            if item.sz_name.is_null() || item.fmt_value.c_status != 0 {
                continue;
            }
            let val = item.fmt_value.double_value;
            if !val.is_finite() || val <= 0.0 || val > MAX_SANE_VRAM_BYTES {
                continue;
            }
            // Read NUL-terminated UTF-16 instance name safely
            let mut len = 0usize;
            while len < 260 && *item.sz_name.add(len) != 0 {
                len += 1;
            }
            let name = from_wide(std::slice::from_raw_parts(item.sz_name, len))
                .to_string_lossy()
                .into_owned();
            if let Some(pid) = parse_gpu_instance_pid(&name) {
                *map.entry(pid).or_insert(0.0) += val / 1_048_576.0;
            }
        }
    }
    map
}

// ========================
// Scanning & Selection
// ========================

pub fn scan_game_candidates(
    saved_keys: &[String],
    current_selection: Option<&HashSet<String>>,
) -> io::Result<Vec<GameAppItem>> {
    let candidates = eco::scan_running()?;
    let vram_by_pid = query_gpu_vram_by_pid();
    let saved_set: HashSet<String> = saved_keys.iter().map(|s| s.to_lowercase()).collect();

    let mut items: Vec<GameAppItem> = candidates
        .into_iter()
        .map(|c| {
            let key = candidate_key(&c);
            let pids: Vec<u32> = c.processes.iter().map(|m| m.process.pid).collect();
            let vram_mb: f64 = pids
                .iter()
                .filter_map(|pid| vram_by_pid.get(pid))
                .copied()
                .sum();
            let protected = is_game_protected(&c.app.primary_exe)
                || c.processes.iter().any(|m| is_game_protected(&m.process.exe));
            let selected = match current_selection {
                Some(sel) => sel.contains(&key),
                None => saved_set.contains(&key),
            };
            GameAppItem {
                key,
                display_name: c.app.display_name,
                primary_exe: c.app.primary_exe,
                exe_path: c.path,
                window_title: c.title,
                pids,
                ram_mb: c.total_mb,
                vram_mb,
                protected,
                selected,
            }
        })
        .collect();

    sort_game_items(&mut items);
    Ok(items)
}

pub fn sort_game_items(items: &mut [GameAppItem]) {
    items.sort_by(|a, b| {
        // Put non-protected heavy consumers at the top so gamers immediately see RAM/VRAM hogs
        a.protected
            .cmp(&b.protected)
            .then_with(|| {
                let score_a = a.ram_mb + a.vram_mb * 2.0;
                let score_b = b.ram_mb + b.vram_mb * 2.0;
                score_b.total_cmp(&score_a)
            })
            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
    });
}

pub fn select_heavy_items(items: &mut [GameAppItem]) -> usize {
    let mut count = 0usize;
    for item in items.iter_mut() {
        let heavy = !item.protected && (item.ram_mb >= 150.0 || item.vram_mb >= 40.0);
        item.selected = heavy;
        if heavy {
            count += 1;
        }
    }
    count
}

// ========================
// Power Plan Helpers
// ========================

pub fn parse_powercfg_guid(output: &str) -> Option<String> {
    for token in output.split_whitespace() {
        let clean = token.trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-');
        if clean.len() == 36
            && clean.chars().nth(8) == Some('-')
            && clean.chars().nth(13) == Some('-')
            && clean.chars().nth(18) == Some('-')
            && clean.chars().nth(23) == Some('-')
            && clean.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        {
            return Some(clean.to_ascii_lowercase());
        }
    }
    None
}

fn get_active_power_guid() -> Option<String> {
    let out = Command::new("powercfg.exe")
        .arg("/getactivescheme")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_powercfg_guid(&String::from_utf8_lossy(&out.stdout))
}

fn set_active_power_guid(guid: &str) -> bool {
    Command::new("powercfg.exe")
        .args(["/setactive", guid])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn restore_power_plan_if_needed(previous_guid: Option<&str>, logs: &mut Vec<String>) {
    if let Some(guid) = previous_guid {
        if set_active_power_guid(guid) {
            logs.push(format!("[成功] 已还原原电源计划 ({guid})"));
        } else {
            logs.push(format!("[警告] 还原原电源计划失败 ({guid})"));
        }
    }
}

// ========================
// Two-Stage Safe Process Closer
// ========================

struct CloseWindowCtx {
    pids: HashSet<u32>,
    sent: usize,
}

unsafe extern "system" fn send_wm_close_enum(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut pid = 0u32;
        if GetWindowThreadProcessId(hwnd, &mut pid) != 0 {
            let ctx = &mut *(lparam as *mut CloseWindowCtx);
            if ctx.pids.contains(&pid) {
                if PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 {
                    ctx.sent += 1;
                }
            }
        }
    }
    1
}

fn is_pid_alive(pid: u32) -> bool {
    unsafe {
        let Some(h) = Handle::new(OpenProcess(PROCESS_SYNCHRONIZE, 0, pid)) else {
            return false;
        };
        WaitForSingleObject(h.0, 0) == WAIT_TIMEOUT
    }
}

pub fn enter_game_mode(targets: &[GameAppItem], opts: GameModeOptions) -> EnterGameResult {
    if win::elevated() {
        let _ = crate::guard_acl::enable_process_privilege("SeDebugPrivilege");
    }
    let mut session = GameSession {
        active: true,
        ..GameSession::default()
    };
    let mut logs = Vec::new();

    // 1. Optional power plan switch (off by default to respect GHelper / OEM controllers)
    if opts.switch_power_plan {
        if let Some(prev) = get_active_power_guid() {
            if prev.eq_ignore_ascii_case(HIGH_PERF_SCHEME_GUID) {
                logs.push("[提示] 当前已处于高性能电源计划，保持不变。".into());
            } else if set_active_power_guid(HIGH_PERF_SCHEME_GUID) {
                session.previous_power_guid = Some(prev);
                logs.push("[成功] 已临时切换至 Windows 高性能电源计划（退出游戏模式时自动还原）。".into());
            } else {
                logs.push("[提示] 当前系统未启用标准高性能电源计划（可能由现代待机/GHelper 接管），已跳过切换。".into());
            }
        }
    }

    if targets.is_empty() {
        logs.push("[提示] 未勾选任何待关闭应用，仅开启游戏模式状态。".into());
        return EnterGameResult {
            session,
            failed_apps: 0,
            logs,
        };
    }

    // 2. Stage 1: Send WM_CLOSE concurrently to all selected applications' visible windows
    let all_target_pids: HashSet<u32> = targets.iter().flat_map(|t| t.pids.iter().copied()).collect();
    if opts.graceful_close && !all_target_pids.is_empty() {
        let mut ctx = CloseWindowCtx {
            pids: all_target_pids.clone(),
            sent: 0,
        };
        unsafe {
            EnumWindows(Some(send_wm_close_enum), (&mut ctx as *mut CloseWindowCtx) as LPARAM);
        }
        if ctx.sent > 0 {
            logs.push(format!("[优雅关闭] 已向 {} 个应用窗口发送关闭请求，等待安全保存退出...", ctx.sent));
            let deadline = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < deadline {
                if !all_target_pids.iter().any(|&pid| is_pid_alive(pid)) {
                    break;
                }
                thread::sleep(Duration::from_millis(120));
            }
        }
    }

    // 3. Stage 2: Terminate any remaining stubborn/background child processes per selected app
    let mut closed_apps = 0usize;
    let mut closed_procs = 0usize;
    let mut failed_apps = 0usize;

    for app in targets {
        let mut exited_for_app = 0usize;
        let mut still_alive_after = 0usize;
        let mut denied = false;

        for &pid in &app.pids {
            if !is_pid_alive(pid) {
                exited_for_app += 1;
                continue;
            }
            unsafe {
                if let Some(h) = Handle::new(OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid)) {
                    if TerminateProcess(h.0, 0) != 0 {
                        WaitForSingleObject(h.0, 1000);
                        exited_for_app += 1;
                    } else {
                        still_alive_after += 1;
                    }
                } else if is_pid_alive(pid) {
                    denied = true;
                    still_alive_after += 1;
                } else {
                    exited_for_app += 1;
                }
            }
        }

        closed_procs += exited_for_app;
        if exited_for_app > 0 && still_alive_after == 0 {
            closed_apps += 1;
            session.freed_ram_mb += app.ram_mb;
            session.freed_vram_mb += app.vram_mb;
            session.suspended_apps.push(SuspendedApp {
                key: app.key.clone(),
                display_name: app.display_name.clone(),
                primary_exe: app.primary_exe.clone(),
                exe_path: app.exe_path.clone(),
                ram_mb: app.ram_mb,
                vram_mb: app.vram_mb,
            });
            logs.push(format!(
                "[已关闭] {}（{} 进程 · 释放约 {:.0} MB 内存 / {:.0} MB 显存）",
                app.display_name, exited_for_app, app.ram_mb, app.vram_mb
            ));
        } else if exited_for_app > 0 {
            closed_apps += 1;
            session.freed_ram_mb += app.ram_mb;
            session.freed_vram_mb += app.vram_mb;
            session.suspended_apps.push(SuspendedApp {
                key: app.key.clone(),
                display_name: app.display_name.clone(),
                primary_exe: app.primary_exe.clone(),
                exe_path: app.exe_path.clone(),
                ram_mb: app.ram_mb,
                vram_mb: app.vram_mb,
            });
            logs.push(format!(
                "[部分关闭] {}（已结束 {}/{} 进程{}）",
                app.display_name,
                exited_for_app,
                app.pids.len(),
                if denied { "，部分进程需管理员权限" } else { "" }
            ));
        } else {
            failed_apps += 1;
            logs.push(format!(
                "[失败] 无法关闭 {}（{}）",
                app.display_name,
                if denied { "权限不足，请以管理员身份重启后重试" } else { "进程受保护或未响应" }
            ));
        }
    }

    logs.push(format!(
        "[完成] 游戏模式已开启：关闭 {closed_apps} 个应用（{closed_procs} 进程），预计释放约 {:.0} MB 内存 / {:.0} MB 显存。",
        session.freed_ram_mb, session.freed_vram_mb
    ));

    EnterGameResult {
        session,
        failed_apps,
        logs,
    }
}

pub fn exit_game_mode(session: GameSession, restore_apps: bool) -> ExitGameResult {
    let mut logs = Vec::new();
    restore_power_plan_if_needed(session.previous_power_guid.as_deref(), &mut logs);

    let mut restored_apps = 0usize;
    let mut skipped_running = 0usize;
    let mut failed_apps = 0usize;

    if restore_apps && !session.suspended_apps.is_empty() {
        let running_keys: HashSet<String> = eco::scan_running()
            .unwrap_or_default()
            .iter()
            .map(candidate_key)
            .collect();

        for app in &session.suspended_apps {
            if running_keys.contains(&app.key) {
                skipped_running += 1;
                continue;
            }
            if app.exe_path.is_empty() || !Path::new(&app.exe_path).is_file() {
                failed_apps += 1;
                logs.push(format!("[跳过] 无法重新启动 {}：找不到程序路径", app.display_name));
                continue;
            }
            match win::shell(null_mut(), "open", &app.exe_path, "") {
                Ok(true) => {
                    restored_apps += 1;
                    logs.push(format!("[已恢复] 重新启动 {}", app.display_name));
                }
                Ok(false) => {
                    failed_apps += 1;
                    logs.push(format!("[跳过] 重新启动 {} 被取消", app.display_name));
                }
                Err(err) => {
                    failed_apps += 1;
                    logs.push(format!("[失败] 重新启动 {} 失败: {err}", app.display_name));
                }
            }
        }
    }

    logs.push(format!(
        "[完成] 已退出游戏模式：重新打开 {restored_apps} 个应用 · 已在运行跳过 {skipped_running} 个 · 失败 {failed_apps} 个。"
    ));

    ExitGameResult { logs }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pdh_gpu_instance_name_extracts_pid() {
        assert_eq!(
            parse_gpu_instance_pid("pid_21180_luid_0x00000000_0x00011171_phys_0"),
            Some(21180)
        );
        assert_eq!(parse_gpu_instance_pid("pid_4_luid_0x00000000_0x00011171_phys_0"), None);
        assert_eq!(parse_gpu_instance_pid("invalid_name"), None);
    }

    #[test]
    fn parse_powercfg_guid_handles_chinese_and_english_output() {
        assert_eq!(
            parse_powercfg_guid("电源方案 GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (平衡)"),
            Some("381b4222-f694-41f0-9685-ff5bb260df2e".to_owned())
        );
        assert_eq!(
            parse_powercfg_guid("Power Scheme GUID: 8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c  (High performance)"),
            Some("8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c".to_owned())
        );
        assert_eq!(parse_powercfg_guid("no guid here"), None);
    }

    #[test]
    fn select_heavy_skips_protected_hardware_and_proxy_apps() {
        let mut items = vec![
            GameAppItem {
                key: "chrome".into(),
                display_name: "Chrome".into(),
                primary_exe: "chrome.exe".into(),
                exe_path: String::new(),
                window_title: String::new(),
                pids: vec![1],
                ram_mb: 1800.0,
                vram_mb: 120.0,
                protected: is_game_protected("chrome.exe"),
                selected: false,
            },
            GameAppItem {
                key: "ghelper".into(),
                display_name: "GHelper".into(),
                primary_exe: "GHelper.exe".into(),
                exe_path: String::new(),
                window_title: String::new(),
                pids: vec![2],
                ram_mb: 260.0,
                vram_mb: 10.0,
                protected: is_game_protected("GHelper.exe"),
                selected: false,
            },
            GameAppItem {
                key: "clash".into(),
                display_name: "Clash Verge".into(),
                primary_exe: "clash-verge.exe".into(),
                exe_path: String::new(),
                window_title: String::new(),
                pids: vec![3],
                ram_mb: 220.0,
                vram_mb: 50.0,
                protected: is_game_protected("clash-verge.exe"),
                selected: false,
            },
            GameAppItem {
                key: "tiny".into(),
                display_name: "Tiny".into(),
                primary_exe: "tiny.exe".into(),
                exe_path: String::new(),
                window_title: String::new(),
                pids: vec![4],
                ram_mb: 25.0,
                vram_mb: 2.0,
                protected: false,
                selected: false,
            },
        ];

        assert!(!items[0].protected);
        assert!(items[1].protected);
        assert!(items[2].protected);
        let picked = select_heavy_items(&mut items);
        assert_eq!(picked, 1);
        assert!(items[0].selected);
        assert!(!items[1].selected);
        assert!(!items[2].selected);
        assert!(!items[3].selected);
    }

    #[test]
    fn live_gpu_vram_query_runs_without_panicking() {
        let map = query_gpu_vram_by_pid();
        eprintln!("LIVE_GPU_VRAM_PIDS={}", map.len());
    }
}
