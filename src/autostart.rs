//! "Start with Windows" via an elevated logon scheduled task (no UAC prompt at boot).

use crate::single_instance::ProtectedSd;
use std::io::{self, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::FromRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_NONE};
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{GUID, HSTRING};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TASK_NAME: &str = "LanControl";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// Task Scheduler XML: logon trigger for `user`, elevated, runs on battery,
/// no time limit, one instance. Priority 4 starts it in the normal priority
/// class: the default, 7, means below normal (and low I/O priority), so a
/// busy game would hold up its own packets in the router.
pub fn task_xml(exe: &Path, user: &str) -> String {
    let user = xml_escape(user);
    let exe = xml_escape(&exe.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>--minimized</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// `schtasks` arguments that create the task from the XML file `xml`.
pub fn create_args(xml: &Path) -> Vec<String> {
    vec!["/Create".into(), "/TN".into(), TASK_NAME.into(), "/XML".into(), xml.display().to_string(), "/F".into()]
}

fn current_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
        _ => user,
    }
}

fn schtasks(args: &[String]) -> io::Result<std::process::Output> {
    // By full path: a bare name would be looked up in the app's folder first.
    let exe = known_dir(GetSystemDirectoryW)?.join("schtasks.exe");
    Command::new(exe).args(args).creation_flags(CREATE_NO_WINDOW).output()
}

fn check(out: std::process::Output) -> io::Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    Err(io::Error::other(format!("schtasks failed: {msg}")))
}

/// Creates (`on`) or deletes the logon task.
pub fn set_enabled(on: bool) -> io::Result<()> {
    if on {
        let exe = std::env::current_exe()?;
        let xml = task_xml(&exe, &current_user());
        let mut bytes = vec![0xFF, 0xFE];
        for u in xml.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let path = write_task_file(&task_file_dir()?, &bytes)?;
        let result = schtasks(&create_args(&path)).and_then(check);
        let _ = std::fs::remove_file(&path);
        result
    } else {
        let args: Vec<String> = ["/Delete", "/TN", TASK_NAME, "/F"].map(String::from).to_vec();
        let out = schtasks(&args)?;
        // Deleting a task that is not there is fine.
        if !out.status.success() && is_enabled() {
            return check(out);
        }
        Ok(())
    }
}

/// The task file's ACL: SYSTEM and Administrators may change it, the user
/// may only read it, and the owner-rights entry takes away an owner's
/// implicit right to change the ACL. LanControl runs elevated, so it and the
/// `schtasks` it starts are Administrators; a non-elevated process of the
/// same user is not, and cannot swap the task's command between the write
/// and `schtasks` (review M9).
const TASK_FILE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;{user})(A;;RC;;;OW)";

/// Runs one of the `Get*DirectoryW` calls.
fn known_dir(get: unsafe fn(Option<&mut [u16]>) -> u32) -> io::Result<PathBuf> {
    let mut buf = [0u16; 260];
    // SAFETY: a valid buffer; the call returns the length written, or 0 on
    // error, or the size needed if the buffer is too small.
    let n = unsafe { get(Some(&mut buf)) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(io::Error::other("cannot find the Windows folder"));
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
}

/// The Windows folder, asked from Windows (see [`task_dir`]).
pub(crate) fn windows_dir() -> io::Result<PathBuf> {
    known_dir(GetSystemWindowsDirectoryW)
}

/// Where the task file goes: the Windows temp folder. Not the user's own:
/// there the user may delete any file whatever its ACL says, and put another
/// one in its place. Asked from Windows, not from environment variables,
/// which the user's programs can set.
fn task_file_dir() -> io::Result<PathBuf> {
    Ok(known_dir(GetSystemWindowsDirectoryW)?.join("Temp"))
}

/// Writes the task XML to a new file in `dir` that no one else could have
/// prepared (`CREATE_NEW`, unpredictable name) and that only Administrators
/// can change. Returns its path.
fn write_task_file(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let sd = ProtectedSd::for_user(TASK_FILE_SDDL).ok_or_else(|| io::Error::other("cannot build the task file's ACL"))?;
    let sa = sd.attributes();
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = dir.join(format!("lancontrol-task-{}-{nonce:x}.xml", std::process::id()));
    // SAFETY: valid path string and security attributes (alive across the
    // call); the handle is owned by the File below and closed once.
    let h = unsafe {
        CreateFileW(
            &HSTRING::from(path.as_os_str()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            Some(&sa),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(io::Error::other)?;
    // SAFETY: a fresh, owned file handle.
    let mut f = unsafe { std::fs::File::from_raw_handle(h.0) };
    let written = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// A warning for the user if the logon task would start LanControl from a
/// folder where non-elevated programs can replace it (and so run their own
/// code elevated at the next logon): anywhere outside Program Files. `None`
/// if the location is safe. The folders come from Windows, not from
/// environment variables, which the user's programs can set (review m6).
pub fn location_warning(exe: &Path) -> Option<String> {
    let roots: Vec<PathBuf> =
        [FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86].iter().filter_map(known_folder).collect();
    location_warning_in(exe, &roots)
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: a valid folder id; the returned string is freed exactly once.
    unsafe {
        let s = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(s.as_wide()));
        CoTaskMemFree(Some(s.0.cast()));
        Some(path)
    }
}

fn location_warning_in(exe: &Path, safe_roots: &[PathBuf]) -> Option<String> {
    let norm = |p: &Path| crate::procs::normalize_path(p).trim_end_matches('\\').to_string() + "\\";
    let e = norm(exe);
    if safe_roots.iter().any(|r| !r.as_os_str().is_empty() && e.starts_with(&norm(r))) {
        return None;
    }
    let dir = exe.parent().unwrap_or(exe).display();
    Some(format!(
        "LanControl will start elevated at logon from {dir}. Other programs can change files there, so move \
         LanControl to a folder under Program Files and turn this option on again from there."
    ))
}

/// True if the logon task exists.
pub fn is_enabled() -> bool {
    let args: Vec<String> = ["/Query", "/TN", TASK_NAME].map(String::from).to_vec();
    schtasks(&args).map(|o| o.status.success()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_has_required_settings_and_escaped_path() {
        let x = task_xml(Path::new(r"C:\Tom & Jerry\lancontrol.exe"), r"PC\me");
        assert!(x.contains(r"<Command>C:\Tom &amp; Jerry\lancontrol.exe</Command>"));
        assert!(x.contains("<Arguments>--minimized</Arguments>"));
        assert!(x.contains("<LogonTrigger>"));
        assert!(x.contains("<UserId>PC\\me</UserId>"));
        assert!(x.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(x.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(x.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(x.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(x.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
    }

    #[test]
    fn the_task_starts_lancontrol_at_normal_priority() {
        let x = task_xml(Path::new(r"C:\s\lancontrol.exe"), "me");
        let p = x.split_once("<Priority>").and_then(|(_, r)| r.split_once("</Priority>")).unwrap().0;
        assert!((4..=6).contains(&p.parse::<u32>().unwrap()), "4 to 6 are the normal class: {p}");
        let (settings, rest) = (x.find("<Settings>").unwrap(), x.find("</Settings>").unwrap());
        assert!((settings..rest).contains(&x.find("<Priority>").unwrap()));
    }

    #[test]
    fn the_task_file_is_new_and_only_administrators_can_change_it() {
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, GetFileSecurityW, PSECURITY_DESCRIPTOR};
        let dir = std::env::temp_dir();
        let p = write_task_file(&dir, b"<xml/>").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"<xml/>");
        // Read back the DACL as SDDL.
        let name = HSTRING::from(p.as_os_str());
        let mut need = 0u32;
        // SAFETY: test-only Win32 calls with valid buffers.
        let sddl = unsafe {
            let _ = GetFileSecurityW(&name, DACL_SECURITY_INFORMATION.0, None, 0, &mut need);
            let mut buf = vec![0u64; (need as usize).div_ceil(8)];
            let sd = PSECURITY_DESCRIPTOR(buf.as_mut_ptr().cast());
            GetFileSecurityW(&name, DACL_SECURITY_INFORMATION.0, Some(sd), need, &mut need).ok().unwrap();
            let mut s = windows::core::PWSTR::null();
            ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut s, None)
                .unwrap();
            s.to_string().unwrap()
        };
        let me = crate::single_instance::current_user_sid().unwrap();
        assert!(sddl.starts_with("D:P"), "{sddl}");
        assert!(sddl.contains(&format!("(A;;FR;;;{me})")), "user may only read: {sddl}");
        assert!(sddl.contains("(A;;RC;;;OW)"), "owner may not change the ACL: {sddl}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn the_task_file_and_schtasks_are_in_the_windows_folder() {
        let dir = task_file_dir().unwrap();
        assert!(dir.is_absolute() && dir.ends_with("Temp"), "{}", dir.display());
        assert_ne!(
            crate::procs::normalize_path(&dir),
            crate::procs::normalize_path(&std::env::temp_dir()).trim_end_matches('\\'),
            "not the user's temp folder"
        );
        assert!(known_dir(GetSystemDirectoryW).unwrap().join("schtasks.exe").is_file());
    }

    #[test]
    fn autostart_from_a_user_writable_folder_is_warned_about() {
        let roots = [PathBuf::from(r"C:\Program Files"), PathBuf::from(r"C:\Program Files (x86)"), PathBuf::new()];
        assert_eq!(location_warning_in(Path::new(r"C:\Program Files\LanControl\lancontrol.exe"), &roots), None);
        assert_eq!(location_warning_in(Path::new(r"c:\program files\LanControl\lancontrol.exe"), &roots), None);
        let w = location_warning_in(Path::new(r"C:\Users\me\Downloads\lancontrol.exe"), &roots).unwrap();
        assert!(w.contains(r"C:\Users\me\Downloads") && w.contains("Program Files"), "{w}");
        // The real folders, from Windows.
        let pf = known_folder(&FOLDERID_ProgramFiles).unwrap();
        assert!(pf.is_dir());
        assert_eq!(location_warning(&pf.join(r"LanControl\lancontrol.exe")), None);
        assert!(location_warning(&known_dir(GetSystemWindowsDirectoryW).unwrap().join(r"Temp\lancontrol.exe")).is_some());
        // A sibling folder that only starts with the same text is not inside.
        assert!(location_warning_in(Path::new(r"C:\Program Files Evil\lancontrol.exe"), &roots).is_some());
    }

    #[test]
    fn create_args_use_xml() {
        let a = create_args(Path::new(r"C:\t\x.xml"));
        assert_eq!(a.join(" "), r"/Create /TN LanControl /XML C:\t\x.xml /F");
    }
}
