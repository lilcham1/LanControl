//! One LanControl per machine.
//!
//! Two routers on the same traffic would each divert every default-link
//! packet (two user-space round trips), hold new flows twice, and in
//! Combined mode could move a live flow between links. So the first
//! instance registers itself and later launches exit.
//!
//! # The instance record
//!
//! A small named shared-memory section (`Global\LanControl-instance`) holds
//! the running instance's PID and the low 32 bits of its creation time. It
//! is in the `Global\` namespace: the router acts on the whole machine's
//! traffic, so an instance in another logon session (fast user switching,
//! the elevated logon task) must count too.
//!
//! Why a section and not a mutex: anyone may create a mutex in `Global\`,
//! so any unprivileged program could squat a mutex name (with a deny-all
//! DACL even) and keep LanControl from ever starting. Creating a *section* in
//! `Global\` needs `SeCreateGlobalPrivilege`, which the elevated LanControl has
//! and ordinary (non-elevated) processes do not.
//!
//! The section gets a protected DACL (SYSTEM and Administrators only;
//! LanControl always runs elevated), so no non-elevated program, not even one
//! of the same user, can open it and write itself in as the owner.
//! It is still not trusted blindly:
//! - A record naming a process that is gone (or a reused PID: the creation
//!   time differs) is stale: this launch takes it over (compare-and-swap,
//!   so of two racing launches only one wins).
//! - A name we may not open (access denied) or that is not a section is not
//!   LanControl's (any program may create a mutex or event with that name):
//!   this launch looks at the running processes instead and, if none is
//!   really LanControl ([`is_earlier_lancontrol`]: elevated, and the same exe or
//!   one with the WinDivert files next to it), starts without the guard
//!   (logged). Never starting at all would be worse. Of two launches that do
//!   this at once, the earlier one starts.
//!
//! Builds before the record existed hold a mutex, [`OLD_MUTEX_NAME`]. The
//! first instance holds it too, so such a build started later exits; if it
//! exists already, the running processes are checked the same way. It also
//! tells a later launch about an instance that runs without the record.
//!
//! A second launch in the same session asks the first one to show its
//! window: the first instance waits on a `Local\` (per-session) auto-reset
//! event and raises a flag the UI polls ([`take_show_request`]). If the
//! running instance is in another session there is no such event in ours;
//! the second launch then tells the user (see `main`).

use crate::procs::{ProcessInfo, normalize_path, process_info};
use crate::{log_info, log_warn};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, INFINITE, OpenEventW,
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, SetEvent, WaitForSingleObject,
};
use windows::core::{HSTRING, PWSTR};

/// The machine-wide instance record.
pub const RECORD_NAME: &str = r"Global\LanControl-instance";
/// The instance mutex of older builds.
const OLD_MUTEX_NAME: &str = r"Global\LanControl-single-instance";
/// The per-session "show your window" event of the running instance.
pub const SHOW_EVENT_NAME: &str = r"Local\LanControl-show-window";

/// The record's ACL: SYSTEM and Administrators only. The owner-rights entry
/// takes away the owner's implicit right to change the ACL, in case the
/// owner is the user and not Administrators.
const RECORD_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;RC;;;OW)";

const STILL_ACTIVE: u32 = 259;

static SHOW_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Owns the instance record (and the show event). Keep it alive for the
/// whole process; the OS releases both when the process ends, however it
/// ends.
pub struct Guard {
    _record: Option<Record>,
    _old_mutex: Option<OldMutex>,
}

/// Result of [`acquire`].
pub enum Instance {
    /// This is the only LanControl: go on, and keep the guard alive.
    First(Guard),
    /// Another LanControl is running. `shown`: it was asked to show its window.
    Running { shown: bool },
}

/// Takes the machine-wide instance lock.
pub fn acquire() -> Instance {
    let names =
        Names { record: RECORD_NAME, old_mutex: OLD_MUTEX_NAME, event: SHOW_EVENT_NAME, sddl: RECORD_SDDL };
    acquire_with(&names, Owner::current(), &Owner::is_alive, &earlier_lancontrol_running)
}

/// The kernel objects [`acquire_with`] uses (tests have private ones).
#[derive(Clone, Copy)]
struct Names<'a> {
    record: &'a str,
    old_mutex: &'a str,
    event: &'a str,
    /// ACL of the record and the mutex (tests are not elevated and need one
    /// that lets the user in).
    sddl: &'a str,
}

/// [`acquire`] with explicit object names, the identity to register (`me`),
/// how to tell a live owner (`alive`), and the process check used when the
/// record cannot be relied on alone.
fn acquire_with(
    names: &Names,
    me: Owner,
    alive: &dyn Fn(Owner) -> bool,
    other_running: &dyn Fn() -> bool,
) -> Instance {
    let record = match Record::open(names.record, names.sddl) {
        Ok(r) if r.claim(me, alive) => Some(r),
        Ok(_) => return Instance::Running { shown: signal_show(names.event) },
        // Access denied, or another type of object: not LanControl's (we could
        // open another user's elevated one). Or an unknown failure. None of
        // them may keep LanControl from starting.
        Err(e) => {
            log_warn!("single-instance record {} unavailable: {e}; checking the running processes", names.record);
            None
        }
    };
    let (old_mutex, existed) = OldMutex::create(names.old_mutex, names.sddl);
    if (record.is_none() || existed) && other_running() {
        if let Some(r) = record {
            r.release(me);
        }
        return Instance::Running { shown: signal_show(names.event) };
    }
    if record.is_none() {
        log_warn!("no other LanControl is running; starting without the instance record");
    }
    watch_show_event(names.event);
    Instance::First(Guard { _record: record, _old_mutex: old_mutex })
}

/// The instance mutex of older builds, held open (its existence is the sign;
/// nobody waits on it).
struct OldMutex(HANDLE);

// SAFETY: a process-wide handle, only closed.
unsafe impl Send for OldMutex {}

impl OldMutex {
    /// Creates (or opens) it. Also returns whether something had the name
    /// already.
    fn create(name: &str, sddl: &str) -> (Option<OldMutex>, bool) {
        let sd = ProtectedSd::for_user(sddl);
        let sa = sd.as_ref().map(ProtectedSd::attributes);
        // SAFETY: plain Win32 call; `sa` and its descriptor outlive it.
        // GetLastError is read before any other call can change it.
        let (r, existed) = unsafe {
            let r = CreateMutexW(sa.as_ref().map(|s| s as *const _), false, &HSTRING::from(name));
            let existed = r.is_err() || GetLastError() == ERROR_ALREADY_EXISTS;
            (r, existed)
        };
        (r.ok().map(OldMutex), existed)
    }
}

impl Drop for OldMutex {
    fn drop(&mut self) {
        // SAFETY: the handle we own; closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// True once (per request) when another launch asked this instance to show
/// its window.
pub fn take_show_request() -> bool {
    SHOW_REQUESTED.swap(false, Ordering::AcqRel)
}

/// A process, as the record stores it: PID in the high 32 bits, low 32 bits
/// of its creation time (100 ns units) in the low ones, so a reused PID does
/// not match. 0 = nobody.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Owner(u64);

impl Owner {
    fn current() -> Owner {
        let pid = std::process::id();
        // SAFETY: the pseudo-handle of this process needs no close.
        let created = unsafe { creation_low32(GetCurrentProcess()) }.unwrap_or(0);
        Owner::new(pid, created)
    }

    fn new(pid: u32, created_low: u32) -> Owner {
        Owner((u64::from(pid) << 32) | u64::from(created_low))
    }

    fn pid(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// The process is running and is the one that wrote this record.
    fn is_alive(self) -> bool {
        let pid = self.pid();
        if pid == 0 {
            return false;
        }
        // SAFETY: plain Win32 calls; the handle is closed exactly once.
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
            let mut code = 0u32;
            let running = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE;
            let same = creation_low32(h).is_some_and(|c| Owner::new(pid, c) == self);
            let _ = CloseHandle(h);
            running && same
        }
    }
}

/// Low 32 bits of a process's creation time.
///
/// # Safety
/// `h` is a valid process handle with query rights.
unsafe fn creation_low32(h: HANDLE) -> Option<u32> {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: valid out pointers; the caller vouches for the handle.
    unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) }.ok()?;
    Some(c.dwLowDateTime)
}

/// The mapped instance record: one atomic [`Owner`] word.
struct Record {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: the handle and view are process-wide; the word is only accessed
// atomically.
unsafe impl Send for Record {}

impl Record {
    /// Creates the record, or opens the existing one.
    fn open(name: &str, sddl: &str) -> windows::core::Result<Record> {
        let sd = ProtectedSd::for_user(sddl);
        let sa = sd.as_ref().map(ProtectedSd::attributes);
        // SAFETY: plain Win32 calls; `sa` (and the descriptor it points to)
        // outlive the call. GetLastError is not needed: an existing record is
        // handled by `claim`, whoever created it.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                sa.as_ref().map(|s| s as *const _),
                PAGE_READWRITE,
                0,
                8,
                &HSTRING::from(name),
            )?
        };
        // SAFETY: a valid section handle of at least 8 bytes.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 8) };
        if view.Value.is_null() {
            let e = windows::core::Error::from_thread();
            // SAFETY: the handle we just got; closed once.
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(e);
        }
        Ok(Record { handle, view })
    }

    fn word(&self) -> &AtomicU64 {
        // SAFETY: the view is page-aligned, at least 8 bytes, and mapped for
        // the life of `self`.
        unsafe { &*(self.view.Value as *const AtomicU64) }
    }

    /// Makes `me` the owner unless a live instance owns the record: an empty
    /// (just created) or stale record is taken with a compare-and-swap, so of
    /// two racing launches exactly one wins and the other sees it alive.
    /// Returns whether `me` owns it now.
    fn claim(&self, me: Owner, alive: &dyn Fn(Owner) -> bool) -> bool {
        let w = self.word();
        loop {
            let cur = Owner(w.load(Ordering::Acquire));
            if cur == me {
                return true;
            }
            if cur.0 != 0 && alive(cur) {
                return false;
            }
            // Empty, or stale (dead owner, reused PID): take over.
            if w.compare_exchange(cur.0, me.0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                if cur.0 != 0 {
                    log_info!("single-instance record: previous owner (pid {}) is gone; taking over", cur.pid());
                }
                return true;
            }
            // Someone else changed it meanwhile: look again.
        }
    }

    /// Gives up ownership (this launch exits after all).
    fn release(&self, me: Owner) {
        let _ = self.word().compare_exchange(me.0, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        // SAFETY: the view and handle we own; each released once.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// A protected security descriptor built from SDDL (freed on drop).
pub(crate) struct ProtectedSd(PSECURITY_DESCRIPTOR);

impl ProtectedSd {
    /// From an SDDL string in which `{user}` stands for the current user's SID.
    pub(crate) fn for_user(template: &str) -> Option<ProtectedSd> {
        let sid = match current_user_sid() {
            Some(s) => s,
            None => {
                log_warn!("cannot read the current user's SID; default security");
                return None;
            }
        };
        let sddl = template.replace("{user}", &sid);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid wide string and out pointer.
        let r = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None)
        };
        match r {
            Ok(()) => Some(ProtectedSd(sd)),
            Err(e) => {
                log_warn!("cannot build the security descriptor: {e}; default security");
                None
            }
        }
    }

    /// For a `Create*` call; valid while `self` lives.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for ProtectedSd {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptor...W with LocalAlloc.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

/// The current process user's SID as a string ("S-1-5-21-...").
pub(crate) fn current_user_sid() -> Option<String> {
    // SAFETY: plain Win32 calls; the token handle is closed and the string
    // freed exactly once; the buffer is large enough per the size query.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let got = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len);
        let _ = CloseHandle(token);
        got.ok()?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut s).ok()?;
        let out = s.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

/// Another real LanControl that started before this one is running (any
/// session). Only used when the record cannot settle it. Any doubt (a
/// process that cannot be read) counts as no: LanControl must be able to start.
fn earlier_lancontrol_running() -> bool {
    let Some(me) = process_info(std::process::id()) else { return false };
    let Some(my_name) = file_name_lower(&me.path) else { return false };
    // SAFETY: plain Win32 call.
    let now = unsafe { GetSystemTimeAsFileTime() };
    let now = u64::from(now.dwHighDateTime) << 32 | u64::from(now.dwLowDateTime);
    crate::procs::process_names()
        .into_iter()
        .filter(|(_, n)| n.to_lowercase() == my_name || n.eq_ignore_ascii_case(EXE_NAME))
        .filter_map(|(pid, _)| process_info(pid))
        .any(|p| is_earlier_lancontrol(&p, &me, now, &|dir| dir.join("WinDivert.dll").is_file()))
}

const EXE_NAME: &str = "lancontrol.exe";

fn file_name_lower(p: &Path) -> Option<String> {
    p.file_name().map(|n| n.to_string_lossy().to_lowercase())
}

/// Whether `p` is a running LanControl that started before `me`. The file name
/// proves nothing: any program can be called lancontrol.exe. A real one
/// - is elevated (it exits otherwise, and cannot route), which no ordinary
///   program can fake, and
/// - is this same exe, or, in another folder, has the WinDivert files next to
///   it (`has_driver(folder)`), without which LanControl cannot run.
///
/// Only earlier ones count, so two launches that see each other do not both
/// exit. A start time in the future (the clock was set back) is earlier.
fn is_earlier_lancontrol(p: &ProcessInfo, me: &ProcessInfo, now: u64, has_driver: &dyn Fn(&Path) -> bool) -> bool {
    let earlier = (p.created, p.pid) < (me.created, me.pid) || p.created > now;
    let same_exe = normalize_path(&p.path) == normalize_path(&me.path);
    p.pid != me.pid && p.elevated && earlier && (same_exe || p.path.parent().is_some_and(has_driver))
}

/// Creates the show event and a thread that raises [`SHOW_REQUESTED`] each
/// time it is signalled. The thread and handle live until process exit.
fn watch_show_event(event_name: &str) {
    // SAFETY: plain Win32 call; auto-reset, initially unsignalled.
    let ev = match unsafe { CreateEventW(None, false, false, &HSTRING::from(event_name)) } {
        Ok(h) => h,
        Err(e) => {
            log_warn!("show-window event {event_name} unavailable: {e}; a second launch cannot raise this window");
            return;
        }
    };
    // SAFETY: GetLastError right after the create, before any other call.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        log_warn!("show-window event {event_name} already existed; another program may be holding it");
    }
    // The raw value crosses to the thread; the handle is never closed.
    let raw = ev.0 as usize;
    let spawned = std::thread::Builder::new().name("show-window".into()).spawn(move || {
        loop {
            // SAFETY: the event handle stays open for the process lifetime.
            let r = unsafe { WaitForSingleObject(HANDLE(raw as *mut _), INFINITE) };
            if r != WAIT_OBJECT_0 {
                log_warn!("show-window wait ended: {r:?}");
                return;
            }
            log_info!("another launch asked to show the window");
            SHOW_REQUESTED.store(true, Ordering::Release);
        }
    });
    if let Err(e) = spawned {
        log_warn!("cannot start the show-window thread: {e}");
    }
}

/// Signals the running instance's show event. False if there is none in
/// this session (or it could not be signalled).
fn signal_show(event_name: &str) -> bool {
    // SAFETY: plain Win32 calls; the handle is closed exactly once.
    unsafe {
        let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(event_name)) else { return false };
        let ok = SetEvent(h).is_ok();
        let _ = CloseHandle(h);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn names(tag: &str) -> (String, String) {
        let pid = std::process::id();
        (format!(r"Local\lancontrol-test-{tag}-{pid}-record"), format!(r"Local\lancontrol-test-{tag}-{pid}-show"))
    }

    /// [`RECORD_SDDL`] plus the (not elevated) test user.
    const TEST_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user})";

    fn never() -> bool {
        false
    }

    const FIRST: Owner = Owner(1 << 32 | 1);
    const SECOND: Owner = Owner(2 << 32 | 2);

    fn acquire_test(
        record: &str,
        event: &str,
        me: Owner,
        alive: &dyn Fn(Owner) -> bool,
        other_running: &dyn Fn() -> bool,
    ) -> Instance {
        let old_mutex = format!("{record}-old-mutex");
        acquire_with(&Names { record, old_mutex: &old_mutex, event, sddl: TEST_SDDL }, me, alive, other_running)
    }

    /// A launch as `me`, where only `FIRST` counts as running.
    fn launch(m: &str, e: &str, me: Owner) -> Instance {
        acquire_test(m, e, me, &|o| o == FIRST, &never)
    }

    #[test]
    fn second_launch_finds_the_first_and_raises_its_window() {
        let (m, e) = names("show");
        let first = launch(&m, &e, FIRST);
        assert!(matches!(first, Instance::First(Guard { _record: Some(_), .. })));
        match launch(&m, &e, SECOND) {
            Instance::Running { shown } => assert!(shown),
            Instance::First(_) => panic!("second acquire must see the first"),
        }
        let until = Instant::now() + Duration::from_secs(2);
        while !take_show_request() {
            assert!(Instant::now() < until, "show request never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn running_elsewhere_without_a_show_event_still_blocks() {
        let (m, e) = names("noevent");
        let _first = launch(&m, &e, FIRST);
        // The running instance's show event is not reachable under this name
        // (as for an instance in another session): still "running".
        match launch(&m, &format!("{e}-other-session"), SECOND) {
            Instance::Running { shown } => assert!(!shown),
            Instance::First(_) => panic!("must not start a second router"),
        }
    }

    #[test]
    fn a_record_left_by_a_dead_or_reused_process_is_taken_over() {
        let (m, e) = names("stale");
        // Someone keeps the record open (as a squatter or a leaked handle
        // would) after its owner is gone.
        let held = Record::open(&m, TEST_SDDL).unwrap();
        held.word().store(Owner::new(4_000_000_000, 7).0, Ordering::Release);
        let me = launch(&m, &e, FIRST);
        assert!(matches!(me, Instance::First(Guard { _record: Some(_), .. })), "dead owner: we take over");
        assert_eq!(Owner(held.word().load(Ordering::Acquire)), FIRST);
        // And now we are the one a later launch finds.
        assert!(matches!(launch(&m, &e, SECOND), Instance::Running { .. }));
        drop(me);

        // A live PID with another creation time is a reused PID: stale too.
        let (m, e) = names("reused");
        let held = Record::open(&m, TEST_SDDL).unwrap();
        let cur = Owner::current();
        held.word().store(Owner::new(cur.pid(), (cur.0 as u32).wrapping_add(1)).0, Ordering::Release);
        assert!(!Owner(held.word().load(Ordering::Acquire)).is_alive());
        let me = acquire_test(&m, &e, cur, &Owner::is_alive, &never);
        assert!(matches!(me, Instance::First(Guard { _record: Some(_), .. })));
    }

    #[test]
    fn an_empty_record_is_claimed_and_a_racing_claim_loses() {
        let (m, _) = names("empty");
        let held = Record::open(&m, TEST_SDDL).unwrap();
        let r = Record::open(&m, TEST_SDDL).unwrap();
        let me = Owner::new(1, 1);
        assert!(r.claim(me, &|_| true), "0 means nobody");
        // A racing launch that claimed first wins; we see it as running.
        let other = Owner::new(2, 2);
        assert!(!held.claim(other, &|o| o == me));
        assert_eq!(Owner(held.word().load(Ordering::Acquire)), me);
    }

    #[test]
    fn a_name_squatted_with_a_deny_all_dacl_does_not_block_startup() {
        let (m, e) = names("squat");
        // A squatter's section that nobody may open.
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: test-only Win32 calls with valid arguments.
        let h = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from("D:P"), SDDL_REVISION_1, &mut sd, None)
                .unwrap();
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let h = CreateFileMappingW(INVALID_HANDLE_VALUE, Some(&sa), PAGE_READWRITE, 0, 8, &HSTRING::from(m.as_str()))
                .unwrap();
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            h
        };
        // No other LanControl: start (without the guard).
        assert!(matches!(launch(&m, &e, SECOND), Instance::First(Guard { _record: None, .. })));
        // Another LanControl process is running: this is its record (or it
        // will handle the traffic anyway): do not start a second router.
        let other = acquire_test(&m, &format!("{e}-2"), SECOND, &|_| true, &|| true);
        assert!(matches!(other, Instance::Running { .. }));
        // SAFETY: the handle created above.
        unsafe {
            let _ = CloseHandle(h);
        }
    }

    #[test]
    fn a_name_held_by_another_object_type_does_not_block_startup() {
        let (m, e) = names("event");
        // SAFETY: test-only Win32 call.
        let ev = unsafe { CreateEventW(None, false, false, &HSTRING::from(m.as_str())) }.unwrap();
        assert!(matches!(launch(&m, &e, SECOND), Instance::First(Guard { _record: None, .. })));
        // SAFETY: the handle created above.
        unsafe {
            let _ = CloseHandle(ev);
        }
    }

    #[test]
    fn an_older_build_that_holds_the_old_mutex_counts_as_running() {
        // Review m4.
        let (m, e) = names("old");
        let (old, existed) = OldMutex::create(&format!("{m}-old-mutex"), TEST_SDDL);
        assert!(old.is_some() && !existed);
        // Keeps the record object alive across the launches below.
        let held = Record::open(&m, TEST_SDDL).unwrap();
        assert!(matches!(acquire_test(&m, &e, FIRST, &|_| true, &|| true), Instance::Running { .. }));
        assert_eq!(held.word().load(Ordering::Acquire), 0, "the record is given back");
        // The name alone, with no LanControl running, blocks nothing.
        assert!(matches!(acquire_test(&m, &e, FIRST, &|_| true, &never), Instance::First(Guard { _record: Some(_), .. })));
    }

    #[test]
    fn the_first_instance_holds_the_old_mutex() {
        let (m, e) = names("hold");
        let first = launch(&m, &e, FIRST);
        let (old, existed) = OldMutex::create(&format!("{m}-old-mutex"), TEST_SDDL);
        assert!(existed, "an older build started now exits");
        drop(old);
        drop(first);
        assert!(!OldMutex::create(&format!("{m}-old-mutex"), TEST_SDDL).1);
    }

    #[test]
    fn only_a_real_lancontrol_that_started_earlier_counts() {
        // Reviews N1 and m3: a program merely called lancontrol.exe does not.
        let proc = |pid, created, path: &str, elevated| ProcessInfo { pid, created, path: path.into(), elevated };
        let exe = r"C:\Program Files\LanControl\lancontrol.exe";
        let me = proc(10, 1000, exe, true);
        let driver = |dir: &Path| dir == Path::new(r"D:\old build");
        let counts = |p: &ProcessInfo| is_earlier_lancontrol(p, &me, 2000, &driver);
        assert!(counts(&proc(5, 900, r"c:\program files\lancontrol\LANCONTROL.exe", true)), "the same exe");
        assert!(counts(&proc(5, 900, r"D:\old build\lancontrol.exe", true)), "another copy, with the driver files");
        assert!(!counts(&proc(5, 900, r"C:\Audio\lancontrol.exe", true)), "another program of that name");
        assert!(!counts(&proc(5, 900, r"D:\old build\lancontrol.exe", false)), "not elevated: a decoy");
        assert!(!counts(&proc(5, 900, exe, false)));
        assert!(!counts(&me), "never itself");
        // Two launches at once: exactly one of them gives way.
        let twin = proc(11, 1000, exe, true);
        assert!(!counts(&twin) && is_earlier_lancontrol(&me, &twin, 2000, &driver));
        assert!(counts(&proc(5, 3000, exe, true)), "started before the clock was set back");
    }

    #[test]
    fn the_record_gets_a_protected_dacl() {
        assert!(current_user_sid().is_some_and(|s| s.starts_with("S-1-")));
        assert!(ProtectedSd::for_user(RECORD_SDDL).is_some());
        // Neither the user nor the owner may write to (or re-ACL) the record.
        assert!(!RECORD_SDDL.contains("{user}"));
        assert!(RECORD_SDDL.contains("(A;;RC;;;OW)"));
    }

    #[test]
    fn owner_packs_pid_and_creation_time() {
        let o = Owner::new(1234, 0xDEAD_BEEF);
        assert_eq!(o.pid(), 1234);
        assert!(Owner::current().is_alive());
        assert!(!Owner(0).is_alive());
    }
}
