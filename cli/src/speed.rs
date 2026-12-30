//! Stage 4: a real address, pings and a download through the adapter.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use ar9271_core::station::{Offer, Station, StationError};
use ar9271_core::usb::{Adapter, Error};

use crate::connect::{explain, finish, join, pick};
use crate::net::{HttpError, Lease, Link, Net, Ping};

const WARM_UP: Duration = Duration::from_secs(15);
const PINGS: u16 = 100;
const PING_INTERVAL: Duration = Duration::from_millis(100);
const INTERNET: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
const DOWNLOAD_TIME: Duration = Duration::from_secs(10);
const GOAL_MBPS: f64 = 5.0;
/// A public test file that is served without TLS.
const FILE: (&str, &str) = ("cachefly.cachefly.net", "/100mb.test");

impl Link for Station<Adapter> {
    type Error = StationError;

    fn send(&mut self, frame: &[u8]) -> Result<(), StationError> {
        Station::send(self, frame)
    }

    fn receive(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, StationError> {
        Station::receive(self, deadline)
    }
}

/// Ways to introduce ourselves, from the least to the most. The access point
/// picks its rate by this.
const VARIANTS: [(&str, Offer, bool); 5] = [
    ("A: şimdiki", offer(false, false, false), false),
    (
        "B: zorunlu hızlar işaretli",
        offer(true, false, false),
        false,
    ),
    ("C: B + WMM", offer(true, true, false), false),
    ("D: C + 802.11n", offer(true, true, true), false),
    ("E: D + alıcı kalibrasyonu", offer(true, true, true), true),
];

const fn offer(basic_rates: bool, multimedia: bool, high_throughput: bool) -> Offer {
    Offer {
        basic_rates,
        multimedia,
        high_throughput,
    }
}

pub fn test() -> Result<bool, Error> {
    let Some((network, key)) = pick()? else {
        return Ok(false);
    };
    let mut lease = None;
    let mut results = Vec::new();
    for (name, offer, calibrated) in VARIANTS {
        println!("\n--- {name}");
        log::info!("variant {name}");
        let Some((station, mac)) = join(&network, key, offer, calibrated)? else {
            results.push((name, 0.0, false));
            continue;
        };
        let seed = station.seed();
        let mut net = Net::new(station, mac.0, seed);
        let (speed, no_loss) = match run(&mut net, &mut lease) {
            Ok(result) => result,
            Err(e) => {
                log::error!("connection lost: {e}");
                println!("HATA: bağlantı koptu: {}", explain(&e));
                (0.0, false)
            }
        };
        log::info!("{:?} {:?}", net.link().counters(), net.link().tx_counters());
        results.push((name, speed, no_loss));
        finish(net.into_link().leave());
    }

    println!("\nSonuç:");
    for (name, speed, no_loss) in &results {
        let ping = if *no_loss { "%0 kayıp" } else { "kayıp var" };
        println!("  {name}: {speed:.1} Mbps, ping {ping}");
    }
    let passed = results.iter().any(|(_, s, ok)| *ok && *s >= GOAL_MBPS);
    if passed {
        println!("AŞAMA 4 GEÇTİ");
    } else {
        println!("HATA: Aşama 4 geçmedi");
    }
    Ok(passed)
}

/// Download speed, and whether every ping came back.
fn run(
    net: &mut Net<Station<Adapter>>,
    lease: &mut Option<Lease>,
) -> Result<(f64, bool), StationError> {
    match lease {
        Some(lease) => net.use_lease(lease),
        None => *lease = net.configure()?,
    }
    let Some(lease) = lease else {
        println!("HATA: modem adres vermedi");
        return Ok((0.0, false));
    };
    let Some(router) = lease.router else {
        println!("HATA: modem ağ geçidi bildirmedi");
        return Ok((0.0, false));
    };
    // The access point lets traffic through only after a while.
    let started = Instant::now();
    while net.ping(router, 1, PING_INTERVAL)?.received == 0 {
        if started.elapsed() > WARM_UP {
            println!("HATA: modem ping'e cevap vermiyor");
            return Ok((0.0, false));
        }
    }
    let ping = net.ping(router, PINGS, PING_INTERVAL)?;
    show("modem", ping);
    let dns = lease.dns.first().copied().unwrap_or(INTERNET);
    let speed = measure(net, FILE.0, FILE.1, dns)?;
    Ok((speed, ping.received == ping.sent))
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
    net.link_mut().take_rates();
    let before = net.link().counters();
    let chip_before = net.link_mut().chip().firmware_counters()?;
    let result = net.download(address, host, path, DOWNLOAD_TIME)?;
    let after = net.link().counters();
    let chip = net.link_mut().chip().firmware_counters()?;
    log::info!("{host}: {result:?}\n  {before:?}\n  {after:?}\n  {chip_before:?}\n  {chip:?}");
    let rates = net.link_mut().take_rates();
    log::info!("rates: {rates:?}");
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
            for (code, r) in rates {
                println!(
                    "    {} Mbps ile gelen: {} sağlam ({} tekrar deneme), {} bozuk",
                    rate_name(code),
                    r.good,
                    r.retried,
                    r.damaged
                );
            }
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
        0x80..=0x87 => format!("MCS{}", code & 7),
        other => format!("{other:#04x}"),
    }
}
