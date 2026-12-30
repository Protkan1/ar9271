//! Stage 4: a real address, pings and a download through the adapter.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use ar9271_core::station::{Station, StationError};
use ar9271_core::usb::{Adapter, Error};

use crate::connect::{explain, finish, join};
use crate::net::{HttpError, Link, Net, Ping};

const PINGS: u16 = 100;
const PING_INTERVAL: Duration = Duration::from_millis(100);
const INTERNET: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
const DOWNLOAD_TIME: Duration = Duration::from_secs(15);
const GOAL_MBPS: f64 = 5.0;
/// Public test files that are served without TLS.
const FILES: [(&str, &str); 3] = [
    ("cachefly.cachefly.net", "/100mb.test"),
    ("proof.ovh.net", "/files/100Mb.dat"),
    ("speedtest.tele2.net", "/100MB.zip"),
];

impl Link for Station<Adapter> {
    type Error = StationError;

    fn send(&mut self, frame: &[u8]) -> Result<(), StationError> {
        Station::send(self, frame)
    }

    fn receive(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, StationError> {
        Station::receive(self, deadline)
    }
}

pub fn test() -> Result<bool, Error> {
    let Some((station, mac)) = join()? else {
        return Ok(false);
    };
    let seed = station.seed();
    let mut net = Net::new(station, mac.0, seed);
    let passed = match run(&mut net) {
        Ok(passed) => passed,
        Err(e) => {
            log::error!("connection lost: {e}");
            println!("HATA: bağlantı koptu: {}", explain(&e));
            false
        }
    };
    let (c, tx) = (net.link().counters(), net.link().tx_counters());
    log::info!("{c:?} {tx:?}");
    println!(
        "Telsiz: {} dBm, alınan {}, çözülemeyen {}, tekrar {}, gönderilen {} (onaylı {}, kayıp {})",
        c.signal_dbm,
        c.received,
        c.undecryptable,
        c.replayed,
        tx.sent,
        tx.acked,
        tx.failed + tx.unknown
    );
    if passed {
        println!("AŞAMA 4 GEÇTİ");
    } else {
        println!("HATA: Aşama 4 geçmedi");
    }
    finish(net.into_link().leave());
    Ok(passed)
}

fn run(net: &mut Net<Station<Adapter>>) -> Result<bool, StationError> {
    let started = Instant::now();
    let Some(lease) = net.configure()? else {
        println!("HATA: modem adres vermedi");
        return Ok(false);
    };
    println!(
        "Adres alındı: {} ({} ms)",
        lease.address,
        started.elapsed().as_millis()
    );
    let Some(router) = lease.router else {
        println!("HATA: modem ağ geçidi bildirmedi");
        return Ok(false);
    };

    // The first packet also has to find the peer's hardware address.
    net.ping(router, 1, PING_INTERVAL)?;
    let near = net.ping(router, PINGS, PING_INTERVAL)?;
    show("modem", near);
    let far = net.ping(INTERNET, PINGS / 2, PING_INTERVAL)?;
    show("internet", far);

    let dns = lease.dns.first().copied().unwrap_or(INTERNET);
    let mut speed = None;
    for (host, path) in FILES {
        let address = match net.resolve(host, dns)? {
            Some(address) => address,
            None => match net.resolve(host, INTERNET)? {
                Some(address) => address,
                None => {
                    println!("{host}: adresi bulunamadı");
                    continue;
                }
            },
        };
        println!(
            "{host} üzerinden {} saniye indiriliyor...",
            DOWNLOAD_TIME.as_secs()
        );
        match net.download(address, host, path, DOWNLOAD_TIME)? {
            Ok(d) => {
                println!(
                    "İndirme: {:.1} MB, {:.1} saniye, {:.1} Mbps",
                    d.bytes as f64 / 1e6,
                    d.elapsed.as_secs_f64(),
                    d.mbps()
                );
                speed = Some(d.mbps());
                break;
            }
            Err(HttpError::NoConnection) => println!("  sunucuya bağlanılamadı"),
            Err(HttpError::NoAnswer) => println!("  sunucu cevap vermedi"),
            Err(HttpError::Status(s)) => println!("  sunucu dosyayı vermedi: {s}"),
        }
    }

    let no_loss = near.received == near.sent;
    if !no_loss {
        println!("Ping şartı tutmadı: modeme %0 kayıp gerekiyor");
    }
    let fast = speed.is_some_and(|s| s >= GOAL_MBPS);
    if !fast {
        println!("Hız şartı tutmadı: en az {GOAL_MBPS} Mbps gerekiyor");
    }
    Ok(no_loss && fast)
}

fn show(what: &str, p: Ping) {
    let lost = p.sent - p.received;
    println!(
        "Ping {what}: {} gönderildi, {lost} kayıp (%{:.0}), ortalama {:.1} ms, en uzun {:.1} ms",
        p.sent,
        f64::from(lost) * 100.0 / f64::from(p.sent.max(1)),
        p.average.as_secs_f64() * 1e3,
        p.worst.as_secs_f64() * 1e3
    );
}
