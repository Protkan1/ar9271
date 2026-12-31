//! The part that runs as root: creates the interface and moves frames.
//!
//! macOS has pairs of virtual Ethernet interfaces, `feth`: what goes into one
//! comes out of the other. macOS uses the first like any network card, and
//! this program reads and writes the second through BPF.
//!
//! Everything from the driver is treated as untrusted. It can only put
//! frames on the virtual cable, as any computer on a real one could.

use std::ffi::c_ulong;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write, stdin};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, ExitCode, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use crate::bridge::{MAX_FRAME, MIN_FRAME, read_frame, write_frame};

/// Seen by macOS, and our end of the cable.
const HOST: &str = "feth9271";
const DRIVER: &str = "feth9272";

const IFCONFIG: &str = "/sbin/ifconfig";
const IPCONFIG: &str = "/usr/sbin/ipconfig";
const SCUTIL: &str = "/usr/sbin/scutil";
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(30);
const ADDRESS_POLL: Duration = Duration::from_millis(250);

// <net/bpf.h>
const BIOCSBLEN: c_ulong = 0xc004_4266;
const BIOCPROMISC: c_ulong = 0x2000_4269;
const BIOCSETIF: c_ulong = 0x8020_426c;
const BIOCIMMEDIATE: c_ulong = 0x8004_4270;
const BIOCSHDRCMPLT: c_ulong = 0x8004_4275;
const BIOCSSEESENT: c_ulong = 0x8004_4277;
const BPF_DEVICES: u32 = 256;
const BPF_BUFFER: u32 = 0x8_0000;

pub fn run(mac: &str) -> ExitCode {
    // SAFETY: no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        println!("HATA: bu komutu \"ar9271 connect\" kendisi çalıştırır");
        return ExitCode::from(2);
    }
    // The end of the driver is the only way to stop, so that the interface
    // is always removed. Ctrl+C reaches this process too.
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        // SAFETY: ignoring a signal installs no handler.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    match bridge(mac) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("HATA: ağ arabirimi: {e}");
            ExitCode::FAILURE
        }
    }
}

fn bridge(mac: &str) -> io::Result<()> {
    let mac = parse_mac(mac).ok_or_else(|| io::Error::other("geçersiz MAC adresi"))?;
    let mut driver = UnixStream::from(stdin().as_fd().try_clone_to_owned()?);
    driver
        .peer_addr()
        .map_err(|_| io::Error::other("sürücüye bağlı değil"))?;

    let _pair = Pair::create(&mac)?;
    let mut tap = Tap::open(DRIVER)?;

    let mut to_driver = driver.try_clone()?;
    let mut from_tap = tap.device.try_clone()?;
    let buffer_len = tap.buffer_len;
    // Ready.
    write_frame(&mut to_driver, &[])?;
    thread::spawn(move || {
        let mut buffer = vec![0; buffer_len];
        loop {
            let len = match from_tap.read(&mut buffer) {
                Ok(len) => len,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            for frame in packets(&buffer[..len]) {
                if (MIN_FRAME..=MAX_FRAME).contains(&frame.len())
                    && write_frame(&mut to_driver, frame).is_err()
                {
                    return;
                }
            }
        }
    });

    let mut network = None;
    while let Ok(Some(frame)) = read_frame(&mut driver) {
        if frame.is_empty() {
            if network.is_none() {
                network = Some(thread::spawn(configure));
            }
            continue;
        }
        // A full queue drops the frame, as on any network.
        if let Err(e) = tap.device.write(&frame)
            && !matches!(e.raw_os_error(), Some(libc::ENOBUFS | libc::EAGAIN))
        {
            return Err(e);
        }
    }
    Ok(())
}

/// Canonical form of a unicast address, fit for a command line.
fn parse_mac(text: &str) -> Option<String> {
    let bytes: Vec<u8> = text
        .split(':')
        .map(|part| {
            (part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| u8::from_str_radix(part, 16).ok())
                .flatten()
        })
        .collect::<Option<_>>()?;
    let usable = bytes.len() == 6 && bytes[0] & 1 == 0 && bytes.iter().any(|b| *b != 0);
    usable.then(|| {
        let parts: Vec<_> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        parts.join(":")
    })
}

/// Output of a system program that must succeed.
fn system(program: &str, args: &[&str]) -> io::Result<String> {
    let output = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "{program} {}: {}",
            args.join(" "),
            why.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The two interfaces. Dropping it removes them.
struct Pair;

impl Pair {
    fn create(mac: &str) -> io::Result<Self> {
        // Left behind if an earlier helper was killed.
        Self::destroy();
        system(IFCONFIG, &[HOST, "create"])?;
        let pair = Pair;
        system(IFCONFIG, &[DRIVER, "create"])?;
        system(IFCONFIG, &[HOST, "lladdr", mac])?;
        system(IFCONFIG, &[DRIVER, "peer", HOST])?;
        system(IFCONFIG, &[HOST, "mtu", "1500", "up"])?;
        system(IFCONFIG, &[DRIVER, "mtu", "1500", "up"])?;
        Ok(pair)
    }

    fn destroy() {
        // Fails if they do not exist, which is the usual case at the start.
        let _ = system(IPCONFIG, &["set", HOST, "NONE"]);
        for name in [HOST, DRIVER] {
            let _ = system(IFCONFIG, &[name, "destroy"]);
        }
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        Self::destroy();
    }
}

/// Raw access to one interface.
struct Tap {
    device: File,
    buffer_len: usize,
}

impl Tap {
    fn open(interface: &str) -> io::Result<Self> {
        let device = Self::free_device()?;
        let mut len = BPF_BUFFER;
        let (on, off) = (1u32, 0u32);
        // SAFETY: an all-zero ifreq is valid.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        for (to, from) in request.ifr_name.iter_mut().zip(interface.bytes()) {
            *to = from as _;
        }
        let fd = device.as_raw_fd();
        let check = |result| match result {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        };
        // SAFETY: each request gets a pointer to the type that it is
        // declared with in <net/bpf.h>, and they outlive the calls.
        unsafe {
            // The buffer can only be chosen before the interface.
            check(libc::ioctl(fd, BIOCSBLEN, &raw mut len))?;
            // Reads return at once, not when the buffer is full.
            check(libc::ioctl(fd, BIOCIMMEDIATE, &raw const on))?;
            // Keeps the sender's address, and hides our own frames.
            check(libc::ioctl(fd, BIOCSHDRCMPLT, &raw const on))?;
            check(libc::ioctl(fd, BIOCSSEESENT, &raw const off))?;
            check(libc::ioctl(fd, BIOCSETIF, &raw const request))?;
            check(libc::ioctl(fd, BIOCPROMISC))?;
        }
        Ok(Tap {
            device,
            buffer_len: len as usize,
        })
    }

    fn free_device() -> io::Result<File> {
        for i in 0..BPF_DEVICES {
            let path = format!("/dev/bpf{i}");
            match OpenOptions::new().read(true).write(true).open(path) {
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {}
                result => return result,
            }
        }
        Err(io::ErrorKind::ResourceBusy.into())
    }
}

/// Whole frames in what a BPF device returned.
fn packets(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    // Time stamp, captured length, original length, length of this header.
    const FIXED: usize = 18;
    std::iter::from_fn(move || {
        loop {
            let header = data.get(..FIXED)?;
            let word = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap());
            let (captured, original) = (word(8) as usize, word(12) as usize);
            let start = usize::from(u16::from_ne_bytes([header[16], header[17]]));
            let end = start.checked_add(captured)?;
            if start < FIXED {
                return None;
            }
            let frame = data.get(start..end)?;
            data = data.get(end.next_multiple_of(4)..).unwrap_or(&[]);
            if captured == original {
                return Some(frame);
            }
        }
    })
}

/// Has macOS ask for an address, and prefers this network over others.
/// Returns the process that keeps up the preference while it lives.
fn configure() -> Option<Child> {
    match try_configure() {
        Ok((address, preference)) => {
            println!("İNTERNET HAZIR: Safari ve diğer uygulamalar artık bu adaptörü kullanıyor.");
            println!("  Arabirim {HOST}, adres {address}");
            Some(preference)
        }
        Err(e) => {
            println!("HATA: macOS ağ ayarı: {e}");
            None
        }
    }
}

fn try_configure() -> io::Result<(String, Child)> {
    system(IPCONFIG, &["set", HOST, "DHCP"])?;
    let mut deadline = Some(Instant::now() + ADDRESS_TIMEOUT);
    let (service, address) = loop {
        if let Some(found) = service()? {
            break found;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            println!("Modem hâlâ adres vermedi, beklemeye devam ediliyor.");
            deadline = None;
        }
        sleep(ADDRESS_POLL);
    };
    // Without this macOS would stay with the built-in card. The entry is
    // temporary: it goes away together with `scutil`, whose input closes
    // when this process ends.
    let mut scutil = Command::new(SCUTIL)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let script = format!(
        "d.init\nd.add PrimaryRank First\nadd State:/Network/Service/{service} temporary\n"
    );
    scutil
        .stdin
        .as_mut()
        .ok_or(io::ErrorKind::BrokenPipe)?
        .write_all(script.as_bytes())?;
    Ok((address, scutil))
}

fn scutil(command: &str) -> io::Result<String> {
    let mut child = Command::new(SCUTIL)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        writeln!(input, "{command}")?;
    }
    Ok(String::from_utf8_lossy(&child.wait_with_output()?.stdout).into_owned())
}

/// Identifier and address of our interface's network service, once it has a
/// real address.
fn service() -> io::Result<Option<(String, String)>> {
    let list = scutil("list State:/Network/Service/[^/]+/IPv4")?;
    for id in list.lines().filter_map(service_id) {
        let shown = scutil(&format!("show State:/Network/Service/{id}/IPv4"))?;
        if let Some(address) = service_address(&shown) {
            return Ok(Some((id.to_owned(), address.to_owned())));
        }
    }
    Ok(None)
}

/// From a line like `subKey [0] = State:/Network/Service/ID/IPv4`.
fn service_id(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("State:/Network/Service/")?;
    let id = rest.strip_suffix("/IPv4")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    (!id.is_empty() && id.bytes().all(plain)).then_some(id)
}

fn service_address(shown: &str) -> Option<&str> {
    let mut lines = shown.lines().map(str::trim);
    if !lines
        .clone()
        .any(|l| l == format!("InterfaceName : {HOST}"))
    {
        return None;
    }
    lines.find(|l| l.starts_with("Addresses :"))?;
    let address = lines.next()?.strip_prefix("0 : ")?;
    // macOS makes one up if nobody answers.
    (!address.starts_with("169.254.")).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_addresses() {
        assert_eq!(
            parse_mac("02:00:00:AB:0c:01").as_deref(),
            Some("02:00:00:ab:0c:01")
        );
        for bad in [
            "",
            "02:00:00:00:00",
            "02:00:00:00:00:01:02",
            "03:00:00:00:00:01",
            "00:00:00:00:00:00",
            "2:0:0:0:0:1",
            "+2:00:00:00:00:01",
            "02:00:00:00:00:01 up",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }

    fn captured(frame: &[u8], original: u32) -> Vec<u8> {
        let mut out = vec![0; 8];
        out.extend((frame.len() as u32).to_ne_bytes());
        out.extend(original.to_ne_bytes());
        out.extend(20u16.to_ne_bytes());
        out.extend([0, 0]);
        out.extend(frame);
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    #[test]
    fn bpf_buffers() {
        let mut data = captured(&[1; 15], 15);
        data.extend(captured(&[2; 20], 99));
        data.extend(captured(&[3; 21], 21));
        let found: Vec<_> = packets(&data).collect();
        assert_eq!(found, [&[1; 15][..], &[3; 21][..]]);
        for len in 0..data.len() {
            assert!(packets(&data[..len]).count() <= 2);
        }
        assert_eq!(packets(&[0; 64]).count(), 0);
        assert_eq!(packets(&[0xff; 64]).count(), 0);
    }

    #[test]
    fn scutil_answers() {
        let id = service_id("  subKey [3] = State:/Network/Service/DHCP-feth9271/IPv4");
        assert_eq!(id, Some("DHCP-feth9271"));
        assert_eq!(service_id("State:/Network/Service/a b/IPv4"), None);
        assert_eq!(service_id("  no key"), None);

        let shown = "<dictionary> {\n  Addresses : <array> {\n    0 : 10.0.0.5\n  }\n  \
                     InterfaceName : feth9271\n  Router : 10.0.0.1\n}\n";
        assert_eq!(service_address(shown), Some("10.0.0.5"));
        assert_eq!(service_address(&shown.replace("9271", "927")), None);
        assert_eq!(
            service_address(&shown.replace("10.0.0.5", "169.254.1.1")),
            None
        );
    }
}
