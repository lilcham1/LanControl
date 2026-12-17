//! Rules, targets and the on-disk config file.

use crate::links::LinkId;
use crate::procs::normalize_path;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Link(LinkId),
    Combined {
        links: Vec<LinkId>,
        sticky_by_destination: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// The program, or the main one of a rule for a whole `folder`.
    pub program: PathBuf,
    /// What the user knows it as ("Dota 2"); the file name if `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The rule covers every program in this folder and below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    /// The program is treated as if it had no rule.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    // Last: TOML wants tables after plain values.
    pub target: Target,
}

/// `folder` for comparing: normalized, with one `\` at the end.
fn folder_prefix(folder: &Path) -> String {
    normalize_path(folder).trim_end_matches('\\').to_string() + "\\"
}

impl Rule {
    /// A rule for one program file.
    pub fn new(program: impl Into<PathBuf>, target: Target) -> Rule {
        Rule { program: program.into(), name: None, folder: None, paused: false, target }
    }

    /// The name to show.
    pub fn label(&self) -> String {
        let file = || self.program.file_name().map(|n| n.to_string_lossy().into_owned());
        self.name.clone().or_else(file).unwrap_or_else(|| self.program.display().to_string())
    }

    /// What the rule is for; two rules with the same key are for the same.
    pub fn key(&self) -> String {
        self.folder.as_deref().map_or_else(|| normalize_path(&self.program), folder_prefix)
    }

    /// Whether saving this new rule takes `other` away: it is for the same,
    /// or for one program of this rule's folder. A rule for a folder further
    /// down stays, as it was made to differ.
    pub fn replaces(&self, other: &Rule) -> bool {
        let inside = || other.folder.is_none() && self.fit(&normalize_path(&other.program)).is_some();
        self.key() == other.key() || (self.folder.is_some() && inside())
    }

    /// How closely the rule fits the program `exe` (normalized): `None` if it
    /// does not cover it, more for a deeper folder, most for the file itself.
    fn fit(&self, exe: &str) -> Option<usize> {
        match &self.folder {
            None => (normalize_path(&self.program) == exe).then_some(usize::MAX),
            Some(folder) => {
                let prefix = folder_prefix(folder);
                // An empty folder would cover every program there is.
                (prefix.len() > 1 && exe.starts_with(&prefix)).then_some(prefix.len())
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub rules: Vec<Rule>,
    pub start_with_windows: bool,
    /// Route without the WinDivert driver; see [`crate::direct`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub anticheat_mode: bool,
    /// What everything uses in Anti-cheat mode; Windows' default if `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_link: Option<LinkId>,
    /// Warn when the phone has used this much in a month.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_limit_gb: Option<u32>,
    /// The day on which the phone's month starts, if not the 1st.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_month_day: Option<u8>,
    /// Do not ask GitHub whether a newer version is out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_update_check: bool,
}

#[derive(Debug)]
pub struct LoadOutcome {
    pub config: Config,
    /// For the user: the file could not be used, and what was done about it.
    pub warning: Option<String>,
    /// The file on disk could not be loaded and could not be backed up
    /// either. Nothing may be saved over it until [`backup_bad`] succeeds.
    pub needs_backup: bool,
}

/// Reads that fail with something other than "not found" (a sharing
/// violation from an antivirus, backup tool or editor) are retried this many
/// times, this far apart, before the file counts as unreadable.
const READ_TRIES: u32 = 5;
const READ_RETRY: Duration = Duration::from_millis(100);

impl Config {
    /// Missing file: empty config, no warning. Unreadable or corrupt file:
    /// empty config plus a warning, and the file is copied to
    /// `<name>.bad-<time>` (see [`backup_bad`]). The original is never
    /// changed here. If the backup fails too, `needs_backup` is set.
    pub fn load(path: &Path) -> LoadOutcome {
        let mut tries = 0;
        let read = loop {
            tries += 1;
            match std::fs::read(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound && tries < READ_TRIES => {
                    std::thread::sleep(READ_RETRY);
                }
                r => break r,
            }
        };
        let problem = match read {
            Ok(bytes) => {
                let parsed = std::str::from_utf8(&bytes)
                    .map_err(|e| e.to_string())
                    .and_then(|s| toml::from_str::<Config>(s).map_err(|e| one_line(&e)));
                match parsed {
                    Ok(config) => return LoadOutcome { config, warning: None, needs_backup: false },
                    Err(reason) => format!("Settings file was invalid ({reason})"),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return LoadOutcome { config: Config::default(), warning: None, needs_backup: false };
            }
            Err(e) => format!("Could not read the settings file ({e})"),
        };
        let (warning, needs_backup) = match backup_bad(path) {
            Ok(bad) => (format!("{problem}; started with no rules. The old file was copied to {}", bad.display()), false),
            Err(e) => (
                format!(
                    "{problem}; started with no rules. It could not be backed up either ({e}); \
                     it will be backed up before your next change is saved"
                ),
                true,
            ),
        };
        LoadOutcome { config: Config::default(), warning: Some(warning), needs_backup }
    }

    /// Writes atomically: to `<name>.tmp`, flushed to disk, then renamed
    /// over the target (write-through), so a crash or power loss leaves
    /// either the old file or the new one, never a torn one.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_atomic(path, &toml::to_string_pretty(self).map_err(io::Error::other)?)
    }

    /// The day on which the phone's month starts.
    pub fn phone_start_day(&self) -> u8 {
        self.phone_month_day.unwrap_or(1).clamp(1, crate::usage::LAST_START_DAY)
    }

    /// The rule that decides for the program `exe`: the one that fits it most
    /// closely, or the first of several. `None` if that one is paused: a
    /// wider rule must not take over then.
    pub fn rule_for(&self, exe: &Path) -> Option<&Rule> {
        self.closest_rule(exe).filter(|r| !r.paused)
    }

    /// Like [`rule_for`](Self::rule_for), also if the rule is paused.
    pub fn closest_rule(&self, exe: &Path) -> Option<&Rule> {
        let exe = normalize_path(exe);
        let fits = self.rules.iter().filter_map(|r| Some((r.fit(&exe)?, r)));
        let closest = fits.reduce(|best, r| if r.0 > best.0 { r } else { best });
        closest.map(|(_, r)| r)
    }
}

/// Where the error is and what it is, without the lines of the file that
/// toml draws around it.
fn one_line(e: &toml::de::Error) -> String {
    let what = e.message().lines().collect::<Vec<_>>().join(", ");
    match e.to_string().lines().next() {
        Some(place) if e.span().is_some() => format!("{place}: {what}"),
        _ => what,
    }
}

/// Writes the file at `path` so that a crash leaves the old or the new one;
/// see [`Config::save`].
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = with_suffix(path, ".tmp");
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    replace_file(&tmp, path)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Copies the file at `path` to `<path>.bad-<YYYYMMDD-HHMMSS-mmm>` (local
/// time) and returns the copy's path. The original is left as it is.
pub fn backup_bad(path: &Path) -> io::Result<PathBuf> {
    // SAFETY: plain Win32 call filling a returned struct.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let mut bad = with_suffix(path, &format!(".bad-{stamp}"));
    let mut n = 1;
    while bad.exists() {
        n += 1;
        bad = with_suffix(path, &format!(".bad-{stamp}-{n}"));
    }
    std::fs::copy(path, &bad)?;
    Ok(bad)
}

/// [`backup_bad`] before the first save over a file that could not be loaded:
/// on an error nothing may be saved. `None`: the file is gone, so there is
/// nothing to lose.
pub fn backup_before_save(path: &Path) -> io::Result<Option<PathBuf>> {
    match backup_bad(path) {
        // Asked again, as something else than the file could be missing.
        Err(e) if e.kind() == io::ErrorKind::NotFound && matches!(path.try_exists(), Ok(false)) => Ok(None),
        backup => backup.map(Some),
    }
}

/// Renames `from` over `to`, replacing it, and returns only once the rename
/// is on disk.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    use windows::core::HSTRING;
    // SAFETY: plain Win32 call with two valid wide strings.
    unsafe {
        MoveFileExW(
            &HSTRING::from(from.as_os_str()),
            &HSTRING::from(to.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

/// `%APPDATA%\LanControl\config.toml`
pub fn default_path() -> PathBuf {
    app_dir().join("config.toml")
}

/// `%APPDATA%\LanControl`. If `APPDATA` is unset or not absolute (review #5:
/// a relative path would land wherever the process was started), the
/// Roaming known folder, then `%USERPROFILE%\AppData\Roaming`, then the
/// exe's own folder.
pub fn app_dir() -> PathBuf {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    pick_app_dir(std::env::var_os("APPDATA"), roaming_known_folder, std::env::var_os("USERPROFILE"), exe_dir)
}

fn pick_app_dir(
    appdata: Option<std::ffi::OsString>,
    known: impl FnOnce() -> Option<PathBuf>,
    profile: Option<std::ffi::OsString>,
    exe_dir: Option<PathBuf>,
) -> PathBuf {
    let abs = |p: PathBuf| p.is_absolute().then_some(p);
    let base = appdata
        .map(PathBuf::from)
        .and_then(abs)
        .or_else(|| known().and_then(abs))
        .or_else(|| profile.map(|p| PathBuf::from(p).join("AppData").join("Roaming")).and_then(abs))
        .or(exe_dir)
        .unwrap_or_default();
    base.join("LanControl")
}

/// The user's Roaming AppData folder from the shell.
fn roaming_known_folder() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: valid GUID pointer; the returned string is freed exactly once.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkId;
    use std::path::Path;

    #[test]
    fn app_dir_never_falls_back_to_a_relative_path() {
        // Review #5.
        let exe = Some(PathBuf::from(r"C:\Apps\LanControl"));
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            pick_app_dir(os(r"C:\Users\a\AppData\Roaming"), || None, None, exe.clone()),
            PathBuf::from(r"C:\Users\a\AppData\Roaming\LanControl")
        );
        let known = || Some(PathBuf::from(r"D:\Roam"));
        assert_eq!(pick_app_dir(None, known, None, exe.clone()), PathBuf::from(r"D:\Roam\LanControl"));
        assert_eq!(pick_app_dir(os("relative"), known, None, exe.clone()), PathBuf::from(r"D:\Roam\LanControl"));
        assert_eq!(
            pick_app_dir(None, || None, os(r"C:\Users\b"), exe.clone()),
            PathBuf::from(r"C:\Users\b\AppData\Roaming\LanControl")
        );
        assert_eq!(pick_app_dir(None, || None, None, exe), PathBuf::from(r"C:\Apps\LanControl\LanControl"));
        assert!(roaming_known_folder().is_some_and(|p| p.is_absolute()));
        assert!(app_dir().is_absolute());
    }

    fn sample() -> Config {
        Config {
            rules: vec![
                Rule::new(
                    r"C:\Games\game.exe",
                    Target::Link(LinkId("{A}".into())),
                ),
                Rule::new(
                    r"C:\Tools\dl.exe",
                    Target::Combined {
                        links: vec![LinkId("{A}".into()), LinkId("{B}".into())],
                        sticky_by_destination: true,
                    },
                ),
            ],
            start_with_windows: true,
            ..Default::default()
        }
    }

    #[test]
    fn rule_matches_case_and_slash_insensitive() {
        let cfg = Config {
            rules: vec![Rule::new(
                r"C:\Program Files (x86)\Steam\steam.exe",
                Target::Link(LinkId("{T}".into())),
            )],
            ..Default::default()
        };
        assert!(cfg.rule_for(Path::new(r"c:/program files (x86)/steam/STEAM.EXE")).is_some());
        assert!(cfg.rule_for(Path::new(r"\\?\C:\Program Files (x86)\Steam\steam.exe")).is_some());
        assert!(cfg.rule_for(Path::new(r"D:\Steam\steam.exe")).is_none());
    }

    fn to(link: &str) -> Target {
        Target::Link(LinkId(link.into()))
    }

    fn folder_rule(folder: &str, link: &str) -> Rule {
        Rule { folder: Some(folder.into()), name: Some("G".into()), ..Rule::new(format!(r"{folder}\main.exe"), to(link)) }
    }

    fn target_of<'a>(cfg: &'a Config, exe: &str) -> Option<&'a Target> {
        cfg.rule_for(Path::new(exe)).map(|r| &r.target)
    }

    #[test]
    fn a_folder_rule_covers_the_folder_and_nothing_beside_it() {
        for folder in [r"D:\Games\Dota", r"d:/games/DOTA/", r"\\?\D:\Games\Dota"] {
            let cfg = Config { rules: vec![folder_rule(folder, "A")], ..Default::default() };
            for inside in [r"D:\Games\Dota\x.exe", r"d:\games\dota\bin\win64\DOTA2.exe"] {
                assert_eq!(target_of(&cfg, inside), Some(&to("A")), "{folder}: {inside}");
            }
            for outside in [r"D:\Games\Dota 2\x.exe", r"D:\Games\Dota.exe", r"D:\Games\x.exe", r"C:\Games\Dota\x.exe"] {
                assert_eq!(target_of(&cfg, outside), None, "{folder}: {outside}");
            }
        }
        let cfg = Config { rules: vec![folder_rule("", "A")], ..Default::default() };
        assert_eq!(target_of(&cfg, r"C:\x.exe"), None, "an empty folder is not every folder");
    }

    #[test]
    fn the_closest_rule_wins_in_any_order() {
        let rules = [
            folder_rule(r"C:\G", "wide"),
            folder_rule(r"C:\G\sub", "deep"),
            Rule::new(r"C:\G\sub\one.exe", to("file")),
        ];
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            let cfg = Config { rules: order.map(|i| rules[i].clone()).into(), ..Default::default() };
            assert_eq!(target_of(&cfg, r"C:\G\a.exe"), Some(&to("wide")));
            assert_eq!(target_of(&cfg, r"C:\G\sub\a.exe"), Some(&to("deep")));
            assert_eq!(target_of(&cfg, r"C:\G\sub\one.exe"), Some(&to("file")));
        }
        let twice = Config { rules: vec![Rule::new("a.exe", to("1")), Rule::new("a.exe", to("2"))], ..Default::default() };
        assert_eq!(target_of(&twice, "a.exe"), Some(&to("1")), "the first of two");
    }

    #[test]
    fn a_paused_rule_means_no_rule_even_inside_a_wider_one() {
        let paused = Rule { paused: true, ..Rule::new(r"C:\G\one.exe", to("file")) };
        let mut cfg = Config { rules: vec![folder_rule(r"C:\G", "wide"), paused], ..Default::default() };
        assert_eq!(target_of(&cfg, r"C:\G\one.exe"), None);
        assert_eq!(target_of(&cfg, r"C:\G\two.exe"), Some(&to("wide")));
        cfg.rules[0].paused = true;
        assert_eq!(target_of(&cfg, r"C:\G\two.exe"), None);
    }

    #[test]
    fn a_folder_rule_replaces_the_file_rules_in_it() {
        let new = folder_rule(r"C:\G", "A");
        assert!(new.replaces(&Rule::new(r"c:/g/bin/one.exe", to("B"))));
        assert!(new.replaces(&folder_rule(r"c:\g\", "B")));
        assert!(!new.replaces(&folder_rule(r"C:\G\sub", "B")) && !new.replaces(&Rule::new(r"C:\H\one.exe", to("B"))));
        let one = Rule::new(r"C:\G\one.exe", to("A"));
        assert!(one.replaces(&Rule::new(r"C:\G\ONE.exe", to("B"))));
        assert!(!one.replaces(&new) && !one.replaces(&Rule::new(r"C:\G\two.exe", to("B"))));
    }

    /// Files of earlier versions load, and a rule that uses nothing new is
    /// written as they wrote it.
    #[test]
    fn the_file_stays_readable_for_older_versions() {
        let old = "start_with_windows = true\n\n[[rules]]\nprogram = 'C:\\G\\a.exe'\n\n[rules.target]\nLink = \"{A}\"\n";
        let cfg: Config = toml::from_str(old).unwrap();
        assert_eq!(cfg.rules, [Rule::new(r"C:\G\a.exe", to("{A}"))]);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(!text.contains("name") && !text.contains("folder") && !text.contains("paused"), "{text}");
        assert!(!text.contains("anticheat") && !text.contains("main_link"), "{text}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = sample();
        cfg.rules.push(Rule { paused: true, ..folder_rule(r"C:\G", "A") });
        (cfg.anticheat_mode, cfg.main_link) = (true, Some(LinkId("{A}".into())));
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).config, cfg);
    }

    #[test]
    fn roundtrip_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = sample();
        cfg.save(&path).unwrap();
        let out = Config::load(&path);
        assert_eq!(out.config, cfg);
        assert!(out.warning.is_none());
    }

    #[test]
    fn missing_file_gives_empty_config_no_warning() {
        let dir = tempfile::tempdir().unwrap();
        let out = Config::load(&dir.path().join("nope.toml"));
        assert!(out.config.rules.is_empty());
        assert!(out.warning.is_none());
    }

    fn bad_copies(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("config.toml.bad-"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn corrupt_file_gives_empty_config_and_timestamped_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"not toml [[[").unwrap();
        let out = Config::load(&path);
        assert!(out.config.rules.is_empty());
        assert!(!out.needs_backup);
        let bad = bad_copies(dir.path());
        assert_eq!(bad.len(), 1);
        assert_eq!(std::fs::read(&bad[0]).unwrap(), b"not toml [[[");
        let w = out.warning.unwrap();
        assert!(w.contains(&bad[0].display().to_string()), "warning names the copy: {w}");
        // The original is untouched.
        assert_eq!(std::fs::read(&path).unwrap(), b"not toml [[[");
        // A second load makes a second copy, never overwrites the first.
        Config::load(&path);
        assert_eq!(bad_copies(dir.path()).len(), 2);
    }

    /// Opens `path` with no sharing, as an editor or antivirus might.
    fn lock_exclusively(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
    }

    #[test]
    fn unreadable_file_is_never_overwritten_without_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        sample().save(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let lock = lock_exclusively(&path);
        let out = Config::load(&path);
        assert!(out.config.rules.is_empty());
        assert!(out.needs_backup, "copy cannot be read either");
        assert!(out.warning.unwrap().contains("Could not read"));
        assert!(bad_copies(dir.path()).is_empty());
        drop(lock);
        // Once readable, the backup is made before any save.
        let bad = backup_bad(&path).unwrap();
        assert_eq!(std::fs::read(bad).unwrap(), original);
    }

    #[test]
    fn only_a_file_that_is_gone_needs_no_backup_before_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"not toml [[[").unwrap();
        let lock = lock_exclusively(&path);
        assert!(backup_before_save(&path).is_err(), "there, but cannot be read");
        drop(lock);
        let bad = backup_before_save(&path).unwrap().expect("a copy");
        assert_eq!(std::fs::read(bad).unwrap(), b"not toml [[[");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(backup_before_save(&path).unwrap(), None);
        assert_eq!(backup_before_save(&dir.path().join("gone").join("config.toml")).unwrap(), None);
    }

    /// The whole warning is a notice and a toast.
    #[test]
    fn the_reason_a_file_is_invalid_is_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for bad in ["x = [[[\n\n", "start_with_windows = 5\n", "rules = [1]"] {
            std::fs::write(&path, bad).unwrap();
            let w = Config::load(&path).warning.unwrap();
            assert!(w.starts_with("Settings file was invalid (TOML parse error at line 1, column "), "{w}");
            let reason = w.split("); started with no rules").next().unwrap();
            assert!(!w.contains('\n') && !w.contains('|') && reason.len() > 75 && reason.len() < 170, "{w}");
        }
    }

    #[test]
    fn briefly_locked_file_is_read_after_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        sample().save(&path).unwrap();
        let lock = lock_exclusively(&path);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(lock);
        });
        let out = Config::load(&path);
        t.join().unwrap();
        assert_eq!(out.config, sample());
        assert!(out.warning.is_none());
    }

    #[test]
    fn save_replaces_atomically_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"old").unwrap();
        sample().save(&path).unwrap();
        assert_eq!(Config::load(&path).config, sample());
        assert!(!dir.path().join("config.toml.tmp").exists());
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("config.toml")]);
    }
}
