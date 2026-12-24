use std::{
    collections::{HashMap, HashSet, VecDeque},
    env, io,
    mem::size_of,
    path::Path,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::*,
    System::{Diagnostics::ToolHelp::*, ProcessStatus::*, Threading::*},
    UI::WindowsAndMessaging::*,
};

use crate::{config::{self, App, Config}, win::{self, Handle}};

const PROTECTED: [&str; 33] = [
    "explorer.exe", "svchost.exe", "csrss.exe", "smss.exe", "wininit.exe", "winlogon.exe",
    "services.exe", "lsass.exe", "dwm.exe", "taskhostw.exe", "sihost.exe", "ctfmon.exe",
    "runtimebroker.exe", "applicationframehost.exe", "shellexperiencehost.exe",
    "startmenuexperiencehost.exe", "searchhost.exe", "textinputhost.exe", "systemsettings.exe",
    "conhost.exe", "cmd.exe", "powershell.exe", "pwsh.exe", "msiexec.exe", "rundll32.exe",
    "regsvr32.exe", "dllhost.exe", "wmiprvse.exe", "taskmgr.exe", "autoecocontrol.exe",
    "jiahaotoolbox.exe", "openconsole.exe", "windowsterminal.exe",
];

fn protected(exe: &str) -> bool {
    const SECURITY: &[&str] = &[
        "msmpeng.exe", "mpcmdrun.exe", "mpdefendercoreservice.exe", "nissrv.exe", "mssense.exe",
        "securityhealthservice.exe", "securityhealthsystray.exe", "trustedinstaller.exe",
        "tiworker.exe", "mousocoreworker.exe",
    ];
    PROTECTED.iter().chain(SECURITY).any(|name| name.eq_ignore_ascii_case(exe))
}

pub fn is_protected_exe(exe: &str) -> bool {
    protected(exe)
}

/// Returns true ONLY when `dir` is an absolute path on an online drive that no longer exists on disk.
/// Protects unplugged external drives and non-admin WindowsApps/MSIX read restrictions from false positives.
pub fn is_uninstalled_dir(dir: &str) -> bool {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = normalize(trimmed);
    let path = Path::new(&normalized);
    if !path.is_absolute() {
        return false;
    }
    // Check drive root exists first (never prune apps on unplugged removable/external drives)
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
        let drive_root = &normalized[..3];
        if !Path::new(drive_root).is_dir() {
            return false;
        }
    }
    if let Some((pkg, pub_id)) = msix_package_family(&normalized) {
        if path.exists() {
            return false;
        }
        // Store apps change version folder names on update; only treat as uninstalled if we can read
        // WindowsApps and confirm zero folders match this package family.
        let lower = normalized.to_lowercase();
        let Some(idx) = lower.find(r"\windowsapps\") else { return false; };
        let wa_root = &normalized[..idx + r"\windowsapps\".len()];
        let Ok(entries) = std::fs::read_dir(wa_root) else { return false; };
        let still_installed = entries.flatten().any(|e| {
            msix_package_family(&e.path().to_string_lossy())
                .is_some_and(|(p, pub2)| p == pkg && pub2 == pub_id)
        });
        return !still_installed;
    }
    !path.exists()
}

pub fn normalize(dir: &str) -> String {
    let dir = dir.trim().replace('/', "\\");
    if dir.is_empty() { String::new() } else { format!("{}\\", dir.trim_end_matches('\\')) }
}

fn path_key(path: &str) -> String {
    let path = path.replace('/', "\\");
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}").to_lowercase();
    }
    path.strip_prefix(r"\\?\").unwrap_or(&path).to_lowercase()
}

/// Extracts (package_name, publisher_id) for MSIX/UWP apps under WindowsApps so app upgrades
/// (version folder changes like OpenAI.Codex_26.1212... -> OpenAI.Codex_26.1215...) keep matching.
pub fn msix_package_family(path: &str) -> Option<(String, String)> {
    let key = path_key(path);
    let marker = r"\windowsapps\";
    let idx = key.find(marker)?;
    let rest = &key[idx + marker.len()..];
    let folder = rest.split('\\').next()?.trim();
    if folder.is_empty() {
        return None;
    }
    let (prefix, pub_id) = folder.rsplit_once("__")?;
    if pub_id.is_empty() {
        return None;
    }
    let pkg_name = prefix.split('_').next()?;
    if pkg_name.is_empty() {
        return None;
    }
    Some((pkg_name.to_owned(), pub_id.to_owned()))
}

pub fn same_install_scope(dir_a: &str, dir_b: &str) -> bool {
    if dir_a.is_empty() || dir_b.is_empty() {
        return false;
    }
    if path_key(&normalize(dir_a)) == path_key(&normalize(dir_b)) {
        return true;
    }
    match (msix_package_family(dir_a), msix_package_family(dir_b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn within(path: &str, dir: &str) -> bool {
    if dir.is_empty() || path.is_empty() {
        return false;
    }
    if path_key(path).starts_with(&path_key(&normalize(dir))) {
        return true;
    }
    match (msix_package_family(path), msix_package_family(dir)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn windows_root() -> String {
    env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())
}

fn os_path(path: &str) -> bool {
    within(path, &windows_root())
        || env::var("ProgramData").is_ok_and(|root| within(path, &format!(r"{root}\Microsoft\Windows Defender")))
        || env::var("ProgramFiles").is_ok_and(|root| within(path, &format!(r"{root}\Windows Defender")))
}

pub fn safe_directory(dir: &str) -> bool {
    let dir = normalize(dir);
    let path = Path::new(&dir);
    if dir.len() <= 4 || !path.is_absolute() || os_path(&dir)
        || dir.starts_with(r"\\.\")
        || dir.split('\\').any(|part| {
            let lower = part.to_ascii_lowercase();
            matches!(lower.as_str(), "." | ".." | "temp" | "tmp" | "cache" | "caches")
                || lower.starts_with("scoped_dir")
        })
        || !path.components().any(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return false;
    }
    let mut bases: Vec<String> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA", "APPDATA", "USERPROFILE", "SystemDrive", "ProgramData"]
        .into_iter().filter_map(|name| env::var(name).ok()).collect();
    if let Ok(local) = env::var("LOCALAPPDATA") { bases.push(format!(r"{local}\Programs")); }
    if let Ok(profile) = env::var("USERPROFILE") { bases.push(format!(r"{profile}\Desktop")); }
    !bases.into_iter().any(|root| path_key(&normalize(&root)) == path_key(&dir))
}

pub fn derive_root(exe: &str) -> String {
    let exe = exe.trim().replace('/', "\\");
    // Unify MSIX/WindowsApps deep subpaths (e.g. plugins/extension-host) to the package root folder
    let lower_exe = exe.to_lowercase();
    if let Some(idx) = lower_exe.find(r"\windowsapps\") {
        let rest = &exe[idx + r"\windowsapps\".len()..];
        if let Some(pkg_folder) = rest.split('\\').next().filter(|s| !s.is_empty() && s.contains("__")) {
            let root = format!("{}{}", &exe[..idx + r"\windowsapps\".len()], pkg_folder);
            if safe_directory(&root) {
                return normalize(&root);
            }
        }
    }
    let Some(parent) = Path::new(&exe).parent() else { return String::new(); };
    let Some(leaf) = parent.file_name().and_then(|part| part.to_str()) else { return String::new(); };
    let lower = leaf.to_ascii_lowercase();
    if (lower.starts_with("app-") || matches!(lower.as_str(), "bin" | "current")
        || (leaf.starts_with(|c: char| c.is_numeric()) && leaf.contains('.')))
        && let Some(root) = parent.parent().and_then(|path| path.to_str()).filter(|path| safe_directory(path))
    {
        return normalize(root);
    }
    parent.to_str().filter(|path| safe_directory(path)).map(normalize).unwrap_or_default()
}

fn priority(name: &str) -> u32 {
    match name.to_ascii_lowercase().as_str() {
        "idle" => IDLE_PRIORITY_CLASS,
        "normal" => NORMAL_PRIORITY_CLASS,
        _ => BELOW_NORMAL_PRIORITY_CLASS,
    }
}

pub fn priority_text(raw: u32) -> &'static str {
    match raw {
        IDLE_PRIORITY_CLASS => "低",
        BELOW_NORMAL_PRIORITY_CLASS => "低于正常",
        NORMAL_PRIORITY_CLASS => "正常",
        ABOVE_NORMAL_PRIORITY_CLASS => "高于正常",
        HIGH_PRIORITY_CLASS => "高",
        REALTIME_PRIORITY_CLASS => "实时",
        _ => "未知",
    }
}

#[derive(Clone, Default)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub creation: u64,
    pub exe: String,
    pub path: String,
    pub mb: Option<f64>,
    pub eco: Option<bool>,
    pub priority: u32,
}

fn creation(handle: HANDLE) -> Option<u64> {
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    (unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) } != 0)
        .then_some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
        .filter(|&v| v != 0)
}

fn power(handle: HANDLE) -> Option<PROCESS_POWER_THROTTLING_STATE> {
    let mut state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: 0, StateMask: 0,
    };
    let ok = unsafe { GetProcessInformation(handle, ProcessPowerThrottling,
        (&mut state as *mut PROCESS_POWER_THROTTLING_STATE).cast(), size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32) };
    (ok != 0).then_some(state)
}

fn set_power(handle: HANDLE, mut state: PROCESS_POWER_THROTTLING_STATE) -> bool {
    unsafe { SetProcessInformation(handle, ProcessPowerThrottling,
        (&mut state as *mut PROCESS_POWER_THROTTLING_STATE).cast(), size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32) != 0 }
}

fn working_set(handle: HANDLE) -> Option<f64> {
    let mut memory = PROCESS_MEMORY_COUNTERS::default();
    memory.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    (unsafe { K32GetProcessMemoryInfo(handle, &mut memory, memory.cb) } != 0)
        .then_some(memory.WorkingSetSize as f64 / 1_048_576.0)
}

fn open(pid: u32, rights: u32) -> Option<Handle> {
    Handle::new(unsafe { OpenProcess(rights, 0, pid) })
}

fn eligible(process: &Process) -> bool {
    !protected(&process.exe) && process.creation != 0 && !process.path.is_empty() && !os_path(&process.path)
}

fn snapshot_with_cache(
    collect_metrics: bool,
    mut cache: Option<&mut HashMap<u32, (u32, String, String, u64)>>,
    tracked_dirs: &[String],
) -> io::Result<Vec<Process>> {
    unsafe {
        let handle = Handle::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0))
            .ok_or_else(io::Error::last_os_error)?;
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(handle.0, &mut entry) == 0 { return Err(io::Error::last_os_error()); }
        let mut result = Vec::new();
        let mut seen_pids = HashSet::new();
        let current = GetCurrentProcessId();
        let mut path_buf = vec![0u16; 4096];
        loop {
            let pid = entry.th32ProcessID;
            if pid > 4 && pid != current {
                seen_pids.insert(pid);
                let parent = entry.th32ParentProcessID;
                let exe = win::from_wide(&entry.szExeFile).to_string_lossy().into_owned();
                let mut process = Process {
                    pid, parent, exe,
                    ..Process::default()
                };
                if !protected(&process.exe) {
                    let cached_unrelated = if !collect_metrics {
                        cache.as_deref().and_then(|c| c.get(&pid)).and_then(|(cp, cexe, cpath, ctime)| {
                            if *cp == parent && cexe.eq_ignore_ascii_case(&process.exe)
                                && !tracked_dirs.iter().any(|d| within(cpath, d))
                            {
                                Some((cpath.clone(), *ctime))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };
                    if let Some((cpath, ctime)) = cached_unrelated {
                        process.path = cpath;
                        process.creation = ctime;
                    } else if let Some(handle) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
                        let mut size = path_buf.len() as u32;
                        if QueryFullProcessImageNameW(handle.0, 0, path_buf.as_mut_ptr(), &mut size) != 0 {
                            process.path = String::from_utf16_lossy(&path_buf[..size as usize]);
                        }
                        if !process.path.is_empty() && !os_path(&process.path) {
                            process.creation = creation(handle.0).unwrap_or_default();
                            if collect_metrics {
                                process.priority = GetPriorityClass(handle.0);
                                process.mb = working_set(handle.0);
                                process.eco = power(handle.0).map(|state| state.controlled_eco());
                            }
                        }
                        if let Some(c) = cache.as_deref_mut() {
                            c.insert(pid, (parent, process.exe.clone(), process.path.clone(), process.creation));
                        }
                    }
                }
                result.push(process);
            }
            if Process32NextW(handle.0, &mut entry) == 0 {
                let error = GetLastError();
                if error != ERROR_NO_MORE_FILES { return Err(io::Error::from_raw_os_error(error as i32)); }
                if let Some(c) = cache {
                    c.retain(|pid, _| seen_pids.contains(pid));
                }
                return Ok(result);
            }
        }
    }
}

fn snapshot(collect_metrics: bool) -> io::Result<Vec<Process>> {
    snapshot_with_cache(collect_metrics, None, &[])
}

pub fn is_os_or_protected_exe_path(exe: &str, path: &str) -> bool {
    protected(exe) || os_path(path)
}

trait PowerState {
    fn controlled_eco(&self) -> bool;
}
impl PowerState for PROCESS_POWER_THROTTLING_STATE {
    fn controlled_eco(&self) -> bool {
        self.ControlMask & self.StateMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED != 0
    }
}

#[derive(Clone)]
pub struct Match {
    pub process: Process,
    pub source: &'static str,
}

fn verified(parent: &Process, child: &Process) -> bool {
    child.parent == parent.pid && child.pid != parent.pid
        && parent.creation > 0 && child.creation >= parent.creation
}

fn tree_matches(app: &App, root: &str, snapshot: &[Process], claimed: &HashSet<u32>) -> Vec<Match> {
    let candidates: Vec<_> = snapshot.iter().filter(|p| !claimed.contains(&p.pid) && eligible(p)).collect();
    let mut found = HashMap::new();
    let mut children: HashMap<u32, Vec<&Process>> = HashMap::new();
    let mut queue = VecDeque::new();
    for &p in &candidates {
        children.entry(p.parent).or_default().push(p);
        let known = app.primary_exe.eq_ignore_ascii_case(&p.exe) || config::contains_exe(&app.known_exes, &p.exe);
        let source = if !root.is_empty() {
            if within(&p.path, root) {
                Some(if known { "主程序/同目录" } else { "同目录衍生" })
            } else {
                None
            }
        } else if known {
            Some("主程序/精确名")
        } else {
            None
        };
        if let Some(src) = source {
            found.insert(p.pid, src);
            queue.push_back(p);
        }
    }
    while let Some(parent) = queue.pop_front() {
        for &child in children.get(&parent.pid).into_iter().flatten() {
            if verified(parent, child) && !found.contains_key(&child.pid) {
                let src = if !root.is_empty() && within(&child.path, root) {
                    "同目录子进程"
                } else {
                    "父子进程树(临时)"
                };
                found.insert(child.pid, src);
                queue.push_back(child);
            }
        }
    }
    candidates.into_iter().filter_map(|process| found.get(&process.pid).map(|&source| Match {
        process: process.clone(), source,
    })).collect()
}

fn match_apps(config: &mut Config, snapshot: &[Process], logs: &mut Vec<String>) -> Vec<Vec<Match>> {
    let mut claimed = HashSet::new();
    let mut output = vec![Vec::new(); config.apps.len()];
    // Enabled apps take ownership before unchecked rows generate their preview.
    let mut order: Vec<_> = (0..config.apps.len()).collect();
    order.sort_by_key(|&index| !config.apps[index].enabled);
    for i in order {
        let app = &mut config.apps[i];
        let mut root = if safe_directory(&app.install_dir) { normalize(&app.install_dir) } else { String::new() };
        if root.is_empty() && app.install_dir.trim().is_empty() {
            let mut roots: Vec<_> = snapshot.iter().filter(|p| {
                !claimed.contains(&p.pid) && eligible(p)
                    && (p.exe.eq_ignore_ascii_case(&app.primary_exe) || config::contains_exe(&app.known_exes, &p.exe))
            }).map(|p| derive_root(&p.path)).filter(|path| !path.is_empty()).collect();
            roots.sort_by_key(|path| path_key(path));
            roots.dedup_by(|a, b| path_key(a) == path_key(b));
            if roots.len() == 1 {
                root = roots.pop().unwrap();
                app.install_dir.clone_from(&root);
                logs.push(format!("[自动学习目录] {} → {root}", app.display_name));
            }
        }
        let matches = tree_matches(app, &root, snapshot, &claimed);
        for item in &matches {
            claimed.insert(item.process.pid);
            if !root.is_empty() && within(&item.process.path, &root) {
                // If an MSIX/WindowsApps package updated to a newer version folder, auto-refresh install_dir
                if msix_package_family(&root).is_some()
                    && !path_key(&item.process.path).starts_with(&path_key(&normalize(&root)))
                {
                    let fresh_root = derive_root(&item.process.path);
                    if !fresh_root.is_empty() && same_install_scope(&fresh_root, &root) {
                        app.install_dir = fresh_root.clone();
                        root = fresh_root;
                        logs.push(format!("[自动更新商店目录] {} → {root}", app.display_name));
                    }
                }
                if !config::contains_exe(&app.known_exes, &item.process.exe) {
                    app.known_exes.push(item.process.exe.clone());
                    logs.push(format!("[同目录学习] {} → {}", app.display_name, item.process.exe));
                }
            }
        }
        output[i] = matches;
    }
    output
}

fn foreground(snapshot: &[Process], matches: &[Vec<Match>], mut pid: u32) -> Option<usize> {
    let by_pid: HashMap<_, _> = snapshot.iter().map(|p| (p.pid, p)).collect();
    let tracked: HashMap<_, _> = matches.iter().enumerate()
        .flat_map(|(i, matches)| matches.iter().map(move |p| (p.process.pid, i))).collect();
    for hop in 0..=6 {
        if let Some(&app) = tracked.get(&pid) { return Some(app); }
        if hop == 6 { break; }
        let child = by_pid.get(&pid)?;
        let parent = by_pid.get(&child.parent)?;
        if !verified(parent, child) { break; }
        pid = child.parent;
    }
    None
}

fn foreground_pid() -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
    pid
}

struct Original {
    handle: Handle,
    app: String,
    process: Process,
    priority: Option<u32>,
    power: Option<PROCESS_POWER_THROTTLING_STATE>,
}

impl Original {
    fn live(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle.0, 0) == WAIT_TIMEOUT }
    }
}

#[derive(Default)]
pub struct RestoreResult {
    pub restored: usize,
    pub unmanaged: usize,
    pub exited: usize,
    pub failures: Vec<String>,
}
impl RestoreResult {
    pub fn summary(&self) -> String {
        let message = format!("精准还原：恢复 {} 个 · 未修改 {} 个 · 已退出或复用 {} 个 · 失败 {} 个",
            self.restored, self.unmanaged, self.exited, self.failures.len());
        if self.failures.is_empty() { message } else { format!("{message}\n{}", self.failures.join("\n")) }
    }
}

#[derive(Default)]
pub struct Eco {
    originals: HashMap<u32, Original>,
    last_foreground: HashMap<String, Instant>,
    last_trim: HashMap<u32, (u64, Instant)>,
    denied_pids: HashMap<u32, u64>,
    // Cache (parent_pid, exe, path, creation) for unrelated background PIDs to avoid 150+ OpenProcess calls every 4s
    path_cache: HashMap<u32, (u32, String, String, u64)>,
    pub matches: Vec<Vec<Match>>,
    pub foreground: Option<usize>,
}

impl Eco {
    pub fn clear_denied_cache(&mut self) {
        self.denied_pids.clear();
    }

    pub fn managed(&self, p: &Process) -> bool {
        self.originals.get(&p.pid).is_some_and(|o| o.process.creation == p.creation && o.live())
    }

    pub fn is_foreground_relevant(&self) -> bool {
        if self.foreground.is_some() {
            return true;
        }
        let pid = foreground_pid();
        if pid <= 4 {
            return false;
        }
        self.matches.iter().flatten().any(|m| m.process.pid == pid)
            || self.originals.contains_key(&pid)
    }

    pub fn refresh(&mut self, config: &Config) -> io::Result<()> {
        let snapshot = snapshot(false)?;
        let mut view = config.clone();
        self.matches = match_apps(&mut view, &snapshot, &mut Vec::new());
        for item in self.matches.iter_mut().flatten() {
            if let Some(original) = self.originals.get(&item.process.pid) {
                item.process.eco = power(original.handle.0).map(|value| value.controlled_eco());
                item.process.priority = unsafe { GetPriorityClass(original.handle.0) };
                item.process.mb = working_set(original.handle.0);
            } else if let Some(handle) = open(item.process.pid, PROCESS_QUERY_LIMITED_INFORMATION)
                && creation(handle.0) == Some(item.process.creation)
            {
                item.process.eco = power(handle.0).map(|value| value.controlled_eco());
                item.process.priority = unsafe { GetPriorityClass(handle.0) };
                item.process.mb = working_set(handle.0);
            }
        }
        self.foreground = foreground(&snapshot, &self.matches, foreground_pid());
        self.originals.retain(|_, original| original.live());
        self.last_trim.retain(|pid, (created, _)| snapshot.iter().any(|p| p.pid == *pid && p.creation == *created));
        self.denied_pids.retain(|pid, created| snapshot.iter().any(|p| p.pid == *pid && p.creation == *created));
        Ok(())
    }

    pub fn apply(&mut self, config: &mut Config, only: Option<usize>, trim: bool, collect_ui_metrics: bool) -> io::Result<Vec<String>> {
        let tracked_dirs: Vec<String> = config
            .apps
            .iter()
            .filter(|a| a.enabled && !a.install_dir.is_empty())
            .map(|a| a.install_dir.clone())
            .collect();
        let snapshot = snapshot_with_cache(false, Some(&mut self.path_cache), &tracked_dirs)?;
        let mut logs = Vec::new();
        let mut matches = match_apps(config, &snapshot, &mut logs);
        self.foreground = foreground(&snapshot, &matches, foreground_pid());
        self.originals.retain(|_, original| original.live());
        let now = Instant::now();
        self.last_trim.retain(|pid, (created, _)| snapshot.iter().any(|p| p.pid == *pid && p.creation == *created));
        self.denied_pids.retain(|pid, created| snapshot.iter().any(|p| p.pid == *pid && p.creation == *created));
        self.last_foreground.retain(|id, _| config.apps.iter().any(|app| app.id == *id));

        let settings = (priority(&config.priority_class), config.enable_efficiency_mode);
        let is_admin = win::elevated();
        let mut applied = 0;
        let mut trimmed = 0;
        for (i, (app, processes)) in config.apps.iter().zip(&mut matches).enumerate() {
            let last = self.last_foreground.entry(app.id.clone()).or_insert(now);
            let is_foreground = self.foreground == Some(i);
            if is_foreground { *last = now; }
            let allow_trim = trim && config.enable_idle_memory_trim && !is_foreground
                && last.elapsed() >= Duration::from_secs(config.idle_trim_delay_seconds as u64);
            if is_foreground && config.enable_foreground_exemption {
                let restored = self.restore(Some(&app.id), processes);
                if restored.restored > 0 || !restored.failures.is_empty() {
                    logs.push(format!("[前台豁免] {} · {}", app.display_name, restored.summary()));
                }
                continue;
            }
            if !app.enabled || only.is_some_and(|index| index != i) { continue; }
            for item in processes.iter_mut() {
                let p = &mut item.process;
                if self.denied_pids.get(&p.pid) == Some(&p.creation) {
                    continue;
                }
                match self.apply_process(app, p, settings) {
                    Ok(true) => applied += 1,
                    Ok(false) => {}
                    Err(error) => {
                        if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                            self.denied_pids.insert(p.pid, p.creation);
                            let hint = if is_admin {
                                "受系统内核/PPL 保护，已自动跳过"
                            } else {
                                "权限不足（SYSTEM/受保护进程），请切换管理员模式"
                            };
                            logs.push(format!("{} ({}) 跳过：{hint}", p.exe, p.pid));
                        } else {
                            logs.push(format!("{} ({}) 设置失败：{error}", p.exe, p.pid));
                        }
                        continue;
                    }
                }
                if allow_trim
                    && self.last_trim.get(&p.pid).is_none_or(|(_, last)| last.elapsed()
                        >= Duration::from_secs(config.trim_cooldown_seconds as u64))
                    && let Some(handle) = open(p.pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA)
                    && creation(handle.0) == Some(p.creation)
                {
                    let mb = working_set(handle.0);
                    p.mb = mb;
                    if mb.is_some_and(|v| v >= config.trim_min_working_set_mb) {
                        self.last_trim.insert(p.pid, (p.creation, now));
                        if unsafe { SetProcessWorkingSetSize(handle.0, usize::MAX, usize::MAX) } != 0 { trimmed += 1; }
                    }
                }
            }
        }
        if applied > 0 { logs.push(format!("效率策略已应用到 {applied} 个进程")); }
        if trimmed > 0 { logs.push(format!("后台空闲清理 · {trimmed} 个进程工作集已缩减")); }
        self.matches = matches;
        if collect_ui_metrics {
            for item in self.matches.iter_mut().flatten() {
                if let Some(original) = self.originals.get(&item.process.pid) {
                    item.process.eco = power(original.handle.0).map(|value| value.controlled_eco());
                    item.process.priority = unsafe { GetPriorityClass(original.handle.0) };
                    item.process.mb = working_set(original.handle.0);
                } else if let Some(handle) = open(item.process.pid, PROCESS_QUERY_LIMITED_INFORMATION)
                    && creation(handle.0) == Some(item.process.creation)
                {
                    item.process.eco = power(handle.0).map(|value| value.controlled_eco());
                    item.process.priority = unsafe { GetPriorityClass(handle.0) };
                    item.process.mb = working_set(handle.0);
                }
            }
        }
        Ok(logs)
    }

    fn apply_process(&mut self, app: &App, p: &Process, (priority, eco): (u32, bool)) -> io::Result<bool> {
        use std::collections::hash_map::Entry;
        let entry = self.originals.entry(p.pid);
        let mut pending;
        let original = match entry {
            Entry::Occupied(ref entry) => {
                if entry.get().process.creation != p.creation { return Ok(false); }
                // The occupied case is borrowed separately below.
                pending = None;
                self.originals.get_mut(&p.pid).expect("tracked process")
            }
            Entry::Vacant(_) => {
                let handle = open(p.pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION | PROCESS_SYNCHRONIZE)
                    .ok_or_else(io::Error::last_os_error)?;
                if creation(handle.0) != Some(p.creation) { return Ok(false); }
                pending = Some(Original { handle, app: app.id.clone(), process: p.clone(), priority: None, power: None });
                pending.as_mut().unwrap()
            }
        };
        let handle = original.handle.0;
        let before_priority = unsafe { GetPriorityClass(handle) };
        if before_priority == 0 { return Err(io::Error::last_os_error()); }
        let before_power = if eco || original.power.is_some() {
            Some(power(handle).ok_or_else(io::Error::last_os_error)?)
        } else { None };
        let mut changed = false;
        let mut error = None;
        if let Some(before) = before_power {
            let mut desired = before;
            let bit = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
            if eco {
                desired.ControlMask |= bit;
                desired.StateMask |= bit;
            } else if let Some(saved) = original.power {
                desired.ControlMask = (desired.ControlMask & !bit) | (saved.ControlMask & bit);
                desired.StateMask = (desired.StateMask & !bit) | (saved.StateMask & bit);
            }
            if (before.ControlMask, before.StateMask) != (desired.ControlMask, desired.StateMask) {
                if set_power(handle, desired) {
                    changed = true;
                    original.power.get_or_insert(before);
                } else { error = Some(io::Error::last_os_error()); }
            }
        }
        if before_priority != priority {
            if unsafe { SetPriorityClass(handle, priority) } != 0 {
                changed = true;
                original.priority.get_or_insert(before_priority);
            } else { error = Some(io::Error::last_os_error()); }
        }
        if changed && let Some(original) = pending { self.originals.insert(p.pid, original); }
        error.map_or(Ok(changed), Err)
    }

    pub fn restore(&mut self, only: Option<&str>, matches: &[Match]) -> RestoreResult {
        let mut result = RestoreResult {
            unmanaged: matches.iter().filter(|item| !self.managed(&item.process)).count(),
            ..RestoreResult::default()
        };
        self.originals.retain(|_, original| {
            if only.is_some_and(|app| app != original.app) { return true; }
            if !original.live() || creation(original.handle.0).is_some_and(|time| time != original.process.creation) {
                result.exited += 1;
                return false;
            }

            let mut failures = Vec::new();
            if let Some(saved) = original.power {
                if set_power(original.handle.0, saved) { original.power = None; }
                else { failures.push(format!("EcoQoS {}", io::Error::last_os_error())); }
            }
            if let Some(saved) = original.priority {
                if unsafe { SetPriorityClass(original.handle.0, saved) } != 0 { original.priority = None; }
                else { failures.push(format!("优先级 {}", io::Error::last_os_error())); }
            }
            if failures.is_empty() {
                result.restored += 1;
                false
            } else {
                result.failures.push(format!("{} ({}) · {}", original.process.exe, original.process.pid, failures.join("，")));
                true
            }
        });
        result
    }
}

pub struct Candidate {
    pub app: App,
    pub path: String,
    pub title: String,
    pub total_mb: f64,
    pub processes: Vec<Match>,
}

pub fn app_for_path(path: &Path) -> io::Result<App> {
    let path = path.to_str().ok_or_else(|| io::Error::other("程序路径包含无效字符"))?;
    let exe = Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or_default();
    if protected(exe) || os_path(path) || !exe.to_ascii_lowercase().ends_with(".exe") {
        return Err(io::Error::other("请选择非系统保护的桌面应用程序 (.exe)"));
    }
    let root = derive_root(path);
    Ok(App::new(win::friendly_name(path, exe), exe.into(), root))
}

unsafe extern "system" fn window_title(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
    unsafe {
        if IsWindowVisible(hwnd) == 0 { return 1; }
        let length = GetWindowTextLengthW(hwnd);
        if length == 0 { return 1; }
        let mut title = vec![0; length as usize + 1];
        let mut pid = 0;
        if GetWindowTextW(hwnd, title.as_mut_ptr(), length + 1) > 0
            && GetWindowThreadProcessId(hwnd, &mut pid) != 0
        {
            let text = win::from_wide(&title).to_string_lossy().trim().to_owned();
            if !text.is_empty() {
                let titles = &mut *(data as *mut HashMap<u32, String>);
                titles.entry(pid)
                    .and_modify(|existing| if text.len() > existing.len() { *existing = text.clone(); })
                    .or_insert(text);
            }
        }
    }
    1
}

fn is_common_shared(path: &str) -> bool {
    env::var("CommonProgramFiles")
        .is_ok_and(|root| within(path, &format!(r"{root}\microsoft shared")))
}

fn scan_running_from(snapshot: &[Process], titles: &HashMap<u32, String>) -> Vec<Candidate> {
    let mut seeds: Vec<&Process> = snapshot
        .iter()
        .filter(|p| eligible(p) && !is_common_shared(&p.path))
        .collect();
    seeds.sort_by_key(|p| {
        (
            !titles.contains_key(&p.pid),
            p.path.matches('\\').count(),
            p.pid,
        )
    });

    let mut children: HashMap<u32, Vec<&Process>> = HashMap::new();
    for p in snapshot {
        if eligible(p) {
            children.entry(p.parent).or_default().push(p);
        }
    }

    let mut claimed = HashSet::new();
    let mut group_keys = HashSet::new();
    let mut candidates = Vec::new();

    for seed in seeds {
        if claimed.contains(&seed.pid) {
            continue;
        }
        let install_dir = derive_root(&seed.path);
        let group_key = if !install_dir.is_empty() {
            path_key(&install_dir)
        } else {
            path_key(&seed.path)
        };
        if !group_keys.insert(group_key) {
            continue;
        }

        // Collect all processes belonging to this application (same install_dir, or exact same exe path when in shared dir like Desktop)
        let mut found: HashMap<u32, &'static str> = HashMap::new();
        let mut queue = VecDeque::new();
        for p in snapshot {
            if claimed.contains(&p.pid) || !eligible(p) {
                continue;
            }
            let same_app = if !install_dir.is_empty() {
                within(&p.path, &install_dir)
            } else {
                path_key(&p.path) == path_key(&seed.path)
            };
            if same_app {
                found.insert(p.pid, if install_dir.is_empty() { "主程序(单文件)" } else { "同目录" });
                queue.push_back(p);
            }
        }
        while let Some(parent) = queue.pop_front() {
            for &child in children.get(&parent.pid).into_iter().flatten() {
                if !claimed.contains(&child.pid)
                    && verified(parent, child)
                    && !found.contains_key(&child.pid)
                {
                    let src = if !install_dir.is_empty() && within(&child.path, &install_dir) {
                        "同目录子进程"
                    } else {
                        "父子进程树(临时)"
                    };
                    found.insert(child.pid, src);
                    queue.push_back(child);
                }
            }
        }

        let mut processes: Vec<Match> = snapshot
            .iter()
            .filter_map(|p| found.get(&p.pid).map(|&source| Match { process: p.clone(), source }))
            .collect();
        if processes.is_empty() {
            continue;
        }
        for item in &processes {
            claimed.insert(item.process.pid);
        }

        // Choose best primary process: prefer one with visible window, then largest working set
        let mut best_primary = seed;
        let mut best_title = titles.get(&seed.pid).cloned().unwrap_or_default();
        let mut total_mb = 0.0;
        let mut known_exes = Vec::new();
        for item in &processes {
            let p = &item.process;
            total_mb += p.mb.unwrap_or(0.0);
            let in_trusted = if install_dir.is_empty() {
                path_key(&p.path) == path_key(&seed.path)
            } else {
                within(&p.path, &install_dir)
            };
            if in_trusted && !config::contains_exe(&known_exes, &p.exe) {
                known_exes.push(p.exe.clone());
            }
            if best_title.is_empty() {
                if let Some(t) = titles.get(&p.pid) {
                    best_title = t.clone();
                    best_primary = p;
                } else if p.mb.unwrap_or(0.0) > best_primary.mb.unwrap_or(0.0) && in_trusted {
                    best_primary = p;
                }
            }
        }
        if !config::contains_exe(&known_exes, &best_primary.exe) {
            known_exes.insert(0, best_primary.exe.clone());
        }

        let primary_path = best_primary.path.clone();
        let mut app = App::new(
            win::friendly_name(&primary_path, &best_primary.exe),
            best_primary.exe.clone(),
            install_dir,
        );
        app.known_exes = known_exes;

        processes.sort_by_key(|m| m.process.pid);
        candidates.push(Candidate {
            app,
            path: primary_path,
            title: best_title,
            total_mb,
            processes,
        });
    }

    candidates.sort_by(|a, b| {
        let a_win = !a.title.is_empty();
        let b_win = !b.title.is_empty();
        b_win
            .cmp(&a_win)
            .then_with(|| b.total_mb.total_cmp(&a.total_mb))
            .then_with(|| a.app.display_name.to_lowercase().cmp(&b.app.display_name.to_lowercase()))
    });
    candidates
}

pub fn scan_running() -> io::Result<Vec<Candidate>> {
    let snapshot = snapshot(true)?;
    let mut titles: HashMap<u32, String> = HashMap::new();
    unsafe { EnumWindows(Some(window_title), (&mut titles as *mut HashMap<u32, String>) as LPARAM) };
    Ok(scan_running_from(&snapshot, &titles))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_normalization_and_version_parent() {
        assert_eq!(normalize(r"  D:/Apps/Client/ "), "D:\\Apps\\Client\\");
        for version in ["app-1.2", "bin", "current", "2.5.1"] {
            assert_eq!(derive_root(&format!(r"D:\Apps\Client\{version}\client.exe")), "D:\\Apps\\Client\\");
        }
        assert!(derive_root(r"D:\client.exe").is_empty());
        assert!(is_protected_exe("MpDefenderCoreService.exe"));
        assert!(!is_protected_exe("windhawk.exe"));
        assert!(!is_uninstalled_dir(""));
        assert!(!is_uninstalled_dir(r"Z:\NonExistentExternalDrive\Game\"));
        assert!(is_uninstalled_dir(r"C:\__JiahaoToolbox_Definitely_Uninstalled_Dir_987654__\"));
        assert!(!safe_directory(r"D:\Apps\Client\..\Other"));
        assert!(!safe_directory(r"C:\Users\Demo\AppData\Local\Programs\Quark\Temp\scoped_dir12345\"));
        assert!(!safe_directory(r"C:\Users\Demo\AppData\Local\Temp\MyApp\"));
        assert!(!safe_directory(&format!(r"{}\System32\Drivers", windows_root())));
        assert_eq!(
            derive_root(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1218.5643.0_x64__2p2nqsd0c76g0\app\resources\plugins\chrome\extension-host.exe"),
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1218.5643.0_x64__2p2nqsd0c76g0\"
        );
        assert!(within(r"D:\Apps\CLIENT\helper.exe", r"D:\Apps\Client"));
        assert!(!within(r"D:\Apps\ClientPlus\client.exe", r"D:\Apps\Client"));
    }

    #[test]
    fn scope_parent_identity_and_protected_names() {
        assert_eq!(PROTECTED.len(), 33);
        assert!(PROTECTED.iter().all(|p| protected(&p.to_ascii_uppercase())));
        let make = |pid, parent, creation, exe: &str, path: &str| Process {
            pid, parent, creation, exe: exe.into(), path: path.into(), ..Process::default()
        };
        let snapshot = [
            make(10, 1, 100, "client.exe", r"D:\Apps\Client\client.exe"),
            make(11, 1, 100, "client.exe", r"D:\Apps\ClientPlus\client.exe"),
            make(12, 10, 111, "helper.exe", r"D:\Other\helper.exe"),
            make(13, 10, 99, "stale.exe", r"D:\Other\stale.exe"),
            make(14, 12, 120, "TaskMgr.exe", r"D:\Other\TaskMgr.exe"),
        ];
        let app = App { install_dir: r"D:\Apps\Client".into(), primary_exe: "client.exe".into(), enabled: true, ..App::default() };
        let mut config = Config { apps: vec![app], ..Config::default() };
        let matches = match_apps(&mut config, &snapshot, &mut Vec::new());
        assert_eq!(matches[0].iter().map(|entry| entry.process.pid).collect::<Vec<_>>(), [10, 12]);
        assert_eq!(matches[0][1].source, "父子进程树(临时)");
        assert!(!config::contains_exe(&config.apps[0].known_exes, "helper.exe"));
        assert_eq!(foreground(&snapshot, &matches, 12), Some(0));
        assert_eq!(foreground(&snapshot, &matches, 13), None);
    }

    #[test]
    fn scan_running_includes_tray_background_and_desktop_single_exe_apps() {
        let desktop = env::var("USERPROFILE").map(|p| format!(r"{p}\Desktop")).unwrap_or_else(|_| r"C:\Users\Demo\Desktop".into());
        let make = |pid, parent, creation, exe: &str, path: &str, mb: f64| Process {
            pid, parent, creation, exe: exe.into(), path: path.into(), mb: Some(mb), ..Process::default()
        };
        let snapshot = [
            make(100, 1, 10, "chrome.exe", r"C:\Program Files\Google\Chrome\Application\chrome.exe", 500.0),
            make(101, 100, 11, "chrome.exe", r"C:\Program Files\Google\Chrome\Application\chrome.exe", 200.0),
            make(200, 1, 20, "clash-verge.exe", r"C:\Program Files\Clash Verge\clash-verge.exe", 120.0),
            make(300, 1, 30, "Everything.exe", r"C:\Program Files\Everything\Everything.exe", 60.0),
            make(400, 1, 40, "GHelper.exe", &format!(r"{desktop}\GHelper.exe"), 40.0),
            make(500, 1, 50, "explorer.exe", r"C:\Windows\explorer.exe", 80.0),
        ];
        let mut titles = HashMap::new();
        titles.insert(100, "Google Chrome".to_owned());

        let cands = scan_running_from(&snapshot, &titles);
        let exes: Vec<_> = cands.iter().map(|c| c.app.primary_exe.as_str()).collect();
        // Visible-window app first, then tray/background apps by memory descending
        assert_eq!(exes, ["chrome.exe", "clash-verge.exe", "Everything.exe", "GHelper.exe"]);
        assert_eq!(cands[0].processes.len(), 2);
        // Desktop single-file exe must have empty install_dir so it never grabs sibling desktop apps
        assert!(cands[3].app.install_dir.is_empty());

        // Verify matching works even when install_dir is empty (single-file desktop exe)
        let mut cfg = Config { apps: vec![cands[3].app.clone()], ..Config::default() };
        let matched = match_apps(&mut cfg, &snapshot, &mut Vec::new());
        assert_eq!(matched[0].len(), 1);
        assert_eq!(matched[0][0].process.pid, 400);
        assert!(protected("MpDefenderCoreService.exe"));
        assert_eq!(
            msix_package_family(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.2850.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe"),
            Some(("openai.codex".to_owned(), "2p2nqsd0c76g0".to_owned()))
        );
        assert!(same_install_scope(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1117.4957.0_x64__2p2nqsd0c76g0\app\",
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.2850.0_x64__2p2nqsd0c76g0\app\"
        ));
        assert!(within(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.2850.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe",
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1117.4957.0_x64__2p2nqsd0c76g0\app\"
        ));
    }

    #[test]
    fn live_scan_running_returns_candidates() {
        let list = scan_running().expect("live scan_running should succeed");
        eprintln!("LIVE_CANDIDATES_COUNT={}", list.len());
        for c in &list {
            eprintln!("  - {} | {} | procs={} | {:.0}MB | title='{}' | dir='{}'",
                c.app.display_name, c.app.primary_exe, c.processes.len(), c.total_mb, c.title, c.app.install_dir);
        }
        assert!(!list.is_empty());
    }
}
