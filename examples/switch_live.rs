//! Switches its own running UDP flow between the default connection and
//! another one with the real engine, and says what the other side saw.
//! Usage: switch_live <result file> <STUN server IPv4:port>
//!
//! Sends a STUN request every 25 ms (about 200 KB in all): each answer tells
//! the address it came from. LanControl must not run. Needs administrator
//! rights. Ends by itself after 27 s, and after 40 s whatever happens.

use crossbeam_channel::unbounded;
use lancontrol::config::{Config, Rule, Target};
use lancontrol::engine::{Command, Engine, UiEvent};
use lancontrol::{links, logging};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

/// The number of the request and the public address in the answer.
fn answer(b: &[u8]) -> Option<(u32, [u8; 6])> {
    let id = u32::from_be_bytes(b.get(8..12)?.try_into().ok()?);
    let mut at = 20;
    while let Some(head) = b.get(at..at + 4) {
        let (kind, len) = (u16::from_be_bytes([head[0], head[1]]), usize::from(u16::from_be_bytes([head[2], head[3]])));
        if kind == 0x20 {
            return Some((id, b.get(at + 6..at + 12)?.try_into().ok()?));
        }
        at += 4 + len.next_multiple_of(4);
    }
    None
}

fn run(server: SocketAddr) -> Result<String, String> {
    let all = links::enumerate(&Default::default()).map_err(|e| e.to_string())?;
    let home = all.iter().find(|l| l.is_default && l.usable()).ok_or("no default connection")?.id.clone();
    let other = all.iter().find(|l| !l.is_default && l.usable() && l.v4.is_some()).ok_or("no second connection")?.id.clone();
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let rule = |to: &links::LinkId| Config { rules: vec![Rule::new(exe.clone(), Target::Link(to.clone()))], ..Default::default() };

    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    let (ui_tx, ui_rx) = unbounded();
    let engine = Engine::spawn(rule(&home), ui_tx);

    let begun = Instant::now();
    let plan = [(5, "to the other", &other), (10, "back", &home), (15, "to the other", &other), (20, "back", &home)];
    let mut next = 0;
    let mut sent: Vec<Instant> = Vec::new();
    let mut got: HashMap<u32, (Instant, [u8; 6])> = HashMap::new();
    let mut switches = vec![(begun, "start")];
    let mut out = String::new();
    while begun.elapsed() < Duration::from_secs(26) {
        if let Some((at, what, to)) = plan.get(next)
            && begun.elapsed() >= Duration::from_secs(*at)
        {
            next += 1;
            switches.push((Instant::now(), what));
            let _ = engine.cmd_tx.send(Command::SetConfig(rule(to)));
        }
        if sent.last().is_none_or(|t| t.elapsed() >= Duration::from_millis(25)) && begun.elapsed() < Duration::from_secs(25) {
            let mut p = [0u8; 20];
            p[1] = 1;
            p[4..8].copy_from_slice(&COOKIE);
            p[8..12].copy_from_slice(&(sent.len() as u32).to_be_bytes());
            sent.push(Instant::now());
            let _ = socket.send_to(&p, server);
        }
        let mut b = [0u8; 1500];
        while let Ok((n, _)) = socket.recv_from(&mut b) {
            if let Some((id, from)) = answer(&b[..n]) {
                got.entry(id).or_insert((Instant::now(), from));
            }
        }
        while let Ok(e) = ui_rx.try_recv() {
            if let UiEvent::Notice(t) | UiEvent::Error(t) = e {
                let _ = writeln!(out, "  the user is told: {t}");
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let stopped = engine.quit_within(Duration::from_secs(5));

    // Addresses are private: only which are the same is told.
    let mut names: Vec<[u8; 6]> = Vec::new();
    let mut name = |a: [u8; 6]| {
        let i = names.iter().position(|n| *n == a).unwrap_or_else(|| {
            names.push(a);
            names.len() - 1
        });
        char::from(b'A' + i as u8)
    };
    for (n, (from, what)) in switches.iter().enumerate() {
        let to = switches.get(n + 1).map_or(begun + Duration::from_secs(26), |s| s.0);
        let ids: Vec<u32> = (0..sent.len() as u32).filter(|i| (*from..to).contains(&sent[*i as usize])).collect();
        let mut seen: Vec<(char, usize)> = Vec::new();
        let mut rtts: Vec<u128> = Vec::new();
        for id in &ids {
            let Some((at, address)) = got.get(id) else { continue };
            rtts.push((*at - sent[*id as usize]).as_millis());
            let c = name(*address);
            match seen.last_mut() {
                Some((last, n)) if *last == c => *n += 1,
                _ => seen.push((c, 1)),
            }
        }
        let mut times: Vec<Instant> = got.values().map(|g| g.0).filter(|t| (*from..to).contains(t)).collect();
        times.sort();
        let gap = times.windows(2).map(|w| (w[1] - w[0]).as_millis()).max().unwrap_or(0);
        rtts.sort_unstable();
        let _ = writeln!(
            out,
            "{what:<13} sent {:>3}  lost {:>3}  median {:>3} ms  longest silence {gap:>4} ms  the server saw {seen:?}",
            ids.len(),
            ids.len() - rtts.len(),
            rtts.get(rtts.len() / 2).copied().unwrap_or(0)
        );
    }
    let _ = writeln!(out, "engine stopped: {stopped}");
    Ok(out)
}

fn main() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(40));
        std::process::exit(4);
    });
    let mut args = std::env::args().skip(1);
    let file = PathBuf::from(args.next().expect("result file"));
    let server: SocketAddr = args.next().and_then(|a| a.parse().ok()).expect("server address");
    logging::init(Path::new(&file.with_extension("log")));
    let result = run(server).unwrap_or_else(|e| format!("could not run: {e}\n"));
    std::fs::write(&file, result).expect("write");
}
