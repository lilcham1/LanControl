use super::*;

fn put(root: &Path, files: &[(&str, usize)]) {
    for (file, size) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0; *size]).unwrap();
    }
}

/// A temp folder, under the name Windows gives to programs in it.
fn temp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = real_path(dir.path()).unwrap();
    (dir, path)
}

fn app(name: &str, program: &str, folder: Option<&str>, kind: Kind) -> App {
    App { name: name.into(), program: program.into(), folder: folder.map(Into::into), kind, running: false, strict_anticheat: false }
}

fn running(paths: &[&str]) -> Vec<RunningProgram> {
    let name = |p: &str| p.rsplit('\\').next().unwrap().to_string();
    paths.iter().map(|p| RunningProgram { path: p.into(), name: name(p) }).collect()
}

#[test]
fn steam_games_are_found_in_every_library() {
    let (_dir, root) = temp();
    let (steam, other) = (root.join("Steam"), root.join("More Games"));
    let (dota, elden) = ("steamapps/common/dota 2 beta/game/bin/win64", "steamapps/common/ELDEN RING/Game");
    put(&steam, &[(&format!("{dota}/dota2.exe"), 5), (&format!("{dota}/vconsole2.exe"), 90)]);
    put(&steam, &[("steamapps/common/Steamworks Shared/x.exe", 1)]);
    put(&other, &[(&format!("{elden}/eldenring.exe"), 50), (&format!("{elden}/EasyAntiCheat/EasyAntiCheat_EOS_Setup.exe"), 900)]);
    put(&other, &[("steamapps/common/Not yet here/readme.txt", 1), ("outside.exe", 1)]);
    let library = |n: u32, p: &Path| {
        let path = p.display().to_string().replace('\\', r"\\");
        format!("\t\"{n}\"\n\t{{\n\t\t\"path\"\t\t\"{path}\"\n\t\t\"label\"\t\t\"\"\n\t}}\n")
    };
    let libraries = format!("\"libraryfolders\"\n{{\n{}{}}}\n", library(0, &steam), library(1, &other));
    std::fs::write(steam.join("steamapps/libraryfolders.vdf"), libraries).unwrap();
    let manifest = |root: &Path, n: u32, name: &str, dir: &str| {
        let text = format!("\"AppState\"\n{{\n\t\"appid\"\t\t\"{n}\"\n\t\"name\"\t\t\"{name}\"\n\t\"installdir\"\t\t\"{dir}\"\n}}");
        std::fs::write(root.join(format!("steamapps/appmanifest_{n}.acf")), text).unwrap();
    };
    manifest(&steam, 570, "Dota 2", "dota 2 beta");
    manifest(&steam, 228980, "Steamworks Common Redistributables", "Steamworks Shared");
    manifest(&other, 1, "ELDEN RING", "ELDEN RING");
    manifest(&other, 2, "Not yet here", "Not yet here");
    manifest(&other, 3, "Outside", r"..\\..");

    let games = steam_games(&steam);
    let names: Vec<_> = games.iter().map(|g| (g.name.as_str(), g.strict_anticheat)).collect();
    assert_eq!(names, [("Dota 2", false), ("ELDEN RING", true)]);
    assert_eq!(games[0].program, steam.join(r"steamapps\common\dota 2 beta\game\bin\win64\dota2.exe"));
    assert_eq!(games[0].folder, Some(steam.join(r"steamapps\common\dota 2 beta")));
    assert!(games[1].program.ends_with("eldenring.exe"));
}

#[test]
fn valves_text_format() {
    let text = "\"a\"\n{\n\t\"path\"\t\t\"C:\\\\Dir \\\"x\\\"\"\n\t\"paths\" \"no\"\n\t\"path\" \"cut off\n \"path\"\"D\"\n}";
    assert_eq!(vdf_values(text, "path"), [r#"C:\Dir "x""#, "D"]);
}

#[test]
fn riot_games_are_found_by_their_settings() {
    let (_dir, root) = temp();
    put(&root, &[("VALORANT/live/VALORANT.exe", 1), ("VALORANT/live/ShooterGame/Win64/VALORANT-Win64-Shipping.exe", 9)]);
    let path = root.join("VALORANT/live").display().to_string().replace('\\', "/");
    for (product, path) in [("valorant.live", path.as_str()), ("teamfighttactics.live", "C:/no/such/folder")] {
        let dir = root.join("Metadata").join(product);
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("product_install_full_path: \"{path}\"\nproduct_install_root: \"C:/\"\n");
        std::fs::write(dir.join(format!("{product}.product_settings.yaml")), text).unwrap();
    }
    let games = riot_games(&root.join("Metadata"));
    assert_eq!(games.len(), 1);
    assert_eq!((games[0].name.as_str(), games[0].strict_anticheat), ("VALORANT", true));
    assert!(games[0].program.ends_with("VALORANT-Win64-Shipping.exe"));
    assert_eq!(riot_name("league_of_legends.pbe"), "League of Legends (PBE)");
}

#[test]
fn xbox_games_are_found_by_their_folders() {
    let (_dir, root) = temp();
    put(&root, &[("Forza/Content/forza.exe", 1), ("GameSave/x.exe", 1)]);
    let games = xbox_games(&root);
    let got: Vec<_> = games.iter().map(|g| (g.name.as_str(), g.folder.clone())).collect();
    assert_eq!(got, [("Forza", Some(root.join(r"Forza\Content")))]);
}

#[test]
fn the_main_program_is_not_a_helper() {
    let (_dir, root) = temp();
    put(&root, &[("g/UnityCrashHandler64.exe", 900), ("g/_redist/vcredist_x64.exe", 800), ("g/editor.exe", 700), ("g/My Game.exe", 3)]);
    let main = |names: &[&str]| {
        let found = look_into(&root.join("g"), names).main.unwrap();
        found.file_name().unwrap().to_string_lossy().into_owned()
    };
    assert_eq!(main(&["My Game"]), "My Game.exe");
    assert_eq!(main(&["Else"]), "editor.exe", "the biggest");
    assert_eq!(main(&["My Very Great Game"]), "editor.exe");
    put(&root, &[("g/mvgg.exe", 2)]);
    assert_eq!(main(&["My Very-Great Game"]), "mvgg.exe", "its initials");
    put(&root, &[("only/setup.exe", 0)]);
    assert!(look_into(&root.join("only"), &["x"]).main.is_some(), "better than nothing");
}

#[test]
fn programs_are_known_by_the_name_of_their_game() {
    let named = |stem: &str, name: &str| is_named(&letters(stem), &[letters(name)]);
    for (stem, name) in [("dota2", "dota 2 beta"), ("wallpaper64", "wallpaper_engine"), ("VALORANT-Win64-Shipping", "VALORANT")] {
        assert!(named(stem, name), "{stem}: {name}");
    }
    assert!(!named("vconsole2", "dota 2 beta") && !named("x64", "Max 64") && !named("7z", "Dota 7z"));
    assert_eq!((initials("Counter-Strike 2"), initials("Half-Life")), ("cs2".into(), "hl".into()));
}

#[test]
fn a_folder_named_after_a_version_is_not_the_apps() {
    for (program, folder) in [
        (r"C:\EA\13.690.0-17\EA Desktop\EA.exe", r"C:\EA"),
        (r"C:\D\app-1.0.9\d.exe", r"C:\D"),
        (r"C:\R\Versions\version-76e\r.exe", r"C:\R\Versions"),
        (r"C:\Python\312\p.exe", r"C:\Python\312"),
        (r"C:\app-store\a.exe", r"C:\app-store"),
        (r"C:\a.exe", r"C:\"),
    ] {
        assert_eq!(app_folder(Path::new(program)), Some(folder.into()), "{program}");
    }
}

#[test]
fn a_link_to_a_folder_is_not_followed_but_the_games_own_is_resolved() {
    let (_dir, root) = temp();
    put(&root, &[("real/game.exe", 1), ("other/game.exe", 9)]);
    let link = |at: &Path, to: &Path| {
        let out = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(at).arg(to).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    link(&root.join("moved"), &root.join("real"));
    link(&root.join(r"real\loop"), &root);
    let game = game("Game", &root.join("moved")).unwrap();
    assert_eq!((game.folder, game.program), (Some(root.join("real")), root.join(r"real\game.exe")));
}

#[test]
fn start_menu_shortcuts_become_apps() {
    let (_dir, root) = temp();
    put(&root, &[("Discord/Update.exe", 1), ("Discord/app-1.0.9/Discord.exe", 1), ("Discord/app-1.0.10/Discord.exe", 1)]);
    put(&root, &[("Discord/app-2.0/else.exe", 1), ("Chat/Chat.exe", 1), ("Chat/app-3.1/Chat.exe", 1)]);
    put(&root, &[("Roblox/Versions/version-76e1/Studio.exe", 1), ("Brave/brave.exe", 1), ("Riot/RiotClient.exe", 1)]);
    put(&root, &[("Edge/msedge.exe", 1), ("Edge/unins000.exe", 1), ("Edge/help.html", 1)]);
    let at = |p: &str| root.join(p);
    let shortcut = |name: &str, target: PathBuf, arguments: &str| Shortcut { name: name.into(), target, arguments: arguments.into() };
    let apps = start_menu_apps(vec![
        shortcut("Discord", at("Discord/Update.exe"), "--processStart Discord.exe"),
        shortcut("Chat", at("Chat/Chat.exe"), ""),
        shortcut("Studio", at("Roblox/Versions/version-76e1/Studio.exe"), ""),
        shortcut("Brave", at("Brave/brave.exe"), "--profile-directory=Default"),
        shortcut("VALORANT", at("Riot/RiotClient.exe"), "--launch-product=valorant"),
        shortcut("Microsoft Edge", at("Edge/msedge.exe"), "--source-shortcut-location=start-menu"),
        shortcut("Edge tools", at("Edge/unins000.exe"), ""),
        shortcut("Uninstall Brave", at("Brave/brave.exe"), ""),
        shortcut("Help", at("Edge/help.html"), ""),
        shortcut("Gone", at("Gone/gone.exe"), ""),
        shortcut("Evil", at("Discord/Update.exe"), r"--processStart ..\Edge\msedge.exe"),
        shortcut("Network", r"\\server\share\x.exe".into(), ""),
        shortcut("Notepad", r"C:\Windows\System32\notepad.exe".into(), ""),
        shortcut("Itself", std::env::current_exe().unwrap(), ""),
    ]);
    let mut got: Vec<_> = apps.iter().map(|a| (a.name.as_str(), a.program.clone(), a.folder.clone().unwrap())).collect();
    got.sort();
    let want = [
        ("Brave", at(r"Brave\brave.exe"), at("Brave")),
        ("Chat", at(r"Chat\app-3.1\Chat.exe"), at("Chat")),
        ("Discord", at(r"Discord\app-1.0.10\Discord.exe"), at("Discord")),
        ("Microsoft Edge", at(r"Edge\msedge.exe"), at("Edge")),
        ("Studio", at(r"Roblox\Versions\version-76e1\Studio.exe"), at(r"Roblox\Versions")),
    ];
    assert_eq!(got, want);
}

#[test]
fn only_a_folder_of_its_own_is_covered_as_a_whole() {
    let games = vec![app("Elden", r"C:\Launcher\games\Elden\e.exe", Some(r"C:\Launcher\games\Elden"), Kind::Game)];
    let of = |name: &str, program: &str| app(name, program, Path::new(program).parent().and_then(Path::to_str), Kind::App);
    let apps = vec![
        of("Launcher", r"C:\Launcher\launcher.exe"),
        of("Elden Mod", r"C:\Launcher\games\Elden\mod.exe"),
        of("Steam", r"D:\Steam\Steam.exe"),
        of("Ubisoft Connect", r"C:\U\UbisoftConnect.exe"),
        of("Word", r"C:\Office\WINWORD.EXE"),
        of("Excel", r"C:\Office\EXCEL.EXE"),
        of("Git Bash", r"C:\Git\git-bash.exe"),
        of("Git GUI", r"C:\Git\cmd\git-gui.exe"),
        of("Tool", r"C:\Users\me\Downloads\tool.exe"),
        of("Root", r"E:\root.exe"),
        of("Launcher again", r"c:\launcher\LAUNCHER.exe"),
    ];
    let shared = [r"C:\Users\me\Downloads".into(), r"E:\".into(), r"C:\".into()];
    let got = combine(games, apps, &shared);
    let got: Vec<_> = got.iter().map(|a| (a.name.as_str(), a.folder.is_some())).collect();
    let want = [
        ("Elden", true),
        ("Launcher", false),
        ("Steam", false),
        ("Ubisoft Connect", false),
        ("Word", false),
        ("Excel", false),
        ("Git Bash", true),
        ("Git GUI", true),
        ("Tool", false),
        ("Root", false),
    ];
    assert_eq!(got, want);
}

#[test]
fn the_list_marks_what_runs_and_adds_the_rest() {
    let installed = [
        app("Zelda", r"C:\Z\z.exe", Some(r"C:\Z"), Kind::Game),
        app("dota 2", r"C:\Dota\dota2.exe", Some(r"C:\Dota"), Kind::Game),
        app("Steam", r"C:\Steam\steam.exe", None, Kind::App),
    ];
    let got = list(&installed, running(&[r"c:\dota\bin\helper.exe", r"C:\STEAM\steam.exe", r"C:\Steam\web.exe", r"C:\Dota2\x.exe"]));
    let got: Vec<_> = got.iter().map(|a| (a.name.as_str(), a.kind, a.running)).collect();
    let want = [
        ("dota 2", Kind::Game, true),
        ("Zelda", Kind::Game, false),
        ("Steam", Kind::App, true),
        ("web.exe", Kind::Program, true),
        ("x.exe", Kind::Program, true),
    ];
    assert_eq!(got, want);
}

/// On whatever PC this runs: nothing that the rules above forbid.
#[test]
fn what_is_installed_here_keeps_the_rules() {
    let shared = shared_folders();
    for app in installed() {
        assert!(app.program.is_file() && !app.name.is_empty(), "{app:?}");
        assert_eq!(real_path(&app.program).as_ref(), Some(&app.program));
        if let Some(folder) = &app.folder {
            assert!(app.has(&normalize_path(&app.program)), "{app:?}");
            assert!(!shared.iter().any(|s| is_in(&(normalize_path(s) + "\\"), folder)), "{app:?}");
        }
    }
}

#[test]
fn the_important_ones_are_games_and_what_has_a_window() {
    let app = |name: &str, program: &str, folder: Option<&str>, kind| App { name: name.into(), program: program.into(), folder: folder.map(Into::into), kind, running: false, strict_anticheat: false };
    let installed = [
        app("Dota 2", r"D:\g\dota\dota2.exe", Some(r"D:\g\dota"), Kind::Game),
        app("Other game", r"D:\g\other\o.exe", Some(r"D:\g\other"), Kind::Game),
        app("Discord", r"C:\d\app\discord.exe", Some(r"C:\d"), Kind::App),
        app("Git", r"C:\git\git.exe", Some(r"C:\git"), Kind::App),
        app("Steam", r"C:\Steam\steam.exe", None, Kind::App),
    ];
    let windows_dir = windows_dir().unwrap();
    let notepad = windows_dir.join("notepad.exe").display().to_string();
    let own = std::env::current_exe().unwrap().display().to_string();
    let (helper, indie) = (r"C:\Steam\bin\helper.exe", r"C:\Steam\steamapps\common\indie\indie.exe");
    let paths = [r"D:\g\dota\dota2.exe", r"C:\d\app\discord.exe", r"C:\git\git.exe", r"C:\Steam\steam.exe", helper, indie, r"C:\x\a.exe", r"C:\x\service.exe", &notepad, &own];
    let running = paths.map(|p| RunningProgram { path: p.into(), name: Path::new(p).file_name().unwrap().to_string_lossy().into() });
    let windows = [r"C:\d\app\discord.exe", helper, indie, r"C:\x\a.exe", &notepad, &own].map(|p| normalize_path(Path::new(p)));
    let found = important(&installed, running.into(), &windows.into());
    let names: Vec<_> = found.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["Dota 2", "Discord", "Steam", "a.exe", "indie.exe"]);
}

/// `cargo test --lib -- --ignored --nocapture show_what` to look at it.
#[test]
#[ignore = "only prints"]
fn show_what_is_installed_here() {
    let start = std::time::Instant::now();
    let apps = installed();
    let time = start.elapsed();
    for a in list(&apps, crate::procs::running_programs()) {
        let mark = |on: bool, text| if on { text } else { "" };
        let marks = [mark(a.running, " [running]"), mark(a.strict_anticheat, " [anti-cheat]")].concat();
        println!("{:?} {}{marks} | {} | {:?}", a.kind, a.name, a.program.display(), a.folder);
    }
    println!("{} found in {time:?}", apps.len());
    let start = std::time::Instant::now();
    let (running, windows) = (crate::procs::running_programs(), crate::procs::programs_with_windows());
    println!("-- important, scanned in {:?}; windows: {windows:?}", start.elapsed());
    for a in important(&apps, running, &windows) {
        let window = if windows.iter().any(|w| a.has(w)) { "window" } else { "" };
        println!("* {:?} {} | {window} | {}", a.kind, a.name, a.program.display());
    }
}
