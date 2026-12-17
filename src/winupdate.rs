//! Windows Update as something a rule can be for.
//!
//! Its work is done by services, which all run in copies of `svchost.exe`, as
//! do many others. So the copies that run the update services are told apart by
//! their process ids, and stand for one program of their own: the file of the
//! update service, which is never a process itself.
//!
//! The same services also download apps for the Microsoft Store and the Xbox
//! app. Windows does not say what a download is for, so they cannot be told
//! apart.

use crate::autostart::windows_dir;
use crate::procs::normalize_path;
use std::path::{Path, PathBuf};
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_HANDLE,
    SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
};
use windows::core::{PCWSTR, w};

/// What it is called in the app.
pub const NAME: &str = "Windows Update and Store";

/// Windows Update, its downloads (Delivery Optimization), and the older way
/// to download in the background.
const SERVICES: [PCWSTR; 3] = [w!("wuauserv"), w!("DoSvc"), w!("BITS")];

/// The program of a rule for Windows Update.
pub fn program() -> Option<PathBuf> {
    Some(windows_dir().ok()?.join(r"System32\wuaueng.dll"))
}

/// The file with an icon for it, as its own has none: Windows' Settings, where
/// its page is.
pub fn icon_file() -> Option<PathBuf> {
    Some(
        windows_dir()
            .ok()?
            .join(r"ImmersiveControlPanel\SystemSettings.exe"),
    )
}

/// Whether `path` is [`program`].
pub fn is_program(path: &Path) -> bool {
    program().is_some_and(|p| normalize_path(&p) == normalize_path(path))
}

/// What the process `pid`, whose file is `path`, counts as: [`program`] if it
/// works for Windows Update, and else its own file. `pids` gives
/// [`service_pids`], and is only called if that matters.
pub fn identify(pid: u32, path: PathBuf, pids: impl FnOnce() -> Vec<u32>) -> PathBuf {
    let Ok(windows) = windows_dir() else {
        return path;
    };
    let file = normalize_path(&path);
    let Some(inside) = file.strip_prefix(normalize_path(&windows).trim_end_matches('\\')) else {
        return path;
    };
    let update = match inside {
        r"\system32\svchost.exe" => pids().contains(&pid),
        // Looks for updates, and has its own process.
        _ => inside.ends_with(r"\mousocoreworker.exe"),
    };
    if update {
        program().unwrap_or(path)
    } else {
        path
    }
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened by `service_pids` and closed only here.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// The processes of the update services that run now.
pub fn service_pids() -> Vec<u32> {
    // SAFETY: the names are valid wide strings; the handles are closed on drop.
    let Ok(manager) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }).map(Handle)
    else {
        return Vec::new();
    };
    let pid = |name: &PCWSTR| {
        // SAFETY: as above; the buffer is as large as the structure it holds.
        unsafe {
            let service = Handle(OpenServiceW(manager.0, *name, SERVICE_QUERY_STATUS).ok()?);
            let mut buffer = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
            let mut needed = 0;
            QueryServiceStatusEx(
                service.0,
                SC_STATUS_PROCESS_INFO,
                Some(&mut buffer),
                &mut needed,
            )
            .ok()?;
            Some(
                buffer
                    .as_ptr()
                    .cast::<SERVICE_STATUS_PROCESS>()
                    .read_unaligned()
                    .dwProcessId,
            )
        }
    };
    SERVICES
        .iter()
        .filter_map(pid)
        .filter(|pid| *pid != 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_update_services_are_windows_update() {
        let windows = windows_dir().unwrap();
        let who = |pid, path: PathBuf| identify(pid, path, || vec![7, 8]);
        let svchost = windows.join(r"System32\svchost.exe");
        assert!(is_program(&who(7, svchost.clone())));
        assert_eq!(who(9, svchost.clone()), svchost, "another service");
        assert!(is_program(&who(
            9,
            windows.join(r"UUS\amd64\MoUsoCoreWorker.exe")
        )));
        for other in [
            PathBuf::from(r"C:\g\svchost.exe"),
            r"C:\g\MoUsoCoreWorker.exe".into(),
            windows.join("explorer.exe"),
        ] {
            assert_eq!(who(7, other.clone()), other);
        }
    }

    #[test]
    fn the_services_are_asked_for_only_if_needed() {
        identify(7, PathBuf::from(r"C:\g\game.exe"), || {
            panic!("not for a game")
        });
    }

    /// Reads this PC's services; which of them run varies.
    #[test]
    fn service_processes_count_as_windows_update() {
        for pid in service_pids() {
            if let Some(path) = crate::procs::exe_path(pid) {
                assert!(is_program(&path), "{pid}: {}", path.display());
            }
        }
    }
}
