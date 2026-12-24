use std::{cell::RefCell, mem::{size_of, zeroed}, ptr::{null, null_mut}};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
    UI::{Controls::*, HiDpi::AdjustWindowRectExForDpi, WindowsAndMessaging::*},
};
use crate::{
    config::{App, GameRule},
    draw::{Rect, scale},
    eco::{self, Candidate},
    game,
    game_tune,
    pages::Model,
    win::{self, wide},
};

unsafe fn paint_light_static(wparam: WPARAM) -> LRESULT {
    unsafe {
        let hdc = wparam as HDC;
        SetBkColor(hdc, 0x00FF_FFFF);
        SetTextColor(hdc, 0x002A_170F); // #0f172a in BGR
        GetStockObject(WHITE_BRUSH) as LRESULT
    }
}

fn apply_explorer_theme(hwnd: HWND) {
    type FnSetWindowTheme = unsafe extern "system" fn(HWND, *const u16, *const u16) -> i32;
    unsafe {
        let lib = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if lib.is_null() {
            return;
        }
        if let Some(p) = GetProcAddress(lib, b"SetWindowTheme\0".as_ptr()) {
            let func: FnSetWindowTheme = std::mem::transmute(p);
            let _ = func(hwnd, wide("Explorer").as_ptr(), null());
        }
        FreeLibrary(lib);
    }
}

const CLASS: &str = "JiahaoToolboxRustDialog";
const SEARCH: u16 = 201;
const FIRST: u16 = 202;
const SECOND: u16 = 203;
const LIST: u16 = 204;
const PICKER_COLUMNS: &[(&str, i32)] = &[
    ("应用名称", 156),
    ("主程序", 128),
    ("进程数", 54),
    ("内存", 68),
    ("窗口 / 可信目录", 268),
];
const DETAIL_COLUMNS: &[(&str, i32)] = &[("进程",158),("PID",58),("匹配来源",134),("效率",51),("优先级",72),("工作集",68),("工具接管",65),("完整路径",520)];

#[derive(Clone, Copy, Default)]
pub enum Result { #[default] Close, Apply, Restore }

struct Dialog {
    window: HWND,
    list: HWND,
    search: HWND,
    preview: HWND,
    font: HFONT,
    dpi: u32,
    result: Result,
    done: bool,
    picker: bool,
    candidates: Vec<Candidate>,
    already_added: Vec<bool>,
    rows: Vec<usize>,
    checked: Vec<bool>,
}

impl Dialog {
    fn child(&self, class: &str, label: &str, style: u32, ex: u32, rect: Rect, id: u16) -> HWND {
        let Rect(x,y,w,h) = rect;
        unsafe {
            let hwnd = CreateWindowExW(ex,wide(class).as_ptr(),wide(label).as_ptr(),WS_CHILD | WS_VISIBLE | style,
                scale(self.dpi,x),scale(self.dpi,y),scale(self.dpi,w),scale(self.dpi,h),
                self.window,id as usize as HMENU,GetModuleHandleW(null()),null());
            SendMessageW(hwnd,WM_SETFONT,self.font as usize,0);
            hwnd
        }
    }

    fn add_columns(&self, columns: &[(&str,i32)]) {
        for (i, &(title,width)) in columns.iter().enumerate() {
            let mut label = wide(title);
            let column = LVCOLUMNW { mask:LVCF_TEXT | LVCF_WIDTH, cx:scale(self.dpi,width),
                pszText:label.as_mut_ptr(), ..unsafe { zeroed() } };
            unsafe { SendMessageW(self.list,LVM_INSERTCOLUMNW,i,(&column as *const LVCOLUMNW) as LPARAM) };
        }
    }

    fn row(&self, index: usize, values: &[&str]) {
        unsafe {
            for (column, &text) in values.iter().enumerate() {
                let mut label = wide(text);
                let item = LVITEMW { mask:LVIF_TEXT, iItem:index as i32, iSubItem:column as i32,
                    pszText:label.as_mut_ptr(), ..zeroed() };
                if column == 0 {
                    SendMessageW(self.list,LVM_INSERTITEMW,0,(&item as *const LVITEMW) as LPARAM);
                } else {
                    SendMessageW(self.list,LVM_SETITEMTEXTW,index,(&item as *const LVITEMW) as LPARAM);
                }
            }
        }
    }

    fn filter(&mut self) {
        let search = read_text(self.search).trim().to_lowercase();
        self.rows = self.candidates.iter().enumerate().filter(|(_, c)| {
            search.is_empty()
                || [&c.app.display_name, &c.app.primary_exe, &c.title, &c.app.install_dir, &c.path]
                    .iter()
                    .any(|s| s.to_lowercase().contains(&search))
        }).map(|(i, _)| i).collect();
        unsafe {
            SendMessageW(self.list, LVM_DELETEALLITEMS, 0, 0);
            for (row, &index) in self.rows.iter().enumerate() {
                let item = &self.candidates[index];
                let name = if self.already_added.get(index).copied().unwrap_or(false) {
                    format!("{} (已添加)", item.app.display_name)
                } else {
                    item.app.display_name.clone()
                };
                let mem = format!("{:.0} MB", item.total_mb);
                let desc = if !item.title.is_empty() {
                    item.title.as_str()
                } else if !item.app.install_dir.is_empty() {
                    item.app.install_dir.as_str()
                } else {
                    item.path.as_str()
                };
                self.row(row, &[&name, &item.app.primary_exe, &item.processes.len().to_string(), &mem, desc]);
                if self.checked[index] {
                    let state = LVITEMW { stateMask: LVIS_STATEIMAGEMASK, state: 2 << 12, ..zeroed() };
                    SendMessageW(self.list, LVM_SETITEMSTATE, row, (&state as *const LVITEMW) as LPARAM);
                }
            }
            let text = if self.rows.is_empty() {
                "没有匹配的运行中应用。".to_owned()
            } else {
                format!("共发现 {} 个正在运行的应用（含托盘/后台进程）。选中一行可预览受影响进程与完整路径。", self.rows.len())
            };
            SetWindowTextW(self.preview, wide(text).as_ptr());
        }
    }

    fn preview_row(&self, item: &Candidate) {
        let dir_desc = if item.app.install_dir.is_empty() {
            "（单文件精确匹配模式，不扫描公共父目录）"
        } else {
            &item.app.install_dir
        };
        let mut summary = format!("主程序：{}\r\n可信目录：{dir_desc}\r\n", item.path);
        for item in &item.processes {
            let p = &item.process;
            use std::fmt::Write as _;
            let _ = write!(summary, "{} (PID {}，{}) → {}\r\n", p.exe, p.pid, item.source, p.path);
        }
        unsafe { SetWindowTextW(self.preview, wide(summary).as_ptr()) };
    }

    fn setup(&mut self, width: i32, height: i32, data: Option<(&Model, usize)>) {
        self.font = unsafe { CreateFontW(-scale(self.dpi,12),0,0,0,400,0,0,0,1,0,0,5,0,
            wide("Microsoft YaHei UI").as_ptr()) };
        let title = if self.picker { "勾选需要纳管的应用，点击行查看目录与受影响进程。" }
            else { "关联进程状态 · 双击主页面应用可再次刷新" };
        self.child("STATIC",title,0,0,Rect(14,12,width-28,22),0);
        if self.picker {
            self.search = self.child("EDIT","",WS_TABSTOP | ES_AUTOHSCROLL as u32,WS_EX_CLIENTEDGE,Rect(14,37,width-28,25),SEARCH);
            unsafe { SendMessageW(self.search,EM_SETCUEBANNER,1,wide("搜索应用、进程、窗口或路径").as_ptr() as LPARAM) };
        }
        let list_rect = if self.picker { Rect(14,70,width-28,274) } else { Rect(14,65,width-28,height-121) };
        self.list = self.child("SysListView32","",WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS,
            WS_EX_CLIENTEDGE,list_rect, LIST);
        let styles = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_GRIDLINES | if self.picker { LVS_EX_CHECKBOXES } else { 0 };
        unsafe { SendMessageW(self.list,LVM_SETEXTENDEDLISTVIEWSTYLE,styles as usize,styles as LPARAM) };
        apply_explorer_theme(self.list);
        if self.picker {
            self.add_columns(PICKER_COLUMNS);
            self.child("STATIC","启用前预览",0,0,Rect(14,350,width-28,20),0);
            self.preview = self.child("EDIT","",WS_TABSTOP | WS_VSCROLL | ES_MULTILINE as u32
                | ES_READONLY as u32 | ES_AUTOVSCROLL as u32,WS_EX_CLIENTEDGE,Rect(14,374,width-28,90),0);
            self.child("BUTTON","添加到监控列表",WS_TABSTOP | BS_DEFPUSHBUTTON as u32,0,Rect(width-254,height-42,145,29),FIRST);
            self.filter();
        } else if let Some((model,i)) = data {
            self.add_columns(DETAIL_COLUMNS);
            let app = &model.config.apps[i];
            self.child("STATIC",&format!("安装目录：{}",app.install_dir),0,0,Rect(14,36,width-28,22),0);
            let processes = model.eco.matches.get(i).map(Vec::as_slice).unwrap_or_default();
            for (index,item) in processes.iter().enumerate() {
                let p = &item.process;
                self.row(index,&[&p.exe,&p.pid.to_string(),item.source,
                    match p.eco { Some(true) => "开启", Some(false) => "关闭", None => "未知" },
                    eco::priority_text(p.priority),&p.mb.map_or_else(|| "—".into(), |mb| format!("{mb:.0} MB")),
                    if model.eco.managed(p) { "是" } else { "否" },&p.path]);
            }
            let apply = self.child("BUTTON","对该应用立即生效",WS_TABSTOP | BS_PUSHBUTTON as u32,0,Rect(width-418,height-42,148,29),FIRST);
            if !app.enabled { unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(apply,0) }; }
            self.child("BUTTON","仅精准还原该应用",WS_TABSTOP | BS_PUSHBUTTON as u32,0,Rect(width-260,height-42,148,29),SECOND);
        }
        self.child("BUTTON","关闭",WS_TABSTOP | BS_PUSHBUTTON as u32,0,Rect(width-98,height-42,84,29),IDCANCEL as u16);
    }
}

fn read_text(hwnd: HWND) -> String {
    let mut text = vec![0;unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1];
    unsafe { GetWindowTextW(hwnd,text.as_mut_ptr(),text.len() as i32) };
    win::from_wide(&text).to_string_lossy().into_owned()
}

unsafe extern "system" fn proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let data = (*(lparam as *const CREATESTRUCTW)).lpCreateParams;
            SetWindowLongPtrW(hwnd,GWLP_USERDATA,data as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const RefCell<Dialog>;
        if !ptr.is_null() && let Ok(mut state) = (&*ptr).try_borrow_mut() {
            match message {
                WM_CTLCOLORSTATIC => return paint_light_static(wparam),
                WM_CLOSE => { state.done = true; return 0; }
                WM_COMMAND => {
                    let id = wparam as u16;
                    match id {
                        SEARCH if (wparam >> 16) as u32 == EN_CHANGE => state.filter(),
                        FIRST => { state.done = true; state.result = Result::Apply; }
                        SECOND => { state.done = true; state.result = Result::Restore; }
                        id if id == IDCANCEL as u16 => state.done = true,
                        _ => {}
                    }
                    return 0;
                }
                WM_NOTIFY if state.picker && wparam == LIST as usize
                    && (*(lparam as *const NMHDR)).code == LVN_ITEMCHANGED => {
                    let change = &*(lparam as *const NMLISTVIEW);
                    if let Some(&index) = state.rows.get(change.iItem as usize) {
                        let mask = change.uNewState & LVIS_STATEIMAGEMASK;
                        if (change.uNewState ^ change.uOldState) & LVIS_STATEIMAGEMASK != 0 && mask != 0 {
                            state.checked[index] = mask == 2 << 12;
                        }
                        if change.uNewState & LVIS_SELECTED != 0 { state.preview_row(&state.candidates[index]); }
                    }
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd,message,wparam,lparam)
    }
}

fn modal(owner: HWND, dpi: u32, items: Vec<Candidate>, already_added: Vec<bool>, data: Option<(&Model,usize)>) -> Dialog {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
    let picker = data.is_none();
    let checked = vec![false;items.len()];
    let cell = RefCell::new(Dialog {
        window:null_mut(),list:null_mut(),search:null_mut(),preview:null_mut(),font:null_mut(),
        dpi,result:Result::Close,done:false,picker,candidates:items,already_added,rows:Vec::new(),checked,
    });
    unsafe {
        let module = GetModuleHandleW(null());
        let class = wide(CLASS);
        let setup = WNDCLASSEXW { cbSize:size_of::<WNDCLASSEXW>() as u32,hInstance:module,
            lpfnWndProc:Some(proc),lpszClassName:class.as_ptr(),hbrBackground:(COLOR_WINDOW+1) as HBRUSH,
            hCursor:LoadCursorW(null_mut(),IDC_ARROW),..zeroed() };
        RegisterClassExW(&setup);
        let (width,height) = if picker { (710,520) } else { (810,468) };
        let style = WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut rect = RECT { left:0,top:0,right:scale(dpi,width),bottom:scale(dpi,height) };
        AdjustWindowRectExForDpi(&mut rect,style,0,ex,dpi);
        let (w,h) = (rect.right-rect.left,rect.bottom-rect.top);
        let mut parent = RECT::default();
        GetWindowRect(owner,&mut parent);
        let x = parent.left + (parent.right-parent.left-w)/2;
        let y = parent.top + (parent.bottom-parent.top-h)/2;
        let title = if let Some((model,i)) = data {
            format!("进程详情 · {}",model.config.apps[i].display_name)
        } else { "从运行中应用选择（预览受影响目录与进程）".into() };
        let hwnd = CreateWindowExW(ex,class.as_ptr(),wide(title).as_ptr(),style,x,y,w,h,
            owner,null_mut(),module,(&cell as *const RefCell<Dialog>).cast());
        if hwnd.is_null() {
            win::message(owner,"无法创建应用窗口。",MB_OK | MB_ICONWARNING);
            return cell.into_inner();
        }
        {
            let mut state = cell.borrow_mut();
            state.window = hwnd;
            state.setup(width,height,data);
        }
        EnableWindow(owner,0);
        ShowWindow(hwnd,SW_SHOW);
        SetFocus(if picker { cell.borrow().search } else { cell.borrow().list });
        let mut message: MSG = zeroed();
        while !cell.borrow().done {
            let status = GetMessageW(&mut message,null_mut(),0,0);
            if status <= 0 {
                if status == 0 { PostQuitMessage(message.wParam as i32); }
                break;
            }
            if IsDialogMessageW(hwnd,&message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        EnableWindow(owner,1);
        SetActiveWindow(owner);
        DestroyWindow(hwnd);
        DeleteObject(cell.borrow().font);
    }
    cell.into_inner()
}

fn is_existing_app(c: &Candidate, existing: &[App]) -> bool {
    existing.iter().any(|a| {
        if !c.app.install_dir.is_empty() && !a.install_dir.is_empty() {
            eco::same_install_scope(&c.app.install_dir, &a.install_dir)
        } else {
            a.primary_exe.eq_ignore_ascii_case(&c.app.primary_exe)
        }
    })
}

pub fn pick(owner: HWND, dpi: u32, items: Vec<Candidate>, existing: &[App]) -> Vec<App> {
    let added: Vec<bool> = items.iter().map(|c| is_existing_app(c, existing)).collect();
    let result = modal(owner, dpi, items, added, None);
    if matches!(result.result, Result::Apply) {
        result.candidates.into_iter().zip(result.checked).filter_map(|(item, checked)| checked.then_some(item.app)).collect()
    } else { Vec::new() }
}

pub fn details(owner: HWND, dpi: u32, model: &Model, index: usize) -> Result {
    modal(owner, dpi, Vec::new(), Vec::new(), Some((model, index))).result
}

// ========================
// Game List Manager Dialog
// ========================

const GAME_MGR_CLASS: &str = "JiahaoToolboxGameListDlg";
const GM_LIST: u16 = 301;
const GM_ADD_FILE: u16 = 302;
const GM_SCAN: u16 = 303;
const GM_REMOVE: u16 = 304;
const GM_SAVE: u16 = 305;
const GM_ADD_RUNNING: u16 = 306;

struct GameMgrState {
    window: HWND,
    list: HWND,
    lbl_hint: HWND,
    font: HFONT,
    dpi: u32,
    rules: Vec<GameRule>,
    loading: bool,
    dirty: bool,
    saved: bool,
    done: bool,
}

impl GameMgrState {
    fn child(&self, class: &str, label: &str, style: u32, ex: u32, rect: Rect, id: u16) -> HWND {
        let Rect(x, y, w, h) = rect;
        unsafe {
            let hwnd = CreateWindowExW(
                ex,
                wide(class).as_ptr(),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                scale(self.dpi, x),
                scale(self.dpi, y),
                scale(self.dpi, w),
                scale(self.dpi, h),
                self.window,
                id as usize as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            SendMessageW(hwnd, WM_SETFONT, self.font as usize, 0);
            hwnd
        }
    }

    fn reload_list(&mut self) {
        self.loading = true;
        unsafe {
            SendMessageW(self.list, LVM_DELETEALLITEMS, 0, 0);
            for (row, rule) in self.rules.iter().enumerate() {
                let status = if rule.enabled { "已启用自动检测" } else { "已暂停" };
                let dir = if rule.install_dir.is_empty() { "（按主程序名匹配）" } else { rule.install_dir.as_str() };
                for (col, text) in [rule.display_name.as_str(), rule.primary_exe.as_str(), status, dir]
                    .into_iter()
                    .enumerate()
                {
                    let mut buf = wide(text);
                    let item = LVITEMW {
                        mask: LVIF_TEXT,
                        iItem: row as i32,
                        iSubItem: col as i32,
                        pszText: buf.as_mut_ptr(),
                        ..zeroed()
                    };
                    if col == 0 {
                        SendMessageW(self.list, LVM_INSERTITEMW, 0, (&item as *const LVITEMW) as LPARAM);
                    } else {
                        SendMessageW(self.list, LVM_SETITEMTEXTW, row, (&item as *const LVITEMW) as LPARAM);
                    }
                }
                let state = LVITEMW {
                    stateMask: LVIS_STATEIMAGEMASK,
                    state: if rule.enabled { 2 << 12 } else { 1 << 12 },
                    ..zeroed()
                };
                SendMessageW(self.list, LVM_SETITEMSTATE, row, (&state as *const LVITEMW) as LPARAM);
            }
            let msg = format!("已登记 {} 个游戏（勾选启用自动感知；也可留空仅靠全屏3D高显存自动探测）", self.rules.len());
            SetWindowTextW(self.lbl_hint, wide(msg).as_ptr());
        }
        self.loading = false;
    }

    fn add_rule_dedup(&mut self, rule: GameRule) -> bool {
        if let Some(existing) = self.rules.iter_mut().find(|r| {
            if !r.install_dir.is_empty() && !rule.install_dir.is_empty() {
                eco::same_install_scope(&r.install_dir, &rule.install_dir)
            } else {
                r.primary_exe.eq_ignore_ascii_case(&rule.primary_exe)
            }
        }) {
            // Upgrade previously saved EAC/BE bootstrapper wrapper entries in-place
            if !game_tune::is_likely_game_main_exe(&existing.primary_exe)
                && game_tune::is_likely_game_main_exe(&rule.primary_exe)
            {
                existing.display_name = rule.display_name;
                existing.primary_exe = rule.primary_exe;
                return true;
            }
            false
        } else {
            self.rules.push(rule);
            true
        }
    }

    fn setup(&mut self, width: i32, height: i32) {
        self.font = unsafe {
            CreateFontW(-scale(self.dpi, 12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Microsoft YaHei UI").as_ptr())
        };
        self.child(
            "STATIC",
            "登记你常玩的游戏：启动以下已勾选游戏后，工具箱将自动开启游戏模式并在退出游戏时自动还原。",
            0,
            0,
            Rect(14, 12, width - 28, 22),
            0,
        );
        self.child("BUTTON", "+ 选择程序 (.exe)", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(14, 38, 134, 28), GM_ADD_FILE);
        self.child("BUTTON", "+ 从运行中添加", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(156, 38, 124, 28), GM_ADD_RUNNING);
        self.child("BUTTON", "自动扫描 Steam/常见游戏", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(288, 38, 174, 28), GM_SCAN);
        self.child("BUTTON", "移除选中", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(470, 38, 86, 28), GM_REMOVE);

        self.list = self.child(
            "SysListView32",
            "",
            WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS,
            WS_EX_CLIENTEDGE,
            Rect(14, 74, width - 28, height - 150),
            GM_LIST,
        );
        apply_explorer_theme(self.list);
        let styles = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_GRIDLINES | LVS_EX_CHECKBOXES;
        unsafe { SendMessageW(self.list, LVM_SETEXTENDEDLISTVIEWSTYLE, styles as usize, styles as LPARAM) };
        for (i, &(title, col_w)) in [("游戏名称", 168), ("主程序", 162), ("状态", 96), ("安装目录", 250)].iter().enumerate() {
            let mut label = wide(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH,
                cx: scale(self.dpi, col_w),
                pszText: label.as_mut_ptr(),
                ..unsafe { zeroed() }
            };
            unsafe { SendMessageW(self.list, LVM_INSERTCOLUMNW, i, (&column as *const LVCOLUMNW) as LPARAM) };
        }

        self.lbl_hint = self.child("STATIC", "", 0, 0, Rect(14, height - 68, width - 28, 20), 0);
        self.child("BUTTON", "保存并关闭", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, 0, Rect(width - 218, height - 40, 110, 28), GM_SAVE);
        self.child("BUTTON", "取消", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(width - 98, height - 40, 84, 28), IDCANCEL as u16);
        self.reload_list();
    }
}

unsafe extern "system" fn game_mgr_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let data = (*(lparam as *const CREATESTRUCTW)).lpCreateParams;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, data as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<GameMgrState>;
        if !ptr.is_null() && let Ok(mut state) = (&*ptr).try_borrow_mut() {
            match message {
                WM_CTLCOLORSTATIC => return paint_light_static(wparam),
                WM_CLOSE => {
                    if state.dirty {
                        match win::message(
                            hwnd,
                            "游戏列表有未保存的改动，关闭前是否保存？",
                            MB_YESNOCANCEL | MB_ICONQUESTION,
                        ) {
                            IDYES => { state.saved = true; state.done = true; }
                            IDNO => { state.done = true; }
                            _ => {}
                        }
                    } else {
                        state.done = true;
                    }
                    return 0;
                }
                WM_COMMAND => {
                    match wparam as u16 {
                        GM_ADD_FILE => {
                            if let Ok(Some(path)) = win::choose_executable(hwnd) {
                                let p_str = path.to_string_lossy().into_owned();
                                let exe = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
                                let dir = eco::derive_root(&p_str);
                                let name = win::friendly_name(&p_str, &exe);
                                if !exe.is_empty() && state.add_rule_dedup(GameRule::new(name, exe, dir)) {
                                    state.dirty = true;
                                    state.reload_list();
                                } else {
                                    win::message(hwnd, "该游戏已在列表中或程序路径无效。", MB_OK | MB_ICONINFORMATION);
                                }
                            }
                        }
                        GM_ADD_RUNNING => {
                            match eco::scan_running() {
                                Ok(candidates) => {
                                    let filtered: Vec<Candidate> = candidates
                                        .into_iter()
                                        .filter(|c| !game::is_game_protected(&c.app.primary_exe))
                                        .collect();
                                    let existing_as_apps: Vec<App> = state
                                        .rules
                                        .iter()
                                        .map(|r| App::new(r.display_name.clone(), r.primary_exe.clone(), r.install_dir.clone()))
                                        .collect();
                                    let picked = pick(hwnd, state.dpi, filtered, &existing_as_apps);
                                    let mut added = 0usize;
                                    for app in picked {
                                        if state.add_rule_dedup(GameRule::new(app.display_name, app.primary_exe, app.install_dir)) {
                                            added += 1;
                                        }
                                    }
                                    if added > 0 {
                                        state.dirty = true;
                                        state.reload_list();
                                    }
                                }
                                Err(err) => {
                                    win::message(hwnd, &format!("扫描运行中应用失败：{err}"), MB_OK | MB_ICONWARNING);
                                }
                            }
                        }
                        GM_SCAN => {
                            let found = game_tune::scan_installed_games();
                            let mut added = 0usize;
                            for r in found {
                                if state.add_rule_dedup(r) {
                                    added += 1;
                                }
                            }
                            if added > 0 {
                                state.dirty = true;
                            }
                            state.reload_list();
                            win::message(
                                hwnd,
                                &format!("扫描完成：新增/更新 {added} 个常见平台已安装游戏（别忘点右下角「保存并关闭」生效）。"),
                                MB_OK | MB_ICONINFORMATION,
                            );
                        }
                        GM_REMOVE => {
                            let sel = SendMessageW(state.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as LPARAM);
                            if sel >= 0 && (sel as usize) < state.rules.len() {
                                state.rules.remove(sel as usize);
                                state.dirty = true;
                                state.reload_list();
                            }
                        }
                        GM_SAVE => {
                            state.saved = true;
                            state.dirty = false;
                            state.done = true;
                        }
                        id if id == IDCANCEL as u16 => {
                            if state.dirty {
                                match win::message(
                                    hwnd,
                                    "游戏列表有未保存的改动，是否先保存？",
                                    MB_YESNOCANCEL | MB_ICONQUESTION,
                                ) {
                                    IDYES => { state.saved = true; state.done = true; }
                                    IDNO => { state.done = true; }
                                    _ => {}
                                }
                            } else {
                                state.done = true;
                            }
                        }
                        _ => {}
                    }
                    return 0;
                }
                WM_NOTIFY if !state.loading
                    && wparam == GM_LIST as usize
                    && (*(lparam as *const NMHDR)).code == LVN_ITEMCHANGED =>
                {
                    let change = &*(lparam as *const NMLISTVIEW);
                    let mask = change.uNewState & LVIS_STATEIMAGEMASK;
                    if (change.uNewState ^ change.uOldState) & LVIS_STATEIMAGEMASK != 0 && mask != 0 {
                        let idx = change.iItem as usize;
                        if let Some(rule) = state.rules.get_mut(idx) {
                            let enabled = mask == 2 << 12;
                            rule.enabled = enabled;
                            state.dirty = true;
                            let mut txt = wide(if enabled { "已启用自动检测" } else { "已暂停" });
                            let item = LVITEMW {
                                mask: LVIF_TEXT,
                                iItem: idx as i32,
                                iSubItem: 2,
                                pszText: txt.as_mut_ptr(),
                                ..zeroed()
                            };
                            SendMessageW(state.list, LVM_SETITEMTEXTW, idx, (&item as *const LVITEMW) as LPARAM);
                        }
                    }
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

pub fn manage_games(owner: HWND, dpi: u32, existing: &[GameRule]) -> Option<Vec<GameRule>> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
    let cell = RefCell::new(GameMgrState {
        window: null_mut(),
        list: null_mut(),
        lbl_hint: null_mut(),
        font: null_mut(),
        dpi,
        rules: existing.to_vec(),
        loading: false,
        dirty: false,
        saved: false,
        done: false,
    });
    unsafe {
        let module = GetModuleHandleW(null());
        let class = wide(GAME_MGR_CLASS);
        let cls = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            hInstance: module,
            lpfnWndProc: Some(game_mgr_proc),
            lpszClassName: class.as_ptr(),
            hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..zeroed()
        };
        RegisterClassExW(&cls);
        let (width, height) = (720, 480);
        let style = WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut rect = RECT { left: 0, top: 0, right: scale(dpi, width), bottom: scale(dpi, height) };
        AdjustWindowRectExForDpi(&mut rect, style, 0, ex, dpi);
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let mut parent = RECT::default();
        GetWindowRect(owner, &mut parent);
        let x = parent.left + (parent.right - parent.left - w) / 2;
        let y = parent.top + (parent.bottom - parent.top - h) / 2;
        let hwnd = CreateWindowExW(
            ex,
            class.as_ptr(),
            wide("管理自动检测的游戏列表").as_ptr(),
            style,
            x,
            y,
            w,
            h,
            owner,
            null_mut(),
            module,
            (&cell as *const RefCell<GameMgrState>).cast(),
        );
        if hwnd.is_null() {
            return None;
        }
        {
            let mut st = cell.borrow_mut();
            st.window = hwnd;
            st.setup(width, height);
        }
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(cell.borrow().list);
        let mut msg: MSG = zeroed();
        while !cell.borrow().done {
            let status = GetMessageW(&mut msg, null_mut(), 0, 0);
            if status <= 0 {
                if status == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        EnableWindow(owner, 1);
        SetActiveWindow(owner);
        DestroyWindow(hwnd);
        DeleteObject(cell.borrow().font);
    }
    let state = cell.into_inner();
    state.saved.then_some(state.rules)
}

// ========================
// System Game Tune Dialog (MMCSS / Network / Responsiveness)
// ========================

const TUNE_CLASS: &str = "JiahaoToolboxSystemTuneDlg";
const TN_LIST: u16 = 401;
const TN_APPLY: u16 = 402;
const TN_RESTORE: u16 = 403;
const TN_REFRESH: u16 = 404;

pub struct SystemTuneDialogOutcome {
    pub request_elevate: bool,
    pub logs: Vec<String>,
}

struct TuneState {
    window: HWND,
    list: HWND,
    lbl_summary: HWND,
    font: HFONT,
    dpi: u32,
    admin: bool,
    request_elevate: bool,
    logs: Vec<String>,
    done: bool,
}

impl TuneState {
    fn child(&self, class: &str, label: &str, style: u32, ex: u32, rect: Rect, id: u16) -> HWND {
        let Rect(x, y, w, h) = rect;
        unsafe {
            let hwnd = CreateWindowExW(
                ex,
                wide(class).as_ptr(),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                scale(self.dpi, x),
                scale(self.dpi, y),
                scale(self.dpi, w),
                scale(self.dpi, h),
                self.window,
                id as usize as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            SendMessageW(hwnd, WM_SETFONT, self.font as usize, 0);
            hwnd
        }
    }

    fn reload(&self) {
        let st = game_tune::read_system_tune_status();
        let summary = format!(
            "当前状态：{}  |  权限：{}",
            if st.optimized { "已应用游戏底层调度优化" } else { "Windows 出厂默认（可优化提升稳帧）" },
            if self.admin { "管理员模式（可直接修改）" } else { "普通模式（修改将引导管理员重启）" }
        );
        unsafe {
            SetWindowTextW(self.lbl_summary, wide(summary).as_ptr());
            SendMessageW(self.list, LVM_DELETEALLITEMS, 0, 0);
        }

        let net_cur = match st.network_throttling {
            Some(0xFFFF_FFFF) => "已解除限流 (0xFFFFFFFF)".to_owned(),
            Some(v) => format!("{v} (系统默认限流)"),
            None => "未配置 (默认 10)".to_owned(),
        };
        let rows = [
            (
                "MMCSS Games 线程优先级",
                st.cpu_priority.map_or("未知".into(), |v| v.to_string()),
                "6（出厂默认 2）",
                "提升游戏多媒体调度优先级，改善 1% Low",
            ),
            (
                "MMCSS Games 调度类别",
                st.scheduling_category.clone(),
                "High（出厂 Medium）",
                "让游戏核心线程获得更高调度权重",
            ),
            (
                "MMCSS Games 磁盘 I/O",
                st.sfio_priority.clone(),
                "High（出厂 Normal）",
                "优先调度游戏流式加载与贴图读取 I/O",
            ),
            (
                "MMCSS Games GPU 优先级",
                st.gpu_priority.map_or("未知".into(), |v| v.to_string()),
                "8（最高游戏档）",
                "保证前台游戏 GPU 调度优先级",
            ),
            (
                "后台 CPU 预留比例",
                st.system_responsiveness.map_or("未知".into(), |v| format!("{v}%")),
                "10%（出厂 20%）",
                "压缩后台保留带宽，不设 0% 以免音频爆音",
            ),
            (
                "非多媒体网络限流",
                net_cur,
                "已解除 (0xFFFFFFFF)",
                "降低网游/FPS 后台网卡中断限流抖动",
            ),
            (
                "Windows 原生游戏模式",
                if st.win_game_mode == Some(1) { "已开启 (1)".into() } else { "未开启".into() },
                "已开启 (1)",
                "系统级游戏帧调度配合（只读/同步保障）",
            ),
            (
                "HAGS GPU 硬件调度 / GameDVR",
                format!(
                    "HAGS={} · DVR={}",
                    if st.hags_mode == Some(2) { "开" } else { "关" },
                    if st.game_dvr == Some(0) { "关" } else { "开" }
                ),
                "HAGS=开 · DVR=关",
                "系统显卡调度与后台录屏体检状态",
            ),
        ];

        unsafe {
            for (row, (name, cur, rec, desc)) in rows.iter().enumerate() {
                for (col, text) in [*name, cur.as_str(), *rec, *desc].into_iter().enumerate() {
                    let mut buf = wide(text);
                    let item = LVITEMW {
                        mask: LVIF_TEXT,
                        iItem: row as i32,
                        iSubItem: col as i32,
                        pszText: buf.as_mut_ptr(),
                        ..zeroed()
                    };
                    if col == 0 {
                        SendMessageW(self.list, LVM_INSERTITEMW, 0, (&item as *const LVITEMW) as LPARAM);
                    } else {
                        SendMessageW(self.list, LVM_SETITEMTEXTW, row, (&item as *const LVITEMW) as LPARAM);
                    }
                }
            }
        }
    }

    fn setup(&mut self, width: i32, height: i32) {
        self.font = unsafe {
            CreateFontW(-scale(self.dpi, 12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Microsoft YaHei UI").as_ptr())
        };
        self.lbl_summary = self.child("STATIC", "", 0, 0, Rect(14, 12, width - 28, 22), 0);
        self.list = self.child(
            "SysListView32",
            "",
            WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS,
            WS_EX_CLIENTEDGE,
            Rect(14, 40, width - 28, height - 116),
            TN_LIST,
        );
        let styles = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_GRIDLINES;
        unsafe { SendMessageW(self.list, LVM_SETEXTENDEDLISTVIEWSTYLE, styles as usize, styles as LPARAM) };
        apply_explorer_theme(self.list);
        for (i, &(title, col_w)) in [("系统调优项", 174), ("当前系统值", 142), ("游戏推荐值", 136), ("作用说明", 232)].iter().enumerate() {
            let mut label = wide(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH,
                cx: scale(self.dpi, col_w),
                pszText: label.as_mut_ptr(),
                ..unsafe { zeroed() }
            };
            unsafe { SendMessageW(self.list, LVM_INSERTCOLUMNW, i, (&column as *const LVCOLUMNW) as LPARAM) };
        }
        self.child(
            "STATIC",
            "安全承诺：全部调优均为 Windows 标准注册表参数，绝不破坏反作弊、不抢占 GHelper 电源控制，支持随时一键恢复默认。",
            0,
            0,
            Rect(14, height - 68, width - 28, 20),
            0,
        );
        self.child("BUTTON", "一键应用底层调优", WS_TABSTOP | BS_DEFPUSHBUTTON as u32, 0, Rect(14, height - 40, 148, 28), TN_APPLY);
        self.child("BUTTON", "一键恢复出厂默认", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(170, height - 40, 148, 28), TN_RESTORE);
        self.child("BUTTON", "刷新检测", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(326, height - 40, 86, 28), TN_REFRESH);
        self.child("BUTTON", "关闭", WS_TABSTOP | BS_PUSHBUTTON as u32, 0, Rect(width - 98, height - 40, 84, 28), IDCANCEL as u16);
        self.reload();
    }
}

unsafe extern "system" fn tune_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let data = (*(lparam as *const CREATESTRUCTW)).lpCreateParams;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, data as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TuneState>;
        if !ptr.is_null() && let Ok(mut state) = (&*ptr).try_borrow_mut() {
            match message {
                WM_CTLCOLORSTATIC => return paint_light_static(wparam),
                WM_CLOSE => {
                    state.done = true;
                    return 0;
                }
                WM_COMMAND => {
                    match wparam as u16 {
                        TN_APPLY | TN_RESTORE => {
                            let is_apply = (wparam as u16) == TN_APPLY;
                            if !state.admin {
                                let label = if is_apply { "应用系统底层游戏调优" } else { "恢复系统默认调度参数" };
                                if win::message(
                                    hwnd,
                                    &format!("执行「{label}」需要管理员权限。\n\n是否立即以管理员身份重启「嘉豪工具箱」并回到「游戏模式」页面？"),
                                    MB_YESNO | MB_ICONINFORMATION,
                                ) == IDYES
                                {
                                    state.request_elevate = true;
                                    state.done = true;
                                }
                                return 0;
                            }
                            let res = if is_apply {
                                game_tune::apply_system_game_tune()
                            } else {
                                game_tune::restore_system_game_tune_defaults()
                            };
                            state.logs.extend(res.logs);
                            state.reload();
                            win::message(
                                hwnd,
                                &res.message,
                                MB_OK | if res.success { MB_ICONINFORMATION } else { MB_ICONWARNING },
                            );
                        }
                        TN_REFRESH => state.reload(),
                        id if id == IDCANCEL as u16 => state.done = true,
                        _ => {}
                    }
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

pub fn system_tune(owner: HWND, dpi: u32, admin: bool) -> SystemTuneDialogOutcome {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
    let cell = RefCell::new(TuneState {
        window: null_mut(),
        list: null_mut(),
        lbl_summary: null_mut(),
        font: null_mut(),
        dpi,
        admin,
        request_elevate: false,
        logs: Vec::new(),
        done: false,
    });
    unsafe {
        let module = GetModuleHandleW(null());
        let class = wide(TUNE_CLASS);
        let cls = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            hInstance: module,
            lpfnWndProc: Some(tune_proc),
            lpszClassName: class.as_ptr(),
            hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..zeroed()
        };
        RegisterClassExW(&cls);
        let (width, height) = (720, 410);
        let style = WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut rect = RECT { left: 0, top: 0, right: scale(dpi, width), bottom: scale(dpi, height) };
        AdjustWindowRectExForDpi(&mut rect, style, 0, ex, dpi);
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let mut parent = RECT::default();
        GetWindowRect(owner, &mut parent);
        let x = parent.left + (parent.right - parent.left - w) / 2;
        let y = parent.top + (parent.bottom - parent.top - h) / 2;
        let hwnd = CreateWindowExW(
            ex,
            class.as_ptr(),
            wide("系统底层游戏调优与体检（MMCSS / 网络 / 调度）").as_ptr(),
            style,
            x,
            y,
            w,
            h,
            owner,
            null_mut(),
            module,
            (&cell as *const RefCell<TuneState>).cast(),
        );
        if hwnd.is_null() {
            return SystemTuneDialogOutcome { request_elevate: false, logs: Vec::new() };
        }
        {
            let mut st = cell.borrow_mut();
            st.window = hwnd;
            st.setup(width, height);
        }
        EnableWindow(owner, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(cell.borrow().list);
        let mut msg: MSG = zeroed();
        while !cell.borrow().done {
            let status = GetMessageW(&mut msg, null_mut(), 0, 0);
            if status <= 0 {
                if status == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        EnableWindow(owner, 1);
        SetActiveWindow(owner);
        DestroyWindow(hwnd);
        DeleteObject(cell.borrow().font);
    }
    let state = cell.into_inner();
    SystemTuneDialogOutcome {
        request_elevate: state.request_elevate,
        logs: state.logs,
    }
}
