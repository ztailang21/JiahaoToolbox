use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    mem::{size_of, zeroed},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::null,
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::System::{
    Diagnostics::ToolHelp::*,
    Registry::*,
    Services::*,
    Threading::*,
};

use crate::{
    guard_acl::{
        TrustedInstallerScope, get_service_start_type, is_service_key_protected,
        is_service_key_read_restricted, lock_service_key,
        run_process_as_trusted_installer, service_key_exists, service_key_path,
        set_service_start_type, unlock_service_key,
    },
    win::{self, Handle, RegKey, from_wide, wide},
};

const DEFENDER_POLICY_PATH: &str = r"SOFTWARE\Policies\Microsoft\Windows Defender";
const DEFENDER_RT_POLICY_PATH: &str = r"SOFTWARE\Policies\Microsoft\Windows Defender\Real-Time Protection";
const DEFENDER_FEATURES_PATH: &str = r"SOFTWARE\Microsoft\Windows Defender\Features";
const DEFENDER_RT_PATH: &str = r"SOFTWARE\Microsoft\Windows Defender\Real-Time Protection";
const IFEO_BASE_PATH: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\";
const IFEO_MP_CMD_RUN: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\MpCmdRun.exe";
const AU_POLICY_PATH: &str = r"SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU";
const UX_SETTINGS_PATH: &str = r"SOFTWARE\Microsoft\WindowsUpdate\UX\Settings";
const UPDATE_POLICY_SETTINGS_PATH: &str = r"SOFTWARE\Microsoft\WindowsUpdate\UpdatePolicy\Settings";
const CI_POLICY_PATH: &str = r"SYSTEM\CurrentControlSet\Control\CI\Policy";
const SAC_VALUE_NAME: &str = "VerifiedAndReputablePolicyState";
const BENIGN_STUB: &str = r"C:\Windows\System32\systray.exe";
const STANDARD_WUAUSERV_IMAGE_PATH: &str = r"%systemroot%\system32\svchost.exe -k netsvcs -p";
const PAUSE_EXPIRY_ISO: &str = "2099-12-31T23:59:59Z";
const PAUSE_MAX_DAYS: u32 = 36500;

const PAUSE_STRING_VALUES: &[&str] = &[
    "PauseUpdatesStartTime",
    "PauseUpdatesExpiryTime",
    "PauseFeatureUpdatesStartTime",
    "PauseFeatureUpdatesEndTime",
    "PauseQualityUpdatesStartTime",
    "PauseQualityUpdatesEndTime",
];

const DEFENDER_SERVICES: &[(&str, u32, u32)] = &[
    ("WinDefend", 2, 4),
    ("WdFilter", 0, 4),
    ("WdNisDrv", 3, 4),
    ("WdNisSvc", 3, 4),
];

struct UpdateServiceRule {
    name: &'static str,
    enable_start: u32,
    safe_pause_start: u32,
    hard_disable_start: u32,
    lock_in_safe_pause: bool,
    lock_in_hard_disable: bool,
    required_for_store: bool,
}

const UPDATE_SERVICES: &[UpdateServiceRule] = &[
    // wuauserv / dosvc / BITS / InstallService are required for Microsoft Store downloads & updates.
    UpdateServiceRule { name: "wuauserv", enable_start: 3, safe_pause_start: 3, hard_disable_start: 4, lock_in_safe_pause: false, lock_in_hard_disable: true, required_for_store: true },
    UpdateServiceRule { name: "dosvc", enable_start: 3, safe_pause_start: 3, hard_disable_start: 4, lock_in_safe_pause: false, lock_in_hard_disable: true, required_for_store: true },
    UpdateServiceRule { name: "WaaSMedicSvc", enable_start: 3, safe_pause_start: 4, hard_disable_start: 4, lock_in_safe_pause: true, lock_in_hard_disable: true, required_for_store: false },
    UpdateServiceRule { name: "UsoSvc", enable_start: 2, safe_pause_start: 4, hard_disable_start: 4, lock_in_safe_pause: true, lock_in_hard_disable: true, required_for_store: false },
    UpdateServiceRule { name: "BITS", enable_start: 3, safe_pause_start: 3, hard_disable_start: 3, lock_in_safe_pause: false, lock_in_hard_disable: false, required_for_store: true },
    UpdateServiceRule { name: "InstallService", enable_start: 3, safe_pause_start: 3, hard_disable_start: 4, lock_in_safe_pause: false, lock_in_hard_disable: true, required_for_store: true },
];

const CLOSE_UPDATE_PROCESSES: &[&str] = &[
    "MusNotifyIcon.exe",
    "MusNotification.exe",
    "MusNotificationUx.exe",
    "MoNotificationUx.exe",
    "MoUsoCoreWorker.exe",
];

// Excludes InstallAgent.exe so Store / optional feature installations are never blocked.
const BLOCK_UPDATE_PROCESSES: &[&str] = &[
    "WaaSMedic.exe",
    "WaasMedicAgent.exe",
    "Windows10Upgrade.exe",
    "Windows10UpgraderApp.exe",
    "UpdateAssistant.exe",
    "UsoClient.exe",
    "remsh.exe",
    "EOSnotify.exe",
    "SihClient.exe",
    "MusNotification.exe",
    "MusNotificationUx.exe",
    "MoNotificationUx.exe",
];

const LEGACY_CLEANUP_IFEO_PROCESSES: &[&str] = &[
    "InstallAgent.exe",
];

const TASK_PREFIXES: &[&str] = &[
    r"\Microsoft\Windows\WindowsUpdate\",
    r"\Microsoft\Windows\UpdateOrchestrator\",
];
const WAAS_REMEDIATION_TASK: &str = r"\Microsoft\Windows\WaaSMedic\PerformRemediation";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Green,
    Amber,
    Red,
    Gray,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TamperState {
    Enabled,
    Disabled,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub summary: String,
    pub badge: &'static str,
    pub tone: Tone,
}

impl Status {
    fn new(badge: &'static str, summary: impl Into<String>, tone: Tone) -> Self {
        Self { summary: summary.into(), badge, tone }
    }
}

#[derive(Clone, Debug)]
pub struct Guard {
    pub defender: Status,
    pub update: Status,
    pub sac: Status,
    pub tamper_state: TamperState,
    pub tamper: &'static str,
    pub store_disabled: bool,
    pub store: &'static str,
    pub sac_supported: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct UpdateOptions {
    pub protect_services: bool,
    pub disable_store_install_service: bool,
    pub hide_tray_icon: bool,
}

#[derive(Clone, Debug)]
pub struct OpResult {
    pub success: bool,
    pub requires_tamper_disable: bool,
    pub reboot_recommended: bool,
    pub message: String,
    pub logs: Vec<String>,
}

impl OpResult {
    fn new() -> Self {
        Self {
            success: false,
            requires_tamper_disable: false,
            reboot_recommended: false,
            message: String::new(),
            logs: Vec::new(),
        }
    }
}

struct Scm(SC_HANDLE);
impl Drop for Scm {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}

fn query_service_running(name: &str) -> Option<bool> {
    unsafe {
        let scm_raw = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm_raw.is_null() {
            return None;
        }
        let scm = Scm(scm_raw);
        let svc_raw = OpenServiceW(scm.0, wide(name).as_ptr(), SERVICE_QUERY_STATUS);
        if svc_raw.is_null() {
            return None;
        }
        let svc = Scm(svc_raw);
        let mut status: SERVICE_STATUS = zeroed();
        if QueryServiceStatus(svc.0, &mut status) == 0 {
            return None;
        }
        Some(status.dwCurrentState == SERVICE_RUNNING)
    }
}

fn try_stop_service(name: &str, timeout_secs: u64, log: &mut Vec<String>) -> bool {
    unsafe {
        let scm_raw = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm_raw.is_null() {
            return false;
        }
        let scm = Scm(scm_raw);
        let svc_raw = OpenServiceW(
            scm.0,
            wide(name).as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_STOP,
        );
        if svc_raw.is_null() {
            return false;
        }
        let svc = Scm(svc_raw);
        let mut status: SERVICE_STATUS = zeroed();
        if QueryServiceStatus(svc.0, &mut status) != 0 && status.dwCurrentState == SERVICE_STOPPED {
            return true;
        }
        if ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) == 0 {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        while Instant::now() < deadline {
            if QueryServiceStatus(svc.0, &mut status) != 0 && status.dwCurrentState == SERVICE_STOPPED {
                log.push(format!("[成功] 已停止服务 {name}"));
                return true;
            }
            thread::sleep(Duration::from_millis(150));
        }
        false
    }
}

fn try_start_service(name: &str, timeout_secs: u64, log: &mut Vec<String>) -> bool {
    unsafe {
        let scm_raw = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm_raw.is_null() {
            return false;
        }
        let scm = Scm(scm_raw);
        let svc_raw = OpenServiceW(
            scm.0,
            wide(name).as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_START,
        );
        if svc_raw.is_null() {
            return false;
        }
        let svc = Scm(svc_raw);
        let mut status: SERVICE_STATUS = zeroed();
        if QueryServiceStatus(svc.0, &mut status) != 0 && status.dwCurrentState == SERVICE_RUNNING {
            return true;
        }
        if StartServiceW(svc.0, 0, null()) == 0 {
            let err = std::io::Error::last_os_error();
            log.push(format!("[提示] 未能立即启动 {name}: {err}"));
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        while Instant::now() < deadline {
            if QueryServiceStatus(svc.0, &mut status) != 0 && status.dwCurrentState == SERVICE_RUNNING {
                log.push(format!("[成功] 已启动服务 {name}"));
                return true;
            }
            thread::sleep(Duration::from_millis(150));
        }
        false
    }
}

fn get_tamper_state() -> TamperState {
    match RegKey::open(HKEY_LOCAL_MACHINE, DEFENDER_FEATURES_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("TamperProtection"))
        .ok()
    {
        Some(5) => TamperState::Enabled,
        Some(0 | 4) => TamperState::Disabled,
        _ => TamperState::Unknown,
    }
}

fn is_defender_policy_disabled() -> bool {
    RegKey::open(HKEY_LOCAL_MACHINE, DEFENDER_POLICY_PATH, KEY_QUERY_VALUE)
        .map(|k| {
            k.read_dword("DisableAntiSpyware").ok() == Some(1)
                || k.read_dword("DisableAntiVirus").ok() == Some(1)
        })
        .unwrap_or(false)
}

fn is_defender_realtime_disabled() -> bool {
    let p1 = RegKey::open(HKEY_LOCAL_MACHINE, DEFENDER_RT_POLICY_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("DisableRealtimeMonitoring"))
        .ok();
    if p1 == Some(1) {
        return true;
    }
    RegKey::open(HKEY_LOCAL_MACHINE, DEFENDER_RT_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("DisableRealtimeMonitoring"))
        .ok()
        == Some(1)
}

fn start_type_name(start: Option<u32>) -> &'static str {
    match start {
        Some(0) => "引导",
        Some(1) => "系统",
        Some(2) => "自动",
        Some(3) => "手动",
        Some(4) => "禁用",
        _ => "未知",
    }
}

fn parse_pause_expiry_year(iso: &str) -> Option<u16> {
    let year_str = iso.trim().get(0..4)?;
    year_str.parse::<u16>().ok()
}

fn read_pause_expiry_year() -> Option<u16> {
    let key = RegKey::open(HKEY_LOCAL_MACHINE, UX_SETTINGS_PATH, KEY_QUERY_VALUE).ok()?;
    for name in ["PauseUpdatesExpiryTime", "PauseQualityUpdatesEndTime", "PauseFeatureUpdatesEndTime"] {
        if let Ok(val) = key.read_raw_string(name) {
            if let Some(year) = parse_pause_expiry_year(&val) {
                return Some(year);
            }
        }
    }
    None
}

fn is_au_policy_disabled() -> bool {
    RegKey::open(HKEY_LOCAL_MACHINE, AU_POLICY_PATH, KEY_QUERY_VALUE)
        .and_then(|k| k.read_dword("NoAutoUpdate"))
        .ok()
        == Some(1)
}

impl Guard {
    pub fn read() -> Self {
        let tamper_state = get_tamper_state();
        let tamper = match tamper_state {
            TamperState::Enabled => "已开启",
            TamperState::Disabled => "已关闭",
            TamperState::Unknown => "未知/无",
        };

        // 1. Defender status
        let defender = if !service_key_exists("WinDefend") {
            Status::new("未安装", "未找到 Windows Defender 服务", Tone::Gray)
        } else {
            let start = get_service_start_type("WinDefend");
            let running = query_service_running("WinDefend");
            let policy_off = is_defender_policy_disabled();
            let rt_off = is_defender_realtime_disabled();

            if running == Some(true) {
                if rt_off {
                    Status::new("实时保护关闭", "实时防护已关闭（服务运行中）", Tone::Amber)
                } else {
                    Status::new("已开启", "Windows Defender 运行中", Tone::Green)
                }
            } else if start == Some(4) || policy_off {
                Status::new("已停用", "Windows Defender 已停用", Tone::Red)
            } else {
                Status::new("待重启生效", "已配置启用（服务未运行 / 待重启）", Tone::Amber)
            }
        };

        // 2. Windows Update & Store dependency status
        let wu_start = get_service_start_type("wuauserv");
        let dosvc_start = get_service_start_type("dosvc");
        let store_start = get_service_start_type("InstallService");
        // Store downloads/updates require wuauserv, dosvc and InstallService not disabled.
        let store_disabled = store_start == Some(4) || wu_start == Some(4) || dosvc_start == Some(4);
        let store = if store_start == Some(4) {
            "已禁用"
        } else if wu_start == Some(4) || dosvc_start == Some(4) {
            "受影响（更新服务已禁）"
        } else {
            "正常可用"
        };

        let now_year = win::utc_year();
        let pause_year = read_pause_expiry_year().filter(|&y| y > now_year);
        let au_disabled = is_au_policy_disabled();
        let uso_disabled = get_service_start_type("UsoSvc") == Some(4);
        let waas_disabled = get_service_start_type("WaaSMedicSvc") == Some(4);

        let update = if !service_key_exists("wuauserv") {
            Status::new("服务缺失", "未找到 Windows Update 服务（可点修复）", Tone::Gray)
        } else {
            let read_restricted = is_service_key_read_restricted("wuauserv");
            let is_protected = read_restricted
                || is_service_key_protected("wuauserv")
                || is_service_key_protected("WaaSMedicSvc");
            let running = query_service_running("wuauserv");

            if wu_start == Some(4) {
                if is_protected {
                    Status::new("已禁用(锁定)", "Windows 更新已彻底禁用且已锁定（影响微软商店）", Tone::Red)
                } else {
                    Status::new("已禁用", "Windows 更新已彻底禁用（未锁定 · 影响微软商店）", Tone::Amber)
                }
            } else if read_restricted {
                Status::new("权限受限", "更新服务注册表权限受限（建议点修复或重新禁用）", Tone::Amber)
            } else if let Some(py) = pause_year {
                Status::new(
                    "已暂停(保商店)",
                    format!("系统更新已暂停至 {py} 年（微软商店正常可用）"),
                    Tone::Amber,
                )
            } else if au_disabled && uso_disabled && waas_disabled {
                Status::new(
                    "已拦截自更",
                    "自动更新策略与后台触发已禁用（建议重新点禁用以写入远期暂停）",
                    Tone::Amber,
                )
            } else if running == Some(true) {
                Status::new("已开启", "Windows 更新已启用且正在运行", Tone::Green)
            } else {
                Status::new(
                    "已开启",
                    format!("Windows 更新已启用（待机未运行 · {}）", start_type_name(wu_start)),
                    Tone::Green,
                )
            }
        };

        // 3. Smart App Control status
        let sac_raw = RegKey::open(HKEY_LOCAL_MACHINE, CI_POLICY_PATH, KEY_QUERY_VALUE)
            .and_then(|k| k.read_dword(SAC_VALUE_NAME))
            .ok();
        let (sac, sac_supported) = match sac_raw {
            Some(1) => (Status::new("已开启", "已开启（强制保护模式）", Tone::Green), true),
            Some(2) => (Status::new("评估模式", "评估模式（Evaluation）", Tone::Amber), true),
            Some(0) => (Status::new("已关闭", "已关闭", Tone::Red), true),
            Some(v) => (Status::new("未知", format!("未知状态 ({v})"), Tone::Gray), false),
            None => (Status::new("不支持", "当前系统不支持 / 未配置", Tone::Gray), false),
        };

        Self {
            defender,
            update,
            sac,
            tamper_state,
            tamper,
            store_disabled,
            store,
            sac_supported,
        }
    }
}

// ========================
// Operations
// ========================

pub fn disable_defender() -> OpResult {
    let mut res = OpResult::new();
    if get_tamper_state() == TamperState::Enabled {
        res.requires_tamper_disable = true;
        res.message = "系统已开启「篡改保护」，需先手动关闭后再停用 Defender。".into();
        res.logs.push(format!("[提示] {}", res.message));
        return res;
    }

    // 1. Group policy disable keys
    match RegKey::create(HKEY_LOCAL_MACHINE, DEFENDER_POLICY_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            let _ = k.set_dword("DisableAntiSpyware", 1);
            let _ = k.set_dword("DisableAntiVirus", 1);
            res.logs.push("[成功] 已写入 Defender 策略禁用项 (DisableAntiSpyware/DisableAntiVirus=1)".into());
        }
        Err(err) => res.logs.push(format!("[警告] 写入 Defender 策略项失败: {err}")),
    }

    // 2. IFEO MpCmdRun.exe
    match RegKey::create(HKEY_LOCAL_MACHINE, IFEO_MP_CMD_RUN, KEY_SET_VALUE) {
        Ok(k) => {
            if let Err(err) = k.set_string("Debugger", OsStr::new(BENIGN_STUB)) {
                res.logs.push(format!("[警告] 设置 MpCmdRun.exe 拦截失败: {err}"));
            } else {
                res.logs.push("[成功] 已设置 MpCmdRun.exe 拦截项 (IFEO)".into());
            }
        }
        Err(err) => res.logs.push(format!("[警告] 设置 MpCmdRun.exe 拦截失败: {err}")),
    }

    // 3. Disable core Defender services & drivers (Start=4)
    let mut changed = 0usize;
    for &(name, _, disable_start) in DEFENDER_SERVICES {
        if !service_key_exists(name) {
            res.logs.push(format!("[跳过] 未找到服务 {name}"));
            continue;
        }
        if set_service_start_type(name, disable_start, true, &mut res.logs) {
            changed += 1;
            res.logs.push(format!("[成功] 服务 {name} 已设为禁用 (Start={disable_start})"));
        }
    }

    // 4. Attempt graceful service stop
    let _ = try_stop_service("WdNisSvc", 6, &mut res.logs);
    let stopped = try_stop_service("WinDefend", 6, &mut res.logs);
    if !stopped && query_service_running("WinDefend") == Some(true) {
        res.reboot_recommended = true;
        res.logs.push("[提示] WinDefend 受系统进程保护仍在运行，禁用配置已写入，重启电脑后将彻底停用。".into());
    }

    res.success = changed > 0;
    res.message = if res.reboot_recommended {
        "已写入 Defender 停用配置，建议重启电脑以彻底生效。".into()
    } else if res.success {
        "Windows Defender 已成功停用。".into()
    } else {
        "未能修改 Defender 服务配置，请确认已关闭篡改保护并具备管理员权限。".into()
    };
    res
}

pub fn enable_defender() -> OpResult {
    let mut res = OpResult::new();

    // 1. Clean policy keys
    if let Ok(k) = RegKey::open(HKEY_LOCAL_MACHINE, DEFENDER_POLICY_PATH, KEY_SET_VALUE) {
        let _ = k.delete_value("DisableAntiSpyware");
        let _ = k.delete_value("DisableAntiVirus");
    }
    if let Ok(k) = RegKey::open(HKEY_LOCAL_MACHINE, DEFENDER_RT_POLICY_PATH, KEY_SET_VALUE) {
        let _ = k.delete_value("DisableRealtimeMonitoring");
    }
    res.logs.push("[成功] 已清理 Defender 禁用策略注册表项".into());

    // 2. Clean MpCmdRun.exe IFEO
    let mut delete_empty = false;
    if let Ok(k) = RegKey::open(HKEY_LOCAL_MACHINE, IFEO_MP_CMD_RUN, KEY_SET_VALUE | KEY_QUERY_VALUE) {
        let _ = k.delete_value("Debugger");
        delete_empty = k.is_empty();
    }
    if delete_empty {
        let _ = RegKey::delete_subkey(HKEY_LOCAL_MACHINE, IFEO_MP_CMD_RUN);
    }
    res.logs.push("[成功] 已清理 MpCmdRun.exe 拦截项".into());

    // 3. Restore default Start types
    let mut restored = 0usize;
    for &(name, enable_start, _) in DEFENDER_SERVICES {
        if !service_key_exists(name) {
            res.logs.push(format!("[跳过] 未找到服务 {name}"));
            continue;
        }
        if set_service_start_type(name, enable_start, true, &mut res.logs) {
            restored += 1;
            res.logs.push(format!("[成功] 服务 {name} 已恢复默认启动类型 (Start={enable_start})"));
        }
    }

    // 4. Attempt immediate start
    if try_start_service("WinDefend", 8, &mut res.logs) {
        let _ = try_start_service("WdNisSvc", 6, &mut res.logs);
    } else {
        res.reboot_recommended = true;
        res.logs.push("[提示] 服务与驱动配置已恢复；因内核过滤驱动 WdFilter 需随开机引导加载，请重启电脑完成启用。".into());
    }

    res.success = restored > 0;
    res.message = if res.reboot_recommended {
        "已恢复 Windows Defender 配置，请重启电脑使防病毒服务正常启动。".into()
    } else if res.success {
        "Windows Defender 已成功启用并运行。".into()
    } else {
        "未能恢复 Defender 服务配置。".into()
    };
    res
}

pub fn add_self_to_exclusions() -> OpResult {
    let mut res = OpResult::new();
    let dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_string_lossy().trim_end_matches('\\').to_owned()))
        .unwrap_or_default();
    if dir.is_empty() {
        res.message = "无法获取当前程序所在目录。".into();
        res.logs.push(format!("[失败] {}", res.message));
        return res;
    }

    let escaped = dir.replace('\'', "''");
    let ps_cmd = format!("Add-MpPreference -ExclusionPath '{escaped}'");
    match Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => {
            res.success = true;
            res.message = format!("已将当前程序目录加入 Defender 排除列表: {dir}");
            res.logs.push(format!("[成功] {}", res.message));
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            res.message = "添加排除项失败（若 Defender 当前已停用，需先启用后再添加）。".into();
            res.logs.push(if stderr.is_empty() {
                format!("[警告] {}", res.message)
            } else {
                format!("[警告] {} {stderr}", res.message)
            });
        }
        Err(err) => {
            res.message = format!("调用 PowerShell 添加排除项失败: {err}");
            res.logs.push(format!("[失败] {}", res.message));
        }
    }
    res
}

fn close_update_processes(log: &mut Vec<String>) {
    let mut closed = 0usize;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        let Some(snap) = Handle::new(snap) else { return; };
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap.0, &mut entry) != 0 {
            loop {
                let exe = from_wide(&entry.szExeFile).to_string_lossy().into_owned();
                if CLOSE_UPDATE_PROCESSES.iter().any(|&t| exe.eq_ignore_ascii_case(t)) {
                    if let Some(h) = Handle::new(OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, entry.th32ProcessID)) {
                        if TerminateProcess(h.0, 0) != 0 {
                            WaitForSingleObject(h.0, 1500);
                            closed += 1;
                        }
                    }
                }
                if Process32NextW(snap.0, &mut entry) == 0 {
                    break;
                }
            }
        }
    }
    if closed > 0 {
        log.push(format!("[成功] 已结束 {closed} 个正在运行的更新通知/工作进程"));
    }
}

pub fn is_target_update_task(task_name: &str) -> bool {
    if task_name.eq_ignore_ascii_case(WAAS_REMEDIATION_TASK) {
        return true;
    }
    let lower = task_name.to_ascii_lowercase();
    TASK_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(&prefix.to_ascii_lowercase()))
}

fn schtasks_path() -> PathBuf {
    let root = env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join("schtasks.exe")
}

fn query_matching_scheduled_tasks() -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let Ok(out) = Command::new(schtasks_path())
        .args(["/Query", "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return result;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('"') {
            if let Some(end) = rest.find('"') {
                let task = &rest[..end];
                if is_target_update_task(task) && seen.insert(task.to_ascii_lowercase()) {
                    result.push(task.to_owned());
                }
            }
        }
    }
    result
}

fn set_update_scheduled_tasks(enable: bool, log: &mut Vec<String>) {
    let mut tasks = query_matching_scheduled_tasks();
    if tasks.is_empty() {
        tasks.push(WAAS_REMEDIATION_TASK.to_owned());
    }
    let flag = if enable { "/ENABLE" } else { "/DISABLE" };
    let exe = schtasks_path();
    let mut ok_count = 0usize;

    for task in &tasks {
        let status_ok = Command::new(&exe)
            .args(["/Change", "/TN", task.as_str(), flag])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|o| o.status.success());

        if status_ok {
            ok_count += 1;
        } else {
            let ti_args = format!("/Change /TN \"{task}\" {flag}");
            if run_process_as_trusted_installer(Path::new(&exe), &ti_args, 8000) == Some(0) {
                ok_count += 1;
            }
        }
    }

    log.push(format!(
        "[成功] 计划任务处理完成：{}{ok_count}/{} 个更新相关任务",
        if enable { "已启用 " } else { "已禁用 " },
        tasks.len()
    ));
}

fn set_tray_icon_visibility(visible: bool, log: &mut Vec<String>) {
    match RegKey::create(HKEY_LOCAL_MACHINE, UX_SETTINGS_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            if visible {
                let _ = k.delete_value("TrayIconVisibility");
            } else if let Err(err) = k.set_dword("TrayIconVisibility", 0) {
                log.push(format!("[警告] 设置更新托盘图标可见性失败: {err}"));
            } else {
                log.push("[成功] 已设置隐藏任务栏更新状态图标".into());
            }
        }
        Err(err) => log.push(format!("[警告] 设置更新托盘图标可见性失败: {err}")),
    }
}

fn verify_and_fix_wuauserv_image_path(log: &mut Vec<String>) {
    let sub_path = service_key_path("wuauserv");
    let current = RegKey::open(HKEY_LOCAL_MACHINE, &sub_path, KEY_QUERY_VALUE)
        .and_then(|k| k.read_raw_string("ImagePath"))
        .unwrap_or_default();
    if current.is_empty() || !current.to_ascii_lowercase().contains("svchost.exe") {
        let _ti = TrustedInstallerScope::enter().ok();
        match RegKey::open(HKEY_LOCAL_MACHINE, &sub_path, KEY_SET_VALUE)
            .and_then(|k| k.set_expand_string("ImagePath", STANDARD_WUAUSERV_IMAGE_PATH))
        {
            Ok(()) => log.push("[成功] 检测到 wuauserv ImagePath 异常，已自动修复为标准路径".into()),
            Err(err) => log.push(format!("[警告] 修复 wuauserv ImagePath 失败: {err}")),
        }
    }
}

fn set_pause_updates_until_2099(enable_pause: bool, log: &mut Vec<String>) -> bool {
    let mut ok = false;
    match RegKey::create(HKEY_LOCAL_MACHINE, UX_SETTINGS_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            if enable_pause {
                let now_iso = win::utc_iso8601();
                let mut all_ok = k.set_dword("FlightSettingsMaxPauseDays", PAUSE_MAX_DAYS).is_ok();
                for (name, val) in [
                    ("PauseUpdatesStartTime", now_iso.as_str()),
                    ("PauseUpdatesExpiryTime", PAUSE_EXPIRY_ISO),
                    ("PauseFeatureUpdatesStartTime", now_iso.as_str()),
                    ("PauseFeatureUpdatesEndTime", PAUSE_EXPIRY_ISO),
                    ("PauseQualityUpdatesStartTime", now_iso.as_str()),
                    ("PauseQualityUpdatesEndTime", PAUSE_EXPIRY_ISO),
                ] {
                    if k.set_string(name, OsStr::new(val)).is_err() {
                        all_ok = false;
                    }
                }
                if all_ok {
                    ok = true;
                    log.push("[成功] 已通过 Windows 官方暂停机制将系统功能与质量更新暂停至 2099-12-31".into());
                } else {
                    log.push("[警告] 写入部分系统更新暂停时间键值失败".into());
                }
            } else {
                let _ = k.delete_value("FlightSettingsMaxPauseDays");
                for name in PAUSE_STRING_VALUES {
                    let _ = k.delete_value(name);
                }
                ok = true;
                log.push("[成功] 已清理 Windows 系统更新远期暂停配置".into());
            }
        }
        Err(err) => {
            log.push(format!("[警告] 操作更新暂停注册表项失败: {err}"));
        }
    }

    if !enable_pause {
        if let Ok(k) = RegKey::open(HKEY_LOCAL_MACHINE, UPDATE_POLICY_SETTINGS_PATH, KEY_SET_VALUE) {
            let _ = k.set_dword("PausedFeatureStatus", 0);
            let _ = k.set_dword("PausedQualityStatus", 0);
        }
    }
    ok
}

fn clean_ifeo_list(exes: &[&str]) -> usize {
    let mut cleaned = 0usize;
    for exe in exes {
        let key_path = format!("{IFEO_BASE_PATH}{exe}");
        let mut delete_empty = false;
        if let Ok(k) = RegKey::open(HKEY_LOCAL_MACHINE, &key_path, KEY_SET_VALUE | KEY_QUERY_VALUE) {
            if k.read_raw_string("Debugger").is_ok() && k.delete_value("Debugger").is_ok() {
                cleaned += 1;
            }
            delete_empty = k.is_empty();
        }
        if delete_empty {
            let _ = RegKey::delete_subkey(HKEY_LOCAL_MACHINE, &key_path);
        }
    }
    cleaned
}

pub fn disable_updates(opts: UpdateOptions) -> OpResult {
    let mut res = OpResult::new();
    let hard_disable = opts.disable_store_install_service;
    close_update_processes(&mut res.logs);

    // Always remove legacy InstallAgent.exe IFEO so Microsoft Store / optional installs are never harmed.
    let legacy_cleaned = clean_ifeo_list(LEGACY_CLEANUP_IFEO_PROCESSES);
    if legacy_cleaned > 0 {
        res.logs.push("[成功] 已清理历史遗留的 InstallAgent.exe 拦截项，避免影响微软商店".into());
    }

    // 1. Official Windows Update pause to 2099 (keeps Microsoft Store fully functional in safe-pause mode)
    let pause_ok = set_pause_updates_until_2099(true, &mut res.logs);

    // 2. Configure update services according to mode
    let mut modified = 0usize;
    for rule in UPDATE_SERVICES {
        if !service_key_exists(rule.name) {
            res.logs.push(format!("[跳过] 未找到服务 {}", rule.name));
            continue;
        }

        let target_start = if hard_disable { rule.hard_disable_start } else { rule.safe_pause_start };
        let should_lock = opts.protect_services
            && target_start == 4
            && if hard_disable { rule.lock_in_hard_disable } else { rule.lock_in_safe_pause };

        let _ = unlock_service_key(rule.name, &mut res.logs);
        if target_start == 4 {
            let _ = try_stop_service(rule.name, 5, &mut res.logs);
        }

        if set_service_start_type(rule.name, target_start, true, &mut res.logs) {
            modified += 1;
            if !hard_disable && rule.required_for_store {
                res.logs.push(format!(
                    "[保留] 服务 {} 保持 {} (Start={}) 以确保微软商店可正常下载与更新应用",
                    rule.name,
                    start_type_name(Some(target_start)),
                    target_start
                ));
            } else {
                res.logs.push(format!(
                    "[成功] 服务 {} 已设为 {} (Start={})",
                    rule.name,
                    start_type_name(Some(target_start)),
                    target_start
                ));
            }
        }

        if should_lock && lock_service_key(rule.name, &mut res.logs) {
            res.logs.push(format!("[成功] 已锁定服务 {} 注册表权限，防止系统自动恢复", rule.name));
        }
    }

    // 3. Disable scheduled update triggers
    set_update_scheduled_tasks(false, &mut res.logs);

    // 4. IFEO block popup/remediation/upgrade helpers (never InstallAgent.exe)
    let mut blocked = 0usize;
    for exe in BLOCK_UPDATE_PROCESSES {
        let key_path = format!("{IFEO_BASE_PATH}{exe}");
        match RegKey::create(HKEY_LOCAL_MACHINE, &key_path, KEY_SET_VALUE)
            .and_then(|k| k.set_string("Debugger", OsStr::new(BENIGN_STUB)))
        {
            Ok(()) => blocked += 1,
            Err(err) => res.logs.push(format!("[警告] 设置进程拦截 {exe} 失败: {err}")),
        }
    }
    res.logs.push(format!("[成功] 已设置 {blocked} 个系统更新触发/弹窗进程拦截 (IFEO)"));

    // 5. Group Policy: disable auto-download/auto-restart (AUOptions=2 avoids breaking Store)
    match RegKey::create(HKEY_LOCAL_MACHINE, AU_POLICY_PATH, KEY_SET_VALUE) {
        Ok(k) => {
            let _ = k.set_dword("NoAutoUpdate", 1);
            let _ = k.set_dword("AUOptions", if hard_disable { 1 } else { 2 });
            res.logs.push("[成功] 已写入禁止自动下载与重启策略 (NoAutoUpdate=1)".into());
        }
        Err(err) => res.logs.push(format!("[警告] 写入更新组策略失败: {err}")),
    }

    // 6. Optional tray update icon hiding
    if opts.hide_tray_icon {
        set_tray_icon_visibility(false, &mut res.logs);
    }

    res.success = modified > 0 || pause_ok;
    res.message = if hard_disable {
        "Windows 自动更新底层服务已彻底禁用并锁定（将影响微软商店更新应用，需用商店时请先点启用更新）。".into()
    } else {
        "Windows 系统更新已暂停至 2099 年并关闭后台触发（wuauserv/dosvc/InstallService 已保留手动，微软商店可正常下载与更新应用）。".into()
    };
    res
}

fn restore_updates_core(is_repair: bool) -> OpResult {
    let mut res = OpResult::new();
    let mut restored = 0usize;

    // 1. Clear 2099 pause keys
    let _ = set_pause_updates_until_2099(false, &mut res.logs);

    // 2. Unlock and restore all update & store services
    for rule in UPDATE_SERVICES {
        if !service_key_exists(rule.name) {
            res.logs.push(format!("[跳过] 未找到服务 {}", rule.name));
            continue;
        }
        let _ = unlock_service_key(rule.name, &mut res.logs);
        if set_service_start_type(rule.name, rule.enable_start, true, &mut res.logs) {
            restored += 1;
            res.logs.push(format!("[成功] 已解锁并恢复服务 {} (Start={})", rule.name, rule.enable_start));
        }
    }

    if is_repair {
        verify_and_fix_wuauserv_image_path(&mut res.logs);
    }

    let cleaned = clean_ifeo_list(BLOCK_UPDATE_PROCESSES) + clean_ifeo_list(LEGACY_CLEANUP_IFEO_PROCESSES);
    res.logs.push(format!("[成功] 已清理 {cleaned} 个更新进程拦截项"));

    if let Ok(k) = RegKey::open(HKEY_LOCAL_MACHINE, AU_POLICY_PATH, KEY_SET_VALUE) {
        let _ = k.delete_value("NoAutoUpdate");
        let _ = k.delete_value("AUOptions");
        res.logs.push("[成功] 已清理自动更新禁用组策略".into());
    }

    set_tray_icon_visibility(true, &mut res.logs);
    set_update_scheduled_tasks(true, &mut res.logs);
    let _ = try_start_service("wuauserv", 8, &mut res.logs);

    res.success = restored > 0;
    res.message = if is_repair {
        "Windows 更新服务与相关配置已完成全面修复。".into()
    } else {
        "Windows 自动更新（及微软商店安装服务）已恢复启用。".into()
    };
    res
}

pub fn enable_updates() -> OpResult {
    restore_updates_core(false)
}

pub fn repair_updates() -> OpResult {
    restore_updates_core(true)
}

pub fn set_smart_app_control(target_value: u32) -> OpResult {
    let mut res = OpResult::new();
    let current = Guard::read();
    if !current.sac_supported {
        res.message = "当前系统不包含智能应用控制策略项，已跳过修改。".into();
        res.logs.push(format!("[跳过] {}", res.message));
        return res;
    }

    let label = match target_value {
        0 => "关闭 (0)",
        2 => "评估模式 (2)",
        _ => "开启 (1)",
    };

    let mut written = false;
    let mut last_err = String::new();

    match TrustedInstallerScope::enter() {
        Ok(_scope) => {
            match RegKey::open(HKEY_LOCAL_MACHINE, CI_POLICY_PATH, KEY_SET_VALUE)
                .and_then(|k| k.set_dword(SAC_VALUE_NAME, target_value))
            {
                Ok(()) => written = true,
                Err(err) => last_err = err.to_string(),
            }
        }
        Err(err) => last_err = err.to_string(),
    }

    if !written {
        match RegKey::open(HKEY_LOCAL_MACHINE, CI_POLICY_PATH, KEY_SET_VALUE)
            .and_then(|k| k.set_dword(SAC_VALUE_NAME, target_value))
        {
            Ok(()) => written = true,
            Err(err) => last_err = err.to_string(),
        }
    }

    if written {
        res.success = true;
        res.reboot_recommended = true;
        res.message = format!("已将智能应用控制设为 {label}，请重启电脑使更改生效。");
        res.logs.push(format!("[成功] {}", res.message));
    } else {
        res.message = "修改智能应用控制失败（可能受系统篡改保护或安全策略限制，建议点「打开系统设置」手动调整）。".into();
        res.logs.push(if last_err.is_empty() {
            format!("[失败] {}", res.message)
        } else {
            format!("[失败] {} 原因: {last_err}", res.message)
        });
    }
    res
}

pub fn restore_all_defaults() -> OpResult {
    let mut res = OpResult::new();
    res.logs.push("[执行] 开始一键恢复系统默认配置...".into());
    let wu = repair_updates();
    res.logs.extend(wu.logs);
    let def = enable_defender();
    res.logs.extend(def.logs);
    res.success = wu.success || def.success;
    res.reboot_recommended = def.reboot_recommended;
    res.message = if def.reboot_recommended {
        "已完成默认配置恢复。\n\n因 Defender 内核驱动需随开机引导加载，建议重启电脑以完全生效。".into()
    } else {
        "已完成默认配置恢复。".into()
    };
    res.logs.push("[完成] 一键恢复完成。".into());
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard_acl::{parse_sc_start_type, service_key_path};

    #[test]
    fn sc_start_type_handles_spacing_and_ignores_error_codes() {
        assert_eq!(parse_sc_start_type("SERVICE_NAME: test\r\n  TYPE: 20\r\n START_TYPE   :   4   DISABLED"), Some(4));
        assert_eq!(parse_sc_start_type(" start_type : 2 AUTO_START"), Some(2));
        assert_eq!(parse_sc_start_type("[SC] OpenService FAILED 5:\r\nAccess is denied."), None);
        assert_eq!(parse_sc_start_type(" START_TYPE: 42"), None);
    }

    #[test]
    fn update_task_matching_covers_wu_orchestrator_and_waasmedic() {
        assert!(is_target_update_task(r"\Microsoft\Windows\WindowsUpdate\Scheduled Start"));
        assert!(is_target_update_task(r"\microsoft\windows\updateorchestrator\Schedule Scan"));
        assert!(is_target_update_task(r"\Microsoft\Windows\WaaSMedic\PerformRemediation"));
        assert!(!is_target_update_task(r"\Microsoft\Windows\Defender\Windows Defender Scheduled Scan"));
        assert!(!is_target_update_task(r"\GoogleUpdateTaskMachineCore"));
    }

    #[test]
    fn store_required_services_stay_manual_in_safe_pause_mode() {
        for name in ["wuauserv", "dosvc", "BITS", "InstallService"] {
            let rule = UPDATE_SERVICES.iter().find(|r| r.name == name).expect("service rule exists");
            assert!(rule.required_for_store);
            assert_eq!(rule.safe_pause_start, 3, "{name} must stay manual in safe pause mode");
            assert!(!rule.lock_in_safe_pause, "{name} must not be ACL locked in safe pause mode");
        }
        for name in ["WaaSMedicSvc", "UsoSvc"] {
            let rule = UPDATE_SERVICES.iter().find(|r| r.name == name).expect("service rule exists");
            assert_eq!(rule.safe_pause_start, 4);
            assert!(rule.lock_in_safe_pause);
        }
        assert!(!BLOCK_UPDATE_PROCESSES.iter().any(|p| p.eq_ignore_ascii_case("InstallAgent.exe")));
        assert_eq!(parse_pause_expiry_year("2099-12-31T23:59:59Z"), Some(2099));
        assert_eq!(service_key_path("wuauserv"), r"SYSTEM\CurrentControlSet\Services\wuauserv");
    }
}
