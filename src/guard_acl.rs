use std::{
    ffi::c_void,
    io,
    mem::{size_of, zeroed},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::{DELETE, READ_CONTROL, WRITE_DAC, WRITE_OWNER},
    System::{
        Diagnostics::ToolHelp::*,
        Registry::*,
        Services::*,
        Threading::*,
    },
    UI::WindowsAndMessaging::SW_HIDE,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
}

const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

use crate::win::{Handle, RegKey, from_wide, wide};

const SID_SYSTEM: &str = "S-1-5-18";
const SID_ADMINS: &str = "S-1-5-32-544";
const SID_USERS: &str = "S-1-5-32-545";
const SID_WORLD: &str = "S-1-1-0";

const ACCESS_DENIED_ACE_TYPE_U8: u8 = 1;
const ACCESS_ALLOWED_ACE_TYPE_U8: u8 = 0;

const LOCK_DENY_RIGHTS: u32 =
    KEY_SET_VALUE | KEY_CREATE_SUB_KEY | DELETE | WRITE_DAC | WRITE_OWNER;

struct LocalMem(*mut c_void);
impl LocalMem {
    fn new(ptr: *mut c_void) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}
impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

struct ScmHandle(SC_HANDLE);
impl Drop for ScmHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}

fn parse_sid(sddl: &str) -> io::Result<LocalMem> {
    let mut sid: PSID = null_mut();
    let ok = unsafe { ConvertStringSidToSidW(wide(sddl).as_ptr(), &mut sid) };
    if ok == 0 || sid.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(LocalMem(sid))
    }
}

pub fn enable_process_privilege(name: &str) -> bool {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let Some(token) = Handle::new(token) else { return false; };
        enable_privilege_on_token(token.0, name)
    }
}

fn enable_thread_privilege(name: &str) -> bool {
    unsafe {
        let mut token = null_mut();
        if OpenThreadToken(GetCurrentThread(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, 0, &mut token) == 0 {
            return false;
        }
        let Some(token) = Handle::new(token) else { return false; };
        enable_privilege_on_token(token.0, name)
    }
}

fn enable_privilege_on_token(token: HANDLE, name: &str) -> bool {
    unsafe {
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(null(), wide(name).as_ptr(), &mut luid) == 0 {
            return false;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        if AdjustTokenPrivileges(token, 0, &tp, 0, null_mut(), null_mut()) == 0 {
            return false;
        }
        GetLastError() == ERROR_SUCCESS
    }
}

fn find_pids_by_name(exe_name: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        let Some(snap) = Handle::new(snap) else { return pids; };
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap.0, &mut entry) != 0 {
            loop {
                let name = from_wide(&entry.szExeFile).to_string_lossy().into_owned();
                if name.eq_ignore_ascii_case(exe_name) {
                    pids.push(entry.th32ProcessID);
                }
                if Process32NextW(snap.0, &mut entry) == 0 {
                    break;
                }
            }
        }
    }
    pids
}

fn find_system_process_pid() -> io::Result<u32> {
    let mut current_session = 0u32;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut current_session) };
    for candidate in ["winlogon.exe", "lsass.exe", "services.exe"] {
        let pids = find_pids_by_name(candidate);
        let mut fallback = None;
        for pid in pids {
            let mut session = 0u32;
            if unsafe { ProcessIdToSessionId(pid, &mut session) } != 0 && session == current_session {
                return Ok(pid);
            }
            if fallback.is_none() {
                fallback = Some(pid);
            }
        }
        if let Some(pid) = fallback {
            return Ok(pid);
        }
    }
    Err(io::Error::other("未找到可用的 SYSTEM 系统进程"))
}

fn ensure_trusted_installer_running() -> io::Result<u32> {
    unsafe {
        let scm_raw = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm_raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let scm = ScmHandle(scm_raw);
        let svc_raw = OpenServiceW(
            scm.0,
            wide("TrustedInstaller").as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_START,
        );
        if svc_raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let svc = ScmHandle(svc_raw);
        let mut status: SERVICE_STATUS = zeroed();
        if QueryServiceStatus(svc.0, &mut status) != 0 {
            if status.dwCurrentState == SERVICE_STOP_PENDING {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if QueryServiceStatus(svc.0, &mut status) == 0
                        || status.dwCurrentState == SERVICE_STOPPED
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            if status.dwCurrentState == SERVICE_STOPPED {
                let _ = StartServiceW(svc.0, 0, null());
            }
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                if QueryServiceStatus(svc.0, &mut status) != 0
                    && status.dwCurrentState == SERVICE_RUNNING
                {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    for _ in 0..20 {
        let pids = find_pids_by_name("TrustedInstaller.exe");
        if let Some(&pid) = pids.first() {
            return Ok(pid);
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("TrustedInstaller 服务已启动但未找到 TrustedInstaller.exe 进程"))
}

fn duplicate_token_from_process(pid: u32, token_type: TOKEN_TYPE) -> io::Result<Handle> {
    unsafe {
        let mut h_proc = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
        if h_proc.is_null() {
            h_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        }
        let Some(proc_handle) = Handle::new(h_proc) else {
            return Err(io::Error::last_os_error());
        };
        let mut raw_token = null_mut();
        if OpenProcessToken(proc_handle.0, TOKEN_DUPLICATE | TOKEN_QUERY, &mut raw_token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let Some(token) = Handle::new(raw_token) else {
            return Err(io::Error::last_os_error());
        };
        let mut dup = null_mut();
        if DuplicateTokenEx(
            token.0,
            MAXIMUM_ALLOWED,
            null(),
            SecurityImpersonation,
            token_type,
            &mut dup,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Handle::new(dup).ok_or_else(io::Error::last_os_error)
    }
}

pub struct TrustedInstallerScope {
    _token: Handle,
}

impl TrustedInstallerScope {
    pub fn enter() -> io::Result<Self> {
        enable_process_privilege("SeDebugPrivilege");
        enable_process_privilege("SeImpersonatePrivilege");
        enable_process_privilege("SeTakeOwnershipPrivilege");
        enable_process_privilege("SeRestorePrivilege");
        enable_process_privilege("SeBackupPrivilege");

        let ti_pid = ensure_trusted_installer_running()?;
        let sys_pid = find_system_process_pid()?;

        let sys_token = duplicate_token_from_process(sys_pid, TokenImpersonation)?;
        unsafe {
            if ImpersonateLoggedOnUser(sys_token.0) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let ti_token_res = duplicate_token_from_process(ti_pid, TokenImpersonation);
        unsafe { RevertToSelf() };
        let ti_token = ti_token_res?;

        unsafe {
            if ImpersonateLoggedOnUser(ti_token.0) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        enable_thread_privilege("SeTakeOwnershipPrivilege");
        enable_thread_privilege("SeRestorePrivilege");
        enable_thread_privilege("SeBackupPrivilege");

        Ok(Self { _token: ti_token })
    }
}

impl Drop for TrustedInstallerScope {
    fn drop(&mut self) {
        unsafe { RevertToSelf() };
    }
}

pub fn run_process_as_trusted_installer(exe: &Path, args: &str, timeout_ms: u32) -> Option<i32> {
    enable_process_privilege("SeDebugPrivilege");
    enable_process_privilege("SeImpersonatePrivilege");
    enable_process_privilege("SeAssignPrimaryTokenPrivilege");
    enable_process_privilege("SeIncreaseQuotaPrivilege");

    let ti_pid = ensure_trusted_installer_running().ok()?;
    let sys_pid = find_system_process_pid().ok()?;
    let sys_token = duplicate_token_from_process(sys_pid, TokenImpersonation).ok()?;
    unsafe {
        if ImpersonateLoggedOnUser(sys_token.0) == 0 {
            return None;
        }
    }
    let ti_primary_res = duplicate_token_from_process(ti_pid, TokenPrimary);
    unsafe { RevertToSelf() };
    let ti_primary = ti_primary_res.ok()?;

    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_HIDE as u16;

    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
    let mut cmd = wide(format!("\"{}\" {args}", exe.display()));
    let ok = unsafe {
        CreateProcessWithTokenW(
            ti_primary.0,
            0,
            null(),
            cmd.as_mut_ptr(),
            CREATE_NO_WINDOW,
            null(),
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return None;
    }
    let proc_handle = Handle::new(pi.hProcess);
    let _thread_handle = Handle::new(pi.hThread);
    let proc_handle = proc_handle?;
    unsafe {
        if WaitForSingleObject(proc_handle.0, timeout_ms) == WAIT_OBJECT_0 {
            let mut exit_code = 0u32;
            if GetExitCodeProcess(proc_handle.0, &mut exit_code) != 0 {
                return Some(exit_code as i32);
            }
        }
    }
    None
}

// ========================
// Registry ACL Helpers
// ========================

pub fn service_key_path(service_name: &str) -> String {
    format!(r"SYSTEM\CurrentControlSet\Services\{service_name}")
}

/// Safe existence check: ERROR_ACCESS_DENIED (5) means the key exists with restricted ACL.
pub fn service_key_exists(service_name: &str) -> bool {
    let path = service_key_path(service_name);
    match RegKey::open(HKEY_LOCAL_MACHINE, &path, KEY_QUERY_VALUE) {
        Ok(_) => true,
        Err(err) => err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
    }
}

pub fn is_service_key_read_restricted(service_name: &str) -> bool {
    let path = service_key_path(service_name);
    match RegKey::open(HKEY_LOCAL_MACHINE, &path, KEY_QUERY_VALUE) {
        Ok(_) => false,
        Err(err) => err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
    }
}

pub fn get_service_start_type(service_name: &str) -> Option<u32> {
    let path = service_key_path(service_name);
    match RegKey::open(HKEY_LOCAL_MACHINE, &path, KEY_QUERY_VALUE) {
        Ok(key) => {
            if let Ok(val) = key.read_dword("Start") {
                return Some(val);
            }
            return None;
        }
        Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {}
        Err(_) => return None,
    }

    // Fallback 1: SCM QueryServiceConfigW
    if let Some(val) = query_start_type_scm(service_name) {
        return Some(val);
    }
    // Fallback 2: sc.exe qc "<service>"
    query_start_type_sc_exe(service_name)
}

fn query_start_type_scm(service_name: &str) -> Option<u32> {
    unsafe {
        let scm_raw = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm_raw.is_null() {
            return None;
        }
        let scm = ScmHandle(scm_raw);
        let svc_raw = OpenServiceW(scm.0, wide(service_name).as_ptr(), SERVICE_QUERY_CONFIG);
        if svc_raw.is_null() {
            return None;
        }
        let svc = ScmHandle(svc_raw);
        let mut bytes = 0u32;
        QueryServiceConfigW(svc.0, null_mut(), 0, &mut bytes);
        if bytes == 0 {
            return None;
        }
        let mut buf = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let info = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        if QueryServiceConfigW(svc.0, info, bytes, &mut bytes) != 0 {
            Some((*info).dwStartType)
        } else {
            None
        }
    }
}

fn query_start_type_sc_exe(service_name: &str) -> Option<u32> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let out = Command::new(PathBuf::from(root).join("System32").join("sc.exe"))
        .args(["qc", service_name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_sc_start_type(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_sc_start_type(text: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if !key.trim().eq_ignore_ascii_case("START_TYPE") {
            return None;
        }
        let raw: u32 = value.split_whitespace().next()?.parse().ok()?;
        (raw <= SERVICE_DISABLED).then_some(raw)
    })
}

/// Inspects DACL on the service registry key to determine whether SYSTEM write is blocked/locked.
pub fn is_service_key_protected(service_name: &str) -> bool {
    let path = service_key_path(service_name);
    let key = match RegKey::open(HKEY_LOCAL_MACHINE, &path, READ_CONTROL) {
        Ok(k) => k,
        Err(err) => return err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
    };

    let Ok(sys_sid) = parse_sid(SID_SYSTEM) else { return false; };
    let Ok(world_sid) = parse_sid(SID_WORLD) else { return false; };

    unsafe {
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let code = GetSecurityInfo(
            key.0 as HANDLE,
            SE_REGISTRY_KEY,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        );
        let _sd_guard = LocalMem::new(sd);
        if code != ERROR_SUCCESS {
            return code == ERROR_ACCESS_DENIED;
        }
        if dacl.is_null() {
            return false;
        }

        let mut size_info: ACL_SIZE_INFORMATION = zeroed();
        if GetAclInformation(
            dacl,
            (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        ) == 0
        {
            return false;
        }

        let mut system_can_write = false;
        for i in 0..size_info.AceCount {
            let mut ace_ptr: *mut c_void = null_mut();
            if GetAce(dacl, i, &mut ace_ptr) == 0 || ace_ptr.is_null() {
                continue;
            }
            let header = &*(ace_ptr as *const ACE_HEADER);
            if header.AceType == ACCESS_DENIED_ACE_TYPE_U8 {
                let ace = &*(ace_ptr as *const ACCESS_DENIED_ACE);
                let sid = (&ace.SidStart as *const u32) as PSID;
                let matches_sid = EqualSid(sid, sys_sid.as_ptr()) != 0
                    || EqualSid(sid, world_sid.as_ptr()) != 0;
                if matches_sid && (ace.Mask & KEY_SET_VALUE) == KEY_SET_VALUE {
                    return true;
                }
            } else if header.AceType == ACCESS_ALLOWED_ACE_TYPE_U8 {
                let ace = &*(ace_ptr as *const ACCESS_ALLOWED_ACE);
                let sid = (&ace.SidStart as *const u32) as PSID;
                if EqualSid(sid, sys_sid.as_ptr()) != 0
                    && (ace.Mask & KEY_SET_VALUE) == KEY_SET_VALUE
                {
                    system_can_write = true;
                }
            }
        }

        size_info.AceCount > 0 && !system_can_write
    }
}

fn make_explicit_access(
    sid: PSID,
    permissions: u32,
    mode: ACCESS_MODE,
    inheritance: u32,
) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: permissions,
        grfAccessMode: mode,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    }
}

fn try_unlock_internal(sub_path: &str) -> bool {
    let Ok(admins) = parse_sid(SID_ADMINS) else { return false; };
    let Ok(system) = parse_sid(SID_SYSTEM) else { return false; };
    let Ok(users) = parse_sid(SID_USERS) else { return false; };

    // Step 1: Take ownership to Administrators (requires only WRITE_OWNER)
    if let Ok(owner_key) = RegKey::open(HKEY_LOCAL_MACHINE, sub_path, WRITE_OWNER) {
        unsafe {
            let _ = SetSecurityInfo(
                owner_key.0 as HANDLE,
                SE_REGISTRY_KEY,
                OWNER_SECURITY_INFORMATION,
                admins.as_ptr(),
                null_mut(),
                null(),
                null(),
            );
        }
    }

    // Step 2: Open with ONLY WRITE_DAC (do not require READ_CONTROL) and write clean inheritable DACL
    let Ok(acl_key) = RegKey::open(HKEY_LOCAL_MACHINE, sub_path, WRITE_DAC) else {
        return false;
    };

    let entries = [
        make_explicit_access(admins.as_ptr(), KEY_ALL_ACCESS, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
        make_explicit_access(system.as_ptr(), KEY_ALL_ACCESS, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
        make_explicit_access(users.as_ptr(), KEY_READ, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
    ];

    unsafe {
        let mut new_dacl: *mut ACL = null_mut();
        let code = SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), null(), &mut new_dacl);
        let _dacl_guard = LocalMem::new(new_dacl.cast());
        if code != ERROR_SUCCESS || new_dacl.is_null() {
            return false;
        }
        SetSecurityInfo(
            acl_key.0 as HANDLE,
            SE_REGISTRY_KEY,
            DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_dacl,
            null(),
        ) == ERROR_SUCCESS
    }
}

pub fn unlock_service_key(service_name: &str, log: &mut Vec<String>) -> bool {
    let sub_path = service_key_path(service_name);
    if !service_key_exists(service_name) {
        return false;
    }

    enable_process_privilege("SeTakeOwnershipPrivilege");
    enable_process_privilege("SeRestorePrivilege");
    enable_process_privilege("SeBackupPrivilege");

    if try_unlock_internal(&sub_path) {
        return true;
    }

    match TrustedInstallerScope::enter() {
        Ok(_scope) => {
            if try_unlock_internal(&sub_path) {
                return true;
            }
        }
        Err(err) => {
            log.push(format!("[警告] 解锁服务键 {service_name} 时获取 TrustedInstaller 失败: {err}"));
        }
    }
    false
}

/// Hardens the service registry key ACL:
/// - Cuts inheritance (PROTECTED_DACL_SECURITY_INFORMATION)
/// - Explicitly denies SYSTEM write/delete/WRITE_DAC/WRITE_OWNER so WaaSMedic/SCM cannot revert Start
/// - Keeps Administrators FullControl and Users/Everyone/SYSTEM ReadKey so status queries never fail
pub fn lock_service_key(service_name: &str, log: &mut Vec<String>) -> bool {
    let sub_path = service_key_path(service_name);
    if !service_key_exists(service_name) {
        return false;
    }

    let _ = unlock_service_key(service_name, log);

    let Ok(admins) = parse_sid(SID_ADMINS) else { return false; };
    let Ok(system) = parse_sid(SID_SYSTEM) else { return false; };
    let Ok(users) = parse_sid(SID_USERS) else { return false; };
    let Ok(world) = parse_sid(SID_WORLD) else { return false; };

    let acl_key = match RegKey::open(HKEY_LOCAL_MACHINE, &sub_path, WRITE_DAC) {
        Ok(k) => k,
        Err(err) => {
            log.push(format!("[警告] 锁定服务键 {service_name} 失败: {err}"));
            return false;
        }
    };

    let entries = [
        make_explicit_access(system.as_ptr(), LOCK_DENY_RIGHTS, DENY_ACCESS, NO_INHERITANCE),
        make_explicit_access(admins.as_ptr(), KEY_ALL_ACCESS, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
        make_explicit_access(users.as_ptr(), KEY_READ, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
        make_explicit_access(world.as_ptr(), KEY_READ, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
        make_explicit_access(system.as_ptr(), KEY_READ, GRANT_ACCESS, CONTAINER_INHERIT_ACE),
    ];

    unsafe {
        let mut new_dacl: *mut ACL = null_mut();
        let code = SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), null(), &mut new_dacl);
        let _dacl_guard = LocalMem::new(new_dacl.cast());
        if code != ERROR_SUCCESS || new_dacl.is_null() {
            log.push(format!("[警告] 构造服务键 {service_name} ACL 失败 (err={code})"));
            return false;
        }
        let res = SetSecurityInfo(
            acl_key.0 as HANDLE,
            SE_REGISTRY_KEY,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_dacl,
            null(),
        );
        if res != ERROR_SUCCESS {
            log.push(format!("[警告] 写入服务键 {service_name} 锁定权限失败 (err={res})"));
            return false;
        }
    }
    true
}

fn try_write_start(sub_path: &str, start_value: u32) -> bool {
    RegKey::open(HKEY_LOCAL_MACHINE, sub_path, KEY_SET_VALUE)
        .and_then(|key| key.set_dword("Start", start_value))
        .is_ok()
}

pub fn set_service_start_type(
    service_name: &str,
    start_value: u32,
    prefer_ti: bool,
    log: &mut Vec<String>,
) -> bool {
    let sub_path = service_key_path(service_name);
    if !service_key_exists(service_name) {
        log.push(format!("[跳过] 未找到服务 {service_name}"));
        return false;
    }

    if is_service_key_protected(service_name) || is_service_key_read_restricted(service_name) {
        let _ = unlock_service_key(service_name, log);
    }

    if !prefer_ti && try_write_start(&sub_path, start_value) {
        return true;
    }

    match TrustedInstallerScope::enter() {
        Ok(_scope) => {
            if try_write_start(&sub_path, start_value) {
                return true;
            }
        }
        Err(err) => {
            log.push(format!("[警告] TrustedInstaller 写入 {service_name} 异常: {err}"));
        }
    }

    let _ = unlock_service_key(service_name, log);
    if try_write_start(&sub_path, start_value) {
        return true;
    }

    log.push(format!("[失败] 无法修改服务 {service_name} 的 Start={start_value}"));
    false
}
