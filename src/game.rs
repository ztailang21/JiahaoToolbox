use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    io,
    mem::{size_of, zeroed},
    os::windows::process::CommandExt,
    path::Path,
    process::Command,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        Diagnostics::ToolHelp::*,
        LibraryLoader::{GetProcAddress, LoadLibraryW},
        Threading::*,
    },
    UI::{
        Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
        WindowsAndMessaging::*,
    },
};

use crate::{
    config::GameRule,
    eco::{self, Candidate},
    win::{self, Handle, from_wide, wide},
};

const HIGH_PERF_SCHEME_GUID: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const MAX_SANE_VRAM_BYTES: f64 = 64.0 * 1024.0 * 1024.0 * 1024.0;
const FULLSCREEN_VRAM_THRESHOLD_MB: f64 = 250.0;

// Hardware control, GPU overlays, audio, anti-cheat, game platforms, and network proxy/accelerator processes
// that must never be auto-closed or auto-throttled into E-Cores.
const GAME_PROTECTED_EXES: &[&str] = &[
    // Hardware control & GPU overlays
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
    "lghub.exe",
    "lghub_agent.exe",
    "razercentral.exe",
    "audiodg.exe",
    "windhawk.exe",
    // Network proxies & game accelerators
    "clash-verge.exe",
    "flclash.exe",
    "clash.exe",
    "mihomo.exe",
    "v2rayn.exe",
    "v2ray.exe",
    "sing-box.exe",
    "nekoray.exe",
    "nekobox.exe",
    "nekodrop-flclash-link.exe",
    "uu.exe",
    "leigod.exe",
    "leigod_launcher.exe",
    "leishensdk.exe",
    "nn.exe",
    "xunyou.exe",
    "qiyou.exe",
    "biubiu.exe",
    "ak.exe",
    "golink.exe",
    "bohe.exe",
    "gameviewer.exe",
    // Game platforms & launchers (closing Steam/Epic/WeGame kills cloud sync & game DRM)
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "epicgameslauncher.exe",
    "wegame.exe",
    "tgp_daemon.exe",
    "rail.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "hoyoplay.exe",
    "battlenet.exe",
    "agent.exe",
    "eaapp.exe",
    "eadesktop.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "galaxyclient.exe",
    // Anti-cheat services & helpers
    "vgc.exe",
    "vgtray.exe",
    "beservice.exe",
    "bedaisy.exe",
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "sguard64.exe",
    "sguardsvc64.exe",
    "ace-tray.exe",
    "anticheat.exe",
];

// Non-game apps that can legitimately go fullscreen with >250MB VRAM (browsers, IDEs, players, remote desktop).
const NON_GAME_FULLSCREEN_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "arc.exe",
    "code.exe",
    "antigravity.exe",
    "cursor.exe",
    "windsurf.exe",
    "chatgpt.exe",
    "devenv.exe",
    "idea64.exe",
    "clion64.exe",
    "pycharm64.exe",
    "potplayermini64.exe",
    "potplayermini.exe",
    "vlc.exe",
    "mpv.exe",
    "bilibili.exe",
    "douyin.exe",
    "obs64.exe",
    "mstsc.exe",
    "gameviewer.exe",
    "sunshine.exe",
    "moonlight.exe",
    "powerpnt.exe",
    "winword.exe",
    "excel.exe",
    "wps.exe",
    "photoshop.exe",
    "premiere.exe",
    "blender.exe",
    "gemini.exe",
    "sharex.exe",
    "snippingtool.exe",
];

pub fn is_game_protected(exe: &str) -> bool {
    let lower = exe.to_ascii_lowercase();
    GAME_PROTECTED_EXES.iter().any(|&p| p == lower)
        || lower.contains("anticheat")
        || lower.contains("battleye")
}

pub fn is_non_game_fullscreen_app(exe: &str) -> bool {
    let lower = exe.to_ascii_lowercase();
    NON_GAME_FULLSCREEN_EXES.iter().any(|&p| p == lower) || is_game_protected(exe)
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
    pub pids: Vec<u32>,
    pub ram_mb: f64,
    pub vram_mb: f64,
    pub protected: bool,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub struct DetectedGame {
    pub key: String,
    pub display_name: String,
    pub primary_exe: String,
    pub pids: Vec<u32>,
    pub vram_mb: f64,
    pub via_rule: bool,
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

#[derive(Clone)]
pub struct SavedProcState {
    pub pid: u32,
    pub creation: u64,
    pub exe: String,
    pub orig_priority: Option<u32>,
    pub orig_power: Option<PROCESS_POWER_THROTTLING_STATE>,
}

impl std::fmt::Debug for SavedProcState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedProcState")
            .field("pid", &self.pid)
            .field("creation", &self.creation)
            .field("exe", &self.exe)
            .field("orig_priority", &self.orig_priority)
            .field(
                "orig_power",
                &self.orig_power.map(|p| (p.ControlMask, p.StateMask)),
            )
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct GameSession {
    pub active: bool,
    pub auto_triggered: bool,
    pub game_name: Option<String>,
    pub game_primary_exe: Option<String>,
    pub game_pids: Vec<u32>,
    pub suspended_apps: Vec<SuspendedApp>,
    pub throttled_procs: Vec<SavedProcState>,
    pub boosted_procs: Vec<SavedProcState>,
    pub freed_ram_mb: f64,
    pub freed_vram_mb: f64,
    pub trimmed_bg_procs: usize,
    pub previous_power_guid: Option<String>,
    pub paused_eco_watcher: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct GameModeOptions {
    pub auto_triggered: bool,
    pub graceful_close: bool,
    pub boost_game_process: bool,
    pub throttle_background: bool,
    pub trim_bg_on_enter: bool,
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
    pub restored_apps: usize,
    pub restored_procs: usize,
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
// Automatic Game Detection (Custom Rules + Fullscreen 3D Heuristic)
// ========================

fn is_foreground_fullscreen() -> (bool, u32) {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() || IsWindowVisible(hwnd) == 0 {
            return (false, 0);
        }
        let mut fg_pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut fg_pid);
        if fg_pid <= 4 {
            return (false, 0);
        }

        // Check exclusive D3D fullscreen via Windows Shell notification state
        let mut quns = 0i32;
        if SHQueryUserNotificationState(&mut quns) == 0 && quns == QUNS_RUNNING_D3D_FULL_SCREEN {
            return (true, fg_pid);
        }

        // Check borderless fullscreen window covering entire monitor bounds
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return (false, fg_pid);
        }
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut mi) == 0 {
            return (false, fg_pid);
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr) == 0 {
            return (false, fg_pid);
        }
        let mon = mi.rcMonitor;
        let covers = wr.left <= mon.left + 2
            && wr.top <= mon.top + 2
            && wr.right >= mon.right - 2
            && wr.bottom >= mon.bottom - 2;
        (covers, fg_pid)
    }
}

fn query_pid_image_path(pid: u32) -> Option<String> {
    let h = Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut size) } == 0 || size == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..size as usize]))
}

fn key_for_exe_path(exe: &str, path: &str) -> String {
    let dir = eco::derive_root(path);
    if let Some((pkg, pub_id)) = eco::msix_package_family(&dir) {
        format!("msix:{pkg}__{pub_id}")
    } else if !dir.is_empty() {
        eco::normalize(&dir).to_lowercase()
    } else {
        format!("exe:{}", exe.to_ascii_lowercase())
    }
}

/// Ultra-fast (~0.05ms) pre-check used before ever loading PDH or spawning a poll thread.
/// Returns `Some((pid, exe_name, full_path))` ONLY when a non-excluded user app is actually fullscreen.
pub fn quick_fullscreen_candidate() -> Option<(u32, String, String)> {
    let (is_fs, fg_pid) = is_foreground_fullscreen();
    if !is_fs || fg_pid <= 4 {
        return None;
    }
    let path = query_pid_image_path(fg_pid)?;
    let exe = Path::new(&path).file_name()?.to_str()?.to_owned();
    if is_non_game_fullscreen_app(&exe) || eco::is_os_or_protected_exe_path(&exe, &path) {
        return None;
    }
    Some((fg_pid, exe, path))
}

/// Walks the kernel Toolhelp32 process name table (~0.2ms, zero OpenProcess on unmatched processes, zero PDH).
fn find_pids_by_exe_names(targets: &[String]) -> HashMap<String, Vec<u32>> {
    let mut out: HashMap<String, Vec<u32>> = HashMap::new();
    if targets.is_empty() {
        return out;
    }
    let want: HashSet<String> = targets.iter().map(|s| s.to_ascii_lowercase()).collect();
    unsafe {
        let Some(snap) = Handle::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap.0, &mut entry) == 0 {
            return out;
        }
        let self_pid = GetCurrentProcessId();
        loop {
            let pid = entry.th32ProcessID;
            if pid > 4 && pid != self_pid {
                let exe = from_wide(&entry.szExeFile).to_string_lossy().to_ascii_lowercase();
                if want.contains(&exe) {
                    out.entry(exe).or_default().push(pid);
                }
            }
            if Process32NextW(snap.0, &mut entry) == 0 {
                break;
            }
        }
    }
    out
}

/// Ultra-light game detector:
/// - Channel 1 (explicit rules): lightweight Process32 name match (~0.2ms), ZERO PDH, ZERO EnumWindows/PE reads.
/// - Channel 2 (fullscreen 3D): short-circuits in ~0.05ms when not fullscreen or excluded; loads PDH ONLY when a real candidate is fullscreen.
pub fn detect_running_game(rules: &[GameRule], auto_detect_fullscreen: bool) -> Option<DetectedGame> {
    // Channel 1: Explicit user-configured game rules (highest priority, zero false positives, zero PDH overhead)
    let enabled_rules: Vec<&GameRule> = rules
        .iter()
        .filter(|r| r.enabled && !r.primary_exe.trim().is_empty())
        .collect();
    if !enabled_rules.is_empty() {
        let wanted: Vec<String> = enabled_rules.iter().map(|r| r.primary_exe.clone()).collect();
        let matched = find_pids_by_exe_names(&wanted);
        for rule in enabled_rules {
            let exe_lower = rule.primary_exe.to_ascii_lowercase();
            let Some(pids) = matched.get(&exe_lower) else { continue; };
            let mut verified_pids = Vec::new();
            let mut sample_path = String::new();
            for &pid in pids {
                if let Some(p) = query_pid_image_path(pid) {
                    if !rule.install_dir.is_empty() {
                        let root = eco::derive_root(&p);
                        let in_dir = p.to_lowercase().starts_with(&eco::normalize(&rule.install_dir).to_lowercase())
                            || (!root.is_empty() && eco::same_install_scope(&rule.install_dir, &root));
                        if !in_dir {
                            continue;
                        }
                    }
                    if sample_path.is_empty() {
                        sample_path = p;
                    }
                    verified_pids.push(pid);
                } else if rule.install_dir.is_empty() {
                    verified_pids.push(pid);
                }
            }
            if !verified_pids.is_empty() {
                let key = if !sample_path.is_empty() {
                    key_for_exe_path(&rule.primary_exe, &sample_path)
                } else if !rule.install_dir.is_empty() {
                    eco::normalize(&rule.install_dir).to_lowercase()
                } else {
                    format!("exe:{exe_lower}")
                };
                let name = if rule.display_name.is_empty() {
                    rule.primary_exe.trim_end_matches(".exe").to_owned()
                } else {
                    rule.display_name.clone()
                };
                return Some(DetectedGame {
                    key,
                    display_name: name,
                    primary_exe: rule.primary_exe.clone(),
                    pids: verified_pids,
                    vram_mb: 0.0,
                    via_rule: true,
                });
            }
        }
    }

    // Channel 2: Optional smart fullscreen 3D + high-VRAM heuristic (ONLY touches PDH when a non-excluded app is actually fullscreen)
    if auto_detect_fullscreen
        && let Some((fg_pid, exe, path)) = quick_fullscreen_candidate()
    {
        let mut pids = find_pids_by_exe_names(&[exe.clone()])
            .remove(&exe.to_ascii_lowercase())
            .unwrap_or_else(|| vec![fg_pid]);
        if !pids.contains(&fg_pid) {
            pids.push(fg_pid);
        }
        let vram_by_pid = query_gpu_vram_by_pid();
        let vram_mb: f64 = pids.iter().filter_map(|p| vram_by_pid.get(p)).copied().sum();
        if vram_mb >= FULLSCREEN_VRAM_THRESHOLD_MB {
            return Some(DetectedGame {
                key: key_for_exe_path(&exe, &path),
                display_name: win::friendly_name(&path, &exe),
                primary_exe: exe,
                pids,
                vram_mb,
                via_rule: false,
            });
        }
    }

    None
}

/// Ultra-light (~0.01ms fast-path) check whether the tracked game of an active auto-triggered session is still alive.
pub fn is_tracked_game_running(
    tracked_pids: &[u32],
    tracked_exe: Option<&str>,
    rules: &[GameRule],
) -> bool {
    if tracked_pids.iter().any(|&pid| is_pid_alive(pid)) {
        return true;
    }
    let mut wanted: Vec<String> = rules
        .iter()
        .filter(|r| r.enabled && !r.primary_exe.trim().is_empty())
        .map(|r| r.primary_exe.clone())
        .collect();
    if let Some(exe) = tracked_exe.filter(|s| !s.is_empty()) {
        wanted.push(exe.to_owned());
    }
    !find_pids_by_exe_names(&wanted).is_empty()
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
// Power Plan & Process Scheduling Helpers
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

fn query_creation_time(handle: HANDLE) -> u64 {
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) } != 0 {
        (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
    } else {
        0
    }
}

fn query_power_state(handle: HANDLE) -> Option<PROCESS_POWER_THROTTLING_STATE> {
    let mut state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: 0,
        StateMask: 0,
    };
    let ok = unsafe {
        GetProcessInformation(
            handle,
            ProcessPowerThrottling,
            (&mut state as *mut PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    (ok != 0).then_some(state)
}

fn set_power_state(handle: HANDLE, mut state: PROCESS_POWER_THROTTLING_STATE) -> bool {
    unsafe {
        SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            (&mut state as *mut PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        ) != 0
    }
}

/// Applies either "Boost for P-Core Game" (High priority + EcoQoS off) or "Throttle to E-Core" (Idle + EcoQoS on).
/// Returns SavedProcState when any scheduling property was modified so we can restore it cleanly on exit.
fn adjust_process_scheduling(
    pid: u32,
    exe: &str,
    boost: bool,
    trim_once: bool,
) -> Result<Option<SavedProcState>, i32> {
    let base_rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION;
    let (h, can_trim) = if trim_once {
        if let Some(h) = Handle::new(unsafe { OpenProcess(base_rights | PROCESS_SET_QUOTA, 0, pid) }) {
            (h, true)
        } else if let Some(h) = Handle::new(unsafe { OpenProcess(base_rights, 0, pid) }) {
            (h, false)
        } else {
            return Err(unsafe { GetLastError() as i32 });
        }
    } else if let Some(h) = Handle::new(unsafe { OpenProcess(base_rights, 0, pid) }) {
        (h, false)
    } else {
        return Err(unsafe { GetLastError() as i32 });
    };
    let creation = query_creation_time(h.0);
    let before_prio = unsafe { GetPriorityClass(h.0) };
    let before_power = query_power_state(h.0);

    let target_prio = if boost { HIGH_PRIORITY_CLASS } else { IDLE_PRIORITY_CLASS };
    let mut saved_prio = None;
    let mut saved_power = None;

    if before_prio != 0 && before_prio != target_prio && before_prio != REALTIME_PRIORITY_CLASS {
        if unsafe { SetPriorityClass(h.0, target_prio) } != 0 {
            saved_prio = Some(before_prio);
        }
    }

    if let Some(before) = before_power {
        let bit = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        let desired = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: before.ControlMask | bit,
            StateMask: if boost { before.StateMask & !bit } else { before.StateMask | bit },
        };
        if (before.ControlMask, before.StateMask) != (desired.ControlMask, desired.StateMask)
            && set_power_state(h.0, desired)
        {
            saved_power = Some(before);
        }
    }

    if can_trim {
        unsafe { SetProcessWorkingSetSize(h.0, usize::MAX, usize::MAX) };
    }

    if saved_prio.is_some() || saved_power.is_some() {
        Ok(Some(SavedProcState {
            pid,
            creation,
            exe: exe.to_owned(),
            orig_priority: saved_prio,
            orig_power: saved_power,
        }))
    } else {
        Ok(None)
    }
}

pub fn restore_saved_processes(list: &[SavedProcState]) -> usize {
    let mut restored = 0usize;
    for item in list {
        let Some(h) = Handle::new(unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION, 0, item.pid)
        }) else {
            continue;
        };
        if item.creation > 0 {
            let live_ct = query_creation_time(h.0);
            if live_ct != 0 && live_ct != item.creation {
                continue; // PID reused, never touch
            }
        }
        let mut any_ok = false;
        if let Some(p) = item.orig_power {
            if set_power_state(h.0, p) {
                any_ok = true;
            }
        }
        if let Some(prio) = item.orig_priority {
            if unsafe { SetPriorityClass(h.0, prio) } != 0 {
                any_ok = true;
            }
        }
        if any_ok {
            restored += 1;
        }
    }
    restored
}

// ========================
// Two-Stage Close + 3-Tier Optimization Enter / Exit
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
            if ctx.pids.contains(&pid) && PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 {
                ctx.sent += 1;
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

pub fn enter_game_mode(
    close_targets: &[GameAppItem],
    all_running: &[GameAppItem],
    detected_game: Option<&DetectedGame>,
    opts: GameModeOptions,
) -> EnterGameResult {
    if win::elevated() {
        let _ = crate::guard_acl::enable_process_privilege("SeDebugPrivilege");
    }

    let mut session = GameSession {
        active: true,
        auto_triggered: opts.auto_triggered,
        game_name: detected_game.map(|g| g.display_name.clone()),
        game_primary_exe: detected_game.map(|g| g.primary_exe.clone()),
        game_pids: detected_game.map(|g| g.pids.clone()).unwrap_or_default(),
        ..GameSession::default()
    };
    let mut logs = Vec::new();

    if let Some(game) = detected_game {
        let vram_note = if game.vram_mb >= 1.0 {
            format!(" · 显存 {:.0} MB", game.vram_mb)
        } else {
            String::new()
        };
        logs.push(format!(
            "[识别游戏] 《{}》（{}{vram_note} · {}）",
            game.display_name,
            game.primary_exe,
            if game.via_rule { "游戏清单" } else { "全屏3D自动探测" }
        ));
    }

    // Never close the currently detected game itself even if accidentally checked
    let game_key_ref = detected_game.map(|g| g.key.as_str());
    let game_pids: HashSet<u32> = detected_game
        .map(|g| g.pids.iter().copied().collect())
        .unwrap_or_default();
    let effective_close: Vec<&GameAppItem> = close_targets
        .iter()
        .filter(|app| game_key_ref != Some(app.key.as_str()))
        .collect();
    let close_keys: HashSet<&str> = effective_close.iter().map(|a| a.key.as_str()).collect();

    // 1. Optional power plan switch (off by default to respect GHelper)
    if opts.switch_power_plan {
        if let Some(prev) = get_active_power_guid() {
            if prev.eq_ignore_ascii_case(HIGH_PERF_SCHEME_GUID) {
                logs.push("[提示] 当前已处于高性能电源计划，保持不变。".into());
            } else if set_active_power_guid(HIGH_PERF_SCHEME_GUID) {
                session.previous_power_guid = Some(prev);
                logs.push("[成功] 已临时切换至 Windows 高性能电源计划（退出时自动还原）。".into());
            } else {
                logs.push("[提示] 当前系统未启用标准高性能电源计划（可能由 GHelper 接管），已跳过切换。".into());
            }
        }
    }

    // 2. Tier 1: Two-stage close heavy selected apps to reclaim RAM + VRAM
    let all_close_pids: HashSet<u32> = effective_close
        .iter()
        .flat_map(|t| t.pids.iter().copied())
        .filter(|pid| !game_pids.contains(pid))
        .collect();

    if opts.graceful_close && !all_close_pids.is_empty() {
        let mut ctx = CloseWindowCtx {
            pids: all_close_pids.clone(),
            sent: 0,
        };
        unsafe {
            EnumWindows(Some(send_wm_close_enum), (&mut ctx as *mut CloseWindowCtx) as LPARAM);
        }
        if ctx.sent > 0 {
            logs.push(format!("[优雅关闭] 已向 {} 个窗口发送关闭信号，等待安全退出...", ctx.sent));
            let deadline = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < deadline {
                if !all_close_pids.iter().any(|&pid| is_pid_alive(pid)) {
                    break;
                }
                thread::sleep(Duration::from_millis(120));
            }
        }
    }

    let mut closed_apps = 0usize;
    let mut closed_procs = 0usize;
    let mut failed_apps = 0usize;

    for app in &effective_close {
        let mut exited_for_app = 0usize;
        let mut still_alive_after = 0usize;
        let mut denied = false;

        for &pid in &app.pids {
            if game_pids.contains(&pid) {
                continue;
            }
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
        if exited_for_app > 0 {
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
            if still_alive_after == 0 {
                logs.push(format!(
                    "[已关闭] {}（{} 进程 · 约释放 {:.0} MB 内存 / {:.0} MB 显存）",
                    app.display_name, exited_for_app, app.ram_mb, app.vram_mb
                ));
            } else {
                logs.push(format!(
                    "[部分关闭] {}（结束 {}/{} 进程{}）",
                    app.display_name,
                    exited_for_app,
                    app.pids.len(),
                    if denied { "，部分需管理员权限" } else { "" }
                ));
            }
        } else {
            failed_apps += 1;
            logs.push(format!(
                "[失败] 无法关闭 {}（{}）",
                app.display_name,
                if denied { "权限不足" } else { "进程受保护" }
            ));
        }
    }

    // 3. Tier 2: Throttle remaining non-protected background apps to E-Core (EcoQoS + Idle) + one-shot trim
    if opts.throttle_background {
        let mut throttled_apps = 0usize;
        let mut trimmed_count = 0usize;
        for app in all_running {
            if app.protected || close_keys.contains(app.key.as_str()) || game_key_ref == Some(app.key.as_str()) {
                continue;
            }
            let mut app_throttled = false;
            let should_trim_app = opts.trim_bg_on_enter && app.ram_mb >= 80.0;
            for &pid in &app.pids {
                if game_pids.contains(&pid) || !is_pid_alive(pid) {
                    continue;
                }
                if let Ok(Some(saved)) = adjust_process_scheduling(pid, &app.primary_exe, false, should_trim_app) {
                    session.throttled_procs.push(saved);
                    app_throttled = true;
                    if should_trim_app {
                        trimmed_count += 1;
                    }
                }
            }
            if app_throttled {
                throttled_apps += 1;
            }
        }
        session.trimmed_bg_procs = trimmed_count;
        if throttled_apps > 0 {
            logs.push(format!(
                "[能效核压制] 已将 {throttled_apps} 个其余后台应用（{} 进程）压至 E-Core 并腾空性能核{}",
                session.throttled_procs.len(),
                if trimmed_count > 0 { format!("，一次性整理 {trimmed_count} 个后台冷内存") } else { String::new() }
            ));
        }
    }

    // 4. Tier 3: Boost detected game main processes (High priority + disable EcoQoS; silently skip anti-cheat PPL)
    if opts.boost_game_process {
        if let Some(game) = detected_game {
            let mut ac_skipped = false;
            for &pid in &game.pids {
                match adjust_process_scheduling(pid, &game.primary_exe, true, false) {
                    Ok(Some(saved)) => session.boosted_procs.push(saved),
                    Ok(None) => {}
                    Err(code) if code == ERROR_ACCESS_DENIED as i32 => {
                        ac_skipped = true;
                    }
                    Err(_) => {}
                }
            }
            if !session.boosted_procs.is_empty() {
                logs.push(format!(
                    "[游戏提优] 已将《{}》{} 个进程设为高优先级并解除 EcoQoS 节流（独占 P-Core）",
                    game.display_name,
                    session.boosted_procs.len()
                ));
            } else if ac_skipped {
                logs.push(format!(
                    "[保护跳过] 《{}》受反作弊内核保护，已跳过优先级改动以防冲突。",
                    game.display_name
                ));
            }
        }
    }

    logs.push(format!(
        "[完成] 游戏模式已开启：关闭 {closed_apps} 应用({closed_procs}进程) · 释放约 {:.0}MB 内存 / {:.0}MB 显存 · 压制 {} 后台进程。",
        session.freed_ram_mb,
        session.freed_vram_mb,
        session.throttled_procs.len()
    ));

    EnterGameResult {
        session,
        failed_apps,
        logs,
    }
}

pub fn exit_game_mode(session: GameSession, restore_apps: bool) -> ExitGameResult {
    if win::elevated() {
        let _ = crate::guard_acl::enable_process_privilege("SeDebugPrivilege");
    }
    let mut logs = Vec::new();

    // 1. Restore all boosted game procs & E-Core throttled background procs
    let restored_boosted = restore_saved_processes(&session.boosted_procs);
    let restored_throttled = restore_saved_processes(&session.throttled_procs);
    let restored_procs = restored_boosted + restored_throttled;
    if restored_procs > 0 {
        logs.push(format!(
            "[调度还原] 已精准还原 {restored_procs} 个进程的原始优先级与 EcoQoS 状态。"
        ));
    }

    // 2. Restore original power plan if changed
    restore_power_plan_if_needed(session.previous_power_guid.as_deref(), &mut logs);

    // 3. Re-launch previously closed applications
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
        "[完成] 已退出游戏模式：重开 {restored_apps} 应用 · 跳过已运行 {skipped_running} · 还原调度 {restored_procs} 进程 · 失败 {failed_apps}。"
    ));

    ExitGameResult {
        restored_apps,
        restored_procs,
        logs,
    }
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
    fn non_game_fullscreen_filter_protects_browsers_ides_and_anticheat() {
        assert!(is_non_game_fullscreen_app("chrome.exe"));
        assert!(is_non_game_fullscreen_app("Antigravity.exe"));
        assert!(is_non_game_fullscreen_app("PotPlayerMini64.exe"));
        assert!(is_game_protected("GHelper.exe"));
        assert!(is_game_protected("EasyAntiCheat_EOS.exe"));
        assert!(is_game_protected("SGuard64.exe"));
        assert!(is_game_protected("steam.exe"));
        assert!(is_game_protected("steamwebhelper.exe"));
        assert!(is_game_protected("leigod.exe"));
        assert!(is_game_protected("leigod_launcher.exe"));
        assert!(is_non_game_fullscreen_app("steam.exe"));
        assert!(!is_non_game_fullscreen_app("YuanShen.exe"));
        assert!(!is_non_game_fullscreen_app("Cyberpunk2077.exe"));
    }

    #[test]
    fn select_heavy_skips_protected_hardware_and_proxy_apps() {
        let mut items = vec![
            GameAppItem {
                key: "chrome".into(),
                display_name: "Chrome".into(),
                primary_exe: "chrome.exe".into(),
                exe_path: String::new(),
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
