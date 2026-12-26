use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, DUPLICATE_SAME_ACCESS, ERROR_ACCESS_DENIED,
    GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, MAX_PATH, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileType, GetFinalPathNameByHandleW, QueryDosDeviceW, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject, PROCESS_DUP_HANDLE, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, PROCESS_VM_READ,
};

const SYNCHRONIZE: u32 = 0x0010_0000;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassNameW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
};

use crate::drive::{from_wide_null, normalize_drive_letter, to_wide};

const STATUS_INFO_LENGTH_MISMATCH: i32 = -1073741820; // 0xC0000004
const SYSTEM_EXTENDED_HANDLE_INFORMATION: u32 = 64;
const PROCESS_BASIC_INFORMATION_CLASS: u32 = 0;

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;

    fn NtQueryInformationProcess(
        process_handle: HANDLE,
        process_information_class: u32,
        process_information: *mut c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[repr(C)]
struct SystemHandleInformationEx {
    number_of_handles: usize,
    reserved: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SystemHandleTableEntryInfoEx {
    object: *mut c_void,
    unique_process_id: usize,
    handle_value: usize,
    granted_access: u32,
    creator_back_trace_index: u16,
    object_type_index: u16,
    handle_attributes: u32,
    reserved: u32,
}

#[repr(C)]
struct ProcessBasicInformation {
    exit_status: i32,
    peb_base_address: *mut c_void,
    affinity_mask: usize,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RemoteUnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OccupationReason {
    ExecutableOnDrive(String),
    LoadedModule(String),
    WorkingDirectory(String),
    OpenFileHandle(String),
    ExplorerWindow(String),
}

impl OccupationReason {
    pub fn category_zh(&self) -> &'static str {
        match self {
            OccupationReason::ExecutableOnDrive(_) => "程序运行中",
            OccupationReason::LoadedModule(_) => "加载了DLL",
            OccupationReason::WorkingDirectory(_) => "工作目录",
            OccupationReason::OpenFileHandle(_) => "打开的文件",
            OccupationReason::ExplorerWindow(_) => "资源管理器窗口",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            OccupationReason::ExecutableOnDrive(s)
            | OccupationReason::LoadedModule(s)
            | OccupationReason::WorkingDirectory(s)
            | OccupationReason::OpenFileHandle(s)
            | OccupationReason::ExplorerWindow(s) => s,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OccupyingProcess {
    pub pid: u32,
    pub name: String,
    pub is_explorer: bool,
    pub reasons: Vec<OccupationReason>,
    pub explorer_hwnds: Vec<isize>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub processes: Vec<OccupyingProcess>,
    pub access_denied_pids: Vec<u32>,
    pub scan_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct ReleaseReport {
    pub explorer_windows_closed: usize,
    pub processes_terminated: usize,
    pub access_denied_pids: Vec<u32>,
    pub warnings: Vec<String>,
}

fn clean_dos_path(raw: &str) -> String {
    raw.strip_prefix(r"\\?\")
        .unwrap_or(raw)
        .trim_end_matches('\0')
        .to_string()
}

fn path_is_on_drive(path: &str, drive_upper: &str) -> bool {
    let clean = clean_dos_path(path);
    if clean.len() < 2 {
        return false;
    }
    let prefix = format!("{}\\", drive_upper);
    clean.eq_ignore_ascii_case(drive_upper)
        || (clean.len() >= prefix.len() && clean[..prefix.len()].eq_ignore_ascii_case(&prefix))
}

fn read_window_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if copied <= 0 {
            return String::new();
        }
        from_wide_null(&buf[..copied as usize])
    }
}

fn read_class_name(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 128];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return String::new();
        }
        from_wide_null(&buf[..len as usize])
    }
}

struct ExplorerEnumCtx {
    drive_upper: String,
    drive_tag: String,
    hits: Vec<(u32, isize, String)>,
}

struct ChildTextCtx {
    drive_upper: String,
    drive_tag: String,
    matched_text: Option<String>,
}

fn text_references_drive(text: &str, drive_upper: &str, drive_tag: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    let root = format!("{}\\", drive_upper);
    upper.contains(&root) || upper.contains(drive_tag)
}

unsafe extern "system" fn enum_explorer_child(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = &mut *(lparam as *mut ChildTextCtx);
    let cls = read_class_name(hwnd);
    if cls.contains("ToolbarWindow32")
        || cls.contains("Breadcrumb")
        || cls.eq_ignore_ascii_case("Edit")
        || cls.eq_ignore_ascii_case("Static")
    {
        let txt = read_window_text(hwnd);
        if !txt.is_empty() && text_references_drive(&txt, &ctx.drive_upper, &ctx.drive_tag) {
            ctx.matched_text = Some(txt);
            return 0; // stop
        }
    }
    1
}

unsafe extern "system" fn enum_explorer_top(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = &mut *(lparam as *mut ExplorerEnumCtx);
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    let cls = read_class_name(hwnd);
    if cls != "CabinetWClass" && cls != "ExploreWClass" {
        return 1;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 {
        return 1;
    }

    let title = read_window_text(hwnd);
    let mut matched = if text_references_drive(&title, &ctx.drive_upper, &ctx.drive_tag) {
        Some(title.clone())
    } else {
        None
    };

    if matched.is_none() {
        let mut child_ctx = ChildTextCtx {
            drive_upper: ctx.drive_upper.clone(),
            drive_tag: ctx.drive_tag.clone(),
            matched_text: None,
        };
        EnumChildWindows(
            hwnd,
            Some(enum_explorer_child),
            &mut child_ctx as *mut _ as LPARAM,
        );
        matched = child_ctx.matched_text;
    }

    if let Some(desc) = matched {
        ctx.hits.push((pid, hwnd as isize, desc));
    }
    1
}

fn scan_explorer_windows(drive_upper: &str) -> Vec<(u32, isize, String)> {
    let mut ctx = ExplorerEnumCtx {
        drive_upper: drive_upper.to_string(),
        drive_tag: format!("({})", drive_upper),
        hits: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(enum_explorer_top), &mut ctx as *mut _ as LPARAM);
    }
    ctx.hits
}

fn list_processes() -> Vec<(u32, String)> {
    let mut result = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return result;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let name = from_wide_null(&entry.szExeFile);
                result.push((entry.th32ProcessID, name));
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    result
}

fn query_process_exe(pid: u32) -> Result<String, u32> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(GetLastError());
        }
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut size);
        let err = if ok == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        if ok == 0 {
            Err(err)
        } else {
            Ok(String::from_utf16_lossy(&buf[..size as usize]))
        }
    }
}

fn query_process_modules_on_drive(pid: u32, drive_upper: &str) -> Vec<String> {
    let mut hits = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return hits;
        }
        let mut me: MODULEENTRY32W = zeroed();
        me.dwSize = size_of::<MODULEENTRY32W>() as u32;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                let mod_path = from_wide_null(&me.szExePath);
                if path_is_on_drive(&mod_path, drive_upper) {
                    hits.push(mod_path);
                    if hits.len() >= 3 {
                        break;
                    }
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    hits
}

#[cfg(target_arch = "x86_64")]
fn query_process_cwd(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut pbi: ProcessBasicInformation = zeroed();
        let mut ret_len: u32 = 0;
        let status = NtQueryInformationProcess(
            h,
            PROCESS_BASIC_INFORMATION_CLASS,
            &mut pbi as *mut _ as *mut c_void,
            size_of::<ProcessBasicInformation>() as u32,
            &mut ret_len,
        );
        if status != 0 || pbi.peb_base_address.is_null() {
            CloseHandle(h);
            return None;
        }

        // x64 PEB.ProcessParameters offset is 0x20
        let mut params_ptr: usize = 0;
        let mut bytes_read: usize = 0;
        let ok = ReadProcessMemory(
            h,
            (pbi.peb_base_address as usize + 0x20) as *const c_void,
            &mut params_ptr as *mut _ as *mut c_void,
            size_of::<usize>(),
            &mut bytes_read,
        );
        if ok == 0 || params_ptr == 0 {
            CloseHandle(h);
            return None;
        }

        // x64 RTL_USER_PROCESS_PARAMETERS.CurrentDirectory.DosPath offset is 0x38
        let mut ustr: RemoteUnicodeString = zeroed();
        let ok = ReadProcessMemory(
            h,
            (params_ptr + 0x38) as *const c_void,
            &mut ustr as *mut _ as *mut c_void,
            size_of::<RemoteUnicodeString>(),
            &mut bytes_read,
        );
        if ok == 0 || ustr.length == 0 || ustr.buffer == 0 || ustr.length > 2048 {
            CloseHandle(h);
            return None;
        }

        let u16_count = (ustr.length as usize) / 2;
        let mut buf = vec![0u16; u16_count];
        let ok = ReadProcessMemory(
            h,
            ustr.buffer as *const c_void,
            buf.as_mut_ptr() as *mut c_void,
            u16_count * 2,
            &mut bytes_read,
        );
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf))
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn query_process_cwd(_pid: u32) -> Option<String> {
    None
}

fn query_system_handles() -> Option<Vec<u8>> {
    let mut size: usize = 4 * 1024 * 1024;
    for _ in 0..8 {
        let mut buf = vec![0u8; size];
        let mut ret_len: u32 = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                &mut ret_len,
            )
        };
        if status == 0 {
            return Some(buf);
        }
        if status == STATUS_INFO_LENGTH_MISMATCH {
            size = (ret_len as usize).saturating_add(1024 * 1024).max(size * 2);
            if size > 128 * 1024 * 1024 {
                return None;
            }
            continue;
        }
        return None;
    }
    None
}

fn iter_handles(buf: &[u8]) -> &[SystemHandleTableEntryInfoEx] {
    if buf.len() < size_of::<SystemHandleInformationEx>() {
        return &[];
    }
    let header = unsafe { &*(buf.as_ptr() as *const SystemHandleInformationEx) };
    let data_offset = size_of::<SystemHandleInformationEx>();
    let entry_size = size_of::<SystemHandleTableEntryInfoEx>();
    let max_entries = (buf.len() - data_offset) / entry_size;
    let count = header.number_of_handles.min(max_entries);
    unsafe {
        std::slice::from_raw_parts(
            buf.as_ptr().add(data_offset) as *const SystemHandleTableEntryInfoEx,
            count,
        )
    }
}

fn detect_file_object_type_index() -> Option<u16> {
    let nul_w = to_wide(r"\\.\NUL");
    let handle = unsafe {
        CreateFileW(
            nul_w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let self_pid = std::process::id() as usize;
    let target_hv = handle as usize;
    let type_idx = query_system_handles().and_then(|buf| {
        iter_handles(&buf)
            .iter()
            .find(|e| e.unique_process_id == self_pid && e.handle_value == target_hv)
            .map(|e| e.object_type_index)
    });
    unsafe { CloseHandle(handle) };
    type_idx
}

struct HandleQueryWorker {
    tx: mpsc::Sender<usize>,
    rx: mpsc::Receiver<Option<String>>,
}

impl HandleQueryWorker {
    fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<usize>();
        let (res_tx, res_rx) = mpsc::channel::<Option<String>>();
        thread::spawn(move || {
            let mut buf = vec![0u16; MAX_PATH as usize * 2];
            while let Ok(raw_handle) = req_rx.recv() {
                let h = raw_handle as HANDLE;
                let result = unsafe {
                    if GetFileType(h) != FILE_TYPE_DISK {
                        None
                    } else {
                        let len = GetFinalPathNameByHandleW(
                            h,
                            buf.as_mut_ptr(),
                            buf.len() as u32,
                            VOLUME_NAME_DOS,
                        );
                        if len == 0 {
                            None
                        } else if (len as usize) < buf.len() {
                            Some(String::from_utf16_lossy(&buf[..len as usize]))
                        } else {
                            let mut big = vec![0u16; len as usize + 1];
                            let len2 = GetFinalPathNameByHandleW(
                                h,
                                big.as_mut_ptr(),
                                big.len() as u32,
                                VOLUME_NAME_DOS,
                            );
                            if len2 > 0 && (len2 as usize) < big.len() {
                                Some(String::from_utf16_lossy(&big[..len2 as usize]))
                            } else {
                                None
                            }
                        }
                    }
                };
                if res_tx.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    fn query(&self, handle: HANDLE) -> Result<Option<String>, ()> {
        if self.tx.send(handle as usize).is_err() {
            return Err(());
        }
        match self.rx.recv_timeout(Duration::from_millis(40)) {
            Ok(res) => Ok(res),
            Err(_) => Err(()),
        }
    }
}

fn should_skip_granted_access(access: u32) -> bool {
    matches!(access, 0x0012019f | 0x001a019f | 0x00120189 | 0x00100000)
}

fn query_drive_nt_device(drive_upper: &str) -> Option<String> {
    let drv_w = to_wide(drive_upper);
    let mut buf = [0u16; 256];
    let len = unsafe { QueryDosDeviceW(drv_w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        None
    } else {
        Some(from_wide_null(&buf[..len as usize]))
    }
}

fn add_reason(
    map: &mut BTreeMap<u32, OccupyingProcess>,
    pid: u32,
    name_map: &BTreeMap<u32, String>,
    reason: OccupationReason,
) {
    let name = name_map
        .get(&pid)
        .cloned()
        .unwrap_or_else(|| format!("PID {pid}"));
    let is_explorer = name.eq_ignore_ascii_case("explorer.exe");
    let entry = map.entry(pid).or_insert_with(|| OccupyingProcess {
        pid,
        name,
        is_explorer,
        reasons: Vec::new(),
        explorer_hwnds: Vec::new(),
    });
    if entry.reasons.len() < 8
        && !entry.reasons.iter().any(|r| {
            r.category_zh() == reason.category_zh()
                && r.detail().eq_ignore_ascii_case(reason.detail())
        })
    {
        entry.reasons.push(reason);
    }
}

pub fn scan_drive_occupiers(drive_letter: &str) -> ScanResult {
    let start = Instant::now();
    let Some(drive_upper) = normalize_drive_letter(drive_letter) else {
        return ScanResult::default();
    };
    let self_pid = std::process::id();
    let _nt_dev = query_drive_nt_device(&drive_upper);

    let proc_list = list_processes();
    let name_map: BTreeMap<u32, String> = proc_list.iter().cloned().collect();

    let mut found: BTreeMap<u32, OccupyingProcess> = BTreeMap::new();
    let mut denied: HashSet<u32> = HashSet::new();

    // 1. Explorer windows browsing target drive
    for (pid, hwnd, desc) in scan_explorer_windows(&drive_upper) {
        if pid == self_pid || pid <= 4 {
            continue;
        }
        add_reason(
            &mut found,
            pid,
            &name_map,
            OccupationReason::ExplorerWindow(desc),
        );
        if let Some(entry) = found.get_mut(&pid) {
            if !entry.explorer_hwnds.contains(&hwnd) {
                entry.explorer_hwnds.push(hwnd);
            }
        }
    }

    // 2. Process executable path, loaded modules, and PEB working directory
    for (pid, name) in &proc_list {
        let pid = *pid;
        if pid == self_pid || pid <= 4 {
            continue;
        }
        let is_explorer = name.eq_ignore_ascii_case("explorer.exe");

        match query_process_exe(pid) {
            Ok(exe_path) => {
                if path_is_on_drive(&exe_path, &drive_upper) {
                    add_reason(
                        &mut found,
                        pid,
                        &name_map,
                        OccupationReason::ExecutableOnDrive(exe_path),
                    );
                }
            }
            Err(code) if code == ERROR_ACCESS_DENIED => {
                denied.insert(pid);
            }
            Err(_) => {}
        }

        if !is_explorer {
            for mod_path in query_process_modules_on_drive(pid, &drive_upper) {
                add_reason(
                    &mut found,
                    pid,
                    &name_map,
                    OccupationReason::LoadedModule(mod_path),
                );
            }
            if let Some(cwd) = query_process_cwd(pid) {
                if path_is_on_drive(&cwd, &drive_upper) {
                    add_reason(
                        &mut found,
                        pid,
                        &name_map,
                        OccupationReason::WorkingDirectory(cwd),
                    );
                }
            }
        }
    }

    // 3. Open disk file handles via NtQuerySystemInformation(SystemExtendedHandleInformation)
    if let (Some(file_type_idx), Some(buf)) =
        (detect_file_object_type_index(), query_system_handles())
    {
        let mut proc_handles: BTreeMap<u32, Option<HANDLE>> = BTreeMap::new();
        let mut worker = HandleQueryWorker::spawn();
        let cur_proc = unsafe { GetCurrentProcess() };
        let deadline = start + Duration::from_secs(6);

        for entry in iter_handles(&buf) {
            if Instant::now() > deadline {
                break;
            }
            if entry.object_type_index != file_type_idx {
                continue;
            }
            let pid = entry.unique_process_id as u32;
            if pid <= 4 || pid == self_pid {
                continue;
            }
            if should_skip_granted_access(entry.granted_access) {
                continue;
            }
            // Limit per-process recorded handle reasons so huge apps don't slow down scanning
            if let Some(existing) = found.get(&pid) {
                if existing.reasons.len() >= 8 {
                    continue;
                }
            }

            let src_proc_opt = *proc_handles.entry(pid).or_insert_with(|| {
                let h = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
                if h.is_null() {
                    if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
                        denied.insert(pid);
                    }
                    None
                } else {
                    Some(h)
                }
            });

            let Some(src_proc) = src_proc_opt else {
                continue;
            };

            let mut dup: HANDLE = null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    src_proc,
                    entry.handle_value as HANDLE,
                    cur_proc,
                    &mut dup,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 || dup.is_null() {
                continue;
            }

            match worker.query(dup) {
                Ok(Some(raw_path)) => {
                    unsafe { CloseHandle(dup) };
                    let clean = clean_dos_path(&raw_path);
                    if path_is_on_drive(&clean, &drive_upper) {
                        add_reason(
                            &mut found,
                            pid,
                            &name_map,
                            OccupationReason::OpenFileHandle(clean),
                        );
                    }
                }
                Ok(None) => {
                    unsafe { CloseHandle(dup) };
                }
                Err(()) => {
                    // Worker hung on a blocking handle — intentionally abandon old worker & handle
                    // (do not block current thread closing a stuck pipe handle) and spawn fresh worker.
                    worker = HandleQueryWorker::spawn();
                }
            }
        }

        for (_, h_opt) in proc_handles {
            if let Some(h) = h_opt {
                unsafe { CloseHandle(h) };
            }
        }
    }

    let mut access_denied_pids: Vec<u32> = denied.into_iter().collect();
    access_denied_pids.sort_unstable();

    ScanResult {
        processes: found.into_values().collect(),
        access_denied_pids,
        scan_ms: start.elapsed().as_millis(),
    }
}

pub fn close_explorer_windows(hwnds: &[isize]) -> usize {
    let mut closed = 0usize;
    for &hwnd in hwnds {
        if hwnd != 0 {
            let ok = unsafe { PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
            if ok != 0 {
                closed += 1;
            }
        }
    }
    closed
}

struct ClosePidWindowsCtx {
    target_pid: u32,
    sent: usize,
}

unsafe extern "system" fn enum_close_pid_windows(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = &mut *(lparam as *mut ClosePidWindowsCtx);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == ctx.target_pid && IsWindowVisible(hwnd) != 0 {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
        ctx.sent += 1;
    }
    1
}

pub fn terminate_process(pid: u32, graceful_first: bool) -> Result<(), u32> {
    if pid <= 4 || pid == std::process::id() {
        return Ok(());
    }

    if graceful_first {
        let mut ctx = ClosePidWindowsCtx {
            target_pid: pid,
            sent: 0,
        };
        unsafe {
            EnumWindows(Some(enum_close_pid_windows), &mut ctx as *mut _ as LPARAM);
        }
        if ctx.sent > 0 {
            let h_wait = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
            if !h_wait.is_null() {
                let res = unsafe { WaitForSingleObject(h_wait, 700) };
                unsafe { CloseHandle(h_wait) };
                if res == WAIT_OBJECT_0 {
                    return Ok(());
                }
            }
        }
    }

    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return Err(GetLastError());
        }
        let ok = TerminateProcess(h, 1);
        let err = if ok == 0 { GetLastError() } else { 0 };
        if ok != 0 {
            WaitForSingleObject(h, 500);
        }
        CloseHandle(h);
        if ok != 0 {
            Ok(())
        } else {
            Err(err)
        }
    }
}

pub fn release_all_occupiers(drive_letter: &str, force_kill: bool) -> ReleaseReport {
    let mut report = ReleaseReport::default();
    let scan = scan_drive_occupiers(drive_letter);

    for proc_info in &scan.processes {
        if proc_info.is_explorer {
            if !proc_info.explorer_hwnds.is_empty() {
                report.explorer_windows_closed += close_explorer_windows(&proc_info.explorer_hwnds);
            }
            // Never kill explorer.exe itself.
            continue;
        }
        if !force_kill {
            // Still try graceful close when force_kill is false.
            match terminate_process(proc_info.pid, true) {
                Ok(()) => report.processes_terminated += 1,
                Err(code) if code == ERROR_ACCESS_DENIED => {
                    report.access_denied_pids.push(proc_info.pid);
                }
                Err(code) => report.warnings.push(format!(
                    "无法结束进程 {} (PID {}，错误码 {})",
                    proc_info.name, proc_info.pid, code
                )),
            }
        } else {
            match terminate_process(proc_info.pid, true) {
                Ok(()) => report.processes_terminated += 1,
                Err(code) if code == ERROR_ACCESS_DENIED => {
                    report.access_denied_pids.push(proc_info.pid);
                }
                Err(code) => report.warnings.push(format!(
                    "无法结束进程 {} (PID {}，错误码 {})",
                    proc_info.name, proc_info.pid, code
                )),
            }
        }
    }

    report.access_denied_pids.sort_unstable();
    report.access_denied_pids.dedup();
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_workspace_drive_finishes_and_excludes_self() {
        let cwd = std::env::current_dir().unwrap();
        let drive = crate::drive::extract_drive_letter(&cwd).unwrap_or_else(|| "C:".to_string());
        let self_pid = std::process::id();

        let res = scan_drive_occupiers(&drive);
        assert!(
            res.scan_ms < 15_000,
            "Scan took too long: {}ms",
            res.scan_ms
        );
        assert!(
            !res.processes.iter().any(|p| p.pid == self_pid),
            "Scanner must exclude current PID {self_pid}"
        );
    }

    #[test]
    fn test_path_is_on_drive() {
        assert!(path_is_on_drive(r"\\?\E:\sdk\go\bin\go.exe", "E:"));
        assert!(path_is_on_drive(r"e:\foo", "E:"));
        assert!(!path_is_on_drive(r"F:\foo", "E:"));
        assert!(!path_is_on_drive(r"EE:\foo", "E:"));
    }
}
