//! Prints what each program sends and receives, for some seconds (10, or the
//! first argument). Only listens. Needs administrator rights.
//! A second argument names a file to write to instead.

use lancontrol::meter::Meter;
use lancontrol::procs::ExeCache;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let seconds = args.next().and_then(|a| a.parse().ok()).unwrap_or(10);
    let mut out = String::new();
    let begun = Instant::now();
    match Meter::start() {
        Ok(meter) => {
            let _ = writeln!(out, "started in {:?}", begun.elapsed());
            std::thread::sleep(Duration::from_secs(seconds));
            let mut seen: Vec<_> = meter.take().into_iter().collect();
            seen.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
            let mut exes = ExeCache::new();
            for (s, bytes) in seen {
                let exe = exes.get(s.pid).map_or_else(|| format!("process {}", s.pid), |p| p.display().to_string());
                let _ = writeln!(out, "{bytes:>10} {:?} {} - {} {exe}", s.proto, s.ends[0], s.ends[1]);
            }
            let begun = Instant::now();
            drop(meter);
            let _ = writeln!(out, "stopped in {:?}", begun.elapsed());
        }
        Err(e) => out = format!("could not start: {e}\n"),
    }
    match args.next() {
        Some(file) => std::fs::write(file, out).expect("write"),
        None => print!("{out}"),
    }
}
