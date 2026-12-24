use std::collections::VecDeque;
use windows_sys::Win32::Graphics::Gdi::{DT_CENTER, DT_LEFT, DT_RIGHT};
use crate::{
    config::{Config, Store},
    draw::{Canvas, Font, Rect},
    eco::Eco,
    game::{GameAppItem, GameSession},
    guard::{Guard, TamperState, Tone},
    win,
};

pub const WIDTH: i32 = 860;
pub const HEIGHT: i32 = 650;
const WHITE: u32 = 0xffffff;
const SURFACE: u32 = 0xf7f9fc;
const SIDEBAR: u32 = 0xf1f5fb;
const BORDER: u32 = 0xe2e8f0;
const HAIRLINE: u32 = 0xeef2f6;
const DIVIDER: u32 = 0xe5e9f0;
const BLUE: u32 = 0x1652b8;
const BLUE_TEXT: u32 = 0x1d4ed8;
const BADGE: u32 = 0xdceafe;
const ACTIVE: u32 = 0xdbeafe;
const PRIMARY: u32 = 0x0f172a;
const SECONDARY: u32 = 0x475569;
const MUTED: u32 = 0x64748b;

const GREEN_TEXT: u32 = 0x15803d;
const RED_TEXT: u32 = 0xb91c1c;
const AMBER_TEXT: u32 = 0xb45309;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Overview,
    Eco,
    Game,
    Guard,
    Settings,
}

impl Page {
    pub const ALL: [Self; 5] = [Self::Overview, Self::Eco, Self::Game, Self::Guard, Self::Settings];
    pub fn key(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Eco => "eco",
            Self::Game => "game",
            Self::Guard => "guard",
            Self::Settings => "settings",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonStyle {
    PrimaryBlue,
    Outline,
    SoftBlue,
    SoftSuccess,
    SoftDanger,
    SoftWarning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nav(Page),
    Refresh,
    Elevate,
    ToggleWatch,
    PickRunning,
    PickFile,
    Details,
    Remove,
    Apply,
    Restore,
    Select(usize),
    Enable(usize),
    EcoScrollPage(i32),
    EcoCopy,
    EcoClear,
    // Game Mode actions
    ToggleGameMode,
    GameManageList,
    GameSystemTune,
    GameRefresh,
    GameSelectHeavy,
    GameToggleItem(usize),
    GameScrollPage(i32),
    GameCopy,
    GameClear,
    GameOptAutoDetect,
    GameOptAutoFullscreen,
    GameOptThrottleBg,
    GameOptBoostGame,
    GameOptRestore,
    GameOptPowerPlan,
    Foreground,
    Priority,
    Poll,
    OpenDir,
    Import,
    MinTray,
    AutoWatch,
    Autostart,
    Trim,
    Efficiency,
    // Guard & Update controls
    RestoreAllDefaults,
    DisableDefender,
    EnableDefender,
    AddExclusion,
    DisableUpdates,
    EnableUpdates,
    RepairUpdates,
    ToggleProtectServices,
    ToggleHideTrayIcon,
    ToggleDisableStore,
    DisableSac,
    EvalSac,
    Defender,
    Update,
    Services,
    Tasks,
    Troubleshoot,
    SmartApp,
    Copy,
    Clear,
}

pub struct Hit(pub Rect, pub Action);

pub struct Model {
    pub config: Config,
    pub store: Store,
    pub eco: Eco,
    pub guard: Guard,
    pub game_items: Vec<GameAppItem>,
    pub game_session: GameSession,
    pub game_tune_optimized: bool,
    pub game_offset: usize,
    pub game_busy: bool,
    pub page: Page,
    pub admin: bool,
    pub guard_busy: bool,
    pub autostart: bool,
    pub watching: bool,
    pub selected: Option<usize>,
    pub offset: usize,
    pub hover: Option<Action>,
    pub down: Option<Action>,
    pub focus: Option<Action>,
    pub eco_log: VecDeque<String>,
    pub game_log: VecDeque<String>,
    pub guard_log: VecDeque<String>,
}

impl Model {
    pub fn load(mut store: Store, page: Page, preview: bool, preview_admin: bool) -> Self {
        let (config, issue) = store.load(preview);
        let mut eco = Eco::default();
        let mut eco_log = VecDeque::new();
        if let Some(issue) = issue {
            Self::log(&mut eco_log, &issue);
        }
        if let Err(error) = eco.refresh(&config) {
            Self::log(&mut eco_log, &format!("进程状态读取失败：{error}"));
        }
        if eco_log.is_empty() {
            Self::log(
                &mut eco_log,
                if preview { "已读取当前应用与进程状态。" } else { "已载入效率管理配置。" },
            );
        }
        let mut game_log = VecDeque::new();
        let game_items = if preview || page == Page::Game {
            match crate::game::scan_game_candidates(&config.game_mode_close_apps, None) {
                Ok(items) => {
                    Self::log(
                        &mut game_log,
                        &format!("[提示] 已扫描到 {} 个运行中应用（含内存与 GPU 专用显存占用）。", items.len()),
                    );
                    items
                }
                Err(err) => {
                    Self::log(&mut game_log, &format!("[警告] 扫描运行中应用失败：{err}"));
                    Vec::new()
                }
            }
        } else {
            Self::log(&mut game_log, "[提示] 打开游戏模式页面时按需采样内存与显存（后台常驻零显存采样负载）。");
            Vec::new()
        };
        let game_tune_optimized = crate::game_tune::read_system_tune_status().optimized;
        let mut guard_log = VecDeque::new();
        Self::log(&mut guard_log, "[提示] 已检测当前系统防护、更新与智能应用控制状态。");
        Self {
            config,
            store,
            eco,
            guard: Guard::read(),
            game_items,
            game_session: GameSession::default(),
            game_tune_optimized,
            game_offset: 0,
            game_busy: false,
            page,
            admin: if preview && preview_admin { true } else { win::elevated() },
            guard_busy: false,
            autostart: win::autostart(),
            watching: false,
            selected: None,
            offset: 0,
            hover: None,
            down: None,
            focus: None,
            eco_log,
            game_log,
            guard_log,
        }
    }

    pub fn log(log: &mut VecDeque<String>, message: &str) {
        let time = win::timestamp();
        for line in message.lines() {
            log.push_back(format!("[{}] {line}", &time[11..]));
            if log.len() > 200 {
                log.pop_front();
            }
        }
    }
}

struct View<'a> {
    c: &'a Canvas,
    model: &'a Model,
    hits: Vec<Hit>,
}

fn palette(tone: Tone) -> (u32, u32, u32) {
    match tone {
        Tone::Green => (0xf0fdf4, 0xbbf7d0, GREEN_TEXT),
        Tone::Red => (0xfef2f2, 0xfecaca, RED_TEXT),
        Tone::Amber => (0xfffbeb, 0xfde68a, AMBER_TEXT),
        Tone::Gray => (0xf1f5f9, 0xcbd5e1, MUTED),
    }
}

impl View<'_> {
    fn text(&self, rect: Rect, text: &str, font: Font, color: u32) {
        self.c.text(rect, text, font, color, DT_LEFT);
    }

    fn card(&self, rect: Rect) {
        let Rect(x, y, w, h) = rect;
        self.c.rounded(Rect(x, y + 2, w, h), 12, 0xecf0f6, 0xecf0f6);
        self.c.rounded(rect, 12, WHITE, BORDER);
    }

    fn button(&mut self, rect: Rect, label: &str, action: Action, style: ButtonStyle, enabled: bool) {
        let active = self.model.hover == Some(action) && enabled;
        let down = self.model.down == Some(action) && active;
        let (fill, mut border, color) = if !enabled {
            (0xf8fafc, BORDER, 0x94a3b8)
        } else {
            match style {
                ButtonStyle::PrimaryBlue => {
                    let bg = if down { 0x124398 } else if active { 0x1d5fd6 } else { BLUE };
                    (bg, bg, WHITE)
                }
                ButtonStyle::Outline => {
                    let bg = if down { ACTIVE } else if active { 0xf0f6ff } else { WHITE };
                    (bg, 0xcbd5e1, PRIMARY)
                }
                ButtonStyle::SoftBlue => {
                    let bg = if down { 0xbfdbfe } else if active { 0xdbeafe } else { 0xeff6ff };
                    (bg, 0x93c5fd, BLUE_TEXT)
                }
                ButtonStyle::SoftSuccess => {
                    let bg = if down { 0xbbf7d0 } else if active { 0xdcfce7 } else { 0xf0fdf4 };
                    (bg, 0x86efac, GREEN_TEXT)
                }
                ButtonStyle::SoftDanger => {
                    let bg = if down { 0xfecaca } else if active { 0xfee2e2 } else { 0xfef2f2 };
                    (bg, 0xfca5a5, RED_TEXT)
                }
                ButtonStyle::SoftWarning => {
                    let bg = if down { 0xfde68a } else if active { 0xfef3c7 } else { 0xfffbeb };
                    (bg, 0xfcd34d, AMBER_TEXT)
                }
            }
        };
        if enabled && self.model.focus == Some(action) {
            border = BLUE_TEXT;
        }
        self.c.rounded(rect, 7, fill, border);
        let Rect(x, y, w, h) = rect;
        let font = if h <= 24 { Font::Small } else { Font::Body };
        self.c.text(Rect(x + 4, y, (w - 8).max(1), h), label, font, color, DT_CENTER);
        if enabled {
            self.hits.push(Hit(rect, action));
        }
    }

    fn pill(&mut self, rect: Rect, label: &str, tone: Tone, action: Option<Action>) {
        let (fill, mut border, color) = palette(tone);
        if action.is_some() && (self.model.hover == action || self.model.focus == action) {
            border = color;
        }
        let Rect(x, y, w, h) = rect;
        self.c.rounded(rect, h / 2, fill, border);
        self.c.rounded(Rect(x + 10, y + (h - 6) / 2, 6, 6), 3, color, color);
        self.text(Rect(x + 22, y, (w - 27).max(1), h), label, Font::Small, color);
        if let Some(action) = action {
            self.hits.push(Hit(rect, action));
        }
    }

    fn check_colored(
        &mut self,
        rect: Rect,
        label: &str,
        checked: bool,
        action: Action,
        text_color: u32,
        enabled: bool,
    ) {
        let Rect(x, y, w, h) = rect;
        let top = y + (h - 14) / 2;
        let border = if !enabled {
            BORDER
        } else if self.model.hover == Some(action) || self.model.focus == Some(action) {
            BLUE
        } else {
            0x94a3b8
        };
        let fill = if checked {
            if enabled { BLUE } else { 0x93c5fd }
        } else {
            WHITE
        };
        self.c.rounded(Rect(x, top, 14, 14), 3, fill, if checked { fill } else { border });
        if checked {
            self.c.line(&[(x + 3, top + 7), (x + 6, top + 10), (x + 11, top + 4)], WHITE, 1.6);
        }
        self.text(
            Rect(x + 21, y, (w - 21).max(1), h),
            label,
            Font::Small,
            if enabled { text_color } else { 0x94a3b8 },
        );
        if enabled {
            self.hits.push(Hit(rect, action));
        }
    }

    fn check(&mut self, rect: Rect, label: &str, checked: bool, action: Action) {
        self.check_colored(rect, label, checked, action, PRIMARY, true);
    }

    fn icon(&self, page: Page, x: i32, y: i32, color: u32) {
        let line = |coords: &[(i32, i32)]| {
            let points: Vec<_> = coords.iter().map(|&(px, py)| (x + px, y + py)).collect();
            self.c.line(&points, color, 1.45);
        };
        match page {
            Page::Overview => {
                for (px, py) in [(1, 1), (10, 1), (1, 10), (10, 10)] {
                    line(&[(px, py), (px + 6, py), (px + 6, py + 6), (px, py + 6), (px, py)]);
                }
            }
            Page::Eco => {
                line(&[(2, 15), (3, 7), (7, 4), (16, 2), (15, 9), (12, 14), (5, 15), (2, 17)]);
                line(&[(4, 14), (8, 10), (12, 7)]);
            }
            Page::Game => {
                // Clean anti-aliased gamepad outline + D-pad + action buttons
                line(&[
                    (4, 5), (14, 5), (17, 8), (17, 13), (15, 15), (12, 12),
                    (6, 12), (3, 15), (1, 13), (1, 8), (4, 5),
                ]);
                line(&[(4, 9), (8, 9)]);
                line(&[(6, 7), (6, 11)]);
                line(&[(12, 8), (13, 8)]);
                line(&[(14, 10), (15, 10)]);
            }
            Page::Guard => {
                line(&[(9, 1), (16, 4), (15, 11), (12, 15), (9, 17), (4, 14), (2, 10), (2, 4), (9, 1)]);
                line(&[(5, 8), (8, 11), (12, 6)]);
            }
            Page::Settings => {
                line(&[
                    (7, 2), (11, 2), (12, 4), (15, 4), (17, 7), (15, 9), (16, 12), (14, 15), (11, 14),
                    (10, 17), (7, 17), (6, 14), (3, 15), (1, 12), (3, 9), (1, 7), (3, 4), (6, 4), (7, 2),
                ]);
                line(&[(7, 7), (11, 7), (12, 9), (11, 12), (7, 12), (6, 9), (7, 7)]);
            }
        }
    }

    fn frame(&mut self) {
        self.c.fill(Rect(0, 0, WIDTH, HEIGHT), SURFACE);
        self.c.fill(Rect(0, 0, WIDTH, 52), WHITE);
        self.c.fill(Rect(0, 52, 186, 598), SIDEBAR);
        self.c.fill(Rect(185, 52, 1, 598), DIVIDER);
        self.c.fill(Rect(0, 51, WIDTH, 1), DIVIDER);
        self.c.rounded(Rect(18, 12, 28, 28), 8, BLUE, BLUE);
        self.icon(Page::Overview, 23, 17, WHITE);
        self.text(Rect(54, 0, 200, 52), "嘉豪工具箱", Font::Heading, PRIMARY);
        let admin = self.model.admin;
        self.pill(
            Rect(674, 14, 120, 24),
            if admin { "管理员模式" } else { "普通模式" },
            if admin { Tone::Green } else { Tone::Gray },
            (!admin).then_some(Action::Elevate),
        );
        self.c.text(Rect(798, 14, 45, 24), "v2.2.1", Font::Mono, MUTED, DT_RIGHT);
        for (page, label, y) in [
            (Page::Overview, "总览", 68),
            (Page::Eco, "效率管理", 112),
            (Page::Game, "游戏模式", 156),
            (Page::Guard, "防护与更新", 200),
            (Page::Settings, "通用设置", 596),
        ] {
            let rect = Rect(12, y, 162, 38);
            let action = Action::Nav(page);
            let active = page == self.model.page;
            let hover = self.model.hover == Some(action) || self.model.focus == Some(action);
            if active || hover {
                let bg = if active { ACTIVE } else { 0xe8effa };
                self.c.rounded(rect, 8, bg, if self.model.focus == Some(action) { BLUE_TEXT } else { bg });
            }
            let color = if active { BLUE_TEXT } else { SECONDARY };
            self.icon(page, 25, y + 10, color);
            self.text(Rect(51, y, 116, 38), label, if active { Font::Bold } else { Font::Body }, color);
            self.hits.push(Hit(rect, action));
        }
    }

    fn title(&self, label: &str, subtitle: &str) {
        self.text(Rect(212, 62, 350, 30), label, Font::Title, PRIMARY);
        self.text(Rect(214, 93, 610, 22), subtitle, Font::Body, MUTED);
    }

    fn overview(&mut self) {
        self.title("总览", "快速查看后台效率与 Windows 状态");
        for (x, page, heading, subtitle) in [
            (212, Page::Eco, "效率管理", "为选定应用管理后台效率模式"),
            (532, Page::Guard, "防护与更新", "查看安全防护及系统更新状态"),
        ] {
            self.card(Rect(x, 150, 302, 366));
            self.c.rounded(Rect(x + 22, 174, 40, 40), 11, BADGE, BADGE);
            self.icon(page, x + 33, 185, BLUE_TEXT);
            self.text(Rect(x + 22, 224, 258, 25), heading, Font::Heading, PRIMARY);
            self.text(Rect(x + 22, 251, 258, 22), subtitle, Font::Body, MUTED);
        }
        let m = self.model;
        self.kv(234, 294, "自动监控", if m.watching { "运行中" } else { "已停止" }, if m.watching { Tone::Green } else { Tone::Gray });
        self.kv(234, 336, "已选应用", &format!("{} 个", m.config.apps.iter().filter(|app| app.enabled).count()), Tone::Gray);
        self.kv(
            234,
            378,
            "前台自动豁免",
            if m.config.enable_foreground_exemption { "开启" } else { "关闭" },
            if m.config.enable_foreground_exemption { Tone::Green } else { Tone::Gray },
        );
        self.kv(554, 294, "Microsoft Defender", m.guard.defender.badge, m.guard.defender.tone);
        self.kv(554, 336, "Windows 更新", m.guard.update.badge, m.guard.update.tone);
        self.kv(554, 378, "智能应用控制", m.guard.sac.badge, m.guard.sac.tone);
        self.button(Rect(234, 450, 126, 38), "管理应用  →", Action::Nav(Page::Eco), ButtonStyle::PrimaryBlue, true);
        self.button(Rect(554, 450, 126, 38), "查看状态  →", Action::Nav(Page::Guard), ButtonStyle::Outline, true);
        self.card(Rect(212, 540, 622, 52));
        let active = m.eco.matches.iter().flatten().filter(|item| item.process.eco == Some(true)).count();
        let count: usize = m.eco.matches.iter().map(Vec::len).sum();
        let game_text = if m.game_session.active {
            format!("加速中(省 {:.1}GB)", m.game_session.freed_ram_mb / 1024.0)
        } else if m.config.game_mode_auto_detect {
            "自动待命".into()
        } else {
            "未开启".into()
        };
        self.text(
            Rect(228, 550, 412, 32),
            &format!("效率进程：{active}/{count}  ·  游戏模式：{game_text}  ·  商店：{}", m.guard.store),
            Font::Small,
            SECONDARY,
        );
        self.button(
            Rect(644, 552, 82, 28),
            "游戏模式",
            Action::Nav(Page::Game),
            if m.game_session.active { ButtonStyle::SoftSuccess } else { ButtonStyle::SoftBlue },
            true,
        );
        self.button(Rect(732, 552, 86, 28), "刷新状态", Action::Refresh, ButtonStyle::Outline, !m.guard_busy);
    }

    fn kv(&mut self, x: i32, y: i32, label: &str, value: &str, tone: Tone) {
        let w = self.c.measured(value, Font::Small) + 32;
        self.text(Rect(x, y, (248 - w).max(60), 40), label, Font::Body, SECONDARY);
        self.pill(Rect(x + 258 - w, y + 9, w, 22), value, tone, None);
        self.c.fill(Rect(x, y + 40, 258, 1), HAIRLINE);
    }

    fn eco(&mut self) {
        self.title("效率管理", "后台自动应用 EcoQoS 效率模式，切回前台即时恢复原状态");
        let m = self.model;
        self.pill(
            Rect(578, 72, 122, 26),
            if m.watching { "监控运行中" } else { "监控已停止" },
            if m.watching { Tone::Green } else { Tone::Gray },
            None,
        );
        self.button(
            Rect(710, 69, 124, 32),
            if m.watching { "停止自动监控" } else { "开启自动监控" },
            Action::ToggleWatch,
            if m.watching { ButtonStyle::SoftDanger } else { ButtonStyle::PrimaryBlue },
            true,
        );
        self.card(Rect(212, 126, 622, 46));
        let selected = m.selected.is_some_and(|i| i < m.config.apps.len());
        for (x, w, text, action, style, enabled) in [
            (224, 108, "+ 运行中应用", Action::PickRunning, ButtonStyle::PrimaryBlue, true),
            (338, 92, "+ 选择程序", Action::PickFile, ButtonStyle::Outline, true),
            (436, 80, "查看进程", Action::Details, ButtonStyle::Outline, selected),
            (522, 58, "移除", Action::Remove, ButtonStyle::SoftDanger, selected),
            (648, 84, "立即生效", Action::Apply, ButtonStyle::SoftSuccess, true),
            (738, 84, "精准还原", Action::Restore, ButtonStyle::SoftWarning, true),
        ] {
            self.button(Rect(x, 134, w, 30), text, action, style, enabled);
        }

        self.card(Rect(212, 182, 622, 314));
        let total = m.config.apps.len();
        let needs_scroll = total > 10;
        let table_w = if needs_scroll { 586 } else { 598 };
        self.c.fill(Rect(224, 194, table_w, 26), 0xf1f5f9);
        for (x, w, name) in [
            (248, 113, "应用名称"),
            (365, 133, "主程序"),
            (502, 69, "效率 / 进程"),
            (574, 64, "工作集"),
            (640, table_w - 420, "状态"),
        ] {
            self.text(Rect(x, 194, w, 26), name, Font::Small, SECONDARY);
        }
        if m.config.apps.is_empty() {
            self.text(Rect(240, 235, 520, 26), "暂无应用。可从运行中应用或程序文件添加。", Font::Body, MUTED);
        }
        for (row, (i, app)) in m.config.apps.iter().enumerate().skip(m.offset).take(10).enumerate() {
            let y = 220 + row as i32 * 26;
            let action = Action::Select(i);
            let rect = Rect(245, y, table_w - 21, 26);
            let is_sel = m.selected == Some(i);
            if is_sel || m.hover == Some(action) || m.focus == Some(action) {
                self.c.fill(Rect(224, y, table_w, 26), if is_sel { ACTIVE } else { 0xf0f6ff });
            }
            self.check(Rect(228, y, 17, 26), "", app.enabled, Action::Enable(i));
            self.hits.push(Hit(rect, action));
            let processes = m.eco.matches.get(i).map(Vec::as_slice).unwrap_or_default();
            let running = processes.len();
            let active = processes.iter().filter(|p| p.process.eco == Some(true)).count();
            let mem = processes.iter().filter_map(|p| p.process.mb).reduce(|a, b| a + b);
            let (status, status_color) = if !app.enabled {
                if running > 0 { ("运行中（未启用接管）", MUTED) } else { ("未勾选", MUTED) }
            } else if running == 0 {
                ("未运行（启动后自动捕获）", MUTED)
            } else if m.config.enable_foreground_exemption && m.eco.foreground == Some(i) {
                ("前台使用中（自动豁免）", BLUE_TEXT)
            } else if active > 0 && active == running {
                ("后台效率模式生效中", GREEN_TEXT)
            } else if active > 0 {
                ("部分进程已开启效率模式", AMBER_TEXT)
            } else if m.watching {
                ("待后台接管", PRIMARY)
            } else {
                ("待开启监控", PRIMARY)
            };
            let name = if app.display_name.is_empty() { &app.primary_exe } else { &app.display_name };
            for (x, w, value, color) in [
                (248, 113, name.clone(), PRIMARY),
                (365, 133, app.primary_exe.clone(), SECONDARY),
                (502, 69, format!("{active} / {running}"), PRIMARY),
                (574, 64, mem.map_or_else(|| "—".into(), |mb| format!("{mb:.0} MB")), PRIMARY),
                (640, table_w - 420, status.into(), status_color),
            ] {
                self.text(Rect(x, y, w, 26), &value, Font::Small, color);
            }
            self.c.fill(Rect(224, y + 25, table_w, 1), HAIRLINE);
        }

        // Visual scrollbar indicator for > 10 apps
        if needs_scroll {
            let track_x = 814;
            let track_y = 220;
            let track_h = 260;
            self.c.rounded(Rect(track_x, track_y, 7, track_h), 3, 0xf1f5f9, 0xe2e8f0);
            let max_offset = total.saturating_sub(10).max(1);
            let thumb_h = ((10 * track_h) / total as i32).clamp(28, track_h - 8);
            let thumb_travel = (track_h - thumb_h).max(1);
            let thumb_y = track_y + (m.offset as i32 * thumb_travel) / max_offset as i32;
            self.c.rounded(Rect(track_x + 1, thumb_y, 5, thumb_h), 2, 0x94a3b8, 0x94a3b8);
            // Click above/below thumb to page up/down
            if thumb_y > track_y {
                self.hits.push(Hit(Rect(track_x - 2, track_y, 11, thumb_y - track_y), Action::EcoScrollPage(-5)));
            }
            let below_y = thumb_y + thumb_h;
            if below_y < track_y + track_h {
                self.hits.push(Hit(Rect(track_x - 2, below_y, 11, track_y + track_h - below_y), Action::EcoScrollPage(5)));
            }
            self.c.text(
                Rect(560, 480, 262, 14),
                &format!("显示 {}-{} / 共 {} 项（滚轮翻页）", m.offset + 1, (m.offset + 10).min(total), total),
                Font::Small,
                MUTED,
                DT_RIGHT,
            );
        }

        self.card(Rect(212, 506, 622, 128));
        self.check(Rect(226, 514, 116, 26), "前台自动豁免", m.config.enable_foreground_exemption, Action::Foreground);
        self.text(Rect(345, 514, 74, 26), "后台优先级", Font::Small, SECONDARY);
        self.button(
            Rect(418, 514, 151, 26),
            priority_label(&m.config.priority_class),
            Action::Priority,
            ButtonStyle::Outline,
            true,
        );
        self.text(Rect(578, 514, 134, 26), "双击应用行看详情", Font::Small, MUTED);
        self.button(Rect(718, 516, 48, 22), "复制", Action::EcoCopy, ButtonStyle::Outline, !m.eco_log.is_empty());
        self.button(Rect(772, 516, 48, 22), "清空", Action::EcoClear, ButtonStyle::Outline, !m.eco_log.is_empty());
        self.logs(Rect(226, 544, 594, 78), &m.eco_log);
    }

    fn logs(&self, rect: Rect, log: &VecDeque<String>) {
        let Rect(x, y, w, h) = rect;
        self.c.rounded(rect, 6, 0xf8fafc, BORDER);
        let count = ((h - 8) / 16).max(1) as usize;
        for (i, line) in log.iter().skip(log.len().saturating_sub(count)).enumerate() {
            self.text(Rect(x + 8, y + 4 + i as i32 * 16, (w - 16).max(1), 16), line, Font::Mono, SECONDARY);
        }
    }

    fn game(&mut self) {
        self.title("游戏模式", "进游戏自动释放显存内存 + 后台压至能效核，退游戏无损恢复");
        let m = self.model;
        let active = m.game_session.active;
        let idle = !m.game_busy;

        let (pill_text, pill_tone) = if m.game_busy {
            ("正在处理中...", Tone::Amber)
        } else if active {
            if m.game_session.auto_triggered {
                ("自动加速运行中", Tone::Green)
            } else {
                ("游戏加速运行中", Tone::Green)
            }
        } else if m.config.game_mode_auto_detect {
            ("自动感知待命中", Tone::Green)
        } else {
            ("自动感知已关闭", Tone::Gray)
        };
        self.pill(Rect(546, 71, 134, 26), pill_text, pill_tone, None);

        let main_label = if active {
            if m.config.game_mode_restore_on_exit && !m.game_session.suspended_apps.is_empty() {
                "退出并恢复应用"
            } else {
                "退出游戏模式"
            }
        } else {
            "立即开启加速"
        };
        self.button(
            Rect(688, 68, 146, 32),
            main_label,
            Action::ToggleGameMode,
            if active { ButtonStyle::SoftSuccess } else { ButtonStyle::PrimaryBlue },
            idle,
        );

        // Resource estimate + action bar
        self.card(Rect(212, 124, 622, 46));
        if active {
            let game_prefix = m
                .game_session
                .game_name
                .as_deref()
                .map(|n| format!("《{n}》· "))
                .unwrap_or_default();
            let summary = format!(
                "{game_prefix}省 {} 内存 / {} 显存 · 压制 {} 进程",
                format_mb(m.game_session.freed_ram_mb),
                format_mb(m.game_session.freed_vram_mb),
                m.game_session.throttled_procs.len(),
            );
            self.text(Rect(224, 134, 286, 26), &summary, Font::Bold, GREEN_TEXT);
        } else {
            let mut sel_count = 0usize;
            let mut sel_ram = 0.0;
            let mut sel_vram = 0.0;
            for item in &m.game_items {
                if item.selected {
                    sel_count += 1;
                    sel_ram += item.ram_mb;
                    sel_vram += item.vram_mb;
                }
            }
            let summary = if sel_count == 0 {
                format!(
                    "勾选关闭大户，其余压 E-Core（已登记 {} 游戏）",
                    m.config.game_mode_games.iter().filter(|g| g.enabled).count()
                )
            } else {
                format!(
                    "已选关闭 {sel_count} 项 · 省 {} 内存 / {} 显存",
                    format_mb(sel_ram),
                    format_mb(sel_vram)
                )
            };
            self.text(
                Rect(224, 134, 280, 26),
                &summary,
                Font::Small,
                if sel_count > 0 { BLUE_TEXT } else { SECONDARY },
            );
        }

        let enabled_games = m.config.game_mode_games.iter().filter(|g| g.enabled).count();
        let games_label = if enabled_games > 0 {
            format!("游戏列表({enabled_games})")
        } else {
            "游戏列表".into()
        };
        self.button(Rect(508, 133, 92, 28), &games_label, Action::GameManageList, ButtonStyle::SoftBlue, idle);
        self.button(
            Rect(606, 133, 74, 28),
            if m.game_tune_optimized { "底层已优" } else { "底层调优" },
            Action::GameSystemTune,
            if m.game_tune_optimized { ButtonStyle::SoftSuccess } else { ButtonStyle::Outline },
            idle,
        );
        self.button(Rect(686, 133, 74, 28), "选高占用", Action::GameSelectHeavy, ButtonStyle::Outline, idle && !active);
        self.button(Rect(766, 133, 56, 28), "刷新", Action::GameRefresh, ButtonStyle::Outline, idle);

        // Running apps / suspended apps list card (8 visible rows)
        self.card(Rect(212, 178, 622, 274));
        const VISIBLE_ROWS: usize = 8;
        if active {
            let total = m.game_session.suspended_apps.len();
            let needs_scroll = total > VISIBLE_ROWS;
            let table_w = if needs_scroll { 586 } else { 598 };
            self.c.fill(Rect(224, 188, table_w, 24), 0xf0fdf4);
            for (x, w, name) in [
                (234, 152, "本次已关闭的应用"),
                (390, 124, "主程序"),
                (518, 76, "释放内存"),
                (598, 74, "释放显存"),
                (676, table_w - 456, "退出游戏模式时动作"),
            ] {
                self.text(Rect(x, 188, w, 24), name, Font::Small, GREEN_TEXT);
            }
            if total == 0 {
                let msg = format!(
                    "游戏加速运行中：已压制 {} 个后台进程至能效核、提优 {} 个游戏进程，退出后自动精准还原。",
                    m.game_session.throttled_procs.len(),
                    m.game_session.boosted_procs.len()
                );
                self.text(Rect(236, 224, 570, 26), &msg, Font::Body, SECONDARY);
            } else {
                let offset = m.game_offset.min(total.saturating_sub(VISIBLE_ROWS));
                let restore_note = if m.config.game_mode_restore_on_exit {
                    "退出时自动重新启动"
                } else {
                    "仅记录（不自动重开）"
                };
                for (row, app) in m.game_session.suspended_apps.iter().skip(offset).take(VISIBLE_ROWS).enumerate() {
                    let y = 212 + row as i32 * 26;
                    for (x, w, val, color) in [
                        (234, 152, app.display_name.clone(), PRIMARY),
                        (390, 124, app.primary_exe.clone(), SECONDARY),
                        (518, 76, format_mb(app.ram_mb), GREEN_TEXT),
                        (598, 74, if app.vram_mb >= 1.0 { format_mb(app.vram_mb) } else { "—".into() }, AMBER_TEXT),
                        (676, table_w - 456, restore_note.into(), BLUE_TEXT),
                    ] {
                        self.text(Rect(x, y, w, 26), &val, Font::Small, color);
                    }
                    self.c.fill(Rect(224, y + 25, table_w, 1), HAIRLINE);
                }
                if needs_scroll {
                    self.draw_scrollbar(814, 212, 208, offset, VISIBLE_ROWS, total, Action::GameScrollPage(-4), Action::GameScrollPage(4));
                    self.c.text(
                        Rect(560, 428, 262, 16),
                        &format!("显示 {}-{} / 共 {} 项（滚轮翻页）", offset + 1, (offset + VISIBLE_ROWS).min(total), total),
                        Font::Small,
                        MUTED,
                        DT_RIGHT,
                    );
                }
            }
        } else {
            let total = m.game_items.len();
            let needs_scroll = total > VISIBLE_ROWS;
            let table_w = if needs_scroll { 586 } else { 598 };
            self.c.fill(Rect(224, 188, table_w, 24), 0xf1f5f9);
            for (x, w, name) in [
                (248, 134, "应用名称"),
                (386, 42, "进程"),
                (432, 76, "内存 (RAM)"),
                (512, 76, "显存 (VRAM)"),
                (592, table_w - 372, "进游戏时自动动作"),
            ] {
                self.text(Rect(x, 188, w, 24), name, Font::Small, SECONDARY);
            }
            if total == 0 {
                self.text(Rect(236, 224, 560, 26), "当前未发现可管理的运行中用户应用，可点「刷新」重试。", Font::Body, MUTED);
            } else {
                let offset = m.game_offset.min(total.saturating_sub(VISIBLE_ROWS));
                for (row, (i, item)) in m.game_items.iter().enumerate().skip(offset).take(VISIBLE_ROWS).enumerate() {
                    let y = 212 + row as i32 * 26;
                    let action = Action::GameToggleItem(i);
                    let hovered = m.hover == Some(action) || m.focus == Some(action);
                    if item.selected || hovered {
                        self.c.fill(Rect(224, y, table_w, 26), if item.selected { 0xeff6ff } else { 0xf8fafc });
                    }
                    self.check_colored(Rect(228, y, 17, 26), "", item.selected, action, PRIMARY, idle);
                    if idle {
                        self.hits.push(Hit(Rect(245, y, table_w - 21, 26), action));
                    }
                    let ram_color = if item.ram_mb >= 500.0 { RED_TEXT } else if item.ram_mb >= 150.0 { AMBER_TEXT } else { PRIMARY };
                    let (vram_str, vram_color) = if item.vram_mb >= 1.0 {
                        (
                            format_mb(item.vram_mb),
                            if item.vram_mb >= 60.0 { RED_TEXT } else if item.vram_mb >= 20.0 { AMBER_TEXT } else { PRIMARY },
                        )
                    } else {
                        ("—".into(), MUTED)
                    };
                    let (tier_note, tier_color) = if item.selected {
                        ("彻底关闭（释放显存与内存）", RED_TEXT)
                    } else if item.protected {
                        ("硬件/代理保护（不干预）", BLUE_TEXT)
                    } else if m.config.game_mode_throttle_background {
                        ("压至 E-Core 能效核（保活不抢帧）", AMBER_TEXT)
                    } else {
                        ("保持运行（不干预）", MUTED)
                    };
                    for (x, w, val, color) in [
                        (248, 134, item.display_name.clone(), PRIMARY),
                        (386, 42, format!("{}个", item.pids.len()), SECONDARY),
                        (432, 76, format_mb(item.ram_mb), ram_color),
                        (512, 76, vram_str, vram_color),
                        (592, table_w - 372, tier_note.into(), tier_color),
                    ] {
                        self.text(Rect(x, y, w, 26), &val, Font::Small, color);
                    }
                    self.c.fill(Rect(224, y + 25, table_w, 1), HAIRLINE);
                }
                if needs_scroll {
                    self.draw_scrollbar(814, 212, 208, offset, VISIBLE_ROWS, total, Action::GameScrollPage(-4), Action::GameScrollPage(4));
                    self.c.text(
                        Rect(560, 428, 262, 16),
                        &format!("显示 {}-{} / 共 {} 项（滚轮翻页）", offset + 1, (offset + VISIBLE_ROWS).min(total), total),
                        Font::Small,
                        MUTED,
                        DT_RIGHT,
                    );
                }
            }
        }

        // Bottom auto-optimization strategy + log card (fits completely within y=460..636)
        self.card(Rect(212, 460, 622, 176));
        self.check_colored(
            Rect(226, 465, 264, 19),
            "检测到游戏自动开启 / 退出自动恢复",
            m.config.game_mode_auto_detect,
            Action::GameOptAutoDetect,
            PRIMARY,
            idle,
        );
        self.check_colored(
            Rect(500, 465, 320, 19),
            "智能探测全屏高显存 3D 游戏（免逐个登记）",
            m.config.game_mode_auto_detect_fullscreen,
            Action::GameOptAutoFullscreen,
            if m.config.game_mode_auto_detect { PRIMARY } else { MUTED },
            idle && m.config.game_mode_auto_detect,
        );
        self.check_colored(
            Rect(226, 486, 264, 19),
            "其余后台自动压至 E-Core 能效核",
            m.config.game_mode_throttle_background,
            Action::GameOptThrottleBg,
            PRIMARY,
            idle && !active,
        );
        self.check_colored(
            Rect(500, 486, 320, 19),
            "游戏主进程提优（High + 解除 EcoQoS）",
            m.config.game_mode_boost_game_process,
            Action::GameOptBoostGame,
            PRIMARY,
            idle && !active,
        );
        self.check_colored(
            Rect(226, 507, 264, 19),
            "退出游戏模式时自动重开已关闭应用",
            m.config.game_mode_restore_on_exit,
            Action::GameOptRestore,
            PRIMARY,
            idle,
        );
        self.check_colored(
            Rect(500, 507, 320, 19),
            "临时切换高性能电源计划（用 GHelper 建议关）",
            m.config.game_mode_switch_power_plan,
            Action::GameOptPowerPlan,
            if m.config.game_mode_switch_power_plan { AMBER_TEXT } else { SECONDARY },
            idle && !active,
        );
        self.text(Rect(226, 529, 320, 20), "运行日志", Font::Small, SECONDARY);
        self.button(Rect(720, 529, 48, 20), "复制", Action::GameCopy, ButtonStyle::Outline, !m.game_log.is_empty());
        self.button(Rect(772, 529, 48, 20), "清空", Action::GameClear, ButtonStyle::Outline, !m.game_log.is_empty());
        self.logs(Rect(226, 552, 594, 76), &m.game_log);
    }

    fn draw_scrollbar(
        &mut self,
        track_x: i32,
        track_y: i32,
        track_h: i32,
        offset: usize,
        visible: usize,
        total: usize,
        up_action: Action,
        down_action: Action,
    ) {
        self.c.rounded(Rect(track_x, track_y, 7, track_h), 3, 0xf1f5f9, 0xe2e8f0);
        let max_offset = total.saturating_sub(visible).max(1);
        let thumb_h = ((visible as i32 * track_h) / total as i32).clamp(26, track_h - 8);
        let thumb_travel = (track_h - thumb_h).max(1);
        let thumb_y = track_y + (offset as i32 * thumb_travel) / max_offset as i32;
        self.c.rounded(Rect(track_x + 1, thumb_y, 5, thumb_h), 2, 0x94a3b8, 0x94a3b8);
        if thumb_y > track_y {
            self.hits.push(Hit(Rect(track_x - 2, track_y, 11, thumb_y - track_y), up_action));
        }
        let below_y = thumb_y + thumb_h;
        if below_y < track_y + track_h {
            self.hits.push(Hit(Rect(track_x - 2, below_y, 11, track_y + track_h - below_y), down_action));
        }
    }

    fn guard(&mut self) {
        self.title("防护与更新", "管理 Microsoft Defender、Windows 自动更新与智能应用控制");
        let m = self.model;
        let idle = !m.guard_busy;
        self.button(Rect(622, 66, 92, 30), "刷新状态", Action::Refresh, ButtonStyle::Outline, idle);
        self.button(Rect(722, 66, 112, 30), "一键恢复默认", Action::RestoreAllDefaults, ButtonStyle::SoftBlue, idle);

        let mut y = 118;
        if !m.admin {
            self.c.rounded(Rect(212, y, 622, 36), 10, 0xfffbeb, 0xfde68a);
            self.text(Rect(226, y, 444, 36), "当前为普通模式（仅可查看状态），修改系统配置需管理员权限", Font::Small, AMBER_TEXT);
            self.button(Rect(682, y + 5, 140, 26), "以管理员身份重启", Action::Elevate, ButtonStyle::PrimaryBlue, idle);
            y += 43;
        }

        // Card 1: Microsoft Defender
        self.card(Rect(212, y, 622, 92));
        self.text(Rect(228, y + 6, 370, 20), "Microsoft Defender（微软防病毒）", Font::Bold, PRIMARY);
        let tamper_color = if m.guard.tamper_state == TamperState::Enabled { AMBER_TEXT } else { MUTED };
        self.c.text(Rect(606, y + 6, 212, 20), &format!("篡改保护：{}", m.guard.tamper), Font::Small, tamper_color, DT_RIGHT);
        self.pill(Rect(228, y + 28, 590, 24), &m.guard.defender.summary, m.guard.defender.tone, None);
        self.button(Rect(228, y + 58, 118, 26), "停用 Defender", Action::DisableDefender, ButtonStyle::SoftDanger, idle);
        self.button(Rect(354, y + 58, 118, 26), "启用 Defender", Action::EnableDefender, ButtonStyle::SoftSuccess, idle);
        self.button(Rect(624, y + 58, 90, 26), "安全中心", Action::Defender, ButtonStyle::Outline, true);
        self.button(Rect(722, y + 58, 96, 26), "加入排除项", Action::AddExclusion, ButtonStyle::Outline, idle);
        y += 99;

        // Card 2: Windows Update
        self.card(Rect(212, y, 622, 162));
        self.text(Rect(228, y + 6, 344, 20), "Windows 自动更新（Windows Update）", Font::Bold, PRIMARY);
        let store_color = if m.guard.store_disabled { RED_TEXT } else { GREEN_TEXT };
        self.c.text(Rect(574, y + 6, 244, 20), &format!("微软商店：{}", m.guard.store), Font::Small, store_color, DT_RIGHT);
        self.pill(Rect(228, y + 28, 590, 24), &m.guard.update.summary, m.guard.update.tone, None);
        let disable_label = if m.config.disable_store_install_service { "彻底禁用更新" } else { "暂停系统更新" };
        self.button(Rect(228, y + 58, 118, 26), disable_label, Action::DisableUpdates, ButtonStyle::SoftDanger, idle);
        self.button(Rect(354, y + 58, 108, 26), "启用更新", Action::EnableUpdates, ButtonStyle::SoftSuccess, idle);
        self.button(Rect(470, y + 58, 114, 26), "修复更新服务", Action::RepairUpdates, ButtonStyle::SoftBlue, idle);

        self.check_colored(
            Rect(228, y + 88, 316, 20),
            "保护服务设置（强化锁定防自动恢复）",
            m.config.protect_services,
            Action::ToggleProtectServices,
            PRIMARY,
            idle,
        );
        self.check_colored(
            Rect(558, y + 88, 240, 20),
            "隐藏任务栏更新图标",
            m.config.hide_tray_icon,
            Action::ToggleHideTrayIcon,
            PRIMARY,
            idle,
        );
        self.check_colored(
            Rect(228, y + 109, 590, 20),
            "彻底禁用底层服务（同时禁 wuauserv/dosvc/InstallService，会影响微软商店）",
            m.config.disable_store_install_service,
            Action::ToggleDisableStore,
            if m.config.disable_store_install_service { AMBER_TEXT } else { SECONDARY },
            idle,
        );

        let q_w = 140;
        let q_gap = 10;
        for (i, (text, action)) in [
            ("更新设置", Action::Update),
            ("系统服务", Action::Services),
            ("计划任务", Action::Tasks),
            ("疑难解答", Action::Troubleshoot),
        ]
        .into_iter()
        .enumerate()
        {
            self.button(
                Rect(228 + (q_w + q_gap) * i as i32, y + 133, q_w, 23),
                text,
                action,
                ButtonStyle::Outline,
                true,
            );
        }
        y += 169;

        // Card 3: Smart App Control
        self.card(Rect(212, y, 622, 104));
        self.text(Rect(228, y + 6, 590, 20), "智能应用控制（Smart App Control · Windows 11）", Font::Bold, PRIMARY);
        self.pill(Rect(228, y + 27, 590, 24), &m.guard.sac.summary, m.guard.sac.tone, None);
        let sac_enabled = idle && m.guard.sac_supported;
        self.button(Rect(228, y + 56, 142, 26), "关闭智能应用控制", Action::DisableSac, ButtonStyle::SoftDanger, sac_enabled);
        self.button(Rect(378, y + 56, 114, 26), "设为评估模式", Action::EvalSac, ButtonStyle::SoftWarning, sac_enabled);
        self.button(Rect(704, y + 56, 114, 26), "打开系统设置", Action::SmartApp, ButtonStyle::Outline, true);
        self.text(
            Rect(228, y + 84, 590, 16),
            "提示：修改后需重启电脑生效；部分 Win11 版本关闭后系统设置界面内可能无法直接重新开启。",
            Font::Small,
            MUTED,
        );
        y += 111;

        // Card 4: Operation Log (fits completely within 650px client height!)
        let height = (636 - y).max(86);
        self.card(Rect(212, y, 622, height));
        self.text(
            Rect(228, y + 5, 415, 20),
            if m.guard_busy { "操作日志（正在执行后台任务...）" } else { "操作日志" },
            Font::Bold,
            if m.guard_busy { BLUE_TEXT } else { SECONDARY },
        );
        self.button(Rect(714, y + 4, 48, 21), "复制", Action::Copy, ButtonStyle::Outline, !m.guard_log.is_empty());
        self.button(Rect(768, y + 4, 48, 21), "清空", Action::Clear, ButtonStyle::Outline, !m.guard_log.is_empty());
        self.logs(Rect(228, y + 28, 590, (height - 35).max(36)), &m.guard_log);
    }

    fn settings(&mut self) {
        self.title("通用设置", "配置开机自启、系统托盘、效率管理策略与配置文件");
        let m = self.model;
        self.card(Rect(212, 134, 622, 132));
        self.text(Rect(230, 144, 550, 24), "启动与托盘驻留", Font::Bold, PRIMARY);
        self.check(Rect(230, 174, 550, 25), "开机静默自启（托盘常驻，开启时清理旧版自启项）", m.autostart, Action::Autostart);
        self.check(Rect(230, 202, 550, 25), "点击关闭按钮时最小化到右下角系统托盘（右键托盘图标可彻底退出）", m.config.minimize_to_tray_on_close, Action::MinTray);
        self.check(Rect(230, 230, 550, 25), "启动嘉豪工具箱时自动开启后台效率监控", m.config.auto_start_watcher, Action::AutoWatch);

        self.card(Rect(212, 280, 622, 144));
        self.text(Rect(230, 290, 262, 24), "效率管理策略", Font::Bold, PRIMARY);
        self.check(Rect(582, 290, 220, 24), "启用 EcoQoS 效率模式", m.config.enable_efficiency_mode, Action::Efficiency);
        self.text(Rect(230, 320, 105, 25), "后台进程优先级", Font::Small, SECONDARY);
        self.button(Rect(337, 320, 170, 25), priority_label(&m.config.priority_class), Action::Priority, ButtonStyle::Outline, true);
        self.text(Rect(567, 320, 107, 25), "扫描间隔（秒）", Font::Small, SECONDARY);
        self.button(Rect(672, 320, 71, 25), &format!("{}  ▾", m.config.poll_interval_seconds), Action::Poll, ButtonStyle::Outline, true);
        self.check(Rect(230, 354, 560, 24), "前台自动豁免（切到前台恢复原优先级与 EcoQoS）", m.config.enable_foreground_exemption, Action::Foreground);
        self.check(Rect(230, 382, 560, 24), "后台空闲冷内存清理（工作集缩减，默认关闭）", m.config.enable_idle_memory_trim, Action::Trim);

        self.card(Rect(212, 438, 622, 162));
        self.text(Rect(230, 449, 570, 24), "配置、权限与关于", Font::Bold, PRIMARY);
        self.text(Rect(230, 475, 585, 22), &format!("配置位置：{}", m.store.path.display()), Font::Small, MUTED);
        self.button(Rect(230, 508, 114, 30), "打开配置目录", Action::OpenDir, ButtonStyle::Outline, true);
        self.button(Rect(352, 508, 134, 30), "导入旧版效率配置", Action::Import, ButtonStyle::Outline, m.store.legacy_available());
        self.button(
            Rect(494, 508, 152, 30),
            if m.admin { "当前已是管理员模式" } else { "以管理员身份重启" },
            Action::Elevate,
            if m.admin { ButtonStyle::SoftSuccess } else { ButtonStyle::PrimaryBlue },
            !m.admin,
        );
        self.text(Rect(230, 558, 585, 22), "嘉豪工具箱 v2.2.1 · 原生 Rust (x64) 单文件零依赖 · 配置存放在 AppData", Font::Small, MUTED);
    }
}

fn format_mb(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{:.0} MB", mb)
    }
}

pub fn priority_label(priority: &str) -> &'static str {
    match priority.to_ascii_lowercase().as_str() {
        "idle" => "低 (Idle)  ▾",
        "normal" => "正常 (Normal)  ▾",
        _ => "低于正常 (Below Normal)  ▾",
    }
}

pub fn draw(canvas: &Canvas, model: &Model) -> Vec<Hit> {
    let mut view = View { c: canvas, model, hits: Vec::new() };
    view.frame();
    match model.page {
        Page::Overview => view.overview(),
        Page::Eco => view.eco(),
        Page::Game => view.game(),
        Page::Guard => view.guard(),
        Page::Settings => view.settings(),
    }
    view.hits
}
