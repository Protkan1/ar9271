//! The commands that talk to the background service, and what they say.
//!
//! The service listens on a socket that only administrators can open. macOS
//! lets the same people choose Wi-Fi networks.

use std::io;
use std::os::unix::net::UnixStream;
use std::thread::sleep;
use std::time::{Duration, Instant};

use ar9271_core::rx::readable;
use ar9271_core::station;
use ar9271_core::usb::Error;

use crate::Heard;
use crate::bridge::{Kind, Record, read_record, write_record};
use crate::connect::ask_number;
use crate::secret::{Kinds, MAX_SSID, Secret, ask_lock};
use crate::service::{SOCKET, installed};

/// Longer than the service takes for anything.
const TIMEOUT: Duration = Duration::from_secs(120);
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// A network as `scan` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nearby {
    pub signal_dbm: i8,
    pub channel: u8,
    pub usable: bool,
    pub known: bool,
    pub kinds: Kinds,
    pub ssid: Vec<u8>,
}

impl From<&Heard> for Nearby {
    fn from(heard: &Heard) -> Self {
        Nearby {
            signal_dbm: heard.signal_dbm.clamp(-128, 0) as i8,
            channel: heard.channel,
            usable: station::check(&heard.beacon).is_ok(),
            known: false,
            kinds: (&heard.beacon).into(),
            ssid: heard.beacon.ssid.clone(),
        }
    }
}

impl Nearby {
    /// Whether this is the network that the secret is for.
    pub fn opens_with(&self, secret: &Secret) -> bool {
        self.ssid == secret.ssid && secret.lock.fits(self.kinds)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let Kinds { open, wpa2, wpa3 } = self.kinds;
        let flags = [self.usable, self.known, open, wpa2, wpa3];
        let flags = flags.iter().rev().fold(0, |all, f| all << 1 | u8::from(*f));
        let mut out = vec![self.signal_dbm as u8, self.channel, flags];
        out.extend(&self.ssid);
        out
    }

    pub fn parse(data: &[u8]) -> Option<Self> {
        let [signal, channel, flags, ssid @ ..] = data else {
            return None;
        };
        (ssid.len() <= MAX_SSID).then(|| Nearby {
            signal_dbm: *signal as i8,
            channel: *channel,
            usable: flags & 1 != 0,
            known: flags & 2 != 0,
            kinds: Kinds {
                open: flags & 4 != 0,
                wpa2: flags & 8 != 0,
                wpa3: flags & 16 != 0,
            },
            ssid: ssid.to_vec(),
        })
    }
}

/// The service takes a moment to start, after an update for example.
fn reach_service() -> io::Result<UnixStream> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match UnixStream::connect(SOCKET) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// Sends a request and hands every answer but the last to `each`. The last
/// one says how it went.
fn ask(kind: Kind, data: &[u8], mut each: impl FnMut(Record)) -> Result<String, String> {
    if !installed() {
        return Err("arka plan hizmeti kurulu değil. Kurmak için: ar9271 install".into());
    }
    let mut talk = || -> io::Result<Result<String, String>> {
        let mut stream = reach_service()?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        write_record(&mut stream, kind, data)?;
        loop {
            let (kind, data) = read_record(&mut stream)?.ok_or(io::ErrorKind::UnexpectedEof)?;
            match kind {
                Kind::Done => return Ok(Ok(readable(&data))),
                Kind::Problem => return Ok(Err(readable(&data))),
                _ => each((kind, data)),
            }
        }
    };
    match talk() {
        Ok(answer) => answer,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            Err("bu komut için yönetici hesabı gerekiyor".into())
        }
        Err(e) => Err(format!("arka plan hizmeti cevap vermiyor: {e}")),
    }
}

fn tell(answer: Result<String, String>) -> Result<bool, Error> {
    match &answer {
        Ok(text) => println!("{text}"),
        Err(text) => println!("HATA: {text}"),
    }
    Ok(answer.is_ok())
}

/// Networks with a name, strongest first.
pub fn look() -> Result<Vec<Nearby>, String> {
    let mut list: Vec<Nearby> = Vec::new();
    ask(Kind::Scan, &[], |(kind, data)| {
        if kind == Kind::Nearby
            && let Some(n) = Nearby::parse(&data)
        {
            list.push(n);
        }
    })?;
    // Strongest first already; one line for a name is enough, except that one
    // with less security must not hide the real one.
    let mut names = std::collections::HashSet::new();
    list.retain(|n| !n.ssid.is_empty() && names.insert((n.ssid.clone(), n.kinds)));
    Ok(list)
}

fn show(n: &Nearby) -> String {
    let known = if n.known { ", kayıtlı" } else { "" };
    let name = readable(&n.ssid);
    let open = match n.kinds {
        Kinds { open: true, .. } => ", ŞİFRESİZ",
        Kinds { wpa3: true, .. } => ", WPA3",
        _ => "",
    };
    format!(
        "{name}  ({} dBm, kanal {}{open}{known})",
        n.signal_dbm, n.channel
    )
}

pub fn scan() -> Result<bool, Error> {
    println!("Ağlar aranıyor...");
    let list = match look() {
        Ok(list) => list,
        Err(e) => return tell(Err(e)),
    };
    println!();
    for n in &list {
        let mark = if n.usable { "" } else { "  [desteklenmiyor]" };
        println!("  {}{mark}", show(n));
    }
    if list.is_empty() {
        println!("Hiç ağ duyulmadı.");
    } else {
        println!("\nBağlanmak için: ar9271 connect");
    }
    Ok(!list.is_empty())
}

/// Joins a network whose key the service has.
pub fn join_known(ssid: &[u8]) -> Result<String, String> {
    ask(Kind::Join, ssid, |_| {})
}

/// Joins a network and has its key kept if that works.
pub fn join_new(secret: &Secret) -> Result<String, String> {
    ask(Kind::Network, &secret.to_bytes(), |_| {})
}

pub fn leave() -> Result<String, String> {
    ask(Kind::Disconnect, &[], |_| {})
}

pub fn connect() -> Result<bool, Error> {
    println!("Ağlar aranıyor...");
    let mut list = match look() {
        Ok(list) => list,
        Err(e) => return tell(Err(e)),
    };
    println!();
    for n in list.iter().filter(|n| !n.usable) {
        println!("  -  {}  [desteklenmiyor]", show(n));
    }
    list.retain(|n| n.usable);
    if list.is_empty() {
        return tell(Err("bağlanılabilecek ağ duyulmadı".into()));
    }
    for (i, n) in list.iter().enumerate() {
        println!("{:>3}  {}", i + 1, show(n));
    }
    let Some(at) = ask_number("Ağ numarası: ", list.len()) else {
        return Ok(false);
    };
    let network = &list[at];
    let answer = if network.known {
        println!("Bağlanılıyor...");
        join_known(&network.ssid)
    } else {
        let Some(lock) = ask_lock(network.kinds, &network.ssid) else {
            return Ok(false);
        };
        println!("Bağlanılıyor...");
        join_new(&Secret {
            lock,
            ssid: network.ssid.clone(),
        })
    };
    let failed = answer.is_err();
    let done = tell(answer)?;
    if failed && network.known {
        println!("Parolası değiştiyse önce unutturun: ar9271 forget");
    }
    Ok(done)
}

pub fn disconnect() -> Result<bool, Error> {
    tell(leave())
}

/// What the service is doing, and the names of the known networks.
pub fn summary() -> (Result<String, String>, Vec<String>) {
    let mut known = Vec::new();
    let answer = ask(Kind::Status, &[], |(kind, ssid)| {
        if kind == Kind::Network {
            known.push(readable(&ssid));
        }
    });
    (answer, known)
}

/// Strength of the lock and name of the network that is joined.
pub fn joined() -> Result<Option<(u8, Vec<u8>)>, String> {
    let mut joined = None;
    ask(Kind::Status, &[], |(kind, data)| {
        if kind == Kind::Joined {
            joined = data.split_first().map(|(s, ssid)| (*s, ssid.to_vec()));
        }
    })?;
    Ok(joined)
}

pub fn status() -> Result<bool, Error> {
    let (answer, known) = summary();
    let done = tell(answer)?;
    if done && !known.is_empty() {
        println!("Kayıtlı ağlar: {}", known.join(", "));
    }
    Ok(done)
}

pub fn forget() -> Result<bool, Error> {
    let mut known = Vec::new();
    let answer = ask(Kind::Status, &[], |(kind, ssid)| {
        if kind == Kind::Network {
            known.push(ssid);
        }
    });
    if let Err(e) = answer {
        return tell(Err(e));
    }
    if known.is_empty() {
        println!("Kayıtlı ağ yok.");
        return Ok(true);
    }
    for (i, ssid) in known.iter().enumerate() {
        println!("{:>3}  {}", i + 1, readable(ssid));
    }
    match ask_number("Silinecek ağ: ", known.len()) {
        Some(at) => tell(ask(Kind::Forget, &known[at], |_| {})),
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::Lock;

    #[test]
    fn secrets() {
        let lock = |wpa3| Lock::new(wpa3, "password", b"IEEE");
        let secret = |lock| Secret {
            lock,
            ssid: b"name".to_vec(),
        };
        let nearby = |wpa2, wpa3| Nearby {
            signal_dbm: -50,
            channel: 1,
            usable: true,
            known: false,
            kinds: Kinds {
                open: false,
                wpa2,
                wpa3,
            },
            ssid: b"name".to_vec(),
        };
        assert!(nearby(true, true).opens_with(&secret(lock(true))));
        assert!(!nearby(true, false).opens_with(&secret(lock(true))));
        assert!(!nearby(false, true).opens_with(&secret(lock(false))));
        assert!(!nearby(true, true).opens_with(&secret(Lock::Open)));
    }

    #[test]
    fn nearby_networks() {
        let n = Nearby {
            signal_dbm: -45,
            channel: 11,
            usable: true,
            known: false,
            kinds: Kinds {
                open: false,
                wpa2: true,
                wpa3: true,
            },
            ssid: b"name".to_vec(),
        };
        assert_eq!(Nearby::parse(&n.to_bytes()), Some(n));
        assert_eq!(Nearby::parse(&[1, 2]), None);
        assert_eq!(Nearby::parse(&[0; 36]), None);
    }
}
