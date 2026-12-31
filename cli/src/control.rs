//! The commands that talk to the background service, and what they say.
//!
//! The service listens on a socket that only administrators can open. macOS
//! lets the same people choose Wi-Fi networks.

use std::io;
use std::os::unix::net::UnixStream;
use std::thread::sleep;
use std::time::{Duration, Instant};

use ar9271_core::ccmp::Key;
use ar9271_core::rx::readable;
use ar9271_core::station;
use ar9271_core::usb::Error;
use zeroize::Zeroizing;

use crate::Heard;
use crate::bridge::{Kind, Record, read_record, write_record};
use crate::connect::{ask_key, ask_number};
use crate::service::{SOCKET, installed};

const MAX_SSID: usize = 32;
const KEY_LEN: usize = 32;
/// Longer than the service takes for anything.
const TIMEOUT: Duration = Duration::from_secs(120);
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Key and name of a network.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret {
    pub key: Key<KEY_LEN>,
    pub ssid: Vec<u8>,
}

impl Secret {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let (key, ssid) = data.split_first_chunk::<KEY_LEN>()?;
        (1..=MAX_SSID).contains(&ssid.len()).then(|| Secret {
            key: (*key).into(),
            ssid: ssid.to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        [&self.key[..], &self.ssid].concat().into()
    }
}

/// A network as `scan` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nearby {
    pub signal_dbm: i8,
    pub channel: u8,
    pub usable: bool,
    pub known: bool,
    pub ssid: Vec<u8>,
}

impl From<&Heard> for Nearby {
    fn from(heard: &Heard) -> Self {
        Nearby {
            signal_dbm: heard.signal_dbm.clamp(-128, 0) as i8,
            channel: heard.channel,
            usable: station::check(&heard.beacon).is_ok(),
            known: false,
            ssid: heard.beacon.ssid.clone(),
        }
    }
}

impl Nearby {
    pub fn to_bytes(&self) -> Vec<u8> {
        let flags = u8::from(self.usable) | u8::from(self.known) << 1;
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
    // Strongest first already; one line for a name is enough.
    let mut names = std::collections::HashSet::new();
    list.retain(|n| !n.ssid.is_empty() && names.insert(n.ssid.clone()));
    Ok(list)
}

fn show(n: &Nearby) -> String {
    let known = if n.known { ", kayıtlı" } else { "" };
    let name = readable(&n.ssid);
    format!("{name}  ({} dBm, kanal {}{known})", n.signal_dbm, n.channel)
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
    list.retain(|n| n.usable);
    if list.is_empty() {
        return tell(Err("bağlanılabilecek ağ duyulmadı".into()));
    }
    println!();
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
        let Some(key) = ask_key(&network.ssid) else {
            return Ok(false);
        };
        println!("Bağlanılıyor...");
        join_new(&Secret {
            key,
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
    let answer = ask(Kind::Status, &[], |(_, ssid)| known.push(readable(&ssid)));
    (answer, known)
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
    if let Err(e) = ask(Kind::Status, &[], |(_, ssid)| known.push(ssid)) {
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

    #[test]
    fn secrets() {
        for len in 0..80 {
            let data = vec![7; len];
            let secret = Secret::parse(&data);
            assert_eq!(secret.is_some(), (33..=64).contains(&len));
            assert!(secret.is_none_or(|s| *s.to_bytes() == data));
        }
    }

    #[test]
    fn nearby_networks() {
        let n = Nearby {
            signal_dbm: -45,
            channel: 11,
            usable: true,
            known: false,
            ssid: b"name".to_vec(),
        };
        assert_eq!(Nearby::parse(&n.to_bytes()), Some(n));
        assert_eq!(Nearby::parse(&[1, 2]), None);
        assert_eq!(Nearby::parse(&[0; 36]), None);
    }
}
