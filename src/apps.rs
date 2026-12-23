//! Finds the games and apps on this PC, for the "Add rule" list.
//!
//! Only reads local files and the registry, never the network, and every
//! search has a limit. What cannot be read is left out: the user can still
//! pick any program with "Browse…".

use crate::autostart::windows_dir;
use crate::com::Com;
use crate::config::{Rule, Target};
use crate::procs::{RunningProgram, normalize_path};
use crate::winupdate;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_Profile,
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Programs, FOLDERID_PublicDesktop,
    FOLDERID_RoamingAppData, FOLDERID_UserProgramFiles, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{GUID, HSTRING, Interface, PWSTR};

/// The sections of the list, in their order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Game,
    App,
    /// Any other program that is running.
    Program,
}

/// Something a rule can be made for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    /// Its main program, also for its icon.
    pub program: PathBuf,
    /// A rule covers all programs in here; only `program` if `None`.
    pub folder: Option<PathBuf>,
    pub kind: Kind,
    pub running: bool,
    /// It has an anti-cheat that may object to LanControl's driver.
    pub strict_anticheat: bool,
}

impl App {
    /// A rule for all that this is.
    pub fn rule(&self, target: Target) -> Rule {
        let name = (self.kind != Kind::Program).then(|| self.name.clone());
        Rule { name, folder: self.folder.clone(), ..Rule::new(&self.program, target) }
    }

    fn has(&self, program: &str) -> bool {
        match &self.folder {
            Some(folder) => is_in(program, folder),
            None => normalize_path(&self.program) == program,
        }
    }
}

impl From<RunningProgram> for App {
    fn from(p: RunningProgram) -> App {
        let strict_anticheat = strict_by_name(&p.name);
        App { name: p.name, program: p.path, folder: None, kind: Kind::Program, running: true, strict_anticheat }
    }
}

/// Whether the normalized path `path` is below `folder`.
fn is_in(path: &str, folder: &Path) -> bool {
    let folder = normalize_path(folder);
    path.strip_prefix(folder.trim_end_matches('\\')).is_some_and(|rest| rest.starts_with('\\'))
}

/// `installed` (from [`installed`]) with those that run marked, then the
/// `running` programs that belong to none of them. Sorted by kind and name.
pub fn list(installed: &[App], running: Vec<RunningProgram>) -> Vec<App> {
    let mut out = installed.to_vec();
    for app in &mut out {
        app.running = false;
    }
    let mut others = Vec::new();
    for program in running {
        let path = normalize_path(&program.path);
        let mut known = false;
        for app in out.iter_mut().filter(|a| a.has(&path)) {
            app.running = true;
            known = true;
        }
        if !known {
            others.push(App::from(program));
        }
    }
    out.extend(others);
    out.sort_by_cached_key(|a| (a.kind, a.name.to_lowercase()));
    out
}

/// Of [`list`], what the user would call a running app: games, and all with a
/// window. `windows` has the programs with a window (normalized paths). Not
/// Windows' own programs, nor the helpers of an app that is listed.
pub fn important(installed: &[App], running: Vec<RunningProgram>, windows: &HashSet<String>) -> Vec<App> {
    let system = windows_dir().ok();
    let own = std::env::current_exe().map(|p| normalize_path(&p)).unwrap_or_default();
    let mut out = list(installed, running);
    // Steam's window is that of a helper in a folder below. Its games can be
    // there too, and those are no helpers.
    let helps = |path: &str, app: &App| {
        app.kind == Kind::App
            && !path.contains(r"\steamapps\")
            && app.program.parent().is_some_and(|folder| folder.parent().is_some() && is_in(path, folder))
    };
    out.retain(|a| {
        let path = normalize_path(&a.program);
        a.running
            && path != own
            && !system.as_ref().is_some_and(|s| is_in(&path, s))
            && (a.kind == Kind::Game || windows.iter().any(|w| a.has(w) || helps(w, a)))
    });
    let apps: Vec<App> = out.iter().filter(|a| a.kind == Kind::App).cloned().collect();
    out.retain(|a| a.kind != Kind::Program || !apps.iter().any(|app| helps(&normalize_path(&a.program), app)));
    out
}

/// The installed games and apps. Reads many folders: not for the UI thread.
pub fn installed() -> Vec<App> {
    let _com = Com::init();
    let mut games = Vec::new();
    if let Some(steam) = steam_folder() {
        games.extend(steam_games(&steam));
    }
    if let Some(data) = known_folder(&FOLDERID_ProgramData) {
        games.extend(riot_games(&data.join(r"Riot Games\Metadata")));
    }
    for drive in drives().filter(|d| is_local(d)) {
        games.extend(xbox_games(&drive.join("XboxGames")));
    }
    games.extend(ubisoft_games());
    let menus = [FOLDERID_CommonPrograms, FOLDERID_Programs];
    let shortcuts = menus.iter().filter_map(known_folder).flat_map(|d| shortcuts(&d)).collect();
    let mut out = combine(games, start_menu_apps(shortcuts), &shared_folders());
    out.extend(windows_update());
    out
}

fn windows_update() -> Option<App> {
    let (name, program) = (winupdate::NAME.into(), winupdate::program()?);
    Some(App { name, program, folder: None, kind: Kind::App, running: false, strict_anticheat: false })
}

/// All as one list: each program once, and no folder that a rule must not
/// cover as a whole.
fn combine(games: Vec<App>, apps: Vec<App>, shared: &[PathBuf]) -> Vec<App> {
    let mut seen = HashSet::new();
    let mut out: Vec<App> = games.into_iter().filter(|g| seen.insert(normalize_path(&g.program))).collect();
    let games = out.len();
    for app in apps {
        let path = normalize_path(&app.program);
        // What is in a game's folder is a part of it, or a mod of it.
        if !out[..games].iter().any(|g| g.has(&path)) && seen.insert(path) {
            out.push(app);
        }
    }
    let alone: Vec<bool> =
        out.iter().map(|a| a.folder.as_ref().is_none_or(|f| only_its_own(a, f, &out, shared))).collect();
    for (app, alone) in out.iter_mut().zip(alone) {
        if !alone {
            app.folder = None;
        }
    }
    out
}

/// Whether `folder`, that of `app`, holds nothing that the user would take for
/// something else.
fn only_its_own(app: &App, folder: &Path, all: &[App], shared: &[PathBuf]) -> bool {
    // These keep games in their own folder, also those added later.
    const LAUNCHERS: [&str; 3] = ["steam.exe", "ubisoftconnect.exe", "galaxyclient.exe"];
    let launcher = app.program.file_name().is_some_and(|n| LAUNCHERS.iter().any(|l| n.eq_ignore_ascii_case(l)));
    let holds_shared = shared.iter().any(|s| is_in(&(normalize_path(s) + "\\"), folder));
    let mut others = all.iter().filter(|o| o.program != app.program && is_in(&normalize_path(&o.program), folder));
    let foreign = |o: &App| o.kind == Kind::Game || first_word(&o.name) != first_word(&app.name);
    !launcher && !holds_shared && !others.any(foreign)
}

/// "Git Bash" and "Git GUI" are the same app; "Word" and "Excel" are not.
fn first_word(name: &str) -> String {
    name.split_whitespace().next().unwrap_or_default().to_lowercase()
}

// ---- games ----

fn steam_folder() -> Option<PathBuf> {
    registry_text(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath")
        .or_else(|| registry_text(HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath"))
        .map(PathBuf::from)
}

fn steam_games(steam: &Path) -> Vec<App> {
    let Some(libraries) = read_text(&steam.join(r"steamapps\libraryfolders.vdf")) else { return Vec::new() };
    let mut out = Vec::new();
    for library in vdf_values(&libraries, "path") {
        let apps = Path::new(&library).join("steamapps");
        for manifest in files_in(&apps, "acf") {
            let Some(text) = read_text(&manifest) else { continue };
            let value = |key| vdf_values(&text, key).into_iter().next();
            let (Some(name), Some(dir)) = (value("name"), value("installdir")) else { continue };
            // Parts that games share are no game.
            if !name.starts_with("Steamworks Common") && is_plain_name(&dir) {
                out.extend(game(&name, &apps.join("common").join(dir)));
            }
        }
    }
    out
}

/// The values of `key` in Valve's text format: lines of `"key" "value"`.
fn vdf_values(text: &str, key: &str) -> Vec<String> {
    let value = |line: &str| {
        let rest = line.trim().strip_prefix('"')?.strip_prefix(key)?.strip_prefix('"')?;
        let mut rest = rest.trim_start().strip_prefix('"')?.chars();
        let mut out = String::new();
        loop {
            match rest.next()? {
                '"' => return Some(out),
                '\\' => out.push(rest.next()?),
                c => out.push(c),
            }
        }
    };
    text.lines().filter_map(value).collect()
}

fn riot_games(metadata: &Path) -> Vec<App> {
    let mut out = Vec::new();
    for file in folders_in(metadata).iter().flat_map(|dir| files_in(dir, "yaml")) {
        let file_name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let Some(product) = file_name.strip_suffix(".product_settings.yaml") else { continue };
        let Some(text) = read_text(&file) else { continue };
        let path = text.lines().find_map(|l| l.trim().strip_prefix("product_install_full_path:"));
        if let Some(path) = path {
            out.extend(game(&riot_name(product), Path::new(path.trim().trim_matches('"'))));
        }
    }
    out
}

/// "league_of_legends.pbe" as the user knows it.
fn riot_name(product: &str) -> String {
    let (game, line) = product.split_once('.').unwrap_or((product, "live"));
    let name = match game {
        "valorant" => "VALORANT".into(),
        "league_of_legends" => "League of Legends".into(),
        "teamfighttactics" => "Teamfight Tactics".into(),
        other => other.replace('_', " "),
    };
    if line == "live" { name } else { format!("{name} ({})", line.to_uppercase()) }
}

fn xbox_games(root: &Path) -> Vec<App> {
    let game = |dir: &PathBuf| game(&dir.file_name()?.to_string_lossy(), &dir.join("Content"));
    folders_in(root).iter().filter_map(game).collect()
}

fn ubisoft_games() -> Vec<App> {
    const INSTALLS: &str = r"SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs";
    let game = |id: String| {
        let dir = PathBuf::from(registry_text(HKEY_LOCAL_MACHINE, &format!(r"{INSTALLS}\{id}"), "InstallDir")?);
        game(&dir.file_name()?.to_string_lossy(), &dir)
    };
    registry_keys(HKEY_LOCAL_MACHINE, INSTALLS).into_iter().filter_map(game).collect()
}

/// The game in `folder`, if there is a program in it.
fn game(name: &str, folder: &Path) -> Option<App> {
    let folder = real_path(folder)?;
    let found = look_into(&folder, &[name, &folder.file_name()?.to_string_lossy()]);
    Some(App {
        name: name.trim().into(),
        program: found.main?,
        folder: Some(folder),
        kind: Kind::Game,
        running: false,
        strict_anticheat: found.anticheat || strict_by_name(name),
    })
}

/// Games whose anti-cheat is not in their folder, or has another name.
fn strict_by_name(name: &str) -> bool {
    let name = name.to_lowercase();
    ["valorant", "league of legends", "call of duty"].iter().any(|g| name.starts_with(g))
}

#[derive(Debug, Default)]
struct Found {
    main: Option<PathBuf>,
    anticheat: bool,
}

/// What is looked at of one game, from its folder down.
const MAX_DEPTH: usize = 7;
const MAX_ENTRIES: usize = 20_000;

/// Looks for the main program of a game with one of `names`, and for an
/// anti-cheat.
fn look_into(folder: &Path, names: &[&str]) -> Found {
    let initials: Vec<String> = names.iter().map(|n| initials(n)).collect();
    let names: Vec<String> = names.iter().map(|n| letters(n)).collect();
    let mut found = Found::default();
    let mut best = (false, false, 0);
    let mut left = MAX_ENTRIES;
    // The folders near the top first, as the limit cuts off the rest.
    let mut todo = VecDeque::from([(folder.to_path_buf(), 0)]);
    while let Some((dir, depth)) = todo.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if left == 0 {
                return found;
            }
            left -= 1;
            let name = entry.file_name().to_string_lossy().to_lowercase();
            found.anticheat |= is_anticheat(&name);
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() && depth < MAX_DEPTH {
                todo.push_back((entry.path(), depth + 1));
            } else if kind.is_file()
                && let Some(stem) = name.strip_suffix(".exe")
            {
                let size = entry.metadata().map_or(0, |m| m.len());
                let plain = letters(stem);
                let named = is_named(&plain, &names) || initials.contains(&plain);
                let rank = (!is_helper(stem), named, size);
                if found.main.is_none() || rank > best {
                    best = rank;
                    found.main = Some(entry.path());
                }
            }
        }
    }
    found
}

fn is_anticheat(name: &str) -> bool {
    const NAMES: [&str; 5] = ["easyanticheat", "battleye", "beservice", "eaanticheat", "start_protected_game"];
    NAMES.iter().any(|a| name.starts_with(a))
}

/// Programs that come with a game but are not the game.
fn is_helper(stem: &str) -> bool {
    const PARTS: [&str; 13] = [
        "unins", "setup", "install", "redist", "crash", "report", "anticheat", "battleye", "beservice", "protected",
        "helper", "cleanup", "dotnet",
    ];
    PARTS.iter().any(|p| stem.contains(p))
}

fn letters(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// "cs2" for "Counter-Strike 2".
fn initials(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric()).filter_map(|word| word.chars().next()).flat_map(char::to_lowercase).collect()
}

/// Whether a program is called like the game: "dota2" for "dota 2 beta",
/// "VALORANT-Win64-Shipping" for "VALORANT", "wallpaper64" for "Wallpaper
/// Engine". All from [`letters`].
fn is_named(stem: &str, names: &[String]) -> bool {
    let long = |s: &str| s.chars().count() >= 3;
    let stem = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    long(stem) && names.iter().any(|n| n.contains(stem) || (long(n) && stem.contains(n.as_str())))
}

// ---- apps ----

#[derive(Clone, Debug)]
struct Shortcut {
    name: String,
    target: PathBuf,
    arguments: String,
}

/// All that is looked at in one Start menu.
const MAX_SHORTCUTS: usize = 2000;

/// The shortcuts in `folder` and below.
fn shortcuts(folder: &Path) -> Vec<Shortcut> {
    // SAFETY: plain COM call, on a thread where COM is set up.
    let link: windows::core::Result<IShellLinkW> = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) };
    let Ok(link) = link else { return Vec::new() };
    let mut out = Vec::new();
    let mut left = MAX_SHORTCUTS;
    let mut todo = VecDeque::from([(folder.to_path_buf(), 0)]);
    while let Some((dir, depth)) = todo.pop_front() {
        for file in files_in(&dir, "lnk") {
            if left == 0 {
                return out;
            }
            left -= 1;
            out.extend(read_shortcut(&link, &file));
        }
        if depth < MAX_DEPTH {
            todo.extend(folders_in(&dir).into_iter().map(|d| (d, depth + 1)));
        }
    }
    out
}

/// Only reads the file: nothing looks for a target that has moved.
fn read_shortcut(link: &IShellLinkW, path: &Path) -> Option<Shortcut> {
    let (mut target, mut arguments) = ([0u16; 1024], [0u16; 1024]);
    let file: IPersistFile = link.cast().ok()?;
    // SAFETY: plain COM calls; the buffers' sizes go with them.
    unsafe {
        file.Load(&HSTRING::from(path.as_os_str()), STGM_READ).ok()?;
        link.GetPath(&mut target, std::ptr::null_mut(), 0).ok()?;
        link.GetArguments(&mut arguments).ok()?;
    }
    let until_nul = |b: &[u16]| b.iter().position(|c| *c == 0).unwrap_or(b.len());
    let target = std::ffi::OsString::from_wide(&target[..until_nul(&target)]);
    let arguments = String::from_utf16_lossy(&arguments[..until_nul(&arguments)]);
    Some(Shortcut { name: path.file_stem()?.to_string_lossy().into_owned(), target: target.into(), arguments })
}

fn start_menu_apps(mut shortcuts: Vec<Shortcut>) -> Vec<App> {
    // Of several for one program the plainest counts.
    shortcuts.sort_by_key(|s| (!s.arguments.trim().is_empty(), s.name.len()));
    let windows = windows_dir().ok();
    let own = std::env::current_exe().ok().map(|p| normalize_path(&p));
    let app = |s: Shortcut| {
        let program = start_menu_program(&s)?;
        let path = normalize_path(&program);
        if windows.as_ref().is_none_or(|w| is_in(&path, w)) || Some(&path) == own.as_ref() {
            return None;
        }
        Some(App {
            folder: app_folder(&program),
            strict_anticheat: strict_by_name(&s.name),
            name: s.name,
            program,
            kind: Kind::App,
            running: false,
        })
    };
    shortcuts.into_iter().filter_map(app).collect()
}

/// The program a shortcut opens, if it is an app of that name.
fn start_menu_program(s: &Shortcut) -> Option<PathBuf> {
    let stem = s.target.file_stem()?.to_string_lossy().to_lowercase();
    let is_exe = s.target.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe || stem.starts_with("unins") || s.name.to_lowercase().starts_with("uninstall") {
        return None;
    }
    let arguments = s.arguments.trim();
    let target = if let Some(started) = arguments.strip_prefix("--processStart ") {
        // Apps made with Squirrel are started by their updater.
        let name = started.split_whitespace().next()?.trim_matches('"');
        newest_version(&s.target.with_file_name(is_plain_name(name).then_some(name)?))
    } else if arguments.is_empty() || arguments.starts_with("--source-shortcut-location=") {
        newest_version(&s.target)
    } else {
        // It can be a document, or a game that its launcher starts: then the
        // program is called something else.
        is_named(&letters(&stem), &[letters(&s.name)]).then(|| s.target.clone())?
    };
    real_path(&target).filter(|p| p.is_file())
}

/// `program`, or the one of that name in the newest `app-1.2.3` folder next to
/// it: then that is the app, and `program` only starts it.
fn newest_version(program: &Path) -> PathBuf {
    let version = |dir: &Path| -> Option<Vec<u64>> {
        let name = dir.file_name()?.to_string_lossy().to_lowercase();
        Some(name.strip_prefix("app-")?.split(['.', '-']).map(|n| n.parse().unwrap_or(0)).collect())
    };
    let newest = || {
        let (dir, name) = (program.parent()?, program.file_name()?);
        let all = folders_in(dir).into_iter().filter_map(|d| Some((version(&d)?, d.join(name))));
        all.filter(|(_, p)| p.is_file()).max()
    };
    newest().map_or_else(|| program.into(), |(_, p)| p)
}

/// The folder an app is in. One that is named after the version changes with
/// each update, so then it is the one above that.
fn app_folder(program: &Path) -> Option<PathBuf> {
    let versioned = |dir: &Path| {
        let name = dir.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        let number = name.strip_prefix("app-").unwrap_or(&name);
        name.starts_with("version-") || (number.starts_with(|c: char| c.is_ascii_digit()) && number.contains('.'))
    };
    let above = program.ancestors().skip(1).filter(|dir| versioned(dir)).last().and_then(Path::parent);
    above.or(program.parent()).map(Into::into)
}

/// Folders that many programs share: no rule may cover one as a whole, nor
/// one above it.
fn shared_folders() -> Vec<PathBuf> {
    let known = [
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
        FOLDERID_ProgramData,
        FOLDERID_Profile,
        FOLDERID_Desktop,
        FOLDERID_PublicDesktop,
        FOLDERID_Documents,
        FOLDERID_Downloads,
        FOLDERID_LocalAppData,
        FOLDERID_RoamingAppData,
        FOLDERID_UserProgramFiles,
    ];
    known.iter().filter_map(known_folder).chain(windows_dir().ok()).chain(drives()).collect()
}

// ---- reading ----

fn drives() -> impl Iterator<Item = PathBuf> {
    ('A'..='Z').map(|d| PathBuf::from(format!(r"{d}:\")))
}

/// One plain part of a path, not a way out of the folder it is put after.
fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None))
}

/// Whether `path` is on a disk of this PC, so that looking at it is quick and
/// asks no other computer.
fn is_local(path: &Path) -> bool {
    const DRIVE_FIXED: u32 = 3;
    let path = path.to_string_lossy().replace('/', r"\");
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let drive = path.get(..3).filter(|d| d.ends_with(r":\"));
    // SAFETY: plain Win32 call with a valid string.
    drive.is_some_and(|d| unsafe { GetDriveTypeW(&HSTRING::from(d)) } == DRIVE_FIXED)
}

/// `path` as Windows names the programs in it: without links to folders.
/// `None` if it does not exist or is not on a local disk.
fn real_path(path: &Path) -> Option<PathBuf> {
    let real = if is_local(path) { std::fs::canonicalize(path).ok()? } else { return None };
    let plain = real.to_str()?.strip_prefix(r"\\?\")?;
    is_local(&real).then(|| plain.into())
}

/// A text file, if it is a small one, as all of these are.
fn read_text(path: &Path) -> Option<String> {
    const MAX: u64 = 1 << 20;
    if !is_local(path) {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn entries(dir: &Path, want: impl Fn(&std::fs::DirEntry) -> bool) -> Vec<PathBuf> {
    if !is_local(dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries.flatten().take(MAX_ENTRIES).filter(want).map(|e| e.path()).collect()
}

/// The folders in `dir`, not those that are links.
fn folders_in(dir: &Path) -> Vec<PathBuf> {
    entries(dir, |e| e.file_type().is_ok_and(|t| t.is_dir()))
}

fn files_in(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let wanted = |e: &std::fs::DirEntry| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case(extension));
    entries(dir, |e| e.file_type().is_ok_and(|t| t.is_file()) && wanted(e))
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: the string is freed once, after it was copied.
    unsafe {
        let text = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(text.as_wide()));
        CoTaskMemFree(Some(text.0.cast()));
        Some(path)
    }
}

fn registry_text(root: HKEY, key: &str, value: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut bytes = size_of_val(&buf) as u32;
    let (key, value) = (HSTRING::from(key), HSTRING::from(value));
    let into = Some(buf.as_mut_ptr().cast());
    // SAFETY: valid strings, and a buffer of the size that goes with it.
    let got = unsafe { RegGetValueW(root, &key, &value, RRF_RT_REG_SZ, None, into, Some(&mut bytes)) };
    let text = buf.get(..bytes as usize / 2).filter(|_| got == ERROR_SUCCESS)?;
    let text = String::from_utf16_lossy(text).trim_end_matches('\0').to_string();
    (!text.is_empty()).then_some(text)
}

/// The names of the keys in `key`.
fn registry_keys(root: HKEY, key: &str) -> Vec<String> {
    const MAX: u32 = 1000;
    let mut out = Vec::new();
    let mut open = HKEY::default();
    // SAFETY: valid strings and buffers with their sizes; the key is closed
    // once, if it was opened.
    unsafe {
        if RegOpenKeyExW(root, &HSTRING::from(key), None, KEY_ENUMERATE_SUB_KEYS, &mut open) != ERROR_SUCCESS {
            return out;
        }
        for i in 0..MAX {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let into = Some(PWSTR(name.as_mut_ptr()));
            if RegEnumKeyExW(open, i, into, &mut len, None, None, None, None) != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        let _ = RegCloseKey(open);
    }
    out
}

#[cfg(test)]
#[path = "apps_tests.rs"]
mod tests;
