use std::{cell::RefCell, mem::{size_of, zeroed}, ptr::{null, null_mut}};
use windows_sys::Win32::{
    Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW,
    UI::{Controls::*, HiDpi::AdjustWindowRectExForDpi, WindowsAndMessaging::*},
};
use crate::{config::App, draw::{Rect, scale}, eco::{self, Candidate}, pages::Model, win::{self, wide}};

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
            eco::normalize(&c.app.install_dir).eq_ignore_ascii_case(&eco::normalize(&a.install_dir))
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
