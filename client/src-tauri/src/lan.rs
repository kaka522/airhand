//! 局域网直连：不用公网中转，也不用别的机器上手工装的中转。
//!
//! 同一个网段里的两台 Airhand，只要各自把原来的中转连不上（断网、或者中转的机器关机了），
//! 就会自己选一台当中转（网段里 IP 最小的一台），把 `airhand-server.exe`（和客户端一起安装）在本机跑起来，
//! 并且每 2 秒在网段里广播一条"我在这里"：
//!
//! ```text
//! AIRHAND-LAN 1 HELLO <自己的 IP> <中转地址 host:port|-> <证书指纹> <名称的 base64> <控制码|->
//! ```
//!
//! 控制端这边收到广播，就知道"附近的电脑"叫什么、控制码是多少、该连哪个中转（见 [`peers`]），
//! 不需要用户手输控制码，也不需要事先知道谁开了中转。
//!
//! 环境变量：
//!
//! * `AIRHAND_LAN`：`auto`（默认，连不上原来的中转 30 秒之后走局域网）/ `on`（一直走局域网）/ `off`（关掉这个功能）
//! * `AIRHAND_LAN_PORT`：本机当中转时监听的 UDP 端口，默认 4533
//! * `AIRHAND_LAN_DISCOVERY`：广播用的 UDP 端口，默认 4534

use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::status::StatusHub;

/// 局域网自己记一份日志（`lan/log.txt`）：服务里的被控端只有 stderr，出问题时看不到
fn note(msg: &str) {
    let Some(dir) = data_dir() else { return };
    let path = dir.join("log.txt");
    // 太大就清空，别无限长
    if std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{now} {msg}");
    }
}

fn base64_encode(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(s)
}

const MAGIC: &str = "AIRHAND-LAN";
const VERSION: &str = "1";
const HELLO: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_secs(3);
/// 多久没再收到某台的广播，就当它已经下线
const PEER_TTL: Duration = Duration::from_secs(12);
/// 连不上原来的中转多久之后改走局域网
const OFFLINE_AFTER: Duration = Duration::from_secs(30);

/// 局域网里的一台电脑（控制台的"附近的电脑"里显示）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Peer {
    /// 这台的 IP（用来选谁当中转，也用来去重）
    pub ip: String,
    /// 它用的中转 `host:port`（直接连 127.0.0.1 的那种也在这里，地址是本机的就当"我自己开的中转"）
    pub relay: String,
    /// 中转的证书指纹（64 位小写十六进制），空的是不校验
    pub fingerprint: String,
    /// 设备名
    pub name: String,
    /// 它的控制码
    pub code: Option<u32>,
    /// 是不是本机自己的广播
    pub mine: bool,
}

#[derive(Debug, Default)]
struct State {
    /// 最近一次收到的广播（不含本机）
    peers: Vec<Peer>,
    /// 本机跑起来的中转子进程
    relay: Option<Child>,
    /// 本机中转的地址（`192.168.x.x:4533`）和证书指纹
    relay_addr: Option<String>,
    relay_fp: String,
    /// 现在用的是不是局域网中转
    lan: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(State::default))
}

fn env_str(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn relay_port() -> u16 {
    env_str("AIRHAND_LAN_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(4533)
}

fn discovery_port() -> u16 {
    env_str("AIRHAND_LAN_DISCOVERY")
        .and_then(|v| v.parse().ok())
        .unwrap_or(4534)
}

/// 局域网发现开着吗：环境变量优先，其次是托盘菜单里的开关（配置文件里的 `lan`）。
/// 默认是关的——用户点了"发现局域网"才开，不点就老老实实连配置里的中转
fn lan_enabled() -> bool {
    match env_str("AIRHAND_LAN").map(|v| v.to_ascii_lowercase()).as_deref() {
        Some("off") | Some("0") | Some("false") | Some("no") => false,
        Some(_) => true,
        None => crate::config::lan_enabled(),
    }
}

/// `on`：不管原来的中转通不通都走局域网
fn always_lan() -> bool {
    matches!(
        env_str("AIRHAND_LAN").map(|v| v.to_ascii_lowercase()).as_deref(),
        Some("on") | Some("1") | Some("true") | Some("yes") | Some("always") | Some("lan")
    )
}

/// 配置文件所在的目录（证书、日志、附近的电脑都放这里）
fn data_dir() -> Option<PathBuf> {
    let dir = crate::config::path()?.parent()?.to_path_buf();
    let dir = dir.join("lan");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn!("can't create {}: {e}", dir.display());
        return None;
    }
    Some(dir)
}

/// 本机的局域网地址：按默认路由挑一个（不需要真的发出去，断网时也拿得到）
fn local_ipv4() -> Option<Ipv4Addr> {
    for probe in ["8.8.8.8:53", "10.255.255.255:53", "192.168.255.255:53"] {
        let Ok(sock) = UdpSocket::bind(("0.0.0.0", 0)) else {
            continue;
        };
        if sock.connect(probe).is_err() {
            continue;
        }
        if let Ok(SocketAddr::V4(a)) = sock.local_addr() {
            if !a.ip().is_unspecified() && !a.ip().is_loopback() {
                return Some(*a.ip());
            }
        }
    }
    None
}

/// 广播地址：255.255.255.255 加上按 /24 猜的网段广播地址（有的网络只放行后者）
fn broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut out = vec![SocketAddr::from((Ipv4Addr::BROADCAST, port))];
    if let Some(ip) = local_ipv4() {
        let o = ip.octets();
        out.push(SocketAddr::from((Ipv4Addr::new(o[0], o[1], o[2], 255), port)));
    }
    out
}

fn send_to_all(sock: &UdpSocket, msg: &[u8]) {
    for to in broadcast_targets(discovery_port()) {
        let _ = sock.send_to(msg, to);
    }
}


/// 从服务端日志里找 `Certificate SHA-256 fingerprint: <64 位十六进制>`
fn parse_fingerprint(log: &str) -> Option<String> {
    for line in log.lines() {
        let Some((_, rest)) = line.split_once("fingerprint:") else {
            continue;
        };
        let fp: String = rest
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if fp.len() == 64 {
            return Some(fp.to_ascii_lowercase());
        }
    }
    None
}

/// 本机中继的指纹：中继不是这个进程起的（另一个实例起的）也能从 relay.log 里读到
fn local_relay_fp() -> Option<String> {
    let dir = data_dir()?;
    let text = std::fs::read_to_string(dir.join("relay.log")).ok()?;
    parse_fingerprint(&text)
}

/// 控制码以配置文件为准：中转重新分配过控制码之后，进程里记住的旧码就过期了，
/// 广播里要是带着旧码，对面点"附近的电脑"一定会被中转拒绝（控制码不存在）。
fn live_code(fallback: Option<u32>) -> Option<u32> {
    let Some(path) = crate::config::path() else {
        return fallback;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return fallback;
    };
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("code = ") {
            if let Ok(c) = rest.trim().parse::<u32>() {
                if c != 0 {
                    return Some(c);
                }
            }
        }
    }
    fallback
}

/// 局域网地址（私有网段或本机回环）
fn is_lan_addr(addr: &str) -> bool {
    addr.rsplit_once(':')
        .and_then(|(host, _)| host.parse::<Ipv4Addr>().ok())
        .is_some_and(|v4| v4.is_private() || v4.is_loopback())
}

/// 和客户端装在一起的 `airhand-server.exe`
fn server_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join("airhand-server.exe"),
        dir.join("resources").join("airhand-server.exe"),
        dir.join("airhand-server"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

/// 在后台把本机的中转跑起来，返回它的证书指纹。已经在跑就直接返回
fn start_relay() -> Option<String> {
    let (running, fp) = state(|s| (s.relay.is_some(), s.relay_fp.clone()));
    if running && !fp.is_empty() {
        return Some(fp);
    }
    let port = relay_port();
    // 端口已经有人占着（另一个实例、或者手工跑的）：直接用，指纹从日志里读
    let dir = data_dir()?;
    let log_path = dir.join("relay.log");
    let exe = server_exe()?;
    // 端口被占着时子进程起不来，会自己退出；先清掉上一次的日志，免得读到旧指纹
    let _ = std::fs::write(&log_path, b"");
    let log = std::fs::File::create(&log_path).ok()?;
    let log2 = log.try_clone().ok()?;
    let mut cmd = Command::new(&exe);
    cmd.env("AIRHAND_LISTEN", format!("0.0.0.0:{port}"))
        .env("AIRHAND_CERT", dir.join("cert.pem"))
        .env("AIRHAND_KEY", dir.join("key.pem"))
        .env("AIRHAND_DB", dir.join("airhand.db"))
        .env("AIRHAND_CERT_NAMES", "airhand,localhost")
        .env("RUST_LOG", "info")
        // 局域网中转不让别的机器知道密码：同一个网段里能收到广播的才会用
        .env_remove("AIRHAND_RELAY_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：不要弹出控制台窗口
        cmd.creation_flags(0x0800_0000);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!("can't start the LAN relay ({}): {e}", exe.display());
            return None;
        }
    };
    state(|s| s.relay = Some(child));
    // 等它打印指纹（证书第一次生成、或者在检查端口，通常 1 秒内）
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if let Some(fp) = parse_fingerprint(&text) {
            state(|s| s.relay_fp = fp.clone());
            info!(port, %fp, "LAN relay started");
            return Some(fp);
        }
        // 程序退出了（端口被占、没有权限）：不用再等
        let dead = state(|s| match s.relay.as_mut() {
            Some(c) => !matches!(c.try_wait(), Ok(None)),
            None => true,
        });
        if dead {
            warn!("the LAN relay exited, see {}", log_path.display());
            return None;
        }
    }
    warn!("the LAN relay didn't print its fingerprint in time");
    None
}

fn parse_beacon(text: &str, from: SocketAddr) -> Option<Peer> {
    let mut it = text.split_whitespace();
    if it.next()? != MAGIC || it.next()? != VERSION || it.next()? != "HELLO" {
        return None;
    }
    let ip = it.next()?.to_string();
    let relay = it.next()?.to_string();
    let fingerprint = it.next().unwrap_or("-").to_string();
    let name = it.next().unwrap_or("");
    let code = it.next().and_then(|c| c.parse().ok());
    let name = String::from_utf8(base64_decode(name).ok()?).ok()?;
    // 广播里写的 IP 可能是别人冒用的：以包的来源地址为准（同一网段里可信）
    let ip = match from.ip() {
        IpAddr::V4(v4) if v4.is_loopback() => ip,
        IpAddr::V4(v4) => v4.to_string(),
        _ => ip,
    };
    let relay = if relay == "-" { String::new() } else { relay };
    let fingerprint = if fingerprint == "-" { String::new() } else { fingerprint };
    Some(Peer {
        ip,
        relay,
        fingerprint,
        name,
        code,
        mine: false,
    })
}

/// 听一轮广播（不阻塞太久）：返回这一轮听到的别的电脑
fn listen(how_long: Duration) -> Vec<Peer> {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", discovery_port())) else {
        return Vec::new();
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
    let deadline = Instant::now() + how_long;
    let mut out: Vec<Peer> = Vec::new();
    let mut buf = [0u8; 1024];
    while Instant::now() < deadline {
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&buf[..n]) else {
            continue;
        };
        let Some(p) = parse_beacon(text, from) else {
            continue;
        };
        if out.iter().all(|q| q.ip != p.ip) {
            out.push(p);
        }
    }
    out
}

fn beacon(ip: Ipv4Addr, relay_addr: &str, fp: &str, name: &str, code: Option<u32>) -> String {
    let name = base64_encode(name.as_bytes());
    let relay = if relay_addr.is_empty() { "-" } else { relay_addr };
    let fp = if fp.is_empty() { "-" } else { fp };
    match code {
        Some(c) => format!("{MAGIC} {VERSION} HELLO {ip} {relay} {fp} {name} {c}"),
        None => format!("{MAGIC} {VERSION} HELLO {ip} {relay} {fp} {name} -"),
    }
}

/// 附近的电脑（控制端的"附近的电脑"里显示）。本机自己的不算
#[allow(dead_code)]
pub fn peers() -> Vec<Peer> {
    state(|s| s.peers.clone())
}

/// 现在的局域网状态，给界面显示
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanStatus {
    /// 现在是不是走的局域网中转
    pub on: bool,
    /// 本机中转的地址（本机没当中转时为空）
    pub relay: String,
    /// 附近的电脑
    pub peers: Vec<Peer>,
}

pub fn status() -> LanStatus {
    state(|s| LanStatus {
        on: s.lan,
        relay: s.relay_addr.clone().unwrap_or_default(),
        peers: s.peers.clone(),
    })
}

/// 把"附近的电脑"写进 `lan-peers.json`：控制台（可能运行在另一个进程里）读它
fn save_peers(peers: &[Peer]) {
    let Some(dir) = data_dir() else { return };
    let Ok(text) = serde_json::to_string_pretty(peers) else {
        return;
    };
    let _ = std::fs::write(dir.join("lan-peers.json"), text);
}

fn load_peers() -> Vec<Peer> {
    let Some(dir) = data_dir() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(dir.join("lan-peers.json")) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// 防火墙放行：局域网中转和广播都是 UDP，Windows 默认不会放行程序没声明过的端口（服务跑在 SYSTEM 下，加规则不用提权）
#[cfg(windows)]
fn ensure_firewall() {
    let exe = std::env::current_exe().ok();
    for (name, path) in [
        ("Airhand (LAN relay)", exe.as_ref().map(|p| p.display().to_string())),
        (
            "Airhand (LAN relay server)",
            server_exe().map(|p| p.display().to_string()),
        ),
    ] {
        let Some(path) = path else { continue };
        let _ = Command::new("netsh")
            .args([
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={name}"),
                "dir=in",
                "action=allow",
                &format!("program={path}"),
                "enable=yes",
                "profile=any",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(windows))]
fn ensure_firewall() {}

/// 启动（被控端启动时调用一次）：后台盯着中转通不通，断了就改走局域网。
/// 这里不判断开关：托盘里随时可以打开/关掉"发现局域网"，后台线程一直活着按开关办事
pub fn start(hub: StatusHub) {
    ensure_firewall();
    std::thread::spawn(move || watch(hub));
}

fn watch(hub: StatusHub) {
    let Some(ip) = local_ipv4() else {
        info!("no LAN address, LAN mode is idle");
        return;
    };
    info!(%ip, "LAN mode ready (relay port {})", relay_port());
    note(&format!("start ip={ip} port={}", relay_port()));
    let mut subscribe = hub.subscribe();
    let mut offline_since: Option<Instant> = None;
    // 一开始听一会儿，知道这个网段里还有谁（开关关着就别占用发现端口）
    let mut heard = if lan_enabled() {
        listen(Duration::from_millis(800))
    } else {
        Vec::new()
    };
    let me = ip.to_string();
    heard.retain(|p| p.ip != me);
    state(|s| s.peers = heard.clone());
    save_peers(&heard);

    let mut tx = UdpSocket::bind(("0.0.0.0", 0)).ok();
    if let Some(s) = &tx {
        let _ = s.set_broadcast(true);
    }
    // 常驻监听。以前是"每轮先发包、再 bind 1.8 秒听一轮"，
    // 两台机器的节奏几乎一样，自己发的包到对方那里正好落在对方还没 bind 的空档里，
    // 于是双方互相看不见（peers 长期为 0，偶尔靠漂移撞上一次）。
    // 现在端口一直开着，收到就记，谁也不会漏。
    let mut rx = UdpSocket::bind(("0.0.0.0", discovery_port())).ok();
    let mut rx_fail = Instant::now();
    if let Some(s) = &rx {
        let _ = s.set_nonblocking(true);
    } else {
        note(&format!(
            "can't listen on udp {}: port is busy",
            discovery_port()
        ));
    }
    // 谁什么时候还活着：超过 PEER_TTL 没消息就从列表里去掉
    let mut seen: std::collections::HashMap<String, Instant> = std::collections::HashMap::new();
    let mut last_hello = Instant::now() - HELLO;
    loop {
        // 托盘里关掉"发现局域网"之后：不广播、不换中转，列表也清空；
        // 端口还留着不关，免得来回开关时抢不到（重新打开马上就能用）
        if !lan_enabled() {
            if !state(|s| !s.peers.is_empty()) {
                state(|s| {
                    s.peers.clear();
                    s.lan = false;
                });
                save_peers(&[]);
                note("LAN discovery is off");
            }
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let st = subscribe.borrow_and_update().clone();
        let connected = matches!(st.host.server, airhand_link::ServerState::Connected);
        let code = live_code(st.host.code);
        let name = crate::sysinfo::host_identity().0;
        let lan_now = state(|s| s.lan);
        let peer_relays: Vec<(String, String, String)> = heard
            .iter()
            .filter(|p| !p.relay.is_empty() && !p.fingerprint.is_empty())
            .map(|p| (p.ip.clone(), p.relay.clone(), p.fingerprint.clone()))
            .collect();

        // 该不该走局域网
        if always_lan() || !connected {
            offline_since.get_or_insert_with(Instant::now);
        } else {
            offline_since = None;
        }
        let force = always_lan()
            || offline_since.is_some_and(|t| t.elapsed() >= OFFLINE_AFTER)
            || (!peer_relays.is_empty() && !connected);
        // 现在用的已经是局域网中转（本机的、对方的，或者用户刚在控制台里点"附近的电脑"换过去的）：不抢，用户说了算
        let cur = crate::config::ServerChoice::of(&crate::config::link()).server;
        let cur_is_lan = cur.starts_with("127.0.0.1:")
            || cur
                .rsplit_once(':')
                .and_then(|(host, _)| host.parse::<Ipv4Addr>().ok())
                .is_some_and(|v4| v4.is_private() || v4.is_loopback());
        // 但"已经是局域网地址却连不上"不算用户的选择（多半是那台中转已经关了），照样要重新选
        let force = force && !(cur_is_lan && connected);
        note(&format!(
            "tick connected={connected} peers={} force={force} lan={lan_now}",
            heard.len()
        ));

        if force {
            // 谁当中转：网段里 IP 最小的一台（包括自己）。选出来的那台开中转、开广播；
            // 别的机器发现更小的那台在广播之后会改用它（一直重新判断，所以两台最后用的是同一个中转）
            let smallest = peer_relays
                .iter()
                .map(|(ip, _, _)| ip.clone())
                .filter(|p| p.parse::<Ipv4Addr>().is_ok())
                .min();
            let me_wins = match &smallest {
                Some(p) => match p.parse::<Ipv4Addr>() {
                    Ok(other) => ip <= other,
                    Err(_) => true,
                },
                None => true,
            };
            let target = if me_wins {
                // 自己当中转：已经跑着的话不重复启动（方法里会判断），否则第一次起
                match start_relay() {
                    Some(fp) => {
                        let addr = format!("{ip}:{}", relay_port());
                        state(|s| {
                            s.relay_addr = Some(addr.clone());
                            s.relay_fp = fp.clone();
                        });
                        Some((format!("127.0.0.1:{}", relay_port()), fp))
                    }
                    None => None,
                }
            } else {
                smallest
                    .as_ref()
                    .and_then(|p| peer_relays.iter().find(|(i, _, _)| i == p))
                    .map(|(_, relay, fp)| (relay.clone(), fp.clone()))
            };
            let _ = lan_now;
            if let Some((server, fp)) = target {
                match crate::config::ServerChoice::new(&server, &fp) {
                    Ok(choice) => {
                        if crate::config::ServerChoice::of(&crate::config::link()) != choice {
                            info!(%server, "switching to the LAN relay");
                            note(&format!("switch to {server}"));
                            if let Err(e) = crate::config::set_server(&choice) {
                                warn!("can't save the LAN relay setting: {e:#}");
                                note(&format!("save failed {e:#}"));
                            }
                        }
                        state(|s| s.lan = true);
                    }
                    Err(e) => warn!("bad LAN relay address {server}: {e:#}"),
                }
            }
        }

        // 广播：我在这里（含本机知道的控制码、用的中转）
        if last_hello.elapsed() >= HELLO {
            if let Some(sock) = &tx {
                let (mut addr, mut fp) = state(|s| {
                    (
                        s.relay_addr.clone().unwrap_or_default(),
                        s.relay_fp.clone(),
                    )
                });
                // 中转不是这个进程起的（另一个实例起的、或者根本没进过"抢中转"那段），
                // relay_addr 就是空的。这时按本机现在实际连着的中转广播出去——
                // 否则对面拿到空地址，只能拿它自己的中转去连，必然连不上。
                if addr.is_empty() {
                    let cur = crate::config::ServerChoice::of(&crate::config::link());
                    if is_lan_addr(&cur.server) {
                        addr = if cur.server.starts_with("127.0.0.1:")
                            || cur.server.starts_with("0.0.0.0:")
                        {
                            // 本机回环要换成本机的局域网 IP，别人才能连
                            format!("{ip}:{}", relay_port())
                        } else {
                            cur.server.clone()
                        };
                        if fp.is_empty() {
                            // 指纹必须和广播出去的地址对得上：广播的是本机自己的中继，
                            // 才读本机中继日志；否则用配置里记下的那个。
                            // 两个都没有就留空（对面第一次连时自己记住），绝不能拿别台中继的指纹凑数。
                            let own = format!("{ip}:{}", relay_port());
                            if addr == own {
                                fp = local_relay_fp().unwrap_or_default();
                            } else if !cur.fingerprint.is_empty() {
                                fp = cur.fingerprint.clone();
                            }
                        }
                    }
                }
                let msg = beacon(ip, &addr, &fp, &name, code);
                send_to_all(sock, msg.as_bytes());
            }
            last_hello = Instant::now();
        }

        // 收别人的广播：常驻端口，来多少收多少
        // 端口被别的实例先占着的话，过几秒再试一次（那个实例退了就轮到我们）
        if rx.is_none() && rx_fail.elapsed() > Duration::from_secs(10) {
            rx_fail = Instant::now();
            if let Ok(s) = UdpSocket::bind(("0.0.0.0", discovery_port())) {
                let _ = s.set_nonblocking(true);
                rx = Some(s);
                note("discovery port acquired");
            }
        }
        if let Some(sock) = &rx {
            let mut buf = [0u8; 1024];
            loop {
                match sock.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        let Ok(text) = std::str::from_utf8(&buf[..n]) else {
                            continue;
                        };
                        let Some(p) = parse_beacon(text, from) else {
                            continue;
                        };
                        if p.ip == me {
                            continue;
                        }
                        seen.insert(p.ip.clone(), Instant::now());
                        match heard.iter_mut().find(|q| q.ip == p.ip) {
                            Some(q) => *q = p,
                            None => heard.push(p),
                        }
                    }
                    Err(_) => break, // 没数据了（非阻塞）
                }
            }
        }
        // 长时间没再听到的，算它下线了
        let dead: Vec<String> = seen
            .iter()
            .filter(|(_, t)| t.elapsed() > PEER_TTL)
            .map(|(k, _)| k.clone())
            .collect();
        if !dead.is_empty() {
            for ip in &dead {
                seen.remove(ip);
            }
            heard.retain(|p| !dead.contains(&p.ip));
        }
        let changed = state(|s| {
            let same = s.peers.len() == heard.len()
                && s.peers.iter().all(|p| heard.iter().any(|q| q.ip == p.ip));
            if !same {
                s.peers = heard.clone();
            }
            !same
        });
        if changed {
            save_peers(&heard);
            note(&format!(
                "peers now {}: {}",
                heard.len(),
                heard
                    .iter()
                    .map(|p| format!("{} {}{}", p.ip, p.name, if p.code.is_some() { "" } else { "(no code)" }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        // 状态变了立刻醒，不然最多等一会儿
        let _ = subscribe.has_changed();
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 手工试一下局域网：控制台里点"查找附近的电脑"时调用。
/// 听 1.5 秒广播，顺便把自己知道的写下来，返回听到的
pub fn scan() -> Vec<Peer> {
    // 本机在当中转、或者界面和后台不是同一个进程的时候，自己听不到广播：
    // 先听一会儿，拿不到就用后台那个进程留下的列表（同一个配置文件目录）
    let mut heard = listen(Duration::from_millis(1200));
    if let Some(ip) = local_ipv4() { let me = ip.to_string(); heard.retain(|p| p.ip != me); }
    if !heard.is_empty() {
        state(|s| s.peers = heard.clone());
        save_peers(&heard);
        return heard;
    }
    let known = state(|s| s.peers.clone());
    if !known.is_empty() {
        return known;
    }
    load_peers()
}

/// 退出时停掉本机的中转
#[allow(dead_code)]
pub fn shutdown() {
    state(|s| {
        if let Some(mut c) = s.relay.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        s.relay_fp.clear();
        s.relay_addr = None;
        s.lan = false;
    });
}

