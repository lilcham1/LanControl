use super::*;
use crate::links::LinkKind;
use std::cell::RefCell;
use std::rc::Rc;

/// A PC with Ethernet (1, the default) and a phone (2).
#[derive(Default)]
struct Pc {
    routes: Vec<Route>,
    conns: Vec<Conn>,
    closed: Vec<Conn>,
    refuse: Vec<IpAddr>,
    /// What the file of routes said at each change.
    file: PathBuf,
    written_first: bool,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<Pc>>);

const STEAM: u32 = 10;
const BROWSER: u32 = 11;
const GAME: u32 = 12;
const LOADER: u32 = 13;

impl Net for Fake {
    fn routes(&self) -> Result<Vec<Route>, String> {
        Ok(self.0.borrow().routes.clone())
    }
    fn add(&mut self, route: &Route) -> Result<(), String> {
        let mut pc = self.0.borrow_mut();
        let text = std::fs::read_to_string(&pc.file).unwrap_or_default();
        pc.written_first &= text.lines().any(|l| Route::from_line(l) == Some(*route));
        if pc.refuse.contains(&route.dest) {
            return Err("refused".into());
        }
        assert!(!pc.routes.contains(route), "made twice: {route:?}");
        pc.routes.push(*route);
        Ok(())
    }
    fn remove(&mut self, route: &Route) -> Result<(), String> {
        self.0.borrow_mut().routes.retain(|r| r != route);
        Ok(())
    }
    fn connections(&self) -> Vec<Conn> {
        self.0.borrow().conns.clone()
    }
    fn program(&mut self, pid: u32) -> Option<PathBuf> {
        let name = match pid {
            STEAM => r"C:\steam\steam.exe",
            BROWSER => r"C:\b\browser.exe",
            GAME => r"C:\g\game.exe",
            LOADER => r"C:\l\loader.exe",
            _ => return None,
        };
        Some(name.into())
    }
    fn close(&mut self, conn: &Conn) -> bool {
        self.0.borrow_mut().closed.push(*conn);
        true
    }
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn route(dest: &str, prefix: u8, if_index: u32, gateway: &str) -> Route {
    Route { dest: ip(dest), prefix, if_index, gateway: ip(gateway) }
}

fn id(s: &str) -> LinkId {
    LinkId(s.into())
}

fn link(name: &str, if_index: u32, v4: &str, is_default: bool) -> Link {
    Link {
        id: id(name),
        name: name.into(),
        kind: LinkKind::Ethernet,
        if_index,
        v4: Some(v4.parse().unwrap()),
        v4_prefix: 24,
        v6: None,
        v6_other: Vec::new(),
        has_gateway: true,
        up: true,
        is_default,
    }
}

fn links() -> Vec<Link> {
    vec![link("eth", 1, "192.168.1.5", true), link("phone", 2, "172.20.10.3", false)]
}

const ETH_GW: &str = "192.168.1.1";
const PHONE_GW: &str = "172.20.10.1";
const SERVER: &str = "93.184.1.1";

fn config(main: Option<&str>, rules: Vec<Rule>) -> Config {
    Config { anticheat_mode: true, main_link: main.map(id), rules, ..Default::default() }
}

fn steam_to(link: &str) -> Rule {
    Rule::new(r"C:\steam\steam.exe", Target::Link(id(link)))
}

fn conn(pid: u32, local: &str, remote: &str) -> Conn {
    let addr = |s: &str, port| SocketAddr::new(ip(s), port);
    Conn { local: addr(local, 50_000 + pid as u16), remote: addr(remote, 443), pid, open: true }
}

struct Test {
    pc: Rc<RefCell<Pc>>,
    direct: Direct<Fake>,
    now: Instant,
    _dir: tempfile::TempDir,
}

fn test() -> Test {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("routes.txt");
    let routes = vec![
        route("0.0.0.0", 0, 1, ETH_GW),
        route("0.0.0.0", 0, 2, PHONE_GW),
        route("192.168.1.0", 24, 1, "0.0.0.0"),
        route("172.20.10.0", 28, 2, "0.0.0.0"),
        route("224.0.0.0", 4, 1, "0.0.0.0"),
    ];
    let pc = Rc::new(RefCell::new(Pc { routes, file: file.clone(), written_first: true, ..Default::default() }));
    Test { direct: Direct::new(Fake(pc.clone()), file), pc, now: Instant::now(), _dir: dir }
}

impl Test {
    fn update(&mut self, config: &Config) -> Result<(), String> {
        self.direct.update(config, &links(), self.now)
    }
    fn poll(&mut self, conns: &[Conn]) {
        self.pc.borrow_mut().conns = conns.to_vec();
        self.now += POLL_EVERY;
        self.direct.poll(self.now);
    }
    /// The routes that this module made.
    fn made(&self) -> Vec<Route> {
        let mut out = self.pc.borrow().routes[5..].to_vec();
        out.sort_by_key(|r| (r.prefix, r.dest));
        out
    }
}

fn phone_is_main() -> Vec<Route> {
    vec![route("0.0.0.0", 1, 2, PHONE_GW), route("128.0.0.0", 1, 2, PHONE_GW)]
}

#[test]
fn the_chosen_connection_gets_all_addresses_until_the_end() {
    let mut t = test();
    t.update(&config(None, Vec::new())).unwrap();
    assert_eq!(t.made(), [], "Windows' default stays");
    t.update(&config(Some("phone"), Vec::new())).unwrap();
    assert_eq!(t.made(), phone_is_main());
    t.update(&config(Some("phone"), Vec::new())).unwrap();
    assert_eq!(t.made(), phone_is_main(), "not made twice");
    t.update(&config(Some("eth"), Vec::new())).unwrap();
    assert!(t.made().iter().all(|r| r.if_index == 1) && t.made().len() == 2);
    assert!(t.pc.borrow().written_first && t.pc.borrow().file.exists());
    let Test { pc, direct, .. } = t;
    drop(direct);
    assert_eq!(pc.borrow().routes.len(), 5, "all is as it was");
    assert!(!pc.borrow().file.exists());
}

#[test]
fn a_main_connection_that_goes_and_comes_back() {
    let mut t = test();
    let cfg = config(Some("phone"), vec![steam_to("eth")]);
    t.update(&cfg).unwrap();
    // Windows drops the routes of an adapter that is gone.
    t.pc.borrow_mut().routes.retain(|r| r.if_index != 2);
    let mut without = links();
    without[1].up = false;
    t.direct.update(&cfg, &without, t.now).unwrap();
    assert!(t.pc.borrow().routes.iter().all(|r| r.prefix != 1));
    t.pc.borrow_mut().routes.extend([route("0.0.0.0", 0, 2, PHONE_GW)]);
    t.update(&cfg).unwrap();
    assert_eq!(t.pc.borrow().routes.iter().filter(|r| r.prefix == 1).count(), 2);
}

#[test]
fn a_vpn_is_left_alone() {
    let mut t = test();
    t.update(&config(Some("phone"), Vec::new())).unwrap();
    t.pc.borrow_mut().routes.push(route("0.0.0.0", 1, 9, "10.2.0.1"));
    let e = t.update(&config(Some("phone"), Vec::new())).unwrap_err();
    assert!(e.contains("VPN"), "{e}");
    assert_eq!(t.made(), [route("0.0.0.0", 1, 9, "10.2.0.1")], "ours are gone");
}

#[test]
fn half_of_a_main_connection_is_none() {
    let mut t = test();
    t.pc.borrow_mut().refuse = vec![ip("128.0.0.0")];
    assert!(t.update(&config(Some("phone"), Vec::new())).is_err());
    assert_eq!(t.made(), []);
}

#[test]
fn a_server_of_a_rule_is_moved_and_kept_a_while() {
    let mut t = test();
    t.update(&config(Some("phone"), vec![steam_to("eth")])).unwrap();
    t.poll(&[conn(STEAM, "172.20.10.3", SERVER), conn(BROWSER, "172.20.10.3", "1.2.3.4")]);
    let moved = route(SERVER, 32, 1, ETH_GW);
    assert_eq!(t.made(), [phone_is_main(), vec![moved]].concat());
    assert!(t.pc.borrow().written_first);
    t.poll(&[]);
    assert!(t.made().contains(&moved), "for its next connection");
    t.now += KEEP;
    t.poll(&[]);
    assert_eq!(t.made(), phone_is_main());
}

#[test]
fn a_rule_that_goes_takes_its_routes_along() {
    for rules in [Vec::new(), vec![Rule { paused: true, ..steam_to("eth") }], vec![steam_to("phone")]] {
        let mut t = test();
        t.update(&config(Some("phone"), vec![steam_to("eth")])).unwrap();
        t.poll(&[conn(STEAM, "172.20.10.3", SERVER)]);
        assert_eq!(t.made().len(), 3);
        t.update(&config(Some("phone"), rules)).unwrap();
        assert_eq!(t.made(), phone_is_main());
    }
}

#[test]
fn a_server_that_others_use_too_stays_on_the_main_connection() {
    let mut t = test();
    t.update(&config(Some("phone"), vec![steam_to("eth")])).unwrap();
    let steam = conn(STEAM, "172.20.10.3", SERVER);
    for other in [BROWSER, GAME, 99] {
        t.poll(&[steam]);
        assert_eq!(t.made().len(), 3);
        t.poll(&[steam, conn(other, "172.20.10.3", SERVER)]);
        assert_eq!(t.made(), phone_is_main(), "{other}");
    }
}

#[test]
fn what_needs_no_route_gets_none() {
    let mut t = test();
    t.pc.borrow_mut().routes.push(route("10.8.0.0", 16, 9, "10.8.0.1"));
    let paused = Rule { paused: true, ..Rule::new(r"C:\l\loader.exe", Target::Link(id("eth"))) };
    let to_main = Rule::new(r"C:\g\game.exe", Target::Link(id("phone")));
    let gone = Rule::new(r"C:\b\browser.exe", Target::Link(id("gone")));
    t.update(&config(Some("phone"), vec![steam_to("eth"), paused, to_main, gone])).unwrap();
    let before = t.made().len();
    let mut conns: Vec<Conn> = ["192.168.1.40", "172.20.10.1", "127.0.0.1", "169.254.3.3", "224.0.0.9", "10.8.4.4", "2001:db8::1"]
        .map(|server| conn(STEAM, "172.20.10.3", server))
        .into();
    conns.extend([LOADER, GAME, BROWSER].map(|pid| conn(pid, "172.20.10.3", &format!("9.9.9.{pid}"))));
    t.poll(&conns);
    assert_eq!(t.made().len(), before, "{:?}", t.made());
    t.poll(&[conn(STEAM, "172.20.10.3", "10.1.2.3")]);
    assert!(t.made().contains(&route("10.1.2.3", 32, 1, ETH_GW)), "a provider's own server is not at home");
}

#[test]
fn programs_with_a_rule_are_taken_off_the_wrong_connection_once() {
    let mut t = test();
    let loader = Rule::new(r"C:\l\loader.exe", Target::Link(id("eth")));
    t.update(&config(Some("phone"), vec![steam_to("eth"), loader])).unwrap();
    let wrong = conn(STEAM, "172.20.10.3", SERVER);
    let right = Conn { local: "192.168.1.5:50100".parse().unwrap(), ..wrong };
    let chat = Conn { remote: format!("{SERVER}:27017").parse().unwrap(), ..wrong };
    let opening = Conn { local: "172.20.10.3:50101".parse().unwrap(), open: false, ..wrong };
    let loader = conn(LOADER, "172.20.10.3", "8.7.6.5");
    let all = [wrong, right, chat, opening, loader, conn(BROWSER, "172.20.10.3", "8.7.6.6")];
    t.poll(&all);
    t.poll(&all);
    assert_eq!(t.pc.borrow().closed, [wrong, chat, loader]);
}

#[test]
fn a_combined_rule_spreads_servers() {
    let mut t = test();
    let links = vec![id("eth"), id("gone"), id("phone")];
    let both = Rule::new(r"C:\steam\steam.exe", Target::Combined { links, sticky_by_destination: true });
    t.update(&config(Some("phone"), vec![both])).unwrap();
    let conns: Vec<Conn> = (0..10).map(|i| conn(STEAM, "172.20.10.3", &format!("9.9.9.{i}"))).collect();
    t.poll(&conns);
    assert_eq!(t.made().len(), 2 + 5);
}

#[test]
fn a_refused_route_is_tried_again_later() {
    let mut t = test();
    t.update(&config(Some("phone"), vec![steam_to("eth")])).unwrap();
    t.pc.borrow_mut().refuse = vec![ip(SERVER)];
    let steam = [conn(STEAM, "172.20.10.3", SERVER)];
    t.poll(&steam);
    t.pc.borrow_mut().refuse.clear();
    t.poll(&steam);
    assert_eq!(t.made(), phone_is_main());
    t.now += RETRY;
    t.poll(&steam);
    assert_eq!(t.made().len(), 3);
}

#[test]
fn there_is_a_limit_to_the_servers() {
    let mut t = test();
    t.update(&config(Some("phone"), vec![steam_to("eth")])).unwrap();
    let conns: Vec<Conn> =
        (0..MAX_SERVERS + 50).map(|i| conn(STEAM, "172.20.10.3", &format!("9.9.{}.{}", i / 250, i % 250))).collect();
    t.poll(&conns);
    assert_eq!(t.made().len(), 2 + MAX_SERVERS);
}

#[test]
fn what_a_crash_left_is_removed_at_the_next_start() {
    let mut t = test();
    t.update(&config(Some("phone"), vec![steam_to("eth")])).unwrap();
    t.poll(&[conn(STEAM, "172.20.10.3", SERVER)]);
    let file = t.pc.borrow().file.clone();
    let mut text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), 3);
    // Not routes of this module: never touched.
    text += "1 0.0.0.0 0 192.168.1.1\n1 192.168.1.0 24 0.0.0.0\nrubbish\n";
    std::mem::forget(t.direct);
    std::fs::write(&file, text).unwrap();
    remove_leftovers(&mut Fake(t.pc.clone()), &file);
    assert_eq!(t.pc.borrow().routes.len(), 5);
    assert!(!file.exists());
    remove_leftovers(&mut Fake(t.pc.clone()), &file);
}

#[test]
fn lines_of_the_file_are_read_back() {
    for r in [route("1.2.3.4", 32, 7, "10.0.0.1"), route("8000::", 1, 7, "fe80::1"), route("2001:db8::1", 128, 7, "fe80::1")] {
        assert_eq!(Route::from_line(&r.to_line()), Some(r));
    }
    assert!(Route::from_line("7 1.2.3.4 32 fe80::1").is_none() && Route::from_line("").is_none());
}

#[test]
fn prefixes_cover_what_they_should() {
    assert!(route("0.0.0.0", 0, 1, ETH_GW).covers(ip("200.1.1.1")));
    assert!(route("::", 0, 1, "fe80::1").covers(ip("2001::1")));
    assert!(!route("0.0.0.0", 0, 1, ETH_GW).covers(ip("2001::1")));
    let net = route("192.168.1.0", 24, 1, "0.0.0.0");
    assert!(net.covers(ip("192.168.1.255")) && !net.covers(ip("192.168.2.0")));
    assert!(route(SERVER, 32, 1, ETH_GW).covers(ip(SERVER)) && !route(SERVER, 32, 1, ETH_GW).covers(ip("93.184.1.2")));
}

#[test]
fn rows_of_the_tcp_table_are_read() {
    let word = |b: [u8; 4]| u32::from_ne_bytes(b);
    let port = |p: u16| u32::from(p.to_be());
    let v4 = [5, word([10, 0, 0, 2]), port(50_000), word([1, 2, 3, 4]), port(443), 77];
    let got = sys::conn_v4(&v4).unwrap();
    assert_eq!((got.local, got.remote), ("10.0.0.2:50000".parse().unwrap(), "1.2.3.4:443".parse().unwrap()));
    assert!(got.pid == 77 && got.open);
    assert!(sys::conn_v4(&[2, 0, 0, 0, 0, 1]).is_none(), "listening");
    assert!(!sys::conn_v4(&[3, 0, 0, 0, 0, 1]).unwrap().open);
    let mut v6 = [0u32; 14];
    (v6[3], v6[5], v6[12], v6[13]) = (word([0, 0, 0, 1]), port(80), 5, 9);
    (v6[6], v6[9], v6[11]) = (word([0x20, 1, 0xd, 0xb8]), word([0, 0, 0, 2]), port(443));
    let got = sys::conn_v6(&v6).unwrap();
    assert_eq!((got.local, got.remote), ("[::1]:80".parse().unwrap(), "[2001:db8::2]:443".parse().unwrap()));
    assert_eq!(got.pid, 9);
}

#[test]
fn rows_of_the_udp_table_are_read() {
    let port = |p: u16| u32::from(p.to_be());
    let v4 = [u32::from_ne_bytes([10, 0, 0, 2]), port(27_015), 77];
    assert_eq!(sys::udp_v4(&v4), ("10.0.0.2:27015".parse().unwrap(), 77));
    assert_eq!(sys::udp_v6(&[0, 0, 0, 0, 0, port(27_015), 9]), ("[::]:27015".parse().unwrap(), 9));
}

/// Reads this PC's own table and connections, and changes nothing.
#[test]
fn windows_tells_its_routes_and_connections() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let mut pc = Windows::default();
    let conns = pc.connections();
    let mine = conns.iter().find(|c| c.local == client.local_addr().unwrap()).expect("our own connection");
    assert!(mine.open && mine.remote == listener.local_addr().unwrap() && mine.pid == std::process::id());
    assert_eq!(pc.program(mine.pid).unwrap().file_name(), std::env::current_exe().unwrap().file_name());
    assert!(pc.routes().unwrap().iter().any(|r| r.covers(ip("127.0.0.1"))));
}

#[test]
fn a_server_in_the_providers_network_is_not_sought_over_the_phone() {
    let mut t = test();
    t.update(&config(None, vec![steam_to("phone")])).unwrap();
    t.poll(&[conn(STEAM, "192.168.1.5", "10.1.2.3"), conn(STEAM, "192.168.1.5", SERVER)]);
    assert_eq!(t.made(), [route(SERVER, 32, 2, PHONE_GW)]);
}
