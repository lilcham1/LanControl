//! Process and path helpers.

use crate::winupdate;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

/// How long a cached lookup (hit or miss) stays valid. Short because PIDs
/// get reused: a stale entry would apply one program's rule (or none) to
/// another program's connections. Bursts of connects from one process
/// still hit the cache.
const CACHE_TTL: Duration = Duration::from_secs(2);
/// Expired entries are dropped once the cache holds more than this many.
const CACHE_PRUNE_AT: usize = 256;

/// Canonical form for comparing program paths: turns `/` into `\`,
/// lowercases, and drops a `\\?\` prefix (`\\?\UNC\server\share` becomes
/// `\\server\share`, the form in which Windows names a running program).
pub fn normalize_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    if let Some(network) = s.strip_prefix(r"\\?\unc\") {
        return format!(r"\\{network}");
    }
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Full executable path of a process, or `None` (PID 0/4, access denied, gone).
/// For the processes that do Windows Update's work it is [`winupdate::program`].
pub fn exe_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 || pid == 4 {
        return None;
    }
    program_of(pid, winupdate::service_pids)
}

fn program_of(pid: u32, update_pids: impl FnOnce() -> Vec<u32>) -> Option<PathBuf> {
    let handle = HandleGuard::open_query_limited(pid)?;
    Some(winupdate::identify(pid, query_image_name(handle.0)?, update_pids))
}

/// A running process, as far as telling a real LanControl from a program that
/// only has its name needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    /// Creation time (100 ns units since 1601).
    pub created: u64,
    pub path: PathBuf,
    pub elevated: bool,
}

/// `None` if the process is gone or any of it cannot be read.
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    const STILL_ACTIVE: u32 = 259;
    let process = HandleGuard::open_query_limited(pid)?;
    let path = query_image_name(process.0)?;
    let mut code = 0u32;
    let mut t = [FILETIME::default(); 4];
    let mut elevation = TOKEN_ELEVATION::default();
    // SAFETY: valid process handle and out pointers; the token handle is
    // owned by its guard.
    unsafe {
        GetExitCodeProcess(process.0, &mut code).ok()?;
        let [created, exited, kernel, user] = &mut t;
        GetProcessTimes(process.0, created, exited, kernel, user).ok()?;
        let mut token = HANDLE::default();
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token).ok()?;
        let token = HandleGuard(token);
        let size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
        let mut len = 0;
        GetTokenInformation(token.0, TokenElevation, Some((&raw mut elevation).cast()), size, &mut len).ok()?;
    }
    let created = u64::from(t[0].dwHighDateTime) << 32 | u64::from(t[0].dwLowDateTime);
    (code == STILL_ACTIVE).then_some(ProcessInfo { pid, created, path, elevated: elevation.TokenIsElevated != 0 })
}

/// Closes the wrapped handle on drop.
struct HandleGuard(HANDLE);

impl HandleGuard {
    /// Opens a process with `PROCESS_QUERY_LIMITED_INFORMATION` and nothing else.
    fn open_query_limited(pid: u32) -> Option<Self> {
        // SAFETY: plain FFI call with a valid access mask; the returned handle
        // is owned by the guard and closed exactly once in `drop`.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        Some(Self(h))
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by a successful Open*/Create* call
        // and is closed only here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The image path, read into a 1 KB stack buffer first (review #14: no
/// 64 KB allocation per lookup); only a longer path (rare, `\\?\` paths up
/// to 32767 characters) takes the large heap buffer.
fn query_image_name(handle: HANDLE) -> Option<PathBuf> {
    let mut small = [0u16; 512];
    if let Some(p) = query_into(handle, &mut small) {
        return Some(p);
    }
    query_into(handle, &mut vec![0u16; 32768])
}

fn query_into(handle: HANDLE, buf: &mut [u16]) -> Option<PathBuf> {
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is valid for `len` u16s; `len` is updated to the number of
    // characters written (excluding the NUL). The handle has query rights.
    // Too small a buffer fails (ERROR_INSUFFICIENT_BUFFER).
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

/// Per-PID cache of `exe_path` results, hits and misses alike.
pub struct ExeCache {
    entries: HashMap<u32, (Instant, Option<PathBuf>)>,
}

impl ExeCache {
    pub fn new() -> Self {
        Self { entries: HashMap::new() }
    }

    pub fn get(&mut self, pid: u32) -> Option<PathBuf> {
        self.get_at(pid, Instant::now())
    }

    /// Like `get`, with the clock supplied (for tests).
    pub fn get_at(&mut self, pid: u32, now: Instant) -> Option<PathBuf> {
        if let Some((stamp, path)) = self.entries.get(&pid)
            && now.saturating_duration_since(*stamp) < CACHE_TTL
        {
            return path.clone();
        }
        if self.entries.len() >= CACHE_PRUNE_AT {
            self.entries.retain(|_, (stamp, _)| now.saturating_duration_since(*stamp) < CACHE_TTL);
        }
        let path = exe_path(pid);
        self.entries.insert(pid, (now, path.clone()));
        path
    }
}

impl Default for ExeCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProgram {
    pub path: PathBuf,
    pub name: String,
}

/// Running programs with a readable path, one per distinct path, sorted by
/// name (case-insensitive). PIDs 0 and 4 are skipped.
pub fn running_programs() -> Vec<RunningProgram> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<RunningProgram> = Vec::new();
    let update_pids = winupdate::service_pids();
    for pid in snapshot_pids() {
        if pid == 0 || pid == 4 {
            continue;
        }
        let Some(path) = program_of(pid, || update_pids.clone()) else { continue };
        if !seen.insert(normalize_path(&path)) {
            continue;
        }
        let Some(mut name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if winupdate::is_program(&path) {
            name = winupdate::NAME.into();
        }
        out.push(RunningProgram { path, name });
    }
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

/// The programs (normalized paths) that have a window the user can see or has
/// minimized.
pub fn programs_with_windows() -> HashSet<String> {
    unsafe extern "system" fn note(window: HWND, pids: LPARAM) -> BOOL {
        let mut cloaked = 0u32;
        let mut pid = 0u32;
        // SAFETY: `pids` is the set below, which outlives the enumeration;
        // the other pointers are to locals of the sizes given.
        unsafe {
            let tool = GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
            // Windows hides the windows of suspended Store apps this way.
            let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
            if IsWindowVisible(window).as_bool() && !tool && cloaked == 0 && GetWindowTextLengthW(window) > 0 {
                GetWindowThreadProcessId(window, Some(&mut pid));
                (*(pids.0 as *mut HashSet<u32>)).insert(pid);
            }
        }
        true.into()
    }
    let mut pids: HashSet<u32> = HashSet::new();
    // SAFETY: the callback runs only during the call.
    let _ = unsafe { EnumWindows(Some(note), LPARAM(&raw mut pids as isize)) };
    pids.into_iter().filter_map(exe_path).map(|p| normalize_path(&p)).collect()
}

/// PIDs of all processes in a toolhelp snapshot (empty on failure).
fn snapshot_pids() -> Vec<u32> {
    process_names().into_iter().map(|(pid, _)| pid).collect()
}

/// (PID, executable file name) of every process in a toolhelp snapshot, in
/// any session (empty on failure). Needs no access to the processes.
pub fn process_names() -> Vec<(u32, String)> {
    // SAFETY: plain FFI call; the snapshot handle is closed by the guard.
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    if snap == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let _guard = HandleGuard(snap);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut out = Vec::new();
    // SAFETY: `entry.dwSize` is set and `entry` outlives the calls; the
    // snapshot handle is valid until `_guard` drops.
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while ok {
        let n = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        out.push((entry.th32ProcessID, String::from_utf16_lossy(&entry.szExeFile[..n])));
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_info_of_the_current_process() {
        let p = process_info(std::process::id()).unwrap();
        assert_eq!(normalize_path(&p.path), normalize_path(&std::env::current_exe().unwrap()));
        assert!(p.created > 0);
        assert_eq!(process_info(0), None);
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize_path(Path::new(r"\\?\C:\A\B.EXE")), r"c:\a\b.exe");
        assert_eq!(normalize_path(Path::new("c:/a/b.exe")), r"c:\a\b.exe");
    }

    #[test]
    fn every_spelling_of_a_network_path_is_the_same() {
        for path in [
            r"\\Server\Share\x.exe",
            r"\\?\UNC\Server\Share\x.exe",
            r"\\?\unc\server\share\X.EXE",
            "//?/UNC/server/share/x.exe",
            "//server/share/x.exe",
        ] {
            assert_eq!(normalize_path(Path::new(path)), r"\\server\share\x.exe", "{path}");
        }
    }

    /// Only the whole prefix `\\?\UNC\` means a network path.
    #[test]
    fn other_paths_with_unc_in_them_stay_as_they_are() {
        for (path, want) in [
            (r"\\?\C:\UNC\x.exe", r"c:\unc\x.exe"),
            (r"\\?\UNCLE\x.exe", r"uncle\x.exe"),
            (r"UNC\server\x.exe", r"unc\server\x.exe"),
            (r"\\UNC\share\x.exe", r"\\unc\share\x.exe"),
            (r"\\?\Volume{1}\x.exe", r"volume{1}\x.exe"),
        ] {
            assert_eq!(normalize_path(Path::new(path)), want, "{path}");
        }
    }

    #[test]
    fn exe_path_of_current_process() {
        let got = exe_path(std::process::id()).expect("own path readable");
        assert!(normalize_path(&got).ends_with(".exe"));
        let me = std::env::current_exe().unwrap();
        assert_eq!(normalize_path(&got), normalize_path(&me));
    }

    #[test]
    fn exe_path_rejects_system_pids() {
        assert_eq!(exe_path(0), None);
        assert_eq!(exe_path(4), None);
    }

    #[test]
    fn running_programs_contains_current_exe() {
        let me = normalize_path(&std::env::current_exe().unwrap());
        let list = running_programs();
        let hit = list.iter().find(|p| normalize_path(&p.path) == me);
        let hit = hit.expect("test exe listed");
        assert_eq!(
            hit.name.to_lowercase(),
            std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_lowercase()
        );
    }

    #[test]
    fn a_path_longer_than_the_stack_buffer_is_still_read() {
        let h = HandleGuard::open_query_limited(std::process::id()).unwrap();
        // One character too few for this process's path: that call fails.
        let me = std::env::current_exe().unwrap();
        let n = me.as_os_str().len();
        assert!(query_into(h.0, &mut vec![0u16; n.min(4)]).is_none());
        assert_eq!(query_image_name(h.0).map(|p| normalize_path(&p)), Some(normalize_path(&me)));
    }

    #[test]
    fn running_programs_sorted_deduped_without_system_processes() {
        let list = running_programs();
        assert!(list.iter().all(|p| !p.name.eq_ignore_ascii_case("System") && !p.name.is_empty()));
        let names: Vec<String> = list.iter().map(|p| p.name.to_lowercase()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        let mut paths: Vec<String> = list.iter().map(|p| normalize_path(&p.path)).collect();
        let n = paths.len();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), n);
    }

    #[test]
    fn cache_prunes_expired_entries_when_large() {
        let mut c = ExeCache::new();
        let t0 = Instant::now();
        // PIDs 0 and 4 are answered without opening a process; fill with
        // stale entries directly.
        for pid in 1000..1000 + CACHE_PRUNE_AT as u32 {
            c.entries.insert(pid, (t0, None));
        }
        assert_eq!(c.get_at(0, t0 + CACHE_TTL), None);
        assert_eq!(c.entries.len(), 1, "stale entries pruned, the new one kept");
    }

    #[test]
    fn cache_returns_current_path_and_serves_hits_from_the_cache() {
        let mut c = ExeCache::new();
        let t0 = Instant::now();
        let me = std::process::id();
        let a = c.get_at(me, t0);
        assert!(a.is_some());
        // A hit within the TTL comes from the cache: plant a marker to see it.
        c.entries.insert(me, (t0, Some(PathBuf::from("cached"))));
        assert_eq!(c.get_at(me, t0 + CACHE_TTL / 2), Some(PathBuf::from("cached")));
        assert_eq!(c.get_at(me, t0 + CACHE_TTL), a, "looked up again after the TTL");
    }

    #[test]
    fn cache_caches_misses_and_expires_after_the_ttl() {
        let mut c = ExeCache::new();
        let t0 = Instant::now();
        assert_eq!(c.get_at(0, t0), None);
        assert_eq!(c.entries[&0].0, t0);
        // Within the TTL the entry is kept (timestamp unchanged).
        assert_eq!(c.get_at(0, t0 + CACHE_TTL - Duration::from_millis(1)), None);
        assert_eq!(c.entries[&0].0, t0);
        // Past the TTL it is looked up again and restamped.
        let t1 = t0 + CACHE_TTL + Duration::from_millis(1);
        assert_eq!(c.get_at(0, t1), None);
        assert_eq!(c.entries[&0].0, t1);
    }
}
