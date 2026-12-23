#![windows_subsystem = "windows"]

mod config;
mod dialog;
mod draw;
mod eco;
mod game;
mod game_tune;
mod guard;
mod guard_acl;
mod pages;
mod win;
mod window;

use std::{
    cell::RefCell, env, ffi::OsString, fs::{self, OpenOptions}, io::{self, Write},
    mem::{size_of, zeroed}, path::PathBuf, ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Com::*, Threading::*},
    UI::{Controls::{ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx},
        WindowsAndMessaging::*},
};
use crate::{config::Store, draw::GdiPlus, pages::{Model, Page}, win::{Handle, wide}, window::Window};

const MUTEX_NAME: &str = r"Local\JiahaoToolbox_SingleInstance_Mutex";
const RESTORE_MESSAGE: &str = "JiahaoToolbox_RestoreWindow_Msg";

#[derive(Default, Debug)]
struct Arguments {
    tray: bool,
    resume: bool,
    page: Page,
    wait_pid: Option<u32>,
    render: Option<PathBuf>,
    preview_admin: bool,
}

impl Arguments {
    fn parse(values: impl IntoIterator<Item = OsString>) -> io::Result<Self> {
        let mut args = Self::default();
        let mut iter = values.into_iter();
        while let Some(value) = iter.next() {
            let lower = value.to_string_lossy().to_ascii_lowercase();
            match lower.as_str() {
                "--render-pages" => {
                    args.render = Some(iter.next().filter(|p| !p.is_empty()).map(PathBuf::from)
                        .ok_or_else(|| io::Error::other("--render-pages 需要输出目录"))?);
                }
                "--preview-admin" => args.preview_admin = true,
                "--tray" => args.tray = true,
                "--resume-eco" => args.resume = true,
                other => {
                    if let Some(page) = other.strip_prefix("--page=") {
                        args.page = Page::ALL.into_iter().find(|p| p.key() == page.trim()).unwrap_or_default();
                    } else if let Some(pid) = other.strip_prefix("--wait-pid=") {
                        args.wait_pid = pid.trim().parse().ok().filter(|&p| p != 0);
                    }
                }
            }
        }
        Ok(args)
    }
}

struct Instance(Handle);
impl Drop for Instance {
    fn drop(&mut self) { unsafe { ReleaseMutex(self.0.0) }; }
}

fn instance(wait_pid: Option<u32>, restore: u32) -> io::Result<Option<Instance>> {
    unsafe {
        if let Some(pid) = wait_pid && pid != GetCurrentProcessId()
            && let Some(handle) = Handle::new(OpenProcess(PROCESS_SYNCHRONIZE, 0, pid))
        {
            WaitForSingleObject(handle.0, 3500);
        }
        let name = wide(MUTEX_NAME);
        let raw = CreateMutexW(null(), 1, name.as_ptr());
        let status = GetLastError();
        if let Some(handle) = Handle::new(raw) {
            if status != ERROR_ALREADY_EXISTS { return Ok(Some(Instance(handle))); }
            if wait_pid.is_some() && matches!(WaitForSingleObject(handle.0, 2000), WAIT_OBJECT_0 | WAIT_ABANDONED) {
                return Ok(Some(Instance(handle)));
            }
        } else if status != ERROR_ACCESS_DENIED {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        PostMessageW(HWND_BROADCAST, restore, 0, 0);
        Ok(None)
    }
}

struct Com;
impl Com {
    fn start() -> io::Result<Self> {
        let result = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
        if result < 0 { Err(io::Error::other(format!("COM 初始化失败 ({result:#x})"))) } else { Ok(Self) }
    }
}
impl Drop for Com { fn drop(&mut self) { unsafe { CoUninitialize() }; } }

fn run(args: &Arguments) -> io::Result<i32> {
    let preview = args.render.is_some();
    let restore = if preview { 0 } else { unsafe { RegisterWindowMessageW(wide(RESTORE_MESSAGE).as_ptr()) } };
    let mutex = if preview { None } else {
        let Some(mutex) = instance(args.wait_pid,restore)? else { return Ok(0); };
        Some(mutex)
    };
    let _com = Com::start()?;
    let _gdiplus = GdiPlus::start()?;
    if !preview && win::elevated() {
        let _ = guard_acl::enable_process_privilege("SeDebugPrivilege");
    }
    unsafe { InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize:size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC:ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
    }); }
    let cell = RefCell::new(Window::new(Model::load(Store::new()?, args.page, preview, args.preview_admin), preview, mutex, restore));
    let hwnd = window::create(&cell)?;
    let result = if let Some(out) = args.render.as_deref() {
        (|| {
            fs::create_dir_all(out)?;
            let mut state = cell.borrow_mut();
            for page in Page::ALL {
                state.model.page = page;
                state.render()?.png(&out.join(format!("page_{}.png",page.key())))?;
            }
            Ok(0)
        })()
    } else {
        cell.borrow_mut().start(args.tray,args.resume);
        let mut message: MSG = unsafe { zeroed() };
        let result = loop {
            let status = unsafe { GetMessageW(&mut message,null_mut(),0,0) };
            if status == 0 { break Ok(message.wParam as i32); }
            if status < 0 { break Err(io::Error::last_os_error()); }
            unsafe { TranslateMessage(&message); DispatchMessageW(&message); }
        };
        cell.borrow_mut().finish();
        result
    };
    unsafe { DestroyWindow(hwnd); }
    result
}

fn main() {
    let args = Arguments::parse(env::args_os().skip(1));
    let preview = args.as_ref().is_ok_and(|args| args.render.is_some());
    let panic_path = if preview { None } else {
        Store::new().ok().map(|store| store.path.with_file_name("crash.log"))
    };
    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = &panic_path {
            let _ = fs::create_dir_all(path.parent().unwrap());
            if let Ok(mut log) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(log,"[{}] {info}\n{}",win::timestamp(),std::backtrace::Backtrace::force_capture());
            }
        }
    }));
    let result = args.and_then(|args| {
        let result = run(&args);
        if let (Some(dir),Err(error)) = (&args.render,&result) {
            let _ = fs::create_dir_all(dir);
            let _ = fs::write(dir.join("render_error.txt"),error.to_string());
        }
        result
    });
    let code = result.unwrap_or_else(|error| {
        if !preview { win::message(null_mut(),&format!("启动失败：{error}"),MB_OK | MB_ICONERROR); }
        1
    });
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_is_case_insensitive_and_keeps_wide_path() {
        let args = Arguments::parse(["--TRAY","--Page=GuArD","--RESUME-ECO","--wait-pid= 42","--RENDER-PAGES","预览 图"]
            .into_iter().map(OsString::from)).unwrap();
        assert!(args.tray && args.resume);
        assert_eq!(args.page,Page::Guard);
        assert_eq!(args.wait_pid,Some(42));
        assert_eq!(args.render,Some(PathBuf::from("预览 图")));
        assert!(Arguments::parse([OsString::from("--render-pages")]).is_err());
        let bad = Arguments::parse(["--page=unknown","--wait-pid=-1"].into_iter().map(OsString::from)).unwrap();
        assert_eq!(bad.page,Page::Overview);
        assert_eq!(bad.wait_pid,None);
    }
}
