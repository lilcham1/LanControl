//! Small append-only file logger: `%APPDATA%\LanControl\lancontrol.log`.
//!
//! One `Mutex<File>`; every line is `local time [level] [thread] module: text`.
//! When the file passes [`MAX_BYTES`] it is renamed to `lancontrol.log.1`
//! (replacing an older one) and a fresh file is started, so at most ~2x the
//! limit is kept. Writing never panics and never blocks on anything but the
//! mutex: errors are swallowed (a logger must not take the router down).
//! Until [`init`] is called (unit tests) lines are dropped.
//!
//! A router thread defers its lines while it is busy with a batch
//! ([`defer_begin`]/[`defer_end`]): file I/O (and waiting for another
//! thread's write) then happens outside the window the watchdog measures.

use std::cell::RefCell;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Rotate at about this size.
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::Info => "INFO ",
            Level::Warn => "WARN ",
            Level::Error => "ERROR",
        })
    }
}

/// An open log file with size-based rotation.
pub struct FileLog {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    max: u64,
}

impl FileLog {
    /// Opens (creating the directory and file) for appending.
    pub fn open(path: &Path, max: u64) -> std::io::Result<FileLog> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(FileLog { path: path.to_path_buf(), file: Some(file), size, max })
    }

    /// Path of the rotated-out previous file.
    pub fn rotated_path(path: &Path) -> PathBuf {
        let mut s = path.as_os_str().to_owned();
        s.push(".1");
        PathBuf::from(s)
    }

    /// Appends one line (a newline is added). Errors are ignored.
    pub fn write_line(&mut self, line: &str) {
        if self.size >= self.max {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut() {
            let ok = f.write_all(line.as_bytes()).and_then(|_| f.write_all(b"\r\n"));
            if ok.is_ok() {
                self.size += line.len() as u64 + 2;
            }
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        let old = Self::rotated_path(&self.path);
        let _ = fs::remove_file(&old);
        let _ = fs::rename(&self.path, &old);
        // If the rename failed (file locked by a viewer), start over in place.
        self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        self.size = self.file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
        if self.size >= self.max
            && let Some(f) = self.file.take()
        {
            let _ = f.set_len(0);
            self.file = OpenOptions::new().append(true).open(&self.path).ok();
            self.size = 0;
        }
    }
}

static LOG: Mutex<Option<FileLog>> = Mutex::new(None);

/// `%APPDATA%\LanControl\lancontrol.log`
pub fn default_path() -> PathBuf {
    crate::config::app_dir().join("lancontrol.log")
}

/// Starts logging to `path`. Returns false if the file cannot be opened
/// (logging then stays off).
pub fn init(path: &Path) -> bool {
    match FileLog::open(path, MAX_BYTES) {
        Ok(f) => {
            *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
            true
        }
        Err(_) => false,
    }
}

/// Local wall-clock time, `YYYY-MM-DD HH:MM:SS.mmm`.
fn now_text() -> String {
    // SAFETY: plain Win32 call filling a returned struct.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Formats one log line (without newline).
pub fn format_line(time: &str, level: Level, thread: &str, module: &str, args: fmt::Arguments<'_>) -> String {
    let module = module.strip_prefix("lancontrol::").unwrap_or(module);
    format!("{time} {level} [{thread}] {module}: {args}")
}

/// Most lines a thread keeps while deferring; later ones are counted only.
pub const DEFER_MAX: usize = 64;

/// This thread's deferred lines and how many were dropped past [`DEFER_MAX`].
struct Deferred {
    lines: Vec<String>,
    dropped: usize,
}

thread_local! {
    static DEFER: RefCell<Option<Deferred>> = const { RefCell::new(None) };
}

/// From now on this thread's lines are kept in memory (timestamped when
/// logged) until [`defer_end`]. No-op if already deferring.
pub fn defer_begin() {
    DEFER.with(|d| {
        let mut d = d.borrow_mut();
        if d.is_none() {
            *d = Some(Deferred { lines: Vec::new(), dropped: 0 });
        }
    });
}

/// Writes the lines deferred since [`defer_begin`] and stops deferring.
pub fn defer_end() {
    let Some(d) = DEFER.with(|d| d.borrow_mut().take()) else { return };
    if d.lines.is_empty() && d.dropped == 0 {
        return;
    }
    let mut g = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(log) = g.as_mut() {
        for l in &d.lines {
            log.write_line(l);
        }
        if d.dropped > 0 {
            log.write_line(&format!("({} more line(s) dropped while busy)", d.dropped));
        }
    }
    drop(g);
}

/// Whether this thread is deferring its lines.
pub fn deferring() -> bool {
    DEFER.with(|d| d.borrow().is_some())
}

/// Defers this thread's lines until the returned guard drops. Nests: if the
/// thread already defers, the guard leaves that deferral alone (its owner
/// ends it).
#[must_use = "the deferral ends when the guard drops"]
pub fn defer_scope() -> DeferScope {
    let started = !deferring();
    defer_begin();
    DeferScope { started }
}

/// See [`defer_scope`].
pub struct DeferScope {
    started: bool,
}

impl Drop for DeferScope {
    fn drop(&mut self) {
        if self.started {
            defer_end();
        }
    }
}

/// Keeps `line` if this thread defers; gives it back otherwise.
fn try_defer(line: String) -> Option<String> {
    DEFER.with(|d| match d.borrow_mut().as_mut() {
        Some(d) if d.lines.len() < DEFER_MAX => {
            d.lines.push(line);
            None
        }
        Some(d) => {
            d.dropped += 1;
            None
        }
        None => Some(line),
    })
}

/// Writes a line if logging is on. Used by the `log_*!` macros.
pub fn write(level: Level, module: &str, args: fmt::Arguments<'_>) {
    let cur = std::thread::current();
    let line = format_line(&now_text(), level, cur.name().unwrap_or("?"), module, args);
    let Some(line) = try_defer(line) else { return };
    let mut g = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(log) = g.as_mut() {
        log.write_line(&line);
    }
    drop(g);
}

#[cfg(test)]
pub(crate) fn deferred_len() -> Option<usize> {
    DEFER.with(|d| d.borrow().as_ref().map(|d| d.lines.len() + d.dropped))
}

/// Logs every panic (thread name, location, message), then runs the
/// previous hook (which prints to stderr, if there is one).
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "(non-string panic payload)".to_string()
        };
        let loc = info.location().map_or_else(|| "?".to_string(), |l| format!("{}:{}", l.file(), l.line()));
        // Flush (and stop) any deferral first, so the panic line is written
        // now and after the lines that led to it.
        defer_end();
        write(Level::Error, "panic", format_args!("PANIC at {loc}: {msg}"));
        prev(info);
    }));
}

#[macro_export]
macro_rules! log_info {
    ($($t:tt)*) => { $crate::logging::write($crate::logging::Level::Info, module_path!(), format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($t:tt)*) => { $crate::logging::write($crate::logging::Level::Warn, module_path!(), format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($t:tt)*) => { $crate::logging::write($crate::logging::Level::Error, module_path!(), format_args!($($t)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_format() {
        let l = format_line("2026-12-13 10:00:00.000", Level::Warn, "divert-out", "lancontrol::divert", format_args!("x={}", 5));
        assert_eq!(l, "2026-12-13 10:00:00.000 WARN  [divert-out] divert: x=5");
    }

    #[test]
    fn appends_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join("a.log");
        FileLog::open(&p, 1000).unwrap().write_line("one");
        FileLog::open(&p, 1000).unwrap().write_line("two");
        assert_eq!(fs::read_to_string(&p).unwrap(), "one\r\ntwo\r\n");
    }

    #[test]
    fn rotates_past_limit() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.log");
        let mut log = FileLog::open(&p, 50).unwrap();
        for i in 0..20 {
            log.write_line(&format!("line {i:02} ........"));
        }
        let cur = fs::metadata(&p).unwrap().len();
        let old = fs::metadata(FileLog::rotated_path(&p)).unwrap().len();
        assert!(cur <= 50 + 21, "current file too big: {cur}");
        assert!(old >= 50, "rotated file should hold the older lines: {old}");
        // The newest line is in the current file.
        assert!(fs::read_to_string(&p).unwrap().contains("line 19"));
    }

    #[test]
    fn now_text_shape() {
        let t = now_text();
        assert_eq!(t.len(), 23, "{t}");
        assert_eq!(&t[4..5], "-");
        assert_eq!(&t[19..20], ".");
    }

    #[test]
    fn deferral_buffers_until_end_and_caps() {
        assert_eq!(deferred_len(), None);
        defer_begin();
        for i in 0..DEFER_MAX + 5 {
            write(Level::Info, "t", format_args!("line {i}"));
        }
        assert_eq!(deferred_len(), Some(DEFER_MAX + 5));
        defer_begin(); // nested begin keeps the buffer
        assert_eq!(deferred_len(), Some(DEFER_MAX + 5));
        defer_end();
        assert_eq!(deferred_len(), None);
        assert_eq!(try_defer("x".into()).as_deref(), Some("x"), "not deferring any more");
    }

    #[test]
    fn defer_scope_ends_only_the_deferral_it_started() {
        assert!(!deferring());
        {
            let _s = defer_scope();
            assert!(deferring());
            write(Level::Info, "t", format_args!("kept"));
            assert_eq!(deferred_len(), Some(1));
        }
        assert!(!deferring(), "a scope that started the deferral ends it");

        defer_begin();
        {
            let _s = defer_scope();
            write(Level::Info, "t", format_args!("inner"));
        }
        assert!(deferring(), "an outer deferral outlives the inner scope");
        assert_eq!(deferred_len(), Some(1));
        defer_end();
        assert!(!deferring());
    }
}
