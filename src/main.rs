#![windows_subsystem = "windows"]

use eframe::egui;
use wirefork::config::{self, Config};
use wirefork::engine::Engine;
use wirefork::single_instance::{self, Instance};
use wirefork::{log_error, log_info, logging};
use wirefork::ui::app::WireforkApp;
use wirefork::ui::start;
use windows::Win32::UI::Shell::IsUserAnAdmin;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW};
use windows::core::{PCWSTR, w};

/// Shown by a second launch that cannot ask the running Wirefork to show
/// its window (it runs in another session or for another user, or does not
/// answer).
const ALREADY_RUNNING: PCWSTR = w!(
    "Wirefork is already running, but its window could not be opened from here: it may be running \
     in another user session. Use its tray icon there, or quit it before starting Wirefork again."
);

fn main() {
    logging::init(&logging::default_path());
    logging::install_panic_hook();
    log_info!(
        "=== wirefork {} start: pid {} args {:?}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        std::env::args().skip(1).collect::<Vec<_>>()
    );
    // SAFETY: plain Win32 calls with static strings.
    unsafe {
        if !IsUserAnAdmin().as_bool() {
            log_error!("not elevated; exiting");
            MessageBoxW(None, w!("Wirefork needs to run as administrator"), w!("Wirefork"), MB_OK | MB_ICONERROR);
            return;
        }
    }
    // Never a second router on the same traffic. Kept alive until exit.
    let _instance = match single_instance::acquire() {
        Instance::First(guard) => guard,
        Instance::Running { shown } => {
            log_info!(
                "=== wirefork exit: another instance is running ({}); not starting a second router",
                if shown { "asked it to show its window" } else { "could not reach it (another session?)" }
            );
            if !shown {
                // Without this a double-click would seem to do nothing.
                // SAFETY: plain Win32 call with static strings.
                unsafe {
                    MessageBoxW(None, ALREADY_RUNNING, w!("Wirefork"), MB_OK | MB_ICONINFORMATION);
                }
            }
            return;
        }
    };
    let minimized = std::env::args().any(|a| a == "--minimized");
    let loaded = Config::load(&config::default_path());
    let (ui_tx, ui_rx) = crossbeam_channel::unbounded();
    let engine = Engine::spawn(loaded.config.clone(), ui_tx);

    let window = egui::ViewportBuilder::default()
        .with_title("Wirefork")
        .with_icon(wirefork::ui::logo::window_icon())
        .with_inner_size(wirefork::ui::views::WINDOW_SIZE)
        .with_min_inner_size(wirefork::ui::views::WINDOW_MIN_SIZE)
        .with_visible(!minimized);
    let result = start::run("Wirefork", window, move |cc| {
        Box::new(WireforkApp::new(
            &cc.egui_ctx,
            loaded.config,
            engine,
            ui_rx,
            loaded.warning,
            loaded.needs_backup,
            minimized,
        ))
    });
    match &result {
        Ok(()) => log_info!("=== wirefork exit: window event loop ended normally"),
        Err(e) => log_error!("=== wirefork exit: window event loop failed: {e}"),
    }
    if let Err(e) = result {
        // SAFETY: as above; the message is a temporary wide string.
        let msg: Vec<u16> = format!("Wirefork failed to start: {e}\0").encode_utf16().collect();
        unsafe {
            MessageBoxW(None, PCWSTR(msg.as_ptr()), w!("Wirefork"), MB_OK | MB_ICONERROR);
        }
    }
}
