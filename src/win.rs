use std::{
    ffi::{OsStr, OsString, c_void},
    io,
    mem::{size_of, zeroed},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

use windows_sys::{
    Win32::{
        Foundation::*,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        Storage::FileSystem::*,
        System::{Com::*, Registry::*, SystemInformation::{GetLocalTime, GetSystemTime}, Threading::*},
        UI::{Controls::Dialogs::*, Shell::*, WindowsAndMessaging::*},
    },
    core::GUID,
};

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

pub fn from_wide(buf: &[u16]) -> OsString {
    OsString::from_wide(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
}

pub struct Handle(pub HANDLE);
impl Handle {
    pub fn new(handle: HANDLE) -> Option<Self> {
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then(|| Self(handle))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub fn timestamp() -> String {
    let mut time = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut time) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", time.wYear, time.wMonth, time.wDay,
        time.wHour, time.wMinute, time.wSecond)
}

pub fn utc_iso8601() -> String {
    let mut time = SYSTEMTIME::default();
    unsafe { GetSystemTime(&mut time) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
    )
}

pub fn utc_year() -> u16 {
    let mut time = SYSTEMTIME::default();
    unsafe { GetSystemTime(&mut time) };
    time.wYear
}

pub fn elevated() -> bool {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 { return false; }
        let Some(token) = Handle::new(token) else { return false; };
        let mut status = TOKEN_ELEVATION::default();
        let mut returned = 0;
        GetTokenInformation(token.0, TokenElevation, (&mut status as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32, &mut returned) != 0 && status.TokenIsElevated != 0
    }
}

pub fn message(hwnd: HWND, text: &str, flags: u32) -> i32 {
    unsafe { MessageBoxW(hwnd, wide(text).as_ptr(), wide("嘉豪工具箱").as_ptr(), flags) }
}

pub fn shell(hwnd: HWND, verb: &str, target: impl AsRef<OsStr>, arguments: &str) -> io::Result<bool> {
    let verb = wide(verb);
    let target = wide(target);
    let arguments = wide(arguments);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        hwnd,
        lpVerb: verb.as_ptr(),
        lpFile: target.as_ptr(),
        lpParameters: arguments.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..unsafe { zeroed() }
    };
    if unsafe { ShellExecuteExW(&mut info) } != 0 { return Ok(true); }
    let error = io::Error::last_os_error();
    if verb == wide("runas") && matches!(error.raw_os_error(), Some(1223 | 5)) {
        Ok(false)
    } else {
        Err(error)
    }
}

pub struct RegKey(pub HKEY);
impl RegKey {
    pub fn open(root: HKEY, key: &str, rights: u32) -> io::Result<Self> {
        let mut handle = null_mut();
        let code = unsafe { RegOpenKeyExW(root, wide(key).as_ptr(), 0, rights | KEY_WOW64_64KEY, &mut handle) };
        if code == ERROR_SUCCESS { Ok(Self(handle)) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    pub fn create(root: HKEY, key: &str, rights: u32) -> io::Result<Self> {
        let mut handle = null_mut();
        let code = unsafe {
            RegCreateKeyExW(root, wide(key).as_ptr(), 0, null(), REG_OPTION_NON_VOLATILE,
                rights | KEY_WOW64_64KEY, null(), &mut handle, null_mut())
        };
        if code == ERROR_SUCCESS { Ok(Self(handle)) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    pub fn read_dword(&self, value: &str) -> io::Result<u32> {
        let mut result = 0u32;
        let mut size = 4;
        let code = unsafe {
            RegGetValueW(self.0, null(), wide(value).as_ptr(), RRF_RT_REG_DWORD, null_mut(),
                (&mut result as *mut u32).cast(), &mut size)
        };
        if code == ERROR_SUCCESS { Ok(result) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    pub fn read_raw_string(&self, value: &str) -> io::Result<String> {
        let mut size = 0u32;
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        let code = unsafe {
            RegGetValueW(self.0, null(), wide(value).as_ptr(), flags, null_mut(), null_mut(), &mut size)
        };
        if code != ERROR_SUCCESS { return Err(io::Error::from_raw_os_error(code as i32)); }
        let mut buf = vec![0u16; (size as usize / 2).max(1)];
        let code = unsafe {
            RegGetValueW(self.0, null(), wide(value).as_ptr(), flags, null_mut(), buf.as_mut_ptr().cast(), &mut size)
        };
        if code != ERROR_SUCCESS { return Err(io::Error::from_raw_os_error(code as i32)); }
        Ok(from_wide(&buf).to_string_lossy().into_owned())
    }

    pub fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
        let bytes = value.to_le_bytes();
        let code = unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_DWORD, bytes.as_ptr(), bytes.len() as u32)
        };
        if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    pub fn set_expand_string(&self, name: &str, value: &str) -> io::Result<()> {
        let data = wide(value);
        let code = unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_EXPAND_SZ, data.as_ptr().cast(), (data.len() * 2) as u32)
        };
        if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    fn has_string(&self, name: &str) -> bool {
        let mut size = 0;
        let code = unsafe {
            RegGetValueW(self.0, null(), wide(name).as_ptr(), RRF_RT_REG_SZ, null_mut(),
                null_mut(), &mut size)
        };
        code == ERROR_SUCCESS && size > 2
    }

    pub fn set_string(&self, name: &str, value: &OsStr) -> io::Result<()> {
        let data = wide(value);
        let code = unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_SZ, data.as_ptr().cast(),
                (data.len() * 2) as u32)
        };
        if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    pub fn delete_value(&self, name: &str) -> io::Result<()> {
        let code = unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) };
        if matches!(code, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
            Ok(())
        } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }

    pub fn is_empty(&self) -> bool {
        let mut subkeys = 0u32;
        let mut values = 0u32;
        let code = unsafe {
            RegQueryInfoKeyW(self.0, null_mut(), null_mut(), null_mut(), &mut subkeys, null_mut(), null_mut(),
                &mut values, null_mut(), null_mut(), null_mut(), null_mut())
        };
        code == ERROR_SUCCESS && subkeys == 0 && values == 0
    }

    pub fn delete_subkey(root: HKEY, key: &str) -> io::Result<()> {
        let code = unsafe { RegDeleteKeyExW(root, wide(key).as_ptr(), KEY_WOW64_64KEY, 0) };
        if matches!(code, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
            Ok(())
        } else { Err(io::Error::from_raw_os_error(code as i32)) }
    }
}
impl Drop for RegKey {
    fn drop(&mut self) { unsafe { RegCloseKey(self.0) }; }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn autostart() -> bool {
    RegKey::open(HKEY_CURRENT_USER, RUN_KEY, KEY_QUERY_VALUE)
        .is_ok_and(|key| key.has_string("JiahaoToolbox"))
}

pub fn set_autostart(enable: bool) -> io::Result<()> {
    let key = RegKey::open(HKEY_CURRENT_USER, RUN_KEY, KEY_SET_VALUE)?;
    if !enable { return key.delete_value("JiahaoToolbox"); }
    let mut command = OsString::from("\"");
    command.push(std::env::current_exe()?.as_os_str());
    command.push("\" --tray");
    key.set_string("JiahaoToolbox", &command)?;
    key.delete_value("AutoEcoControl")?;
    let mut buffer = [0; 260];
    if unsafe { SHGetFolderPathW(null_mut(), CSIDL_STARTUP as i32, null_mut(), 0, buffer.as_mut_ptr()) } >= 0 {
        let legacy = PathBuf::from(from_wide(&buffer)).join("AutoEfficiencyMode.lnk");
        if let Err(error) = std::fs::remove_file(legacy)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    Ok(())
}

pub fn choose_executable(hwnd: HWND) -> io::Result<Option<PathBuf>> {
    let mut path = vec![0u16; 32768];
    let filter = wide("应用程序与快捷方式 (*.exe;*.lnk)\0*.exe;*.lnk\0程序 (*.exe)\0*.exe\0");
    let title = wide("选择程序");
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrFilter: filter.as_ptr(),
        lpstrTitle: title.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER,
        ..unsafe { zeroed() }
    };
    let ok = unsafe { GetOpenFileNameW(&mut dialog) };
    if ok == 0 {
        let code = unsafe { CommDlgExtendedError() };
        return if code == 0 { Ok(None) } else { Err(io::Error::other(format!("文件选择失败 ({code:#x})"))) };
    }
    let path = PathBuf::from(from_wide(&path));
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lnk")) {
        return shortcut(&path).map(Some);
    }
    Ok(Some(path))
}

type QueryInterface = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;
type LoadFile = unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32;
type LinkPath = unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut WIN32_FIND_DATAW, u32) -> i32;

struct ComObject(*mut c_void);
impl ComObject {
    unsafe fn slot(&self, index: usize) -> *const c_void {
        unsafe { *(*(self.0 as *const *const *const c_void)).add(index) }
    }
}
impl Drop for ComObject {
    fn drop(&mut self) {
        unsafe { std::mem::transmute::<_, Release>(self.slot(2))(self.0) };
    }
}

fn hresult(code: i32) -> io::Result<()> {
    if code < 0 { Err(io::Error::other(format!("快捷方式读取失败 ({code:#010x})"))) } else { Ok(()) }
}

fn shortcut(path: &Path) -> io::Result<PathBuf> {
    const SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const SHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
    unsafe {
        let mut ptr = null_mut();
        hresult(CoCreateInstance(&SHELL_LINK, null_mut(), CLSCTX_INPROC_SERVER, &SHELL_LINK_W, &mut ptr))?;
        let link = ComObject(ptr);
        hresult(std::mem::transmute::<_, QueryInterface>(link.slot(0))(link.0, &PERSIST_FILE, &mut ptr))?;
        let file = ComObject(ptr);
        hresult(std::mem::transmute::<_, LoadFile>(file.slot(5))(file.0, wide(path).as_ptr(), 0))?;
        let mut buffer = vec![0; 32768];
        hresult(std::mem::transmute::<_, LinkPath>(link.slot(3))(link.0, buffer.as_mut_ptr(),
            buffer.len() as i32, null_mut(), 0))?;
        let result = PathBuf::from(from_wide(&buffer));
        if result.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) && result.is_file() {
            Ok(result)
        } else {
            Err(io::Error::other("快捷方式未指向可读取的 EXE 程序"))
        }
    }
}

pub fn friendly_name(path: &str, fallback: &str) -> String {
    unsafe {
        let filename = wide(path);
        let size = GetFileVersionInfoSizeW(filename.as_ptr(), null_mut());
        if size > 0 {
            let mut data = vec![0u8; size as usize];
            if GetFileVersionInfoW(filename.as_ptr(), 0, size, data.as_mut_ptr().cast()) != 0 {
                let mut translations = null_mut();
                let mut bytes = 0;
                if VerQueryValueW(data.as_ptr().cast(), wide(r"\VarFileInfo\Translation").as_ptr(),
                    &mut translations, &mut bytes) != 0 && !translations.is_null() {
                    for offset in (0..bytes as usize).step_by(4).take(bytes as usize / 4) {
                        let pair = translations.cast::<u8>().add(offset).cast::<u16>();
                        let (language, page) = (pair.read_unaligned(), pair.add(1).read_unaligned());
                        let mut value = null_mut();
                        let mut length = 0;
                        let key = wide(format!(r"\StringFileInfo\{language:04x}{page:04x}\FileDescription"));
                        if VerQueryValueW(data.as_ptr().cast(), key.as_ptr(), &mut value, &mut length) != 0
                            && !value.is_null() && length > 1 {
                            let text = from_wide(std::slice::from_raw_parts(value.cast(), length as usize))
                                .to_string_lossy().trim().to_owned();
                            if !text.is_empty() { return text; }
                        }
                    }
                }
            }
        }
    }
    Path::new(fallback).file_stem().unwrap_or_default().to_string_lossy().into_owned()
}
