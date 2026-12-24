use std::{
    cell::{Cell, RefCell},
    env, fs, io,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::mpsc,
    thread,
};
use windows_sys::Win32::{
    Foundation::*, Graphics::Gdi::*,
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Threading::*},
    UI::{Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent}, HiDpi::*,
        Controls::WM_MOUSELEAVE, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};
use crate::{Instance, config, dialog, draw::{Canvas, scale}, eco::{self, RestoreResult}, game, game_tune, guard,
    pages::{self, Action, HEIGHT, Hit, Model, Page, WIDTH}, win::{self, wide}};

const CLASS: &str = "JiahaoToolboxRust";
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
const EX_STYLE: u32 = WS_EX_APPWINDOW;
const TRAY: u32 = WM_APP + 1;
const FOCUS_CHANGED: u32 = WM_APP + 2;
const GUARD_DONE: u32 = WM_APP + 3;
const GAME_DONE: u32 = WM_APP + 4;
const GAME_POLL_DONE: u32 = WM_APP + 5;
const WATCH_TIMER: usize = 1;
const FOREGROUND_TIMER: usize = 2;
const GAME_DETECT_TIMER: usize = 3;

enum GamePollOutcome {
    Detected(Option<game::DetectedGame>),
    StillRunning(bool),
}

enum GameJobDone {
    Scanned(io::Result<Vec<game::GameAppItem>>),
    Entered {
        res: game::EnterGameResult,
        paused_eco: bool,
        refreshed: Vec<game::GameAppItem>,
    },
    Exited {
        res: game::ExitGameResult,
        resume_eco: bool,
        auto_exit: bool,
        refreshed: Vec<game::GameAppItem>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardJobKind {
    Refresh,
    DisableDefender,
    EnableDefender,
    AddExclusion,
    DisableUpdates,
    EnableUpdates,
    RepairUpdates,
    SetSac,
    RestoreAllDefaults,
}

struct GuardJobDone {
    kind: GuardJobKind,
    result: Option<guard::OpResult>,
    guard: guard::Guard,
}

thread_local! { static FOCUS_TARGET: Cell<HWND> = const { Cell::new(null_mut()) }; }

unsafe extern "system" fn foreground_event(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    FOCUS_TARGET.with(|target| {
        if !target.get().is_null() { unsafe { PostMessageW(target.get(), FOCUS_CHANGED, 0, 0) }; }
    });
}

pub struct Window {
    pub model: Model,
    preview: bool,
    hwnd: HWND,
    dpi: u32,
    canvas: Option<Canvas>,
    hits: Vec<Hit>,
    mutex: Option<Instance>,
    restore_message: u32,
    taskbar_message: u32,
    hook: HWINEVENTHOOK,
    tray: bool,
    loading_ui: bool,
    guard_rx: Option<mpsc::Receiver<GuardJobDone>>,
    game_rx: Option<mpsc::Receiver<GameJobDone>>,
    game_poll_rx: Option<mpsc::Receiver<GamePollOutcome>>,
    detect_candidate_key: Option<String>,
    detect_hit_streak: u8,
    detect_miss_streak: u8,
}

impl Window {
    pub fn new(model: Model, preview: bool, mutex: Option<Instance>, restore_message: u32) -> Self {
        Self {
            model, preview, mutex, restore_message, hwnd:null_mut(), dpi:96, canvas:None,
            hits:Vec::new(), taskbar_message:0, hook:null_mut(), tray:false, loading_ui:false,
            guard_rx:None, game_rx:None, game_poll_rx:None,
            detect_candidate_key:None, detect_hit_streak:0, detect_miss_streak:0,
        }
    }

    pub fn start(&mut self, tray: bool, resume: bool) {
        unsafe {
            self.taskbar_message = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            if self.model.admin && self.restore_message != 0 {
                ChangeWindowMessageFilterEx(self.hwnd,self.restore_message,MSGFLT_ALLOW,null_mut());
            }
            FOCUS_TARGET.with(|target| target.set(self.hwnd));
            self.hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND,EVENT_SYSTEM_FOREGROUND,
                null_mut(),Some(foreground_event),0,0,WINEVENT_OUTOFCONTEXT);
        }
        self.add_tray();
        self.update_game_detect_timer();
        if resume || (self.model.config.auto_start_watcher || tray) && self.model.config.apps.iter().any(|a| a.enabled) {
            self.watch(true);
        }
        if !tray || !self.tray {
            self.show();
        } else {
            self.trim_own_memory();
        }
    }

    fn is_visible(&self) -> bool {
        !self.hwnd.is_null() && unsafe { IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0 }
    }

    fn trim_own_memory(&self) {
        unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
    }

    fn hide_to_tray(&mut self) {
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        // Release ~5 MB offscreen DIB + GDI+ canvas while hidden in tray; lazily recreated on show()
        self.canvas = None;
        if !self.model.game_session.active {
            self.model.game_items.clear();
        }
        self.trim_own_memory();
        self.tray_update(Some("已最小化到系统托盘，双击图标可恢复窗口。"));
    }

    fn update_game_detect_timer(&self) {
        if self.preview {
            return;
        }
        unsafe {
            KillTimer(self.hwnd, GAME_DETECT_TIMER);
            if self.model.config.game_mode_auto_detect {
                SetTimer(self.hwnd, GAME_DETECT_TIMER, 4000, None);
            }
        }
    }

    pub fn finish(&mut self) {
        if self.mutex.is_some() { self.restore(None); self.shutdown(); }
    }

    pub fn render(&mut self) -> io::Result<&Canvas> {
        if self.canvas.is_none() { self.canvas = Some(Canvas::new(self.dpi, WIDTH, HEIGHT)?); }
        let canvas = self.canvas.as_ref().unwrap();
        self.loading_ui = true;
        self.hits = pages::draw(canvas, &self.model);
        self.loading_ui = false;
        Ok(canvas)
    }

    fn invalidate(&self) { unsafe { InvalidateRect(self.hwnd, null(), 0) }; }

    fn hit(&self, lparam: LPARAM) -> Option<Action> {
        let x = (lparam as i16 as i32) * 96 / self.dpi as i32;
        let y = ((lparam >> 16) as i16 as i32) * 96 / self.dpi as i32;
        self.hits.iter().rev().find(|hit| hit.0.has(x,y)).map(|hit| hit.1)
    }

    fn eco_log(&mut self, text: &str) { Model::log(&mut self.model.eco_log, text); }
    fn game_log(&mut self, text: &str) { Model::log(&mut self.model.game_log, text); }
    fn guard_log(&mut self, text: &str) { Model::log(&mut self.model.guard_log, text); }

    fn save(&mut self) {
        if let Err(error) = self.model.store.save(&self.model.config) {
            self.eco_log(&format!("保存配置失败：{error}"));
            if self.model.page != Page::Eco {
                win::message(self.hwnd, &format!("保存配置失败：{error}"), MB_OK | MB_ICONWARNING);
            }
        }
    }

    fn refresh_eco(&mut self) {
        if let Err(error) = self.model.eco.refresh(&self.model.config) {
            self.eco_log(&format!("进程状态刷新失败：{error}"));
            return;
        }
        // Auto-prune apps whose install directory disappeared after uninstall (with zero running processes)
        let mut removed = Vec::new();
        let mut i = 0usize;
        while i < self.model.config.apps.len() {
            let running = self.model.eco.matches.get(i).is_some_and(|m| !m.is_empty());
            let app = &mut self.model.config.apps[i];
            if !running && !app.install_dir.trim().is_empty() && eco::is_uninstalled_dir(&app.install_dir) {
                if app.id.starts_with("preset_") {
                    app.install_dir.clear();
                    i += 1;
                } else {
                    removed.push(app.display_name.clone());
                    self.model.config.apps.remove(i);
                    if i < self.model.eco.matches.len() {
                        self.model.eco.matches.remove(i);
                    }
                }
            } else {
                i += 1;
            }
        }
        if !removed.is_empty() {
            self.model.selected = None;
            self.model.offset = self.model.offset.min(self.model.config.apps.len().saturating_sub(10));
            self.save();
            self.eco_log(&format!("[自动清理] 已移除已卸载应用：{}", removed.join("、")));
        }
    }

    fn pass(&mut self, only: Option<usize>, trim: bool) {
        if only.is_none() && self.model.config.apps.iter().all(|a| !a.enabled) {
            return;
        }
        let visible = self.is_visible();
        let show_eco_metrics = visible && matches!(self.model.page, Page::Eco | Page::Overview);
        let prev_counts = show_eco_metrics.then(|| {
            let active = self.model.eco.matches.iter().flatten().filter(|m| m.process.eco == Some(true)).count();
            let total: usize = self.model.eco.matches.iter().map(Vec::len).sum();
            (active, total, self.model.eco.foreground)
        });
        let before = self.model.config.apps.clone();
        let had_logs = match self.model.eco.apply(&mut self.model.config, only, trim, show_eco_metrics) {
            Ok(logs) => {
                let any = !logs.is_empty();
                for log in logs { self.eco_log(&log); }
                if before != self.model.config.apps { self.save(); }
                any
            }
            Err(error) => {
                self.eco_log(&format!("扫描失败：{error}"));
                true
            }
        };
        if show_eco_metrics {
            let new_counts = (
                self.model.eco.matches.iter().flatten().filter(|m| m.process.eco == Some(true)).count(),
                self.model.eco.matches.iter().map(Vec::len).sum::<usize>(),
                self.model.eco.foreground,
            );
            if had_logs || self.model.page == Page::Eco || prev_counts != Some(new_counts) {
                self.invalidate();
            }
        }
    }

    fn restore(&mut self, only: Option<usize>) -> RestoreResult {
        let id = only.and_then(|i| self.model.config.apps.get(i)).map(|app| app.id.as_str());
        let matches = match only {
            Some(index) => self.model.eco.matches.get(index).cloned().unwrap_or_default(),
            None => self.model.eco.matches.iter().flatten().cloned().collect(),
        };
        let result = self.model.eco.restore(id, &matches);
        self.eco_log(&result.summary());
        result
    }

    fn timer(&self) {
        unsafe {
            KillTimer(self.hwnd, WATCH_TIMER);
            if self.model.watching {
                SetTimer(self.hwnd, WATCH_TIMER, (self.model.config.poll_interval_seconds as u32).saturating_mul(1000), None);
            }
        }
    }

    fn watch(&mut self, watching: bool) {
        if self.model.watching == watching { return; }
        self.model.watching = watching;
        self.timer();
        self.tray_update(None);
        if watching {
            self.eco_log("已开启后台自动效率监控。");
            self.pass(None, false);
        } else { self.eco_log("已停止后台自动效率监控。"); }
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize:size_of::<NOTIFYICONDATAW>() as u32, hWnd:self.hwnd,uID:1,..unsafe { zeroed() }
        }
    }

    fn add_tray(&mut self) {
        let mut data = self.tray_data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY;
        data.hIcon = icon();
        copy_text(&mut data.szTip,"嘉豪工具箱");
        self.tray = unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0;
        self.tray_update(None);
    }

    fn tray_update(&self, info: Option<&str>) {
        if !self.tray { return; }
        let mut data = self.tray_data();
        data.uFlags = NIF_TIP;
        let tip = if self.model.game_session.active {
            "嘉豪工具箱（游戏模式运行中）"
        } else if self.model.watching {
            "嘉豪工具箱（效率监控运行中）"
        } else {
            "嘉豪工具箱"
        };
        copy_text(&mut data.szTip, tip);
        if let Some(info) = info {
            data.uFlags |= NIF_INFO;
            data.dwInfoFlags = NIIF_INFO;
            copy_text(&mut data.szInfoTitle, "嘉豪工具箱");
            copy_text(&mut data.szInfo, info);
        }
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn show(&mut self) {
        if self.model.page == Page::Eco {
            self.refresh_eco();
        } else if self.model.page == Page::Game && !self.model.game_session.active && self.model.game_items.is_empty() {
            self.spawn_game_refresh();
        }
        unsafe {
            ShowWindow(self.hwnd, if IsIconic(self.hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(self.hwnd);
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    fn shutdown(&mut self) {
        if self.model.game_session.active {
            let _ = game::restore_saved_processes(&self.model.game_session.boosted_procs);
            let _ = game::restore_saved_processes(&self.model.game_session.throttled_procs);
            self.model.game_session.boosted_procs.clear();
            self.model.game_session.throttled_procs.clear();
            if self.model.game_session.previous_power_guid.is_some() {
                let mut logs = Vec::new();
                game::restore_power_plan_if_needed(self.model.game_session.previous_power_guid.as_deref(), &mut logs);
                self.model.game_session.previous_power_guid = None;
            }
        }
        unsafe {
            KillTimer(self.hwnd, WATCH_TIMER);
            KillTimer(self.hwnd, FOREGROUND_TIMER);
            KillTimer(self.hwnd, GAME_DETECT_TIMER);
            if !self.hook.is_null() {
                UnhookWinEvent(self.hook);
                self.hook = null_mut();
            }
            FOCUS_TARGET.with(|target| target.set(null_mut()));
            if self.tray {
                Shell_NotifyIconW(NIM_DELETE, &self.tray_data());
                self.tray = false;
            }
        }
        self.mutex.take();
    }

    fn exit(&mut self) {
        if self.model.game_session.active && !self.model.game_session.suspended_apps.is_empty() {
            let count = self.model.game_session.suspended_apps.len();
            let prompt = format!(
                "当前仍处于「游戏模式」，本次关闭了 {count} 个应用。\n\n• 是(Y)：退出前重新打开这些应用并还原进程调度\n• 否(N)：仅还原进程调度直接退出（不重开应用）\n• 取消：留在嘉豪工具箱"
            );
            match win::message(self.hwnd, &prompt, MB_YESNOCANCEL | MB_ICONQUESTION) {
                IDYES => {
                    let session = std::mem::take(&mut self.model.game_session);
                    let _ = game::exit_game_mode(session, true);
                }
                IDNO => {}
                _ => return,
            }
        }
        let result = self.restore(None);
        if !result.failures.is_empty()
            && win::message(self.hwnd, &format!("{}\n\n仍然退出？",result.summary()), MB_YESNO | MB_ICONWARNING) != IDYES {
            return;
        }
        self.shutdown();
        unsafe { PostQuitMessage(0) };
    }

    fn restart_elevated(&mut self) {
        self.restart_elevated_to(self.model.page, None);
    }

    fn restart_elevated_to(&mut self, target_page: Page, prompt: Option<&str>) {
        if self.model.admin { return; }
        let msg = prompt.unwrap_or("以管理员身份重启嘉豪工具箱？");
        if win::message(self.hwnd, msg, MB_YESNO | MB_ICONQUESTION) != IDYES { return; }
        let result = self.restore(None);
        if !result.failures.is_empty() {
            win::message(self.hwnd, &result.summary(), MB_OK | MB_ICONWARNING);
            return;
        }
        let mut args = format!("--page={} --wait-pid={}", target_page.key(), unsafe { GetCurrentProcessId() });
        if self.model.watching { args.push_str(" --resume-eco"); }
        match env::current_exe().and_then(|exe| win::shell(self.hwnd, "runas", exe, &args)) {
            Ok(true) => {
                self.shutdown();
                unsafe { PostQuitMessage(0) };
            }
            Ok(false) => { if self.model.watching { self.pass(None, false); } }
            Err(error) => { win::message(self.hwnd, &format!("管理员重启失败：{error}"), MB_OK | MB_ICONWARNING); }
        }
    }

    fn ensure_admin_for_guard(&mut self, action_name: &str) -> bool {
        if self.model.admin { return true; }
        let msg = format!(
            "执行「{action_name}」需要管理员权限。\n\n是否立即以管理员身份重启「嘉豪工具箱」并自动回到「防护与更新」页面？"
        );
        self.restart_elevated_to(Page::Guard, Some(&msg));
        false
    }

    fn spawn_guard_job<F>(&mut self, kind: GuardJobKind, start_log: Option<&str>, work: F)
    where
        F: FnOnce() -> Option<guard::OpResult> + Send + 'static,
    {
        if self.model.guard_busy { return; }
        self.model.guard_busy = true;
        if let Some(msg) = start_log {
            self.guard_log(msg);
        }
        let (tx, rx) = mpsc::channel();
        self.guard_rx = Some(rx);
        let hwnd_raw = self.hwnd as usize;
        thread::spawn(move || {
            let result = work();
            let fresh = guard::Guard::read();
            let _ = tx.send(GuardJobDone { kind, result, guard: fresh });
            unsafe { PostMessageW(hwnd_raw as HWND, GUARD_DONE, 0, 0) };
        });
        self.invalidate();
    }

    fn poll_guard_done(&mut self) {
        let Some(rx) = self.guard_rx.as_ref() else { return; };
        let Ok(done) = rx.try_recv() else { return; };
        self.guard_rx = None;
        self.model.guard_busy = false;
        self.model.guard = done.guard;

        if done.kind == GuardJobKind::Refresh {
            let summary = format!(
                "[成功] 已刷新状态：Defender={} | 更新={} | SAC={}",
                self.model.guard.defender.summary,
                self.model.guard.update.summary,
                self.model.guard.sac.summary
            );
            self.guard_log(&summary);
            self.invalidate();
            return;
        }

        if let Some(res) = done.result {
            for line in &res.logs {
                self.guard_log(line);
            }
            if !res.message.is_empty() && !matches!(done.kind, GuardJobKind::AddExclusion | GuardJobKind::RestoreAllDefaults) {
                self.guard_log(&format!("[{}] {}", if res.success { "完成" } else { "失败" }, res.message));
            }
            self.invalidate();

            if res.requires_tamper_disable {
                if win::message(
                    self.hwnd,
                    "检测到系统已开启「篡改保护」，必须先在 Windows 安全中心手动关闭后才能停用 Defender。\n\n是否立即打开安全中心设置页面？",
                    MB_YESNO | MB_ICONWARNING,
                ) == IDYES
                {
                    self.launch_guard("安全中心篡改保护设置", "windowsdefender://threatsettings", Some("ms-settings:windowsdefender"));
                }
            } else if done.kind == GuardJobKind::SetSac {
                win::message(
                    self.hwnd,
                    &res.message,
                    MB_OK | if res.success { MB_ICONINFORMATION } else { MB_ICONWARNING },
                );
            } else if done.kind == GuardJobKind::RestoreAllDefaults || res.reboot_recommended {
                win::message(self.hwnd, &res.message, MB_OK | MB_ICONINFORMATION);
            }
        } else {
            self.invalidate();
        }
    }

    fn persist_game_selection(&mut self) {
        let mut saved: std::collections::HashSet<String> = self
            .model
            .config
            .game_mode_close_apps
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        for item in &self.model.game_items {
            if item.selected {
                saved.insert(item.key.clone());
            } else {
                saved.remove(&item.key);
            }
        }
        let mut list: Vec<String> = saved.into_iter().collect();
        list.sort();
        self.model.config.game_mode_close_apps = list;
        self.save();
    }

    fn spawn_game_refresh(&mut self) {
        if self.model.game_busy {
            return;
        }
        self.model.game_busy = true;
        let saved = self.model.config.game_mode_close_apps.clone();
        let current_sel: std::collections::HashSet<String> = self
            .model
            .game_items
            .iter()
            .filter(|i| i.selected)
            .map(|i| i.key.clone())
            .collect();
        let has_existing = !self.model.game_items.is_empty();
        let (tx, rx) = mpsc::channel();
        self.game_rx = Some(rx);
        let hwnd_raw = self.hwnd as usize;
        thread::spawn(move || {
            let res = game::scan_game_candidates(&saved, has_existing.then_some(&current_sel));
            let _ = tx.send(GameJobDone::Scanned(res));
            unsafe { PostMessageW(hwnd_raw as HWND, GAME_DONE, 0, 0) };
        });
        self.invalidate();
    }

    fn toggle_game_mode(&mut self) {
        if self.model.game_busy {
            return;
        }
        if self.model.game_session.active {
            self.start_exit_game_mode(false);
            return;
        }
        self.start_enter_game_mode(None, false);
    }

    fn start_enter_game_mode(&mut self, detected: Option<game::DetectedGame>, auto_triggered: bool) {
        if self.model.game_busy || self.model.game_session.active {
            return;
        }

        let manual_all = if auto_triggered {
            Vec::new()
        } else {
            self.model.game_items.clone()
        };

        let manual_targets: Vec<game::GameAppItem> = manual_all
            .iter()
            .filter(|i| i.selected)
            .cloned()
            .collect();

        if !auto_triggered && !manual_targets.is_empty() {
            let total_ram: f64 = manual_targets.iter().map(|i| i.ram_mb).sum();
            let total_vram: f64 = manual_targets.iter().map(|i| i.vram_mb).sum();
            let names: Vec<&str> = manual_targets.iter().take(8).map(|i| i.display_name.as_str()).collect();
            let suffix = if manual_targets.len() > 8 {
                format!(" 等共 {} 个应用", manual_targets.len())
            } else {
                String::new()
            };
            let has_protected = manual_targets.iter().any(|i| i.protected);
            let mut prompt = format!(
                "即将开启「游戏模式」并关闭以下 {} 个高占用应用（预计释放约 {:.0} MB 内存 / {:.0} MB 显存）：\n\n{}{}\n\n{}{}",
                manual_targets.len(),
                total_ram,
                total_vram,
                names.join("、"),
                suffix,
                if self.model.config.game_mode_throttle_background {
                    "其余未勾选的非保护后台应用将自动压制至 E-Core 能效核（保活不抢帧）。\n"
                } else {
                    ""
                },
                if has_protected {
                    "⚠ 注意：列表中包含硬件控温或网络代理类受保护软件，确认关闭吗？"
                } else {
                    "请确认已保存重要文档或聊天草稿，是否立即开启？"
                }
            );
            if self.model.config.game_mode_restore_on_exit {
                prompt.push_str("\n（退出游戏模式时将自动重新打开这些应用并还原全部进程调度）");
            }
            if win::message(self.hwnd, &prompt, MB_YESNO | MB_ICONQUESTION) != IDYES {
                return;
            }
        }

        if !auto_triggered {
            self.persist_game_selection();
        }

        let paused_eco = self.model.config.game_mode_pause_eco_watcher && self.model.watching;
        if paused_eco {
            self.watch(false);
            self.game_log("[提示] 已暂停工具箱后台效率定时扫描，退出游戏模式后自动恢复。");
        }

        let opts = game::GameModeOptions {
            auto_triggered,
            graceful_close: self.model.config.game_mode_graceful_close,
            boost_game_process: self.model.config.game_mode_boost_game_process,
            throttle_background: self.model.config.game_mode_throttle_background,
            trim_bg_on_enter: self.model.config.game_mode_trim_bg_on_enter,
            switch_power_plan: self.model.config.game_mode_switch_power_plan,
        };
        let saved = self.model.config.game_mode_close_apps.clone();
        let rules = self.model.config.game_mode_games.clone();
        let auto_fs = self.model.config.game_mode_auto_detect_fullscreen;
        self.model.game_busy = true;
        self.detect_hit_streak = 0;
        self.detect_miss_streak = 0;
        self.game_log(&format!(
            "[执行] {}开启游戏加速（能效核压制={}，游戏提优={}）...",
            if auto_triggered { "自动检测到游戏，" } else { "手动" },
            if opts.throttle_background { "开" } else { "关" },
            if opts.boost_game_process { "开" } else { "关" }
        ));
        let (tx, rx) = mpsc::channel();
        self.game_rx = Some(rx);
        let hwnd_raw = self.hwnd as usize;
        thread::spawn(move || {
            let (all_running, targets) = if auto_triggered {
                let scanned = game::scan_game_candidates(&saved, None).unwrap_or_default();
                let selected: Vec<game::GameAppItem> = scanned
                    .iter()
                    .filter(|i| i.selected)
                    .cloned()
                    .collect();
                (scanned, selected)
            } else {
                (manual_all, manual_targets)
            };
            let detected_live = detected.or_else(|| game::detect_running_game(&rules, auto_fs));
            let res = game::enter_game_mode(&targets, &all_running, detected_live.as_ref(), opts);
            let refreshed = game::scan_game_candidates(&saved, None).unwrap_or_default();
            let _ = tx.send(GameJobDone::Entered { res, paused_eco, refreshed });
            unsafe { PostMessageW(hwnd_raw as HWND, GAME_DONE, 0, 0) };
        });
        self.invalidate();
    }

    fn start_exit_game_mode(&mut self, auto_exit: bool) {
        if self.model.game_busy || !self.model.game_session.active {
            return;
        }
        let session = std::mem::take(&mut self.model.game_session);
        let restore_apps = self.model.config.game_mode_restore_on_exit;
        let resume_eco = session.paused_eco_watcher;
        let saved = self.model.config.game_mode_close_apps.clone();
        self.model.game_busy = true;
        self.detect_hit_streak = 0;
        self.detect_miss_streak = 0;
        self.game_log(if auto_exit {
            "[自动恢复] 检测到游戏已退出，正在还原调度并恢复应用..."
        } else {
            "[执行] 正在退出游戏模式并恢复环境..."
        });
        let (tx, rx) = mpsc::channel();
        self.game_rx = Some(rx);
        let hwnd_raw = self.hwnd as usize;
        thread::spawn(move || {
            let res = game::exit_game_mode(session, restore_apps);
            let refreshed = game::scan_game_candidates(&saved, None).unwrap_or_default();
            let _ = tx.send(GameJobDone::Exited { res, resume_eco, auto_exit, refreshed });
            unsafe { PostMessageW(hwnd_raw as HWND, GAME_DONE, 0, 0) };
        });
        self.invalidate();
    }

    fn poll_auto_game_detect_tick(&mut self) {
        if self.preview
            || !self.model.config.game_mode_auto_detect
            || self.model.game_busy
            || self.game_poll_rx.is_some()
        {
            return;
        }

        // Only auto-exit if the active session was auto-triggered
        if self.model.game_session.active {
            if !self.model.game_session.auto_triggered {
                return;
            }
            // Ultra-light (~0.01ms fast-path when game PID is alive; ~0.2ms exe-name check if exited; zero PDH/thread)
            let alive = game::is_tracked_game_running(
                &self.model.game_session.game_pids,
                self.model.game_session.game_primary_exe.as_deref(),
                &self.model.config.game_mode_games,
            );
            self.process_game_poll_outcome(GamePollOutcome::StillRunning(alive));
            return;
        }

        let has_rules = self.model.config.game_mode_games.iter().any(|r| r.enabled);
        let auto_fs = self.model.config.game_mode_auto_detect_fullscreen;
        if !has_rules && !auto_fs {
            return;
        }

        // Fast-path Channel 1 (explicit game list, ~0.2ms, zero PDH, zero thread)
        if has_rules {
            if let Some(found) = game::detect_running_game(&self.model.config.game_mode_games, false) {
                self.process_game_poll_outcome(GamePollOutcome::Detected(Some(found)));
                return;
            }
        }

        // Fast-path Channel 2 pre-check (~0.05ms): only spawn background PDH check if a real candidate is actually fullscreen!
        if !auto_fs || game::quick_fullscreen_candidate().is_none() {
            self.detect_candidate_key = None;
            self.detect_hit_streak = 0;
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.game_poll_rx = Some(rx);
        let hwnd_raw = self.hwnd as usize;
        let rules = self.model.config.game_mode_games.clone();
        thread::spawn(move || {
            let found = game::detect_running_game(&rules, true);
            let _ = tx.send(GamePollOutcome::Detected(found));
            unsafe { PostMessageW(hwnd_raw as HWND, GAME_POLL_DONE, 0, 0) };
        });
    }

    fn handle_game_poll_done(&mut self) {
        let Some(rx) = self.game_poll_rx.as_ref() else { return; };
        let Ok(outcome) = rx.try_recv() else { return; };
        self.game_poll_rx = None;
        self.process_game_poll_outcome(outcome);
    }

    fn process_game_poll_outcome(&mut self, outcome: GamePollOutcome) {
        if self.model.game_busy || !self.model.config.game_mode_auto_detect {
            return;
        }

        match outcome {
            GamePollOutcome::Detected(Some(game)) if !self.model.game_session.active => {
                if self.detect_candidate_key.as_deref() == Some(game.key.as_str()) {
                    self.detect_hit_streak = self.detect_hit_streak.saturating_add(1);
                } else {
                    self.detect_candidate_key = Some(game.key.clone());
                    self.detect_hit_streak = 1;
                }
                // 2 consecutive hits (~4-8s debounce) before triggering to avoid launcher/splash false positives
                if self.detect_hit_streak >= 2 {
                    self.detect_candidate_key = None;
                    self.detect_hit_streak = 0;
                    self.start_enter_game_mode(Some(game), true);
                }
            }
            GamePollOutcome::Detected(None) => {
                self.detect_candidate_key = None;
                self.detect_hit_streak = 0;
            }
            GamePollOutcome::StillRunning(true) => {
                self.detect_miss_streak = 0;
            }
            GamePollOutcome::StillRunning(false)
                if self.model.game_session.active && self.model.game_session.auto_triggered =>
            {
                self.detect_miss_streak = self.detect_miss_streak.saturating_add(1);
                if self.detect_miss_streak >= 2 {
                    self.detect_miss_streak = 0;
                    self.start_exit_game_mode(true);
                }
            }
            _ => {}
        }
    }

    fn poll_game_done(&mut self) {
        let Some(rx) = self.game_rx.as_ref() else {
            return;
        };
        let Ok(done) = rx.try_recv() else {
            return;
        };
        self.game_rx = None;
        self.model.game_busy = false;

        match done {
            GameJobDone::Scanned(Ok(items)) => {
                let count = items.len();
                self.model.game_items = items;
                self.model.game_offset = self.model.game_offset.min(count.saturating_sub(8));
                self.game_log(&format!("[成功] 已刷新运行中应用列表（共 {count} 项）。"));
            }
            GameJobDone::Scanned(Err(err)) => {
                self.game_log(&format!("[失败] 刷新应用列表失败：{err}"));
            }
            GameJobDone::Entered { mut res, paused_eco, refreshed } => {
                res.session.paused_eco_watcher = paused_eco;
                let auto_tip = if res.session.auto_triggered {
                    let gname = res.session.game_name.as_deref().unwrap_or("游戏");
                    Some(format!(
                        "已为《{gname}》自动开启游戏加速：释放约 {:.0}MB 内存 / {:.0}MB 显存，压制 {} 个后台进程",
                        res.session.freed_ram_mb,
                        res.session.freed_vram_mb,
                        res.session.throttled_procs.len()
                    ))
                } else {
                    None
                };
                for line in &res.logs {
                    self.game_log(line);
                }
                self.model.game_session = res.session;
                self.model.game_items = refreshed;
                self.model.game_offset = 0;
                self.tray_update(auto_tip.as_deref());
                self.refresh_eco();
                if res.failed_apps > 0 {
                    self.game_log(&format!("[提示] 有 {} 个应用未能关闭（可能以管理员运行），可点右上角提权后再试。", res.failed_apps));
                }
            }
            GameJobDone::Exited { res, resume_eco, auto_exit, refreshed } => {
                let auto_tip = auto_exit.then(|| {
                    format!(
                        "检测到游戏已退出，已自动恢复 {} 个应用并还原 {} 个进程调度",
                        res.restored_apps, res.restored_procs
                    )
                });
                for line in &res.logs {
                    self.game_log(line);
                }
                self.model.game_session = game::GameSession::default();
                self.model.game_items = refreshed;
                self.model.game_offset = 0;
                self.tray_update(auto_tip.as_deref());
                if resume_eco {
                    self.watch(true);
                    self.game_log("[已恢复] 后台自动效率监控已重新开启。");
                } else {
                    self.refresh_eco();
                }
            }
        }
        self.invalidate();
    }

    fn add(&mut self, app: config::App) {
        let existing = self.model.config.apps.iter().position(|item| {
            (!item.install_dir.is_empty() && !app.install_dir.is_empty()
                && eco::same_install_scope(&item.install_dir, &app.install_dir))
                || (item.install_dir.is_empty() && (item.primary_exe.eq_ignore_ascii_case(&app.primary_exe)
                    || config::contains_exe(&item.known_exes, &app.primary_exe)))
        });
        let name = app.display_name.clone();
        let index = if let Some(i) = existing {
            let current = &mut self.model.config.apps[i];
            current.enabled = true;
            if current.install_dir.is_empty() { current.install_dir = app.install_dir; }
            for exe in app.known_exes {
                if !config::contains_exe(&current.known_exes, &exe) { current.known_exes.push(exe); }
            }
            i
        } else {
            self.model.config.apps.push(app);
            self.model.config.apps.len() - 1
        };
        self.model.selected = Some(index);
        self.model.offset = index.saturating_sub(9);
        self.eco_log(&format!("已添加：{name}"));
    }

    fn set_config(&mut self, action: Action) {
        match action {
            Action::MinTray => self.model.config.minimize_to_tray_on_close ^= true,
            Action::AutoWatch => self.model.config.auto_start_watcher ^= true,
            Action::Foreground => self.model.config.enable_foreground_exemption ^= true,
            Action::Trim => self.model.config.enable_idle_memory_trim ^= true,
            Action::Efficiency => self.model.config.enable_efficiency_mode ^= true,
            _ => return,
        }
        self.save();
        if self.model.watching && matches!(action, Action::Foreground | Action::Efficiency) { self.pass(None, false); }
    }

    fn action(&mut self, action: Action) {
        if self.loading_ui || self.preview { return; }
        match action {
            Action::Nav(page) => {
                self.model.page = page;
                self.model.focus = None;
                if page == Page::Eco { self.refresh_eco(); }
                if page == Page::Game && !self.model.game_session.active { self.spawn_game_refresh(); }
            }
            Action::Refresh => {
                self.refresh_eco();
                self.spawn_guard_job(GuardJobKind::Refresh, None, || None);
            }
            Action::Elevate => self.restart_elevated(),
            Action::ToggleWatch => self.watch(!self.model.watching),
            Action::Select(index) => self.model.selected = Some(index),
            Action::EcoScrollPage(delta) => {
                self.model.offset = self.model.offset.saturating_add_signed(delta as isize)
                    .min(self.model.config.apps.len().saturating_sub(10));
            }
            Action::EcoCopy => {
                let text = self.model.eco_log.iter().cloned().collect::<Vec<_>>().join("\r\n");
                if let Err(error) = copy_clipboard(self.hwnd, &text) { self.eco_log(&error.to_string()); }
            }
            Action::EcoClear => self.model.eco_log.clear(),
            Action::GameCopy => {
                let text = self.model.game_log.iter().cloned().collect::<Vec<_>>().join("\r\n");
                if let Err(error) = copy_clipboard(self.hwnd, &text) { self.game_log(&error.to_string()); }
            }
            Action::GameClear => self.model.game_log.clear(),
            Action::ToggleGameMode => self.toggle_game_mode(),
            Action::GameManageList => {
                if let Some(updated) = dialog::manage_games(self.hwnd, self.dpi, &self.model.config.game_mode_games) {
                    let enabled = updated.iter().filter(|g| g.enabled).count();
                    self.model.config.game_mode_games = updated;
                    self.save();
                    self.game_log(&format!("[成功] 游戏自动检测清单已保存（已启用 {enabled} 个游戏）。"));
                }
            }
            Action::GameSystemTune => {
                let outcome = dialog::system_tune(self.hwnd, self.dpi, self.model.admin);
                for line in outcome.logs {
                    self.game_log(&line);
                }
                self.model.game_tune_optimized = game_tune::read_system_tune_status().optimized;
                if outcome.request_elevate {
                    self.restart_elevated_to(Page::Game, None);
                }
            }
            Action::GameRefresh => self.spawn_game_refresh(),
            Action::GameSelectHeavy => {
                if !self.model.game_session.active && !self.model.game_busy {
                    let count = game::select_heavy_items(&mut self.model.game_items);
                    self.persist_game_selection();
                    self.game_log(&format!("[提示] 已智能勾选 {count} 个高内存/高显存应用（自动跳过硬件与代理保护项）。"));
                }
            }
            Action::GameToggleItem(index) => {
                if !self.model.game_session.active && !self.model.game_busy {
                    if let Some(item) = self.model.game_items.get_mut(index) {
                        item.selected ^= true;
                        self.persist_game_selection();
                    }
                }
            }
            Action::GameScrollPage(delta) => {
                let len = if self.model.game_session.active {
                    self.model.game_session.suspended_apps.len()
                } else {
                    self.model.game_items.len()
                };
                self.model.game_offset = self.model.game_offset.saturating_add_signed(delta as isize)
                    .min(len.saturating_sub(8));
            }
            Action::GameOptAutoDetect => {
                self.model.config.game_mode_auto_detect ^= true;
                self.detect_candidate_key = None;
                self.detect_hit_streak = 0;
                self.detect_miss_streak = 0;
                self.update_game_detect_timer();
                self.save();
                self.game_log(if self.model.config.game_mode_auto_detect {
                    "[提示] 已开启自动游戏感知：检测到游戏启动将自动加速，退出游戏自动恢复。"
                } else {
                    "[提示] 已关闭自动游戏感知（仍可随时手动开启加速）。"
                });
            }
            Action::GameOptAutoFullscreen => {
                self.model.config.game_mode_auto_detect_fullscreen ^= true;
                self.save();
            }
            Action::GameOptThrottleBg => {
                self.model.config.game_mode_throttle_background ^= true;
                self.save();
            }
            Action::GameOptBoostGame => {
                self.model.config.game_mode_boost_game_process ^= true;
                self.save();
            }
            Action::GameOptRestore => {
                self.model.config.game_mode_restore_on_exit ^= true;
                self.save();
            }
            Action::GameOptPowerPlan => {
                self.model.config.game_mode_switch_power_plan ^= true;
                self.save();
            }
            Action::Enable(index) if index < self.model.config.apps.len() => {
                if self.model.config.apps[index].enabled { self.restore(Some(index)); }
                self.model.config.apps[index].enabled ^= true;
                self.model.selected = Some(index);
                self.changed_apps();
            }
            Action::PickRunning => match eco::scan_running() {
                Ok(candidates) => {
                    let items = dialog::pick(self.hwnd, self.dpi, candidates, &self.model.config.apps);
                    if !items.is_empty() {
                        for app in items { self.add(app); }
                        self.changed_apps();
                    }
                }
                Err(error) => { win::message(self.hwnd,&format!("应用扫描失败：{error}"),MB_OK | MB_ICONWARNING); }
            },
            Action::PickFile => match win::choose_executable(self.hwnd)
                .and_then(|path| path.map(|path| eco::app_for_path(&path)).transpose()) {
                Ok(Some(app)) => { self.add(app); self.changed_apps(); }
                Ok(None) => {}
                Err(error) => { win::message(self.hwnd,&error.to_string(),MB_OK | MB_ICONWARNING); }
            },
            Action::Details => {
                if let Some(i) = self.model.selected.filter(|&i| i < self.model.config.apps.len()) {
                    self.refresh_eco();
                    match dialog::details(self.hwnd, self.dpi, &self.model, i) {
                        dialog::Result::Apply => self.pass(Some(i), false),
                        dialog::Result::Restore => { self.restore(Some(i)); self.refresh_eco(); }
                        _ => {}
                    }
                }
            }
            Action::Remove => {
                if let Some(i) = self.model.selected.filter(|&i| i < self.model.config.apps.len())
                    && win::message(self.hwnd,"移除选中的应用？",MB_YESNO | MB_ICONQUESTION) == IDYES {
                    let restored = self.restore(Some(i));
                    if restored.failures.is_empty() {
                        self.model.config.apps.remove(i);
                        self.model.selected = None;
                        self.model.offset = self.model.offset.min(self.model.config.apps.len().saturating_sub(10));
                        self.save();
                    }
                    self.refresh_eco();
                }
            }
            Action::Apply => {
                self.model.eco.clear_denied_cache();
                self.pass(None, false);
            }
            Action::Restore => { self.watch(false); self.restore(None); self.refresh_eco(); }
            Action::Priority => {
                let choice = popup(self.hwnd, &[(1,"低 (Idle)"),(2,"低于正常 (Below Normal)"),(3,"正常 (Normal)")]);
                if let Some(priority) = ["idle","below_normal","normal"].get(choice.wrapping_sub(1) as usize) {
                    self.model.config.priority_class = (*priority).into();
                    self.save();
                    if self.model.watching { self.pass(None, false); }
                }
            }
            Action::Poll => {
                let choices: Vec<_> = (2..=30).map(|i| (i,i.to_string())).collect();
                let items: Vec<_> = choices.iter().map(|(id,s)| (*id,s.as_str())).collect();
                let interval = popup(self.hwnd,&items);
                if interval > 0 {
                    self.model.config.poll_interval_seconds = interval as i32;
                    self.timer();
                    self.save();
                }
            }
            Action::MinTray | Action::AutoWatch | Action::Foreground | Action::Trim | Action::Efficiency => self.set_config(action),
            Action::Autostart => {
                if let Err(error) = win::set_autostart(!self.model.autostart) {
                    win::message(self.hwnd, &format!("处理自启项失败：{error}"), MB_OK | MB_ICONWARNING);
                }
                self.model.autostart = win::autostart();
            }
            Action::OpenDir => {
                let folder = self.model.store.path.parent().unwrap();
                if let Err(error) = fs::create_dir_all(folder).and_then(|()| win::shell(self.hwnd,"open",folder,"")) {
                    win::message(self.hwnd,&error.to_string(), MB_OK | MB_ICONWARNING);
                }
            }
            Action::Import => self.import(),
            Action::ToggleProtectServices => {
                self.model.config.protect_services ^= true;
                self.save();
            }
            Action::ToggleHideTrayIcon => {
                self.model.config.hide_tray_icon ^= true;
                self.save();
            }
            Action::ToggleDisableStore => {
                self.model.config.disable_store_install_service ^= true;
                self.save();
            }
            Action::DisableDefender => {
                if self.ensure_admin_for_guard("停用 Defender") {
                    self.spawn_guard_job(
                        GuardJobKind::DisableDefender,
                        Some("[执行] 开始停用 Microsoft Defender..."),
                        || Some(guard::disable_defender()),
                    );
                }
            }
            Action::EnableDefender => {
                if self.ensure_admin_for_guard("启用 Defender") {
                    self.spawn_guard_job(
                        GuardJobKind::EnableDefender,
                        Some("[执行] 开始恢复启用 Microsoft Defender..."),
                        || Some(guard::enable_defender()),
                    );
                }
            }
            Action::AddExclusion => {
                if self.ensure_admin_for_guard("加入 Defender 排除项") {
                    self.spawn_guard_job(
                        GuardJobKind::AddExclusion,
                        Some("[执行] 正在将当前程序目录加入 Defender 排除列表..."),
                        || Some(guard::add_self_to_exclusions()),
                    );
                }
            }
            Action::DisableUpdates => {
                let action_title = if self.model.config.disable_store_install_service {
                    "彻底禁用 Windows 更新服务"
                } else {
                    "暂停 Windows 系统更新（保留微软商店）"
                };
                if self.ensure_admin_for_guard(action_title) {
                    let opts = guard::UpdateOptions {
                        protect_services: self.model.config.protect_services,
                        disable_store_install_service: self.model.config.disable_store_install_service,
                        hide_tray_icon: self.model.config.hide_tray_icon,
                    };
                    let msg = if opts.disable_store_install_service {
                        format!(
                            "[执行] 开始彻底禁用 Windows 更新底层服务（含 wuauserv/dosvc/InstallService，锁定={}）...",
                            if opts.protect_services { "开" } else { "关" }
                        )
                    } else {
                        format!(
                            "[执行] 开始暂停 Windows 系统更新至 2099 年（保留 wuauserv/dosvc/InstallService 以支持微软商店，锁定触发服务={}）...",
                            if opts.protect_services { "开" } else { "关" }
                        )
                    };
                    self.spawn_guard_job(GuardJobKind::DisableUpdates, Some(&msg), move || {
                        Some(guard::disable_updates(opts))
                    });
                }
            }
            Action::EnableUpdates => {
                if self.ensure_admin_for_guard("启用 Windows 更新") {
                    self.spawn_guard_job(
                        GuardJobKind::EnableUpdates,
                        Some("[执行] 开始恢复启用 Windows 自动更新..."),
                        || Some(guard::enable_updates()),
                    );
                }
            }
            Action::RepairUpdates => {
                if self.ensure_admin_for_guard("修复 Windows 更新服务") {
                    self.spawn_guard_job(
                        GuardJobKind::RepairUpdates,
                        Some("[执行] 开始全面修复 Windows 更新服务、权限与计划任务..."),
                        || Some(guard::repair_updates()),
                    );
                }
            }
            Action::DisableSac => {
                if self.ensure_admin_for_guard("关闭智能应用控制")
                    && win::message(
                        self.hwnd,
                        "确定要关闭「智能应用控制（Smart App Control）」吗？\n\n注意：\n1. 修改后需要重启电脑才能生效。\n2. 部分 Windows 11 版本关闭后可能无法直接在安全中心界面重新开启。",
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    ) == IDYES
                {
                    self.spawn_guard_job(
                        GuardJobKind::SetSac,
                        Some("[执行] 正在关闭智能应用控制..."),
                        || Some(guard::set_smart_app_control(0)),
                    );
                }
            }
            Action::EvalSac => {
                if self.ensure_admin_for_guard("设置智能应用控制评估模式")
                    && win::message(
                        self.hwnd,
                        "将尝试把智能应用控制策略设为「评估模式 (2)」，需重启电脑验证是否生效（取决于当前 Win11 版本限制）。\n\n是否继续？",
                        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                    ) == IDYES
                {
                    self.spawn_guard_job(
                        GuardJobKind::SetSac,
                        Some("[执行] 正在将智能应用控制设为评估模式..."),
                        || Some(guard::set_smart_app_control(2)),
                    );
                }
            }
            Action::RestoreAllDefaults => {
                if self.ensure_admin_for_guard("一键恢复默认配置")
                    && win::message(
                        self.hwnd,
                        "即将一键恢复以下默认系统配置：\n• 启用并修复 Windows 自动更新（含微软商店安装服务）\n• 启用 Microsoft Defender 服务、驱动与策略\n\n（智能应用控制将保持现状不强行改动）\n\n是否继续？",
                        MB_YESNO | MB_ICONQUESTION,
                    ) == IDYES
                {
                    self.spawn_guard_job(GuardJobKind::RestoreAllDefaults, None, || {
                        Some(guard::restore_all_defaults())
                    });
                }
            }
            Action::Defender => self.launch_guard("Windows 安全中心","windowsdefender://",Some("ms-settings:windowsdefender")),
            Action::Update => self.launch_guard("Windows 更新","ms-settings:windowsupdate",Some("control.exe")),
            Action::Services => self.launch_guard("服务管理","services.msc",None),
            Action::Tasks => self.launch_guard("任务计划程序","taskschd.msc",None),
            Action::Troubleshoot => self.launch_guard("疑难解答","ms-settings:troubleshoot",Some("control.exe")),
            Action::SmartApp => self.launch_guard("智能应用控制","windowsdefender://smartapp",Some("ms-settings:windowsdefender")),
            Action::Copy => {
                let text = self.model.guard_log.iter().cloned().collect::<Vec<_>>().join("\r\n");
                if let Err(error) = copy_clipboard(self.hwnd,&text) { self.guard_log(&error.to_string()); }
            }
            Action::Clear => self.model.guard_log.clear(),
            _ => {}
        }
        self.invalidate();
    }

    fn changed_apps(&mut self) {
        self.save();
        if self.model.watching { self.pass(None, false); } else { self.refresh_eco(); }
    }

    fn import(&mut self) {
        if win::message(self.hwnd, "导入旧版效率配置？导入的应用列表将替换当前列表。", MB_YESNO | MB_ICONQUESTION) != IDYES { return; }
        let mut config = self.model.config.clone();
        match self.model.store.import_eco(&mut config) {
            Ok(count) if self.restore(None).failures.is_empty() => {
                self.model.config = config;
                self.model.selected = None;
                self.model.offset = 0;
                self.timer();
                self.changed_apps();
                win::message(self.hwnd,&format!("已导入旧版效率配置（{count} 个应用）。"),MB_OK | MB_ICONINFORMATION);
            }
            Ok(_) => { win::message(self.hwnd,"部分进程还原失败，导入已取消。",MB_OK | MB_ICONWARNING); }
            Err(error) => { win::message(self.hwnd,&error.to_string(),MB_OK | MB_ICONWARNING); }
        }
    }

    fn launch_guard(&mut self, label: &str, target: &str, fallback: Option<&str>) {
        let result = win::shell(self.hwnd,"open",target,"").or_else(|error| {
            fallback.map_or(Err(error), |target| win::shell(self.hwnd,"open",target,""))
        });
        match result {
            Ok(true) => self.guard_log(&format!("已打开{label}。")),
            Ok(false) => {},
            Err(error) => self.guard_log(&format!("打开{label}失败：{error}")),
        }
    }

    fn tray_menu(&mut self) {
        let toggle_eco = if self.model.watching { "停止后台效率监控" } else { "开启后台效率监控" };
        let toggle_game = if self.model.game_session.active { "退出游戏模式并恢复应用" } else { "打开游戏模式" };
        let toggle_auto = if self.model.config.game_mode_auto_detect { "自动游戏感知：已开启（点击关闭）" } else { "自动游戏感知：已关闭（点击开启）" };
        match popup(self.hwnd,&[(1,"显示嘉豪工具箱"),(2,toggle_eco),(5,toggle_game),(6,toggle_auto),(3,"打开防护与更新"),(0,""),(4,"退出嘉豪工具箱")]) {
            1 => self.show(),
            2 => self.action(Action::ToggleWatch),
            3 => { self.action(Action::Nav(Page::Guard)); self.show(); }
            4 => self.exit(),
            5 => {
                if self.model.game_session.active {
                    self.action(Action::ToggleGameMode);
                } else {
                    self.action(Action::Nav(Page::Game));
                    self.show();
                }
            }
            6 => self.action(Action::GameOptAutoDetect),
            _ => {}
        }
    }
}

fn copy_text(buffer: &mut [u16], text: &str) {
    let size = buffer.len().saturating_sub(1);
    for (i,c) in text.encode_utf16().take(size).enumerate() { buffer[i] = c; }
}

fn popup(owner: HWND, entries: &[(u32,&str)]) -> u32 {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() { return 0; }
        for &(id,label) in entries {
            AppendMenuW(menu, if id == 0 { MF_SEPARATOR } else { MF_STRING }, id as usize, wide(label).as_ptr());
        }
        let mut pos = POINT::default();
        GetCursorPos(&mut pos);
        SetForegroundWindow(owner);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pos.x,pos.y,0,owner,null());
        PostMessageW(owner, WM_NULL, 0, 0);
        DestroyMenu(menu);
        choice as u32
    }
}

fn copy_clipboard(owner: HWND, text: &str) -> io::Result<()> {
    unsafe {
        if OpenClipboard(owner) == 0 { return Err(io::Error::last_os_error()); }
        let result = (|| {
            let data = wide(text);
            let memory = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
            if memory.is_null() { return Err(io::Error::last_os_error()); }
            let dst = GlobalLock(memory).cast::<u16>();
            if dst.is_null() {
                GlobalFree(memory);
                return Err(io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(),dst,data.len());
            GlobalUnlock(memory);
            if EmptyClipboard() == 0 || SetClipboardData(13, memory).is_null() {
                let error = io::Error::last_os_error();
                GlobalFree(memory);
                return Err(error);
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

fn icon() -> HICON {
    unsafe { LoadIconW(GetModuleHandleW(null()), 1usize as *const u16) }
}

unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        unsafe {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<Window>;
    if !ptr.is_null() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Ok(mut state) = unsafe { &*ptr }.try_borrow_mut() {
                return handle(&mut state,hwnd,message,wparam,lparam);
            }
            None
        }));
        match result {
            Ok(Some(value)) => return value,
            Err(_) => {
                unsafe { PostQuitMessage(1) };
                return 0;
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd,message,wparam,lparam) }
}

fn handle(state: &mut Window, hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if message != 0 && message == state.restore_message && !state.preview {
        state.show();
        return Some(0);
    }
    if message != 0 && message == state.taskbar_message && !state.preview {
        state.tray = false;
        state.add_tray();
        return Some(0);
    }
    unsafe {
        match message {
            WM_ERASEBKGND => return Some(1),
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd,&mut paint);
                if let Ok(canvas) = state.render() { canvas.blit(dc); }
                EndPaint(hwnd,&paint);
            }
            WM_DPICHANGED => {
                state.dpi = wparam as u16 as u32;
                state.canvas = None;
                let rect = &*(lparam as *const RECT);
                SetWindowPos(hwnd,null_mut(),rect.left,rect.top,rect.right-rect.left,rect.bottom-rect.top,SWP_NOZORDER | SWP_NOACTIVATE);
                state.invalidate();
            }
            WM_MOUSEMOVE => {
                let hit = state.hit(lparam);
                if state.model.hover != hit {
                    state.model.hover = hit;
                    state.invalidate();
                }
                let mut track = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                TrackMouseEvent(&mut track);
            }
            WM_MOUSELEAVE => { state.model.hover = None; state.invalidate(); }
            WM_LBUTTONDOWN => {
                state.model.down = state.hit(lparam);
                state.model.focus = None;
                SetFocus(hwnd);
                SetCapture(hwnd);
                state.invalidate();
            }
            WM_CAPTURECHANGED => { state.model.down = None; state.invalidate(); }
            WM_LBUTTONUP => {
                let down = state.model.down.take();
                ReleaseCapture();
                if let Some(action) = down.filter(|&a| state.hit(lparam) == Some(a)) { state.action(action); }
                state.invalidate();
            }
            WM_LBUTTONDBLCLK => {
                if let Some(Action::Select(index)) = state.hit(lparam) {
                    state.model.selected = Some(index);
                    state.action(Action::Details);
                }
            }
            WM_MOUSEWHEEL if state.model.page == Page::Eco => {
                let steps = ((wparam >> 16) as i16 as i32 / 120).signum();
                state.model.offset = state.model.offset.saturating_add_signed(-steps as isize)
                    .min(state.model.config.apps.len().saturating_sub(10));
                state.invalidate();
            }
            WM_MOUSEWHEEL if state.model.page == Page::Game => {
                let steps = ((wparam >> 16) as i16 as i32 / 120).signum();
                let len = if state.model.game_session.active {
                    state.model.game_session.suspended_apps.len()
                } else {
                    state.model.game_items.len()
                };
                state.model.game_offset = state.model.game_offset.saturating_add_signed(-steps as isize)
                    .min(len.saturating_sub(8));
                state.invalidate();
            }
            WM_KEYDOWN => {
                if wparam == VK_TAB as usize {
                    let actions: Vec<_> = state.hits.iter().map(|hit| hit.1).collect();
                    let last = actions.len().saturating_sub(1);
                    let prev = state.model.focus.and_then(|a| actions.iter().position(|&item| item == a));
                    let reverse = GetKeyState(VK_SHIFT as i32) < 0;
                    let next = if reverse { prev.filter(|&i| i > 0).map_or(last, |i| i-1) }
                        else { prev.filter(|&i| i < last).map_or(0, |i| i+1) };
                    state.model.focus = actions.get(next).copied();
                    state.invalidate();
                } else if matches!(wparam as u16, VK_RETURN | VK_SPACE) {
                    if let Some(action) = state.model.focus { state.action(action); }
                } else {
                    return None;
                }
            }
            WM_TIMER if wparam == WATCH_TIMER && state.model.watching => { state.pass(None,true); }
            WM_TIMER if wparam == FOREGROUND_TIMER => {
                KillTimer(hwnd,FOREGROUND_TIMER);
                if state.model.watching && state.model.eco.is_foreground_relevant() {
                    state.pass(None,false);
                }
            }
            WM_TIMER if wparam == GAME_DETECT_TIMER => {
                state.poll_auto_game_detect_tick();
            }
            FOCUS_CHANGED if state.model.watching && state.model.config.enable_foreground_exemption => {
                SetTimer(hwnd,FOREGROUND_TIMER,70,None);
            }
            GUARD_DONE => {
                state.poll_guard_done();
            }
            GAME_DONE => {
                state.poll_game_done();
            }
            GAME_POLL_DONE => {
                state.handle_game_poll_done();
            }
            TRAY => match lparam as u32 {
                WM_LBUTTONDBLCLK => state.show(),
                WM_RBUTTONUP | WM_CONTEXTMENU => state.tray_menu(),
                _ => {}
            },
            WM_CLOSE if !state.preview => {
                if state.tray && state.model.config.minimize_to_tray_on_close {
                    state.hide_to_tray();
                } else { state.exit(); }
            }
            WM_ENDSESSION if wparam != 0 => { state.finish(); }
            _ => return None,
        }
    }
    Some(0)
}

pub fn create(cell: &RefCell<Window>) -> io::Result<HWND> {
    unsafe {
        let module = GetModuleHandleW(null());
        let class = wide(CLASS);
        let cls = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32, style: CS_DBLCLKS, lpfnWndProc: Some(wndproc),
            hInstance: module, hIcon: icon(), hIconSm: icon(),
            hCursor: LoadCursorW(null_mut(),IDC_ARROW), lpszClassName: class.as_ptr(), ..zeroed()
        };
        if RegisterClassExW(&cls) == 0 { return Err(io::Error::last_os_error()); }
        let dpi = GetDpiForSystem().max(96);
        let mut bounds = RECT { left:0,top:0,right:scale(dpi,WIDTH),bottom:scale(dpi,HEIGHT) };
        AdjustWindowRectExForDpi(&mut bounds,STYLE,0,EX_STYLE,dpi);
        let (width,height) = (bounds.right-bounds.left,bounds.bottom-bounds.top);
        let mut work = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA,0,(&mut work as *mut RECT).cast(),0);
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + (work.bottom - work.top - height) / 2;
        let hwnd = CreateWindowExW(EX_STYLE,class.as_ptr(),wide("嘉豪工具箱").as_ptr(),
            STYLE,x,y,width,height,null_mut(),null_mut(),module,(cell as *const RefCell<Window>).cast());
        if hwnd.is_null() { return Err(io::Error::last_os_error()); }
        let mut state = cell.borrow_mut();
        state.hwnd = hwnd;
        state.dpi = GetDpiForWindow(hwnd).max(96);
        Ok(hwnd)
    }
}
