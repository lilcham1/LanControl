use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=lancontrol.rc");
    println!("cargo:rerun-if-changed=lancontrol.ico");
    println!("cargo:rerun-if-changed=examples.rc");
    println!("cargo:rerun-if-changed=lancontrol.manifest");
    println!("cargo:rerun-if-changed=vendor/WinDivert");

    // Embed the requireAdministrator manifest into the app and the examples,
    // not into ui_preview: it only draws, and must start without a prompt.
    // The app also gets its icon (made by `ui_preview --icon lancontrol.ico`).
    embed_resource::compile_for("lancontrol.rc", ["lancontrol"], embed_resource::NONE)
        .manifest_required()
        .unwrap();
    embed_resource::compile_for_examples("examples.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();

    // Loaded when it is first used, so not at all in Anti-cheat mode.
    println!("cargo:rustc-link-arg-bin=lancontrol=/DELAYLOAD:WinDivert.dll");
    println!("cargo:rustc-link-arg-bin=lancontrol=delayimp.lib");
    // The test build of the app does not use it at all.
    println!("cargo:rustc-link-arg-bin=lancontrol=/IGNORE:4199");

    // OUT_DIR is target/<profile>/build/<pkg>-<hash>/out; the profile dir is 3 levels up.
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let profile_dir = out_dir.ancestors().nth(3).expect("profile dir").to_path_buf();
    let vendor = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("vendor")
        .join("WinDivert");

    // deps/ is where `cargo test` runs the lib test binary from.
    for dest in [profile_dir.clone(), profile_dir.join("examples"), profile_dir.join("deps")] {
        fs::create_dir_all(&dest).unwrap();
        for file in ["WinDivert.dll", "WinDivert64.sys"] {
            let (src, dst) = (vendor.join(file), dest.join(file));
            // A loaded driver keeps its .sys locked; an identical copy is fine.
            if fs::read(&dst).ok() == Some(fs::read(&src).unwrap()) {
                continue;
            }
            fs::copy(&src, &dst).unwrap_or_else(|e| panic!("copy {file} to {}: {e}", dest.display()));
        }
    }
}
