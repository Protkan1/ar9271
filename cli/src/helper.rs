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
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::bridge::{Kind, MAX_FRAME, MIN_FRAME, read_record, write_record};

/// Seen by macOS, and our end of the cable.
const HOST: &str = "feth9271";
const DRIVER: &str = "feth9272";

const IFCONFIG: &str = "/sbin/ifconfig";
const IPCONFIG: &str = "/usr/sbin/ipconfig";
const NETWORKSETUP: &str = "/usr/sbin/networksetup";
const SCUTIL: &str = "/usr/sbin/scutil";
/// The interface may be switched off while waiting, so start over then.
const ADDRESS_ATTEMPT: Duration = Duration::from_secs(12);
const RETRY: Duration = Duration::from_secs(2);
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(30);
const WATCH_INTERVAL: Duration = Duration::from_secs(5);
/// Looks in a row that find another network in use.
const MISSES: u32 = 2;
/// Looks for an IPv6 address at first, and then only every so many times.
const EARLY_LOOKS: u32 = 12;
const LATER_LOOKS: u32 = 12;
const ADDRESS_POLL: Duration = Duration::from_millis(250);

// <net/bpf.h>
const BIOCSBLEN: c_ulong = 0xc004_4266;
const BIOCPROMISC: c_ulong = 0x2000_4269;
const BIOCSETIF: c_ulong = 0x8020_426c;
const BIOCIMMEDIATE: c_ulong = 0x8004_4270;
const BIOCSHDRCMPLT: c_ulong = 0x8004_4275;
const BIOCSSEESENT: c_ulong = 0x8004_4277;
const BPF_DEVICES: u32 = 256;
/// About 40 full frames. More would only make them wait longer when the
/// radio is slower than the program that sends.
const BPF_BUFFER: u32 = 0x1_0000;

pub fn run(mac: &str) -> ExitCode {
    if !is_root() {
        println!("HATA: bu komutu \"ar9271 connect\" kendisi çalıştırır");
        return ExitCode::from(2);
    }
    // The end of the driver is the only way to stop, so that the interface
    // is always removed. Ctrl+C reaches this process too.
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        // SAFETY: ignoring a signal installs no handler.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let result = parse_mac(mac)
        .ok_or_else(|| io::Error::other("geçersiz MAC adresi"))
        .and_then(|mac| {
            let driver = from_stdin()?;
            let writer = Arc::new(Mutex::new(driver.try_clone()?));
            relay(driver, &writer, &mac, |_, _| {})
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("HATA: ağ arabirimi: {e}");
            ExitCode::FAILURE
        }
    }
}

pub fn is_root() -> bool {
    // SAFETY: no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// The stream that whoever started this program gave it as its input.
pub fn from_stdin() -> io::Result<UnixStream> {
    let stream = UnixStream::from(stdin().as_fd().try_clone_to_owned()?);
    match stream.peer_addr() {
        Ok(_) => Ok(stream),
        Err(_) => Err(io::Error::other("bu komut elle çalıştırılmaz")),
    }
}

/// Sets the interface up and moves frames until the driver is gone. Other
/// records from it go to `tell`.
pub fn relay(
    mut driver: UnixStream,
    writer: &Arc<Mutex<UnixStream>>,
    mac: &str,
    mut tell: impl FnMut(Kind, &[u8]),
) -> io::Result<()> {
    let _pair = Pair::create(mac)?;
    let mut tap = Tap::open(DRIVER)?;

    let mut from_tap = tap.device.try_clone()?;
    let buffer_len = tap.buffer_len;
    let to_driver = writer.clone();
    let write = move |kind, data: &[u8]| {
        let mut stream = to_driver.lock().map_err(|_| io::ErrorKind::BrokenPipe)?;
        write_record(&mut *stream, kind, data)
    };
    write(Kind::Ready, &[])?;
    thread::spawn(move || {
        let mut buffer = vec![0; buffer_len];
        loop {
            let len = match from_tap.read(&mut buffer) {
                Ok(len) => len,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.raw_os_error() == Some(libc::ENETDOWN) => {
                    thread::sleep(ADDRESS_POLL);
                    continue;
                }
                Err(_) => return,
            };
            for frame in packets(&buffer[..len]) {
                if (MIN_FRAME..=MAX_FRAME).contains(&frame.len())
                    && write(Kind::Frame, frame).is_err()
                {
                    return;
                }
            }
        }
    });

    let mut network = None;
    let result = loop {
        let (kind, data) = match read_record(&mut driver) {
            Ok(Some(record)) => record,
            Ok(None) | Err(_) => break Ok(()),
        };
        match kind {
            Kind::Frame => {}
            Kind::Up => {
                if network.is_none() {
                    network = Some((QuietCard::new(), Configuration::start()));
                }
                continue;
            }
            _ => {
                tell(kind, &data);
                continue;
            }
        }
        // A full queue drops the frame, as on any network, and so does an
        // interface that is off for a moment.
        if let Err(e) = tap.device.write(&data)
            && !matches!(
                e.raw_os_error(),
                Some(libc::ENOBUFS | libc::EAGAIN | libc::ENETDOWN)
            )
        {
            break Err(e);
        }
    };
    // The other thread still has a copy.
    let _ = driver.shutdown(Shutdown::Both);
    result
}

/// Address of our interface, once macOS has one for it.
pub fn address() -> Option<String> {
    let address = system(IPCONFIG, &["getifaddr", HOST]).ok()?;
    Some(address.trim().to_owned())
}

/// Canonical form of a unicast address, fit for a command line.
pub fn parse_mac(text: &str) -> Option<String> {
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
pub fn system(program: &str, args: &[&str]) -> io::Result<String> {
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
pub struct Pair;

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

    pub fn destroy() {
        // Fails if they do not exist, which is the usual case at the start.
        let _ = system(IPCONFIG, &["set", HOST, "NONE-V6"]);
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

/// The Mac's own Wi-Fi card, switched off. So close to the adapter, and on
/// the same channel, it makes the adapter deaf for seconds at a time.
/// Dropping this switches it on again.
struct QuietCard {
    devices: Vec<String>,
}

impl QuietCard {
    fn new() -> Self {
        let ports = system(NETWORKSETUP, &["-listallhardwareports"]).unwrap_or_default();
        let devices: Vec<_> = wifi_devices(&ports)
            .filter(|device| {
                system(NETWORKSETUP, &["-getairportpower", device])
                    .is_ok_and(|answer| answer.trim_end().ends_with(": On"))
                    && system(NETWORKSETUP, &["-setairportpower", device, "off"]).is_ok()
            })
            .map(str::to_owned)
            .collect();
        if !devices.is_empty() {
            println!(
                "Mac'in kendi Wi-Fi kartı kapatıldı, çünkü adaptörü bastırıyor. \
                 Bağlantı bitince geri açılacak."
            );
        }
        QuietCard { devices }
    }
}

impl Drop for QuietCard {
    fn drop(&mut self) {
        for device in &self.devices {
            if let Err(e) = system(NETWORKSETUP, &["-setairportpower", device, "on"]) {
                println!("Mac'in kendi Wi-Fi kartı geri açılamadı: {e}");
            }
        }
    }
}

/// From lines like `Hardware Port: Wi-Fi`, then `Device: en1`.
fn wifi_devices(ports: &str) -> impl Iterator<Item = &str> {
    let mut wifi = false;
    ports.lines().filter_map(move |line| {
        if let Some(name) = line.strip_prefix("Hardware Port: ") {
            wifi = matches!(name, "Wi-Fi" | "AirPort");
        }
        line.strip_prefix("Device: ").filter(|_| wifi)
    })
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

/// Has macOS ask for an address, and prefers this network over others while
/// it lives.
struct Configuration {
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Configuration {
    fn start() -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let thread = thread::spawn(move || {
            configure(&flag);
        });
        Configuration {
            cancelled,
            thread: Some(thread),
        }
    }
}

impl Drop for Configuration {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Keeps macOS on our interface until it is cancelled. Nobody would start it
/// again, so it never gives up.
fn configure(cancelled: &AtomicBool) {
    let mut announced = false;
    let mut told = String::new();
    let mut waiting = Instant::now();
    while !cancelled.load(Ordering::Relaxed) {
        match configure_once(cancelled, &mut announced) {
            Ok(true) => {
                told.clear();
                waiting = Instant::now();
            }
            Ok(false) if waiting.elapsed() >= ADDRESS_TIMEOUT && told.is_empty() => {
                told = "Modem hâlâ adres vermedi, denemeye devam ediliyor.".into();
                println!("{told}");
            }
            Ok(false) => {}
            Err(e) => {
                let problem = format!("HATA: macOS ağ ayarı: {e}, yeniden denenecek.");
                if problem != told {
                    println!("{problem}");
                    told = problem;
                }
                thread::park_timeout(RETRY);
            }
        }
    }
}

/// Gets an address and watches over it. `false` if none came in time.
fn configure_once(cancelled: &AtomicBool, announced: &mut bool) -> io::Result<bool> {
    let cancelled = || cancelled.load(Ordering::Relaxed);
    // While it starts, and perhaps later, macOS switches interfaces off that
    // it did not set up itself.
    for name in [HOST, DRIVER] {
        system(IFCONFIG, &[name, "up"])?;
    }
    system(IPCONFIG, &["set", HOST, "DHCP"])?;
    let deadline = Instant::now() + ADDRESS_ATTEMPT;
    let (service, address) = loop {
        if let Some(found) = service(Family::V4)? {
            break found;
        }
        if cancelled() || Instant::now() >= deadline {
            return Ok(false);
        }
        thread::park_timeout(ADDRESS_POLL);
    };
    let _preference = Preference::new(&service)?;
    if !*announced {
        println!("İNTERNET HAZIR: Safari ve diğer uygulamalar artık bu adaptörü kullanıyor.");
        println!("  Arabirim {HOST}, adres {address}");
        *announced = true;
    }
    // Besides the first, which must not suffer if this goes wrong. Many
    // networks have none.
    if let Err(e) = system(IPCONFIG, &["set", HOST, "AUTOMATIC-V6"]) {
        println!("IPv6 açılamadı: {e}");
    }
    let mut preference_v6 = None;
    let mut looks = 0;
    // macOS may set its networks up again, as it does while it starts.
    let mut misses = 0;
    while misses < MISSES && !cancelled() {
        thread::park_timeout(WATCH_INTERVAL);
        looks += 1;
        if preference_v6.is_none()
            && (looks <= EARLY_LOOKS || looks % LATER_LOOKS == 0)
            && let Some((id, _)) = self::service(Family::V6)?
        {
            preference_v6 = Some(Preference::new(&id)?);
            println!("IPv6 da hazır.");
        }
        misses = if is_primary()? { 0 } else { misses + 1 };
    }
    if !cancelled() {
        let left = state(&service)?;
        println!("macOS bu ağı bıraktı ({left}), yeniden ayarlanıyor.");
    }
    Ok(true)
}

/// Whether macOS sends its traffic through our interface.
fn is_primary() -> io::Result<bool> {
    let shown = scutil("show State:/Network/Global/IPv4")?;
    let ours = format!("PrimaryInterface : {HOST}");
    Ok(shown.lines().any(|l| l.trim() == ours))
}

/// For the log: what is left of the network's setting.
fn state(id: &str) -> io::Result<String> {
    let known = service(Family::V4)?.is_some_and(|(found, _)| found == id);
    let interface = system(IFCONFIG, &[HOST])?;
    let flags = interface.lines().next().unwrap_or_default().trim();
    Ok(format!("servis duruyor: {known}, {flags}"))
}

/// Makes macOS prefer a network service. The entry is temporary: it goes
/// away together with `scutil`, whose input closes when this is dropped, or
/// when this process ends in any other way.
struct Preference(Child);

impl Preference {
    fn new(service: &str) -> io::Result<Self> {
        let scutil = Command::new(SCUTIL)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let mut preference = Preference(scutil);
        let input = preference.0.stdin.as_mut();
        write!(
            input.ok_or(io::ErrorKind::BrokenPipe)?,
            "d.init\nd.add PrimaryRank First\n\
             add State:/Network/Service/{service} temporary\n"
        )?;
        Ok(preference)
    }
}

impl Drop for Preference {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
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

#[derive(Debug, Clone, Copy)]
enum Family {
    V4,
    V6,
}

impl Family {
    fn name(self) -> &'static str {
        match self {
            Family::V4 => "IPv4",
            Family::V6 => "IPv6",
        }
    }

    /// Whether it is one that a network gave us. macOS makes addresses up
    /// that only reach the neighbours.
    fn is_real(self, address: &str) -> bool {
        match self {
            Family::V4 => !address.starts_with("169.254."),
            Family::V6 => !address.to_ascii_lowercase().starts_with("fe80:"),
        }
    }
}

/// Identifier and address of our interface's network service, once it has a
/// real address.
fn service(family: Family) -> io::Result<Option<(String, String)>> {
    let name = family.name();
    let list = scutil(&format!("list State:/Network/Service/[^/]+/{name}"))?;
    for id in list.lines().filter_map(|line| service_id(line, name)) {
        let shown = scutil(&format!("show State:/Network/Service/{id}/{name}"))?;
        if let Some(address) = service_address(&shown, family) {
            return Ok(Some((id.to_owned(), address.to_owned())));
        }
    }
    Ok(None)
}

/// From a line like `subKey [0] = State:/Network/Service/ID/IPv4`.
fn service_id<'a>(line: &'a str, family: &str) -> Option<&'a str> {
    let (_, rest) = line.split_once("State:/Network/Service/")?;
    let id = rest.strip_suffix(family)?.strip_suffix('/')?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    (!id.is_empty() && id.bytes().all(plain)).then_some(id)
}

fn service_address(shown: &str, family: Family) -> Option<&str> {
    let mut lines = shown.lines().map(str::trim);
    if !lines
        .clone()
        .any(|l| l == format!("InterfaceName : {HOST}"))
    {
        return None;
    }
    lines.find(|l| l.starts_with("Addresses :"))?;
    // Each with its number in front.
    let addresses = lines.map_while(|l| Some(l.split_once(" : ")?.1));
    addresses
        .take_while(|a| !a.ends_with('{'))
        .find(|a| family.is_real(a))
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

    #[test]
    fn hardware_ports() {
        let ports = "\nHardware Port: Ethernet\nDevice: en0\nEthernet Address: 02:00:00:00:00:01\n\n\
                     Hardware Port: Wi-Fi\nDevice: en1\nEthernet Address: 02:00:00:00:00:02\n\n\
                     Hardware Port: Thunderbolt Bridge\nDevice: bridge0\n";
        assert_eq!(wifi_devices(ports).collect::<Vec<_>>(), ["en1"]);
        assert_eq!(wifi_devices("").count(), 0);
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
        let id = service_id(
            "  subKey [3] = State:/Network/Service/DHCP-feth9271/IPv4",
            "IPv4",
        );
        assert_eq!(id, Some("DHCP-feth9271"));
        assert_eq!(service_id("State:/Network/Service/a b/IPv4", "IPv4"), None);
        assert_eq!(service_id("  no key", "IPv4"), None);

        let shown = "<dictionary> {\n  Addresses : <array> {\n    0 : 10.0.0.5\n  }\n  \
                     InterfaceName : feth9271\n  Router : 10.0.0.1\n}\n";
        assert_eq!(service_address(shown, Family::V4), Some("10.0.0.5"));
        assert_eq!(
            service_address(&shown.replace("9271", "927"), Family::V4),
            None
        );
        assert_eq!(
            service_address(&shown.replace("10.0.0.5", "169.254.1.1"), Family::V4),
            None
        );

        let shown = "<dictionary> {\n  Addresses : <array> {\n    0 : fe80::1\n    1 : 2001:db8::5\n  }\n  \
                     InterfaceName : feth9271\n  Router : fe80::2\n}\n";
        assert_eq!(service_address(shown, Family::V6), Some("2001:db8::5"));
        let local = shown.replace("    1 : 2001:db8::5\n", "");
        assert_eq!(service_address(&local, Family::V6), None);
    }
}
