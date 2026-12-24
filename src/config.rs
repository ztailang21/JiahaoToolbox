use std::{
    env,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use windows_sys::Win32::{
    Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    System::Com::CoCreateGuid,
};

use crate::win::wide;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct App {
    pub id: String,
    pub display_name: String,
    pub primary_exe: String,
    pub install_dir: String,
    pub known_exes: Vec<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct GameRule {
    pub id: String,
    pub display_name: String,
    pub primary_exe: String,
    pub install_dir: String,
    pub enabled: bool,
}

impl GameRule {
    pub fn new(display_name: String, primary_exe: String, install_dir: String) -> Self {
        Self {
            id: id(),
            display_name,
            primary_exe,
            install_dir,
            enabled: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Config {
    pub config_version: i32,
    pub auto_start_watcher: bool,
    pub enable_efficiency_mode: bool,
    pub enable_foreground_exemption: bool,
    pub priority_class: String,
    pub enable_idle_memory_trim: bool,
    pub poll_interval_seconds: i32,
    pub idle_trim_delay_seconds: i32,
    pub trim_cooldown_seconds: i32,
    pub trim_min_working_set_mb: f64,
    pub minimize_to_tray_on_close: bool,
    pub apps: Vec<App>,
    pub protect_services: bool,
    pub disable_store_install_service: bool,
    pub hide_tray_icon: bool,
    pub migrated_from_legacy_eco: bool,
    // Game Mode settings
    pub game_mode_auto_detect: bool,
    pub game_mode_auto_detect_fullscreen: bool,
    pub game_mode_boost_game_process: bool,
    pub game_mode_throttle_background: bool,
    pub game_mode_trim_bg_on_enter: bool,
    pub game_mode_graceful_close: bool,
    pub game_mode_restore_on_exit: bool,
    pub game_mode_pause_eco_watcher: bool,
    pub game_mode_switch_power_plan: bool,
    pub game_mode_close_apps: Vec<String>,
    pub game_mode_games: Vec<GameRule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: 1,
            auto_start_watcher: false,
            enable_efficiency_mode: true,
            enable_foreground_exemption: true,
            priority_class: "idle".into(),
            enable_idle_memory_trim: false,
            poll_interval_seconds: 4,
            idle_trim_delay_seconds: 180,
            trim_cooldown_seconds: 600,
            trim_min_working_set_mb: 80.0,
            minimize_to_tray_on_close: true,
            apps: vec![],
            protect_services: true,
            disable_store_install_service: false,
            hide_tray_icon: true,
            migrated_from_legacy_eco: false,
            game_mode_auto_detect: true,
            game_mode_auto_detect_fullscreen: true,
            game_mode_boost_game_process: true,
            game_mode_throttle_background: true,
            game_mode_trim_bg_on_enter: true,
            game_mode_graceful_close: true,
            game_mode_restore_on_exit: true,
            game_mode_pause_eco_watcher: true,
            game_mode_switch_power_plan: false,
            game_mode_close_apps: vec![],
            game_mode_games: vec![],
        }
    }
}

fn id() -> String {
    let mut guid = windows_sys::core::GUID::default();
    let result = unsafe { CoCreateGuid(&mut guid) };
    assert!(result >= 0, "CoCreateGuid failed: {result:#x}");
    let mut value = format!("{:08x}{:04x}{:04x}", guid.data1, guid.data2, guid.data3);
    for byte in guid.data4 {
        use std::fmt::Write as _;
        write!(value, "{byte:02x}").unwrap();
    }
    value
}

impl App {
    pub fn new(display_name: String, primary_exe: String, install_dir: String) -> Self {
        Self {
            id: id(),
            display_name,
            known_exes: vec![primary_exe.clone()],
            primary_exe,
            install_dir,
            enabled: true,
        }
    }
}

impl Config {
    fn presets() -> Self {
        let presets = [
            ("preset_wechat", "微信", "Weixin.exe",
                "Weixin.exe|WeChat.exe|WeChatAppEx.exe|WeChatPlayer.exe|WeChatUtility.exe"),
            ("preset_baidunetdisk", "百度网盘", "BaiduNetdisk.exe",
                "BaiduNetdisk.exe|BaiduNetdiskRender.exe|baidunetdiskhost.exe|BaiduNetdiskUnite.exe|BaiduNetdiskImageViewer.exe|YunDetectService.exe|YunUtilityService.exe"),
            ("preset_quark", "夸克网盘", "QuarkCloudDrive.exe",
                "quark.exe|new_quark.exe|quark_proxy.exe|new_quark_proxy.exe|QuarkCloudDrive.exe|accelerator.exe|clouddrive_desktop_widget.exe|media_container.exe|notification_helper.exe"),
        ];
        Self {
            apps: presets.into_iter().map(|(id, display_name, primary_exe, known)| App {
                id: id.into(),
                display_name: display_name.into(),
                primary_exe: primary_exe.into(),
                known_exes: known.split('|').map(String::from).collect(),
                ..App::default()
            }).collect(),
            ..Self::default()
        }
    }

    fn normalize(&mut self) {
        let mut ids = std::collections::HashSet::new();
        // Drop dead entries for OS/security-protected executables (e.g. legacy MpDefenderCoreService.exe)
        self.apps.retain(|app| !crate::eco::is_protected_exe(&app.primary_exe));
        // Auto-prune uninstalled non-preset apps (and reset preset install_dir if uninstalled so it can re-learn later)
        self.apps.retain_mut(|app| {
            if !app.install_dir.trim().is_empty() && !crate::eco::safe_directory(&app.install_dir) {
                app.install_dir.clear();
            }
            if !app.install_dir.trim().is_empty() && crate::eco::is_uninstalled_dir(&app.install_dir) {
                if app.id.starts_with("preset_") {
                    app.install_dir.clear();
                    return true;
                }
                return false;
            }
            true
        });
        for app in &mut self.apps {
            if app.id.trim().is_empty() || !ids.insert(app.id.to_ascii_lowercase()) {
                app.id = id();
                ids.insert(app.id.clone());
            }
            if !app.primary_exe.is_empty() && !contains_exe(&app.known_exes, &app.primary_exe) {
                app.known_exes.insert(0, app.primary_exe.clone());
            }
        }
        // Merge duplicate MSIX/WindowsApps package-family entries (e.g. multiple Codex versions)
        let mut merged: Vec<App> = Vec::with_capacity(self.apps.len());
        for app in self.apps.drain(..) {
            if let Some(pos) = merged.iter().position(|existing| {
                !existing.install_dir.is_empty()
                    && !app.install_dir.is_empty()
                    && crate::eco::same_install_scope(&existing.install_dir, &app.install_dir)
                    && existing.primary_exe.eq_ignore_ascii_case(&app.primary_exe)
            }) {
                let target = &mut merged[pos];
                target.enabled |= app.enabled;
                // Prefer lexically newer version path (e.g. 26.1215 > 26.1117)
                if app.install_dir.to_lowercase() > target.install_dir.to_lowercase() {
                    target.install_dir = app.install_dir;
                }
                for exe in app.known_exes {
                    if !contains_exe(&target.known_exes, &exe) {
                        target.known_exes.push(exe);
                    }
                }
            } else {
                merged.push(app);
            }
        }
        self.apps = merged;

        // Canonicalize GameModeCloseApps (migrate legacy versioned WindowsApps paths to msix:<pkg>__<pub> and dedup)
        let mut clean_close: Vec<String> = Vec::with_capacity(self.game_mode_close_apps.len());
        let mut seen_close = std::collections::HashSet::new();
        for raw in self.game_mode_close_apps.drain(..) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let canonical = if let Some((pkg, pub_id)) = crate::eco::msix_package_family(trimmed) {
                format!("msix:{pkg}__{pub_id}")
            } else {
                trimmed.to_lowercase()
            };
            if seen_close.insert(canonical.clone()) {
                clean_close.push(canonical);
            }
        }
        clean_close.sort();
        self.game_mode_close_apps = clean_close;

        self.game_mode_games
            .retain(|g| g.install_dir.trim().is_empty() || !crate::eco::is_uninstalled_dir(&g.install_dir));
        let mut game_ids = std::collections::HashSet::new();
        for game in &mut self.game_mode_games {
            if game.id.trim().is_empty() || !game_ids.insert(game.id.to_ascii_lowercase()) {
                game.id = id();
                game_ids.insert(game.id.clone());
            }
        }
        if self.poll_interval_seconds < 2 { self.poll_interval_seconds = 4; }
        if self.idle_trim_delay_seconds < 30 { self.idle_trim_delay_seconds = 180; }
        if self.trim_cooldown_seconds < 60 { self.trim_cooldown_seconds = 600; }
        if self.trim_min_working_set_mb < 20.0 { self.trim_min_working_set_mb = 80.0; }
        if self.priority_class.trim().is_empty() { self.priority_class = "idle".into(); }
    }

    fn from_json(bytes: &[u8]) -> io::Result<Self> {
        let mut value: Value = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))?;
        // The legacy serializer sometimes wrote null for unset strings or lists.
        if let Some(root) = value.as_object_mut() {
            root.retain(|_, value| !value.is_null());
            if let Some(apps) = root.get_mut("Apps").and_then(Value::as_array_mut) {
                apps.retain(|app| !app.is_null());
                for app in apps.iter_mut().filter_map(Value::as_object_mut) {
                    app.retain(|_, value| !value.is_null());
                    if let Some(exes) = app.get_mut("KnownExes").and_then(Value::as_array_mut) {
                        exes.retain(Value::is_string);
                    }
                }
            }
        }
        serde_json::from_value(value).map_err(Into::into)
    }
}

pub fn contains_exe(list: &[String], exe: &str) -> bool {
    list.iter().any(|name| name.eq_ignore_ascii_case(exe))
}

pub struct Store {
    pub path: PathBuf,
    legacy_eco: PathBuf,
    legacy_guard: PathBuf,
    writable: bool,
}

impl Store {
    pub fn new() -> io::Result<Self> {
        let root = env::var_os("APPDATA")
            .filter(|path| Path::new(path).is_absolute())
            .ok_or_else(|| io::Error::other("无法定位 %APPDATA%"))?;
        Ok(Self::at(Path::new(&root)))
    }

    fn at(root: &Path) -> Self {
        Self {
            path: root.join("JiahaoToolbox").join("config.json"),
            legacy_eco: root.join("AutoEcoControl").join("config.json"),
            legacy_guard: root.join("WinGuardUpdateControl").join("config.json"),
            writable: true,
        }
    }

    pub fn load(&mut self, read_only: bool) -> (Config, Option<String>) {
        match fs::read(&self.path) {
            Ok(bytes) => match Config::from_json(&bytes) {
                Ok(mut config) => {
                    let before = config.clone();
                    config.normalize();
                    if !read_only && config != before {
                        let _ = self.save(&config);
                    }
                    return (config, None);
                }
                Err(error) => {
                    self.writable = false;
                    return (Config::presets(), Some(format!("配置无法解析，原文件已保留：{error}")));
                }
            },
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                self.writable = false;
                return (Config::presets(), Some(format!("无法读取配置：{error}")));
            }
            Err(_) => {}
        }

        let mut config = Config::presets();
        let _ = self.import_eco(&mut config);
        if let Ok(bytes) = fs::read(&self.legacy_guard) {
            let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
            if let Ok(values) = serde_json::from_slice::<Map<String, Value>>(json) {
                for (key, setting) in [
                    ("ProtectServices", &mut config.protect_services),
                    ("DisableStoreInstallService", &mut config.disable_store_install_service),
                    ("HideTrayIcon", &mut config.hide_tray_icon),
                ] {
                    if let Some(value) = values.get(key).and_then(Value::as_bool) {
                        *setting = value;
                    }
                }
            }
        }
        config.normalize();
        let error = if read_only { None } else { self.save(&config).err().map(|e| e.to_string()) };
        (config, error)
    }

    pub fn legacy_available(&self) -> bool {
        self.legacy_eco.is_file()
    }

    pub fn import_eco(&self, target: &mut Config) -> io::Result<usize> {
        let legacy = Config::from_json(&fs::read(&self.legacy_eco)?)?;
        target.auto_start_watcher = legacy.auto_start_watcher;
        target.enable_efficiency_mode = legacy.enable_efficiency_mode;
        target.enable_foreground_exemption = legacy.enable_foreground_exemption;
        if !legacy.priority_class.is_empty() { target.priority_class = legacy.priority_class; }
        target.enable_idle_memory_trim = legacy.enable_idle_memory_trim;
        if legacy.poll_interval_seconds >= 2 { target.poll_interval_seconds = legacy.poll_interval_seconds; }
        target.minimize_to_tray_on_close = legacy.minimize_to_tray_on_close;
        let count = legacy.apps.len();
        if count > 0 { target.apps = legacy.apps; }
        target.migrated_from_legacy_eco = true;
        target.normalize();
        Ok(count)
    }

    pub fn save(&self, config: &Config) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::other("原配置不可读，已保留该文件"));
        }
        fs::create_dir_all(self.path.parent().expect("config parent"))?;
        let temporary = self.path.with_extension("json.tmp");
        let result = (|| {
            let mut file = File::create(&temporary)?;
            serde_json::to_writer_pretty(&mut file, config)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            let ok = unsafe {
                MoveFileExW(wide(temporary.as_os_str()).as_ptr(), wide(self.path.as_os_str()).as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
            };
            if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        })();
        if result.is_err() { let _ = fs::remove_file(&temporary); }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_json_and_normalization() {
        let mut config = Config::from_json(
            b"\xef\xbb\xbf{\"PriorityClass\":null,\"PollIntervalSeconds\":1,\"IdleTrimDelaySeconds\":29,\"TrimCooldownSeconds\":59,\"TrimMinWorkingSetMb\":19,\"Apps\":[{\"PrimaryExe\":\"client.exe\",\"KnownExes\":null,\"Enabled\":true}]}",
        ).unwrap();
        config.normalize();
        assert_eq!(config.poll_interval_seconds, 4);
        assert_eq!(config.idle_trim_delay_seconds, 180);
        assert_eq!(config.trim_cooldown_seconds, 600);
        assert_eq!(config.trim_min_working_set_mb, 80.0);
        assert_eq!(config.priority_class, "idle");
        assert_eq!(config.apps[0].known_exes, ["client.exe"]);
        assert_eq!(config.apps[0].id.len(), 32);
        assert!(!config.disable_store_install_service);
        let bytes = serde_json::to_vec(&config).unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["EnableForegroundExemption"], true);
        assert_eq!(json["Apps"][0]["PrimaryExe"], "client.exe");
        assert!(config.game_mode_auto_detect);
        assert!(config.game_mode_auto_detect_fullscreen);
        assert!(config.game_mode_boost_game_process);
        assert!(config.game_mode_throttle_background);
        assert!(config.game_mode_trim_bg_on_enter);
        assert!(config.game_mode_graceful_close);
        assert!(config.game_mode_restore_on_exit);
        assert!(config.game_mode_pause_eco_watcher);
        assert!(!config.game_mode_switch_power_plan);
        assert_eq!(Config::from_json(&bytes).unwrap(), config);
    }

    #[test]
    fn presets_keep_original_executables_disabled() {
        let config = Config::presets();
        assert_eq!(config.apps.iter().map(|a| a.known_exes.len()).collect::<Vec<_>>(), [5, 7, 9]);
        assert!(config.apps.iter().all(|a| !a.enabled && a.install_dir.is_empty()));
    }

    #[test]
    fn normalize_merges_duplicate_msix_versions_into_latest() {
        let mut cfg = Config {
            apps: vec![
                App {
                    id: "a1".into(),
                    display_name: "Codex".into(),
                    primary_exe: "ChatGPT.exe".into(),
                    install_dir: r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1117.4957.0_x64__2p2nqsd0c76g0\app\".into(),
                    known_exes: vec!["ChatGPT.exe".into()],
                    enabled: false,
                },
                App {
                    id: "a2".into(),
                    display_name: "Codex".into(),
                    primary_exe: "ChatGPT.exe".into(),
                    install_dir: r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.2850.0_x64__2p2nqsd0c76g0\app\".into(),
                    known_exes: vec!["ChatGPT.exe".into(), "codex.exe".into()],
                    enabled: true,
                },
            ],
            ..Config::default()
        };
        cfg.normalize();
        assert_eq!(cfg.apps.len(), 1);
        assert!(cfg.apps[0].enabled);
        assert!(cfg.apps[0].install_dir.contains("26.1215.2850.0"));
        assert!(contains_exe(&cfg.apps[0].known_exes, "codex.exe"));
    }

    #[test]
    fn normalize_heals_temp_dirs_and_canonicalizes_game_close_msix_keys() {
        let mut cfg = Config {
            apps: vec![
                App {
                    id: "q1".into(),
                    display_name: "夸克网盘".into(),
                    primary_exe: "QuarkCloudDrive.exe".into(),
                    install_dir: r"C:\Users\Demo\AppData\Local\Programs\Quark\Temp\scoped_dir22620_2092345402\".into(),
                    known_exes: vec!["QuarkCloudDrive.exe".into()],
                    enabled: true,
                },
                App {
                    id: "def1".into(),
                    display_name: "Defender".into(),
                    primary_exe: "MpDefenderCoreService.exe".into(),
                    install_dir: String::new(),
                    known_exes: vec!["MpDefenderCoreService.exe".into()],
                    enabled: true,
                },
                App {
                    id: "gone1".into(),
                    display_name: "GoneApp".into(),
                    primary_exe: "gone.exe".into(),
                    install_dir: r"C:\__JiahaoToolbox_Definitely_Uninstalled_Dir_987654__\".into(),
                    known_exes: vec!["gone.exe".into()],
                    enabled: true,
                },
            ],
            game_mode_close_apps: vec![
                r"c:\program files\windowsapps\openai.codex_26.1212.5555.0_x64__2p2nqsd0c76g0\app\".into(),
                "msix:openai.codex__2p2nqsd0c76g0".into(),
                r"c:\program files\windowsapps\facebook.muse_6.31.0.0_x64__8xx8rvfyw5nnt\".into(),
                r"C:\Program Files\Google\Chrome\Application\".into(),
            ],
            ..Config::default()
        };
        cfg.normalize();
        assert_eq!(cfg.apps.len(), 1);
        assert_eq!(cfg.apps[0].primary_exe, "QuarkCloudDrive.exe");
        assert!(cfg.apps[0].install_dir.is_empty());
        assert_eq!(
            cfg.game_mode_close_apps,
            vec![
                r"c:\program files\google\chrome\application\",
                "msix:facebook.muse__8xx8rvfyw5nnt",
                "msix:openai.codex__2p2nqsd0c76g0",
            ]
        );
    }
}
