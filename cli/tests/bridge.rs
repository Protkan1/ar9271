//! Puts macOS itself on a small simulated network behind the bridge.
//!
//! Changes the machine's network while it runs, and needs `sudo` without a
//! password, so it only runs when asked for:
//! `cargo test --test bridge -- --ignored`
#![cfg(target_os = "macos")]

#[path = "../src/bridge.rs"]
mod bridge;

use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use bridge::{Bridge, Kind};
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as Time;
use smoltcp::wire::{EthernetAddress, IpCidr, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr};

const HOST_MAC: [u8; 6] = [2, 0, 0, 0x92, 0x71, 1];
const ROUTER_MAC: [u8; 6] = [2, 0, 0, 0x92, 0x71, 2];
const ROUTER: [u8; 4] = [10, 92, 71, 1];
const HOST: [u8; 4] = [10, 92, 71, 50];
/// Reserved for documentation, so only the simulated router answers.
const FAR_AWAY: &str = "http://198.51.100.7/";
const FAR_AWAY_V6: &str = "http://[2001:db8:ffff::7]/";
/// The router's IPv6 address, and what it says about its network.
const ROUTER_V6: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0x9271, 1);
const PREFIX: Ipv6Address = Ipv6Address::new(0x2001, 0xdb8, 0x9271, 0, 0, 0, 0, 0);
const FILE_LEN: usize = 60_000_000;

/// Answer to a DISCOVER or REQUEST.
fn dhcp(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < 282 || frame[12..14] != [8, 0] || frame[23] != 17 || frame[36..38] != [0, 67] {
        return None;
    }
    let mut options = &frame[282..];
    let kind = loop {
        match options {
            [53, 1, kind, ..] => break *kind,
            [0, rest @ ..] => options = rest,
            [255, ..] | [] | [_] => return None,
            [_, len, rest @ ..] => options = rest.get(usize::from(*len)..)?,
        }
    };
    let answer = match kind {
        1 => 2,
        3 => 5,
        _ => return None,
    };
    let mut p = vec![2, 1, 6, 0];
    p.extend(&frame[46..50]);
    p.extend([0; 8]);
    p.extend(HOST);
    p.extend(ROUTER);
    p.extend([0; 4]);
    p.extend(&frame[70..76]);
    p.resize(236, 0);
    p.extend([99, 130, 83, 99, 53, 1, answer, 54, 4]);
    p.extend(ROUTER);
    p.extend([51, 4, 0, 0, 14, 16, 1, 4, 255, 255, 255, 0, 3, 4]);
    p.extend(ROUTER);
    p.extend([6, 4]);
    p.extend(ROUTER);
    p.push(255);
    p.resize(300, 0);

    let mut ip = vec![0x45, 0];
    ip.extend((28 + p.len() as u16).to_be_bytes());
    ip.extend([0, 0, 0, 0, 64, 17, 0, 0]);
    ip.extend(ROUTER);
    ip.extend(HOST);
    let mut sum: u32 = ip
        .chunks(2)
        .map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])))
        .sum();
    sum = (sum & 0xffff) + (sum >> 16);
    ip[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    let mut udp = vec![0, 67, 0, 68];
    udp.extend((8 + p.len() as u16).to_be_bytes());
    udp.extend([0, 0]);
    Some([&HOST_MAC[..], &ROUTER_MAC, &[8, 0], &ip, &udp, &p].concat())
}

/// Tells everybody how to make an IPv6 address (RFC 4861, 4.2).
fn advertisement() -> Vec<u8> {
    let all = Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    let mut message = vec![134, 0, 0, 0, 64, 0, 0x07, 0x08];
    message.extend([0; 8]);
    message.extend([1, 1]);
    message.extend(ROUTER_MAC);
    // On this link, and good for making addresses; for an hour.
    message.extend([3, 4, 64, 0xc0, 0, 0, 14, 16, 0, 0, 14, 16, 0, 0, 0, 0]);
    message.extend(PREFIX.octets());
    let len = message.len() as u16;
    let mut summed = [ROUTER_V6.octets(), all.octets()].concat();
    summed.extend([0, 0]);
    summed.extend(len.to_be_bytes());
    summed.extend([0, 0, 0, 58]);
    summed.extend(&message);
    let mut sum: u32 = summed
        .chunks(2)
        .map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])))
        .sum();
    sum = (sum & 0xffff) + (sum >> 16);
    sum = (sum & 0xffff) + (sum >> 16);
    message[2..4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    let mut frame = vec![0x33, 0x33, 0, 0, 0, 1];
    frame.extend(ROUTER_MAC);
    frame.extend([0x86, 0xdd, 0x60, 0, 0, 0]);
    frame.extend(len.to_be_bytes());
    frame.extend([58, 255]);
    frame.extend(ROUTER_V6.octets());
    frame.extend(all.octets());
    frame.extend(message);
    frame
}

#[derive(Default)]
struct Queues {
    incoming: VecDeque<Vec<u8>>,
    outgoing: VecDeque<Vec<u8>>,
}
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}
impl Device for Queues {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Time) -> Option<(Rx, Tx<'_>)> {
        Some((Rx(self.incoming.pop_front()?), Tx(&mut self.outgoing)))
    }
    fn transmit(&mut self, _: Time) -> Option<Tx<'_>> {
        Some(Tx(&mut self.outgoing))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

/// A router that serves a file to anyone who asks any address.
fn router(mut bridge: Bridge, stop: Arc<AtomicBool>, mute: Arc<AtomicBool>) {
    let mut queues = Queues::default();
    let config = Config::new(EthernetAddress(ROUTER_MAC).into());
    let mut iface = Interface::new(config, &mut queues, Time::now());
    let own = Ipv4Address::from(ROUTER);
    iface.update_ip_addrs(|a| a.push(IpCidr::Ipv4(Ipv4Cidr::new(own, 24))).unwrap());
    iface.set_any_ip(true);
    iface.routes_mut().add_default_ipv4_route(own).unwrap();
    let mut inside = PREFIX.octets();
    inside[15] = 1;
    for own in [ROUTER_V6, inside.into()] {
        let own = IpCidr::Ipv6(Ipv6Cidr::new(own, 64));
        iface.update_ip_addrs(|a| a.push(own).unwrap());
    }
    let routes = iface.routes_mut();
    routes.add_default_ipv6_route(ROUTER_V6).unwrap();
    let mut advertised = Instant::now();
    let mut sockets = SocketSet::new(vec![]);
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let buffer = || tcp::SocketBuffer::new(vec![0; 512 * 1024]);
            sockets.add(tcp::Socket::new(buffer(), buffer()))
        })
        .collect();
    // Bytes left to send, once a request came.
    let mut left: Vec<Option<usize>> = vec![None; handles.len()];
    let chunk = [0x55; 65536];

    while !stop.load(Ordering::Relaxed) {
        let mut idle = true;
        if advertised.elapsed() > Duration::from_secs(1) && !mute.load(Ordering::Relaxed) {
            advertised = Instant::now();
            bridge.send(&advertisement()).unwrap();
        }
        while let Some((_, frame)) = bridge.next().unwrap() {
            idle = false;
            // The stack would claim every address, also the one just leased.
            if frame[12..14] == [8, 6] && frame[38..42] != ROUTER {
                continue;
            }
            match dhcp(&frame) {
                Some(_) if mute.load(Ordering::Relaxed) => {}
                Some(answer) => bridge.send(&answer).unwrap(),
                None => queues.incoming.push_back(frame),
            }
        }
        iface.poll(Time::now(), &mut queues, &mut sockets);
        for (handle, left) in handles.iter().zip(&mut left) {
            let socket = sockets.get_mut::<tcp::Socket>(*handle);
            if !socket.is_open() {
                *left = None;
                socket.listen(80).unwrap();
            }
            if left.is_none()
                && let Ok(true) = socket.recv(|d| (d.len(), d.starts_with(b"GET ")))
            {
                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {FILE_LEN}\r\n\r\n");
                socket.send_slice(header.as_bytes()).unwrap();
                *left = Some(FILE_LEN);
            }
            if let Some(n) = left {
                while *n > 0 && socket.can_send() {
                    *n -= socket.send_slice(&chunk[..chunk.len().min(*n)]).unwrap();
                }
                if *n == 0 {
                    socket.close();
                }
            }
        }
        iface.poll(Time::now(), &mut queues, &mut sockets);
        while let Some(frame) = queues.outgoing.pop_front() {
            idle = false;
            bridge.send(&frame).unwrap();
        }
        if idle {
            sleep(Duration::from_micros(200));
        }
    }
}

fn output(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    let text = [out.stdout, out.stderr].concat();
    String::from_utf8_lossy(&text).into_owned()
}

fn default_route() -> String {
    let route = output("/sbin/route", &["-n", "get", "default"]);
    let line = route.lines().find(|l| l.contains("interface:"));
    line.unwrap_or("none").trim().to_owned()
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "no {what}");
        sleep(Duration::from_millis(200));
    }
}

#[test]
#[ignore = "changes the network of the machine"]
fn macos_uses_the_bridge() {
    let program = Path::new(env!("CARGO_BIN_EXE_ar9271"));
    let before = default_route();
    println!("before: {before}");
    // Twice, to see that nothing is left behind.
    for round in 1..=2 {
        let mut bridge = Bridge::start(program, HOST_MAC)
            .unwrap()
            .expect("no helper");
        bridge.tell(Kind::Up, &[]).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mute = Arc::new(AtomicBool::new(false));
        let network = {
            let (stop, mute) = (stop.clone(), mute.clone());
            thread::spawn(move || router(bridge, stop, mute))
        };
        let started = Instant::now();
        wait_for("route", || default_route().ends_with("feth9271"));
        println!("round {round}: up after {:?}", started.elapsed());
        println!("{}", output("/sbin/ifconfig", &["feth9271"]));
        println!("{}", output("/usr/sbin/scutil", &["--nwi"]));
        let dns = output("/usr/sbin/scutil", &["--dns"]);
        assert!(dns.contains("nameserver[0] : 10.92.71.1"), "{dns}");

        let format = "%{http_code} %{size_download} %{speed_download}";
        let args = ["-sS", "-m", "60", "-o", "/dev/null", "-w", format, FAR_AWAY];
        let result = output("/usr/bin/curl", &args);
        println!("download: {result} bytes/s");
        assert!(result.starts_with(&format!("200 {FILE_LEN} ")), "{result}");
        let ping = output("/sbin/ping", &["-c", "20", "-i", "0.1", "10.92.71.1"]);
        println!("{ping}");
        assert!(ping.contains(" 0.0% packet loss"));

        let route = || output("/sbin/route", &["-n", "get", "-inet6", "default"]);
        wait_for("IPv6", || route().contains("feth9271"));
        println!("{}", output("/sbin/ifconfig", &["feth9271"]));
        println!("{}", output("/usr/sbin/scutil", &["--nwi"]));
        let format = "%{http_code} %{size_download} %{local_ip}";
        let args = [
            "-sS",
            "-g",
            "-m",
            "60",
            "-o",
            "/dev/null",
            "-w",
            format,
            FAR_AWAY_V6,
        ];
        let result = output("/usr/bin/curl", &args);
        println!("over IPv6: {result}");
        let wanted = format!("200 {FILE_LEN} 2001:db8:9271:");
        assert!(result.starts_with(&wanted), "{result}");

        // Something takes the network away from macOS.
        output(
            "/usr/bin/sudo",
            &["/usr/sbin/ipconfig", "set", "feth9271", "NONE"],
        );
        wait_for("loss", || !default_route().ends_with("feth9271"));
        wait_for("route again", || default_route().ends_with("feth9271"));

        // As it does during startup.
        let take_away = || {
            for name in ["feth9271", "feth9272"] {
                output("/usr/bin/sudo", &["/sbin/ifconfig", name, "down"]);
            }
            let args = ["/usr/sbin/ipconfig", "set", "feth9271", "NONE"];
            output("/usr/bin/sudo", &args);
        };
        take_away();
        wait_for("second loss", || !default_route().ends_with("feth9271"));
        println!("{}", output("/sbin/ifconfig", &["feth9271"]));
        wait_for("route once more", || default_route().ends_with("feth9271"));
        let ping = output("/sbin/ping", &["-c", "5", "-i", "0.2", "10.92.71.1"]);
        assert!(ping.contains(" 0.0% packet loss"), "{ping}");

        // And while an address is still awaited.
        mute.store(true, Ordering::Relaxed);
        take_away();
        wait_for("third loss", || !default_route().ends_with("feth9271"));
        let address = || output("/usr/sbin/ipconfig", &["getifaddr", "feth9271"]);
        sleep(Duration::from_secs(15));
        assert!(!address().contains("10.92.71.50"));
        take_away();
        mute.store(false, Ordering::Relaxed);
        let started = Instant::now();
        wait_for("route after silence", || {
            default_route().ends_with("feth9271") && address().contains("10.92.71.50")
        });
        println!("back after {:?}", started.elapsed());

        stop.store(true, Ordering::Relaxed);
        network.join().unwrap();
        let gone = output("/sbin/ifconfig", &["feth9271"]);
        assert!(gone.contains("does not exist"), "{gone}");
        assert!(!route().contains("feth9271"));
        wait_for("way back", || default_route() == before);
    }
}

#[test]
#[ignore = "changes the network of the machine"]
fn a_killed_driver_leaves_nothing_behind() {
    // The reading end goes away without any goodbye.
    let program = env!("CARGO_BIN_EXE_ar9271");
    let script = format!(
        "import os,socket,subprocess,signal\n\
         a,b=socket.socketpair()\n\
         subprocess.Popen(['/usr/bin/sudo','{program}','bridge','02:00:00:92:71:01'],stdin=b)\n\
         b.close()\n\
         assert a.recv(3)==b'\\1\\0\\0'\n\
         subprocess.check_call(['/sbin/ifconfig','feth9271'])\n\
         os.kill(os.getpid(),signal.SIGKILL)\n"
    );
    println!("{}", output("/usr/bin/python3", &["-c", &script]));
    wait_for("cleanup", || {
        output("/sbin/ifconfig", &["feth9271"]).contains("does not exist")
    });
}

#[test]
#[ignore = "changes the network of the machine"]
fn ctrl_c_reaches_the_driver() {
    // Newer versions of sudo can take the terminal over.
    let script = r#"
import os, pty, signal, socket, subprocess, sys, time
pid, terminal = pty.fork()
if pid == 0:
    got = []
    signal.signal(signal.SIGINT, lambda *_: got.append(1))
    a, b = socket.socketpair()
    helper = subprocess.Popen(['/usr/bin/sudo', sys.argv[1], 'bridge', '02:00:00:92:71:01'], stdin=b)
    b.close()
    assert a.recv(3) == b'\1\0\0'
    print('READY', flush=True)
    end = time.time() + 5
    while not got and time.time() < end:
        time.sleep(0.1)
    alive = helper.poll() is None
    a.shutdown(socket.SHUT_RDWR)
    code = helper.wait()
    print('RESULT', bool(got), alive, code, flush=True)
    time.sleep(0.5)
    os._exit(0)
text = b''
while b'READY' not in text:
    text += os.read(terminal, 1000)
time.sleep(1)
os.write(terminal, b'\x03')
try:
    while b'RESULT' not in text or not text.endswith(b'\n'):
        text += os.read(terminal, 1000)
except OSError:
    pass
print(text.decode())
"#;
    let program = env!("CARGO_BIN_EXE_ar9271");
    let result = output("/usr/bin/python3", &["-c", script, program]);
    println!("{result}");
    assert!(result.contains("RESULT True True 0"));
    assert!(output("/sbin/ifconfig", &["feth9271"]).contains("does not exist"));
}

#[test]
#[ignore = "needs the program as another user"]
fn the_driver_is_confined() {
    // Where `nobody` can start it.
    let program = "/private/tmp/ar9271-test";
    std::fs::copy(env!("CARGO_BIN_EXE_ar9271"), program).unwrap();
    let args = ["-u", "nobody", program, "confined"];
    let result = output("/usr/bin/sudo", &args);
    println!("{result}");
    std::fs::remove_file(program).unwrap();
    let (before, after) = result.split_once("after").unwrap();
    assert!(!before.contains("false") && !after.contains("true"));
    println!(
        "{}",
        output(
            "/bin/ls",
            &["-lde", "/Library/Logs", "/var/log", "/usr/local/bin"]
        )
    );
}

#[test]
#[ignore = "installs the service on the machine"]
fn the_service_comes_and_goes() {
    let program = Path::new(env!("CARGO_BIN_EXE_ar9271"));
    // A WPA3 password and a network name.
    let secret = b"\x02\x0atop secrettest network".to_vec();
    let (mut child, mut stream) = bridge::as_root(program, &["install-root"]).unwrap();
    bridge::write_record(&mut stream, Kind::Network, &secret).unwrap();
    assert!(child.wait().unwrap().success());

    let processes = || output("/bin/ps", &["-axo", "user,command"]);
    wait_for("driver", || processes().contains("ar9271 drive"));
    let list = processes();
    let ours: Vec<_> = list
        .lines()
        .filter(|l| l.contains("Tools/ar9271"))
        .collect();
    println!("{ours:#?}");
    assert!(
        ours.iter()
            .any(|l| l.starts_with("root") && l.ends_with("daemon"))
    );
    assert!(
        ours.iter()
            .any(|l| l.starts_with("nobody") && l.ends_with("drive"))
    );
    // There is no adapter here.
    let log = || output("/usr/local/bin/ar9271", &["log"]);
    wait_for("log", || log().contains("adaptör takılı değil"));
    println!("{}", log());
    // Not for ordinary users.
    let key = "/Library/Application Support/ar9271.networks";
    assert!(Path::new(key).exists());
    let denied = std::fs::read(key).unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    println!(
        "{}",
        output("/bin/ls", &["-le", "/Library/PrivilegedHelperTools"])
    );

    // The icon, for the user who installed it.
    wait_for("icon", || {
        let list = processes();
        let mut ours = list.lines().filter(|l| l.ends_with("ar9271 icon"));
        ours.any(|l| !l.starts_with("root"))
    });

    // The commands, through the link.
    let run = |command: &str| {
        let answer = output("/usr/local/bin/ar9271", &[command]);
        println!("{command}: {answer}");
        answer
    };
    assert!(run("status").contains("Kayıtlı ağlar: test network"));
    assert!(run("scan").contains("adaptör takılı değil"));
    wait_for("driver again", || processes().contains("ar9271 drive"));
    assert!(run("disconnect").contains("BAĞLANTI KESİLDİ"));
    assert!(!processes().contains("ar9271 drive"));
    assert!(run("status").contains("bağlantı kesildi"));

    // A network that cannot be joined leaves everything as it was.
    let ask = |kind, data: &[u8]| {
        let mut stream = UnixStream::connect("/var/run/ar9271.sock").unwrap();
        bridge::write_record(&mut stream, kind, data).unwrap();
        loop {
            let (kind, data) = bridge::read_record(&mut stream).unwrap().unwrap();
            if matches!(kind, Kind::Done | Kind::Problem) {
                return (kind, String::from_utf8(data).unwrap());
            }
        }
    };
    let other = [&[1][..], &[0x5a; 32], b"another"].concat();
    let answer = ask(Kind::Network, &other);
    println!("{answer:?}");
    assert_eq!(answer, (Kind::Problem, "adaptör takılı değil".into()));
    let status = run("status");
    assert!(status.contains("bağlantı kesildi") && !status.contains("another"));
    assert_eq!(ask(Kind::Join, b"another").0, Kind::Problem);

    // Somebody uses the name of the saved network, without encryption.
    let (kind, why) = ask(Kind::Network, b"\0test network");
    println!("{why}");
    assert!(kind == Kind::Problem && why.contains("sahte"));
    let weaker = [&[1][..], &[0xa5; 32], b"test network"].concat();
    assert!(ask(Kind::Network, &weaker).1.contains("sahte"));
    // Nothing is joined, so there is no password to show.
    let (mut child, mut stream) = bridge::as_root(program, &["password-root"]).unwrap();
    assert!(bridge::read_record(&mut stream).unwrap().is_none());
    assert!(!child.wait().unwrap().success());
    // The password is there, but not for everybody.
    let passwords = "/Library/Application Support/ar9271.passwords";
    println!(
        "{}",
        output("/bin/ls", &["-ld", "/Library/Application Support"])
    );
    let error = std::fs::read(passwords).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(run("status").contains("Kayıtlı ağlar: test network"));
    assert_eq!(ask(Kind::Frame, &[0; 14]).0, Kind::Problem);
    println!("{}", output("/bin/ls", &["-l", "/var/run/ar9271.sock"]));

    // An update keeps the networks, and connects again.
    let (mut child, mut stream) = bridge::as_root(program, &["install-root"]).unwrap();
    bridge::write_record(&mut stream, Kind::Network, &[]).unwrap();
    assert!(child.wait().unwrap().success());
    wait_for("driver after the update", || {
        processes().contains("ar9271 drive")
    });
    assert!(run("status").contains("Kayıtlı ağlar: test network"));
    assert_eq!(ask(Kind::Forget, b"test network").0, Kind::Done);
    assert!(run("status").contains("kayıtlı ağ yok"));

    // Another version, and back to the one before.
    let installed = "/Library/PrivilegedHelperTools/ar9271";
    let previous = "/Library/PrivilegedHelperTools/ar9271.previous";
    assert!(!Path::new(previous).exists());
    let other = std::env::temp_dir().join("ar9271-other");
    let mut bytes = std::fs::read(program).unwrap();
    bytes.extend(b"other");
    std::fs::copy(program, &other).unwrap();
    std::fs::write(&other, &bytes).unwrap();
    let as_root = |program: &Path, command: &str| {
        let (mut child, mut stream) = bridge::as_root(program, &[command]).unwrap();
        bridge::write_record(&mut stream, Kind::Network, &[]).unwrap();
        assert!(child.wait().unwrap().success(), "{command}");
    };
    let same = |a: &str, b: &Path| std::fs::read(a).unwrap() == std::fs::read(b).unwrap();
    as_root(&other, "install-root");
    assert!(same(installed, &other) && same(previous, program));
    for (now, before) in [(program, &*other), (&*other, program)] {
        as_root(Path::new(installed), "rollback-root");
        assert!(same(installed, now) && same(previous, before));
        // No network is left to start the driver for.
        wait_for("service after going back", || {
            run("status").contains("kayıtlı ağ yok")
        });
    }

    let (mut child, _stream) = bridge::as_root(program, &["uninstall-root"]).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(!processes().contains("Tools/ar9271"));
    assert!(!Path::new("/Library/LaunchAgents/io.github.ar9271.icon.plist").exists());
    assert!(!Path::new("/Library/PrivilegedHelperTools/ar9271").exists());
    assert!(!Path::new("/Library/LaunchDaemons/io.github.ar9271.plist").exists());
    assert!(!Path::new(previous).exists());
    assert!(!Path::new(key).exists());
    assert!(std::fs::symlink_metadata("/usr/local/bin/ar9271").is_err());
}
