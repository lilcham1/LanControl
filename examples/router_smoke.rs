//! Router smoke test (test harness, not the engine).
//!
//! Usage: router_smoke <exe-file-name> <target-link-ipv4> [options]
//!   e.g. router_smoke curl.exe 172.20.10.3 --monitor --secs 120
//!
//! Options (all optional; with none it behaves like the original smoke):
//!   --secs <n>          run for n seconds (default 30), or until Ctrl+C
//!   --monitor           start links::spawn_monitor and call update_filters on
//!                       every LinkEvent::Changed, exactly like the engine
//!   --swap-every <s>    every s seconds call update_filters with the current
//!                       links (as the engine does) and then force a real
//!                       handle swap (Router::reopen), the path a link change takes
//!   --batch <n>         packets per WinDivert recv/send (default 16; 1 = no batching)
//!   --priority <p>      WinDivert priority of the NETWORK handles (default 0)
//!   --log <path>        log file (default %APPDATA%\LanControl\lancontrol.log, same as the app)
//!   --stall-after <s>   (build with --features stall-test) s seconds in, the
//!                       next outbound packet makes divert-out block forever
//!                       inside its busy window; the watchdog must trip
//!   --stall-mode <m>    park (default: block holding no lock) or flows (block
//!                       holding the flow table, like the field deadlock)
//!
//! Starts the socket listener and the Router. Every new connection from a
//! process whose exe file name matches (case-insensitive) is redirected to
//! the link that owns <target-link-ipv4>; every other connection is recorded
//! as Route::Default (System pids 0/4 are ignored, as in the engine). Router
//! counters are printed and logged every 10 s. If the router fails open, the
//! trip is printed with timestamps and the run goes on until --secs (so
//! traffic can be tested while a stuck thread still holds its shut-down
//! handle); the exit code is then 3. A hard-exit thread ends the process at
//! secs + 5 whatever happens (exit code 4). Must run elevated.

use crossbeam_channel::{RecvTimeoutError, bounded, never, unbounded};
use lancontrol::divert::{Router, RouterOptions, Shared, socket};
use lancontrol::flow::Route;
use lancontrol::links::{self, LinkEvent};
use lancontrol::{deadline, log_error, log_info, logging};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: router_smoke <exe-file-name e.g. curl.exe> <target link IPv4> \
[--secs N] [--monitor] [--swap-every S] [--batch N] [--priority P] [--log PATH] \
[--stall-after S [--stall-mode park|flows]]";
/// The hard exit comes this long after --secs.
const HARD_EXIT_AFTER: Duration = Duration::from_secs(5);
const STATS_EVERY: Duration = Duration::from_secs(10);

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}\n{USAGE}");
    exit(2)
}

struct Args {
    exe: String,
    target: Ipv4Addr,
    secs: u64,
    monitor: bool,
    swap_every: Option<Duration>,
    opts: RouterOptions,
    log: PathBuf,
    stall_after: Option<Duration>,
    stall_flows: bool,
}

fn parse_args() -> Args {
    let mut pos = Vec::new();
    let mut a = Args {
        exe: String::new(),
        target: Ipv4Addr::UNSPECIFIED,
        secs: 30,
        monitor: false,
        swap_every: None,
        opts: RouterOptions::default(),
        log: logging::default_path(),
        stall_after: None,
        stall_flows: false,
    };
    let mut it = std::env::args().skip(1);
    fn num<T: std::str::FromStr>(it: &mut impl Iterator<Item = String>, flag: &str) -> T {
        it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| die(&format!("{flag} needs a number")))
    }
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--secs" => a.secs = num(&mut it, "--secs"),
            "--monitor" => a.monitor = true,
            "--swap-every" => a.swap_every = Some(Duration::from_secs(num::<u64>(&mut it, "--swap-every").max(1))),
            "--batch" => a.opts.batch = num(&mut it, "--batch"),
            "--priority" => a.opts.priority = num(&mut it, "--priority"),
            "--stall-after" => a.stall_after = Some(Duration::from_secs(num(&mut it, "--stall-after"))),
            "--stall-mode" => {
                a.stall_flows = match it.next().as_deref() {
                    Some("park") => false,
                    Some("flows") => true,
                    _ => die("--stall-mode needs park or flows"),
                }
            }
            "--log" => a.log = it.next().map(PathBuf::from).unwrap_or_else(|| die("--log needs a path")),
            f if f.starts_with("--") => die(&format!("unknown option {f}")),
            _ => pos.push(arg),
        }
    }
    if pos.len() != 2 {
        die("expected two positional arguments");
    }
    if a.stall_after.is_some() && !cfg!(feature = "stall-test") {
        die("--stall-after needs a build with --features stall-test");
    }
    a.exe = pos[0].to_lowercase();
    a.target = pos[1].parse().unwrap_or_else(|_| die("not an IPv4 address"));
    a
}

/// Prints to the console and logs.
macro_rules! say {
    ($($t:tt)*) => {{
        let s = format!($($t)*);
        println!("{s}");
        log_info!("{s}");
    }};
}

fn main() {
    let args = parse_args();
    if !logging::init(&args.log) {
        eprintln!("warning: cannot open log file {}", args.log.display());
    }
    logging::install_panic_hook();
    let start = Instant::now();
    // Whatever happens (a hang anywhere, a stuck stop), the process ends at
    // secs + 5; exit closes every handle it still has.
    let hard = Duration::from_secs(args.secs) + HARD_EXIT_AFTER;
    std::thread::Builder::new()
        .name("smoke-hard-exit".into())
        .spawn(move || {
            std::thread::sleep(hard);
            say!("t={:.3}s HARD EXIT after {} s", start.elapsed().as_secs_f64(), hard.as_secs());
            exit(4);
        })
        .expect("spawn hard-exit thread");
    say!(
        "=== router_smoke start ({} build): exe={} target={} secs={} monitor={} swap_every={:?} stall_after={:?} \
         stall_flows={} opts={:?} log={}",
        if cfg!(debug_assertions) { "debug" } else { "release" },
        args.exe,
        args.target,
        args.secs,
        args.monitor,
        args.swap_every,
        args.stall_after,
        args.stall_flows,
        args.opts,
        args.log.display()
    );
    let exe = args.exe.clone();
    let target = args.target;

    let all = links::enumerate(&Default::default()).unwrap_or_else(|e| die(&format!("enumerate links: {e}")));
    for l in &all {
        say!(
            "link {:<28} if={:<3} v4={:<15} v6={:?} default={} usable={}",
            l.name,
            l.if_index,
            l.v4.map(|a| a.to_string()).unwrap_or_default(),
            l.v6,
            l.is_default,
            l.usable()
        );
    }
    let Some(link) = all.iter().find(|l| l.v4 == Some(target)).cloned() else {
        die(&format!("no link has address {target}"))
    };
    if link.is_default {
        die("the target link is the default link; pick another one");
    }

    let shared = Arc::new(Shared::new(all));
    let (tx, rx) = unbounded();
    if let Err(e) = socket::spawn_listener(tx) {
        log_error!("listener: {e}");
        eprintln!("error: {e}");
        exit(1);
    }
    let router = Router::start_with(shared.clone(), args.opts).unwrap_or_else(|e| {
        log_error!("router start: {e}");
        eprintln!("error: {e}");
        exit(1)
    });
    say!("routing new {exe} connections via {} ({target}) for {}s; Ctrl+C to stop", link.name, args.secs);
    #[cfg(feature = "stall-test")]
    if let Some(after) = args.stall_after {
        use lancontrol::divert::stall;
        let mode = if args.stall_flows { stall::Mode::HoldFlows } else { stall::Mode::Park };
        stall::arm(start + after, mode);
        say!("stall armed: divert-out blocks ({mode:?}) at the first outbound packet after t={}s", after.as_secs());
    }

    let (link_tx, link_rx) = unbounded();
    let monitor = args.monitor.then(|| links::spawn_monitor(link_tx, Default::default()));
    let link_rx = if monitor.is_some() { link_rx } else { never() };

    let (stop_tx, stop_rx) = bounded::<()>(1);
    ctrlc::set_handler(move || {
        let _ = stop_tx.try_send(());
    })
    .expect("install Ctrl+C handler");

    let deadline = start + Duration::from_secs(args.secs);
    let secs_at = |at: Instant| at.saturating_duration_since(start).as_secs_f64();
    #[cfg(feature = "stall-test")]
    let mut stall_seen = false;
    let mut shut_seen = false;
    let mut next_stats = start + STATS_EVERY;
    let mut next_swap = args.swap_every.map(|d| start + d);
    let mut redirected = 0u32;
    let mut code = 0;
    loop {
        if stop_rx.try_recv().is_ok() {
            say!("Ctrl+C");
            break;
        }
        #[cfg(feature = "stall-test")]
        if !stall_seen && let Some(at) = lancontrol::divert::stall::began_at() {
            stall_seen = true;
            say!("t={:.3}s stall begins (divert-out)", secs_at(at));
        }
        if code == 0
            && let Some(why) = router.failure()
        {
            say!("t={:.3}s watchdog tripped / ROUTER FAILED OPEN: {why}", secs_at(Instant::now()));
            say!("running on until --secs: test traffic now (the stuck thread's handle stays open, shut down)");
            code = 3;
        }
        if !shut_seen && let Some((at, n)) = router.fail_open_shutdown() {
            shut_seen = true;
            say!("t={:.3}s shutdown applied: WinDivertShutdown(BOTH) on {n} handle(s)", secs_at(at));
        }
        let now = Instant::now();
        if now >= deadline {
            say!("time is up");
            break;
        }
        if now >= next_stats {
            next_stats = now + STATS_EVERY;
            say!("t={}s stats: {}", start.elapsed().as_secs(), router.take_stats());
        }
        if let Some(at) = next_swap
            && now >= at
        {
            next_swap = args.swap_every.map(|d| now + d);
            let current = shared.links.read().unwrap_or_else(|e| e.into_inner()).clone();
            let t0 = Instant::now();
            if let Some(e) = router.update_filters(&current).error {
                say!("t={}s update_filters failed: {e}", start.elapsed().as_secs());
            }
            router.reopen();
            say!("t={}s forced handle swap took {} ms", start.elapsed().as_secs(), t0.elapsed().as_millis());
        }
        while let Ok(ev) = link_rx.try_recv() {
            if let LinkEvent::Changed(list) = ev {
                say!("t={}s LinkEvent::Changed ({} links) -> update_filters", start.elapsed().as_secs(), list.len());
                if let Some(e) = router.update_filters(&list).error {
                    say!("t={}s update_filters failed: {e}", start.elapsed().as_secs());
                }
            }
        }
        let ev = match rx.recv_timeout(deadline.saturating_duration_since(now).min(Duration::from_millis(200))) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                say!("socket listener stopped");
                break;
            }
        };
        if ev.pid == 0 || ev.pid == 4 {
            continue;
        }
        let name = lancontrol::procs::exe_path(ev.pid)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        let t = ev.tuple;
        let now = Instant::now();
        // Bounded: a stalled router thread may hold the table forever.
        let Some(mut flows) = deadline::lock_within(&shared.flows, Duration::from_millis(200)) else {
            say!("flow table busy (stuck router thread?): {:?} {} -> {} not recorded", t.proto, t.local, t.remote);
            continue;
        };
        let wants = name == exe && t.local.is_ipv4();
        let rw_local = std::net::SocketAddr::new(IpAddr::V4(target), t.local.port());
        let decision = if flows.lookup_outbound(&t, now).is_some() {
            // The router gave up waiting (15 ms) and already sent it the default way.
            "LATE (kept as it is)"
        } else if wants && !flows.can_rewrite_to(&t, rw_local) {
            flows.insert(t, Route::Default, now);
            "DEFAULT (port taken on target)"
        } else if wants {
            flows.insert(t, Route::Redirect { link: link.id.clone(), rewritten_local: IpAddr::V4(target) }, now);
            redirected += 1;
            "REDIRECT"
        } else {
            flows.insert(t, Route::Default, now);
            "default"
        };
        drop(flows);
        say!(
            "{decision:<31} pid={:<6} {:<16} {:?} {} -> {}",
            ev.pid,
            if name.is_empty() { "?" } else { &name },
            t.proto,
            t.local,
            t.remote
        );
    }

    say!("final stats: {}", router.take_stats());
    router.stop();
    drop(link_rx);
    if let Some(m) = monitor
        && deadline::join_within(m, Duration::from_secs(3)).is_none()
    {
        say!("link monitor did not end; left running");
    }
    say!("=== router_smoke end: {redirected} connection(s) redirected, exit code {code}");
    exit(code);
}
