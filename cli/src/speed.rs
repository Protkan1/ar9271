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
const DOWNLOAD_TIME: Duration = Duration::from_secs(8);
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
    let rates: Vec<_> = net
        .link()
        .rates()
        .map(|(code, good, bad)| format!("{}:{good}/{bad}", rate_name(code)))
        .collect();
    log::info!("rates good/damaged: {}", rates.join(" "));
    println!("Hız başına sağlam/bozuk çerçeve: {}", rates.join("  "));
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
    let mut best = 0f64;
    println!("İndirme, önce şimdiki ayarla:");
    for (host, path) in FILES {
        best = best.max(measure(net, host, path, dns)?);
    }
    println!("İndirme, çip kareleri daha erken bildirirken:");
    net.link_mut().chip().report_frames_sooner()?;
    for (host, path) in FILES {
        best = best.max(measure(net, host, path, dns)?);
    }

    let no_loss = near.received == near.sent;
    if !no_loss {
        println!("Ping şartı tutmadı: modeme %0 kayıp gerekiyor");
    }
    let fast = best >= GOAL_MBPS;
    if !fast {
        println!("Hız şartı tutmadı: en az {GOAL_MBPS} Mbps gerekiyor");
    }
    Ok(no_loss && fast)
}

/// Downloads from one server and tells the speed and where frames got lost.
fn measure(
    net: &mut Net<Station<Adapter>>,
    host: &str,
    path: &str,
    dns: Ipv4Addr,
) -> Result<f64, StationError> {
    let address = match net.resolve(host, dns)? {
        Some(address) => address,
        None => {
            println!("  {host}: adresi bulunamadı");
            return Ok(0.0);
        }
    };
    let before = net.link().counters();
    let chip_before = net.link_mut().chip().firmware_counters()?;
    let result = net.download(address, host, path, DOWNLOAD_TIME)?;
    let after = net.link().counters();
    let chip = net.link_mut().chip().firmware_counters()?;
    log::info!("{host}: {result:?}\n  {before:?}\n  {after:?}\n  {chip_before:?}\n  {chip:?}");
    match result {
        Ok(d) => {
            let lost = after.lost - before.lost;
            let sent = after.received - before.received + lost;
            println!(
                "  {host}: {:.1} Mbps, {sent} çerçeveden {lost} kayıp (%{:.1}), {} bozuk, \
                 taşma {}, yer yok {}, bellek yok {}",
                d.mbps(),
                lost as f64 * 100.0 / sent.max(1) as f64,
                after.damaged - before.damaged,
                chip.rx_overruns - chip_before.rx_overruns,
                chip.rx_out_of_buffers - chip_before.rx_out_of_buffers,
                chip.rx_no_memory - chip_before.rx_no_memory
            );
            return Ok(d.mbps());
        }
        Err(HttpError::NoConnection) => println!("  {host}: bağlanılamadı"),
        Err(HttpError::NoAnswer) => println!("  {host}: cevap vermedi"),
        Err(HttpError::Status(s)) => println!("  {host}: dosyayı vermedi: {s}"),
    }
    Ok(0.0)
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

/// Mbps of a hardware rate code.
fn rate_name(code: u8) -> String {
    match code {
        0x1b => "1".into(),
        0x1a | 0x1e => "2".into(),
        0x19 | 0x1d => "5.5".into(),
        0x18 | 0x1c => "11".into(),
        0x0b => "6".into(),
        0x0f => "9".into(),
        0x0a => "12".into(),
        0x0e => "18".into(),
        0x09 => "24".into(),
        0x0d => "36".into(),
        0x08 => "48".into(),
        0x0c => "54".into(),
        other => format!("{other:#04x}"),
    }
}
