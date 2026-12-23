use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use windows_sys::Win32::System::Registry::*;

use crate::{
    config::GameRule,
    eco,
    win::{self, RegKey},
};

const MMCSS_GAMES_PATH: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks\Games";
const SYSTEM_PROFILE_PATH: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile";
const GAME_BAR_PATH: &str = r"Software\Microsoft\GameBar";
const GAME_CONFIG_STORE_PATH: &str = r"System\GameConfigStore";
const GRAPHICS_DRIVERS_PATH: &str = r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers";
const STEAM_REG_PATH: &str = r"Software\Valve\Steam";

#[derive(Clone, Debug)]
pub struct SystemTuneStatus {
    pub gpu_priority: Option<u32>,
    pub cpu_priority: Option<u32>,
    pub scheduling_category: String,
    pub sfio_priority: String,
    pub system_responsiveness: Option<u32>,
    pub network_throttling: Option<u32>,
    pub win_game_mode: Option<u32>,
    pub hags_mode: Option<u32>,
    pub game_dvr: Option<u32>,
    pub optimized: bool,
}

#[derive(Clone, Debug)]
pub struct TuneOpResult {
    pub success: bool,
    pub message: String,
    pub logs: Vec<String>,
}

pub fn read_system_tune_status() -> SystemTuneStatus {
    let mm = RegKey::open(HKEY_LOCAL_MACHINE, MMCSS_GAMES_PATH, KEY_QUERY_VALUE).ok();
    let gpu_priority = mm.as_ref().and_then(|k| k.read_dword("GPU Priority").ok());
    let cpu_priority = mm.as_ref().and_then(|k| k.read_dword("Priority").ok());
    let scheduling_category = mm
        .as_ref()
        .and_then(|k| k.read_raw_string("Scheduling Category").ok())
        .unwrap_or_else(|| "未知".into());
    let sfio_priority = mm
        .as_ref()
        .and_then(|k| k.read_raw_string("SFIO Priority").ok())
        .unwrap_or_else(|| "未知".into());

    let sp = RegKey::open(HKEY_LOCAL_MACHINE, SYSTEM_PROFILE_PATH, KEY_QUERY_VALUE).ok();
    let system_responsiveness = sp.as_ref().and_then(|k| k.read_dword("SystemResponsiveness").ok());
    let network_throttling = sp.as_ref().and_then(|k| k.read_dword("NetworkThrottlingIndex").ok());

    let win_game_mode = RegKey::open(HKEY_CURRENT_USER, GAME_BAR_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("AutoGameModeEnabled"))
        .ok();
    let hags_mode = RegKey::open(HKEY_LOCAL_MACHINE, GRAPHICS_DRIVERS_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("HwSchMode"))
        .ok();
    let game_dvr = RegKey::open(HKEY_CURRENT_USER, GAME_CONFIG_STORE_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("GameDVR_Enabled"))
        .ok();

    let optimized = cpu_priority.is_some_and(|p| p >= 6)
        && scheduling_category.eq_ignore_ascii_case("High")
        && sfio_priority.eq_ignore_ascii_case("High")
        && system_responsiveness.is_some_and(|v| v <= 10)
        && network_throttling == Some(0xFFFF_FFFF);

    SystemTuneStatus {
        gpu_priority,
        cpu_priority,
        scheduling_category,
        sfio_priority,
        system_responsiveness,
        network_throttling,
        win_game_mode,
        hags_mode,
        game_dvr,
        optimized,
    }
}

pub fn apply_system_game_tune() -> TuneOpResult {
    let mut logs = Vec::new();
    let mut ok_count = 0usize;

    // 1. MMCSS Tasks\Games
    match RegKey::create(HKEY_LOCAL_MACHINE, MMCSS_GAMES_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            let mut sub_ok = true;
            sub_ok &= k.set_dword("GPU Priority", 8).is_ok();
            sub_ok &= k.set_dword("Priority", 6).is_ok();
            sub_ok &= k.set_string("Scheduling Category", OsStr::new("High")).is_ok();
            sub_ok &= k.set_string("SFIO Priority", OsStr::new("High")).is_ok();
            if sub_ok {
                ok_count += 1;
                logs.push("[成功] MMCSS Games 已优化：GPU=8, Priority=6, Scheduling=High, SFIO=High".into());
            } else {
                logs.push("[警告] 写入部分 MMCSS Games 键值失败".into());
            }
        }
        Err(err) => logs.push(format!("[失败] 打开 MMCSS Games 注册表失败：{err}")),
    }

    // 2. Multimedia SystemProfile (keep responsiveness at 10 rather than 0 to avoid audio crackles)
    match RegKey::create(HKEY_LOCAL_MACHINE, SYSTEM_PROFILE_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            let mut sub_ok = true;
            sub_ok &= k.set_dword("SystemResponsiveness", 10).is_ok();
            sub_ok &= k.set_dword("NetworkThrottlingIndex", 0xFFFF_FFFF).is_ok();
            if sub_ok {
                ok_count += 1;
                logs.push("[成功] SystemProfile 已优化：后台预留降至 10%，非多媒体网络限流已解除".into());
            } else {
                logs.push("[警告] 写入 SystemProfile 部分键值失败".into());
            }
        }
        Err(err) => logs.push(format!("[失败] 打开 SystemProfile 注册表失败：{err}")),
    }

    // 3. Ensure Windows native Game Mode on & GameDVR capture off
    if let Ok(k) = RegKey::create(HKEY_CURRENT_USER, GAME_BAR_PATH, KEY_SET_VALUE) {
        let _ = k.set_dword("AutoGameModeEnabled", 1);
    }
    if let Ok(k) = RegKey::create(HKEY_CURRENT_USER, GAME_CONFIG_STORE_PATH, KEY_SET_VALUE) {
        let _ = k.set_dword("GameDVR_Enabled", 0);
    }

    let success = ok_count == 2;
    let message = if success {
        "系统级游戏底层调度调优已应用（MMCSS 高优先级 + 降低后台预留 + 解除网络限流）。重启电脑或新开游戏后效果最佳。".into()
    } else {
        "部分系统底层注册表写入失败，请确认当前处于管理员模式。".into()
    };
    TuneOpResult { success, message, logs }
}

pub fn restore_system_game_tune_defaults() -> TuneOpResult {
    let mut logs = Vec::new();
    let mut ok_count = 0usize;

    match RegKey::create(HKEY_LOCAL_MACHINE, MMCSS_GAMES_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            let mut sub_ok = true;
            sub_ok &= k.set_dword("GPU Priority", 8).is_ok();
            sub_ok &= k.set_dword("Priority", 2).is_ok();
            sub_ok &= k.set_string("Scheduling Category", OsStr::new("Medium")).is_ok();
            sub_ok &= k.set_string("SFIO Priority", OsStr::new("Normal")).is_ok();
            if sub_ok {
                ok_count += 1;
                logs.push("[成功] MMCSS Games 已恢复 Windows 出厂默认值 (Priority=2, Medium, Normal)".into());
            } else {
                logs.push("[警告] 恢复部分 MMCSS Games 键值失败".into());
            }
        }
        Err(err) => logs.push(format!("[失败] 恢复 MMCSS Games 失败：{err}")),
    }

    match RegKey::create(HKEY_LOCAL_MACHINE, SYSTEM_PROFILE_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            let mut sub_ok = true;
            sub_ok &= k.set_dword("SystemResponsiveness", 20).is_ok();
            sub_ok &= k.set_dword("NetworkThrottlingIndex", 10).is_ok();
            if sub_ok {
                ok_count += 1;
                logs.push("[成功] SystemProfile 已恢复 Windows 出厂默认值 (Responsiveness=20, Network=10)".into());
            } else {
                logs.push("[警告] 恢复 SystemProfile 部分键值失败".into());
            }
        }
        Err(err) => logs.push(format!("[失败] 恢复 SystemProfile 失败：{err}")),
    }

    let success = ok_count == 2;
    let message = if success {
        "系统级游戏底层调度参数已一键恢复为 Windows 出厂默认值。".into()
    } else {
        "恢复出厂默认值失败，请确认当前处于管理员模式。".into()
    };
    TuneOpResult { success, message, logs }
}

// ========================
// Installed Game Directory Scanner (Steam / Epic / WeGame / HoYo / Riot)
// ========================

const IGNORED_EXE_SUBSTRINGS: &[&str] = &[
    "unins",
    "setup",
    "install",
    "redist",
    "vcredist",
    "dxsetup",
    "crash",
    "report",
    "updater",
    "update",
    "helper",
    "launcher",
    "bootstrap",
    "anticheat",
    "easyanticheat",
    "battleye",
    "beservice",
    "beclient",
    "cef",
    "webhelper",
    "subprocess",
    "overlay",
    "dotnet",
    "physx",
    "directx",
    "benchmark",
    "server",
    "dedicated",
    "editor",
    "config",
    "tool",
    "repair",
    "patcher",
    "7za",
    "7z",
];

pub fn is_likely_game_main_exe(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if !lower.ends_with(".exe") {
        return false;
    }
    let stem = lower.trim_end_matches(".exe");
    if stem.len() < 2 {
        return false;
    }
    !IGNORED_EXE_SUBSTRINGS.iter().any(|bad| stem.contains(bad))
}

pub fn parse_steam_library_paths(vdf_content: &str) -> Vec<PathBuf> {
    let mut libs = Vec::new();
    for line in vdf_content.lines() {
        let trimmed = line.trim();
        let parts: Vec<&str> = trimmed.split('"').collect();
        if parts.len() >= 4 && parts[1].eq_ignore_ascii_case("path") {
            let raw = parts[3].replace("\\\\", "\\");
            if !raw.is_empty() {
                libs.push(PathBuf::from(raw).join("steamapps").join("common"));
            }
        }
    }
    libs
}

fn find_largest_game_exe(dir: &Path, depth: usize) -> Option<(PathBuf, u64)> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(PathBuf, u64)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue; };
            if !is_likely_game_main_exe(name) {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            // Skip tiny stub executables (< 256 KB) when looking for actual game binaries
            if size < 256 * 1024 {
                continue;
            }
            if best.as_ref().is_none_or(|&(_, bsz)| size > bsz) {
                best = Some((path, size));
            }
        } else if depth > 0 && path.is_dir() {
            let dir_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Skip engine/redist/asset folders to keep scanning instant
            if matches!(
                dir_name.as_str(),
                "_commonredist" | "redist" | "directx" | "movies" | "video" | "audio" | "sound"
                    | "textures" | "assets" | "data" | "content" | "paks" | "logs" | "cache"
                    | "easyanticheat" | "battleye" | "steamworks shared"
            ) {
                continue;
            }
            if let Some(sub) = find_largest_game_exe(&path, depth - 1) {
                if best.as_ref().is_none_or(|&(_, bsz)| sub.1 > bsz) {
                    best = Some(sub);
                }
            }
        }
    }
    best
}

pub fn scan_installed_games() -> Vec<GameRule> {
    let mut roots: Vec<PathBuf> = Vec::new();

    // 1. Steam installation & all Steam library folders
    if let Ok(steam_key) = RegKey::open(HKEY_CURRENT_USER, STEAM_REG_PATH, KEY_QUERY_VALUE) {
        if let Ok(steam_path) = steam_key.read_raw_string("SteamPath") {
            let base = PathBuf::from(steam_path.replace('/', "\\"));
            roots.push(base.join("steamapps").join("common"));
            let vdf = base.join("steamapps").join("libraryfolders.vdf");
            if let Ok(content) = fs::read_to_string(&vdf) {
                roots.extend(parse_steam_library_paths(&content));
            }
        }
    }

    // 2. Common game launcher directories across drives C..G
    for drive in ['C', 'D', 'E', 'F', 'G'] {
        for sub in [
            r"Program Files (x86)\Steam\steamapps\common",
            r"SteamLibrary\steamapps\common",
            r"Steam\steamapps\common",
            r"Program Files\Epic Games",
            r"Epic Games",
            r"WeGameApps",
            r"WeGameApps\rail_apps",
            r"Riot Games",
            r"Games",
            r"Program Files\HoYoPlay\games",
            r"HoYoPlay\games",
        ] {
            let candidate = PathBuf::from(format!(r"{drive}:\{sub}"));
            if candidate.is_dir() {
                roots.push(candidate);
            }
        }
    }

    let mut seen_roots = HashSet::new();
    let mut seen_games = HashSet::new();
    let mut results = Vec::new();

    for root in roots {
        let key = root.to_string_lossy().to_lowercase();
        if !seen_roots.insert(key) || !root.is_dir() {
            continue;
        }
        let Ok(children) = fs::read_dir(&root) else { continue; };
        for child in children.flatten() {
            let game_dir = child.path();
            if !game_dir.is_dir() {
                continue;
            }
            let folder_name = game_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            if folder_name.eq_ignore_ascii_case("Steamworks Shared")
                || folder_name.eq_ignore_ascii_case("Steam Controller Configs")
            {
                continue;
            }
            let Some((exe_path, _)) = find_largest_game_exe(&game_dir, 3) else {
                continue;
            };
            let Some(exe_name) = exe_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let dir_str = eco::normalize(&game_dir.to_string_lossy());
            let dedup_key = format!("{}|{}", dir_str.to_lowercase(), exe_name.to_ascii_lowercase());
            if !seen_games.insert(dedup_key) {
                continue;
            }
            let friendly = win::friendly_name(&exe_path.to_string_lossy(), &folder_name);
            let display = if friendly.eq_ignore_ascii_case(exe_name.trim_end_matches(".exe"))
                && !folder_name.is_empty()
            {
                folder_name
            } else {
                friendly
            };
            results.push(GameRule::new(display, exe_name.to_owned(), dir_str));
        }
    }

    results.sort_by_key(|g| g.display_name.to_lowercase());
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_vdf_parser_extracts_library_common_dirs() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
    }
    "1"
    {
        "path"      "D:\\SteamLibrary"
    }
}
"#;
        let paths = parse_steam_library_paths(vdf);
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\common"));
        assert_eq!(paths[1], PathBuf::from(r"D:\SteamLibrary\steamapps\common"));
    }

    #[test]
    fn likely_game_exe_filters_crash_handlers_and_installers() {
        assert!(is_likely_game_main_exe("Cyberpunk2077.exe"));
        assert!(is_likely_game_main_exe("YuanShen.exe"));
        assert!(is_likely_game_main_exe("VALORANT-Win64-Shipping.exe"));
        assert!(!is_likely_game_main_exe("UnityCrashHandler64.exe"));
        assert!(!is_likely_game_main_exe("unins000.exe"));
        assert!(!is_likely_game_main_exe("EasyAntiCheat_EOS_Setup.exe"));
        assert!(!is_likely_game_main_exe("vc_redist.x64.exe"));
    }
}
