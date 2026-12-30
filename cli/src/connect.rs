//! Stage 3: joins a network and stays connected.

use std::collections::{BTreeMap, HashSet};
use std::io::{Write, stdin, stdout};
use std::time::{Duration, Instant};

use ar9271_core::chip::Chip;
use ar9271_core::eeprom::Mac;
use ar9271_core::radio;
use ar9271_core::rx::{Received, Stream};
use ar9271_core::station::{self, Station, StationError};
use ar9271_core::usb::{Adapter, Error};
use ar9271_core::wpa;

use crate::speed::rate_name;
use crate::{Heard, dhcp, listen, start};

const CALIBRATION_TIMEOUT: Duration = Duration::from_secs(5);
const SURVEY_TIME: Duration = Duration::from_secs(5);
const GOAL: Duration = Duration::from_secs(10 * 60);
const REPORT_INTERVAL: Duration = Duration::from_secs(30);
/// Until the first answer; then only with every report.
const DISCOVER_INTERVAL: Duration = Duration::from_secs(3);

pub fn connect() -> Result<bool, Error> {
    let Some((station, mac)) = join()? else {
        return Ok(false);
    };
    println!("10 dakika bekleniyor.");
    let (chip, passed) = hold(station, mac);
    finish(chip);
    Ok(passed)
}

/// Lets the user pick a network and joins it. Failures are already told.
pub fn join() -> Result<Option<(Station<Adapter>, Mac)>, Error> {
    println!("Ağlar aranıyor...");
    let (mut chip, eeprom) = start(1)?;
    let mut list = listen(&mut chip, &eeprom)?;
    // Nobody reads the adapter while the user types, so leave it idle.
    chip.cold_reset()?.reconnect()?;

    let mut names = HashSet::new();
    list.retain(|n| !n.beacon.ssid.is_empty() && names.insert(n.beacon.ssid.clone()));
    let Some(network) = choose(list) else {
        return Ok(None);
    };
    let Some(master_key) = ask_key(&network.beacon.ssid) else {
        return Ok(None);
    };

    println!("Bağlanılıyor...");
    let (mut chip, eeprom) = start(network.channel)?;
    chip.tune(&eeprom, radio::frequency(network.channel).unwrap())?;
    println!("Alıcı kalibrasyondan önce, ağdaki herkesten duyulan:");
    survey(&mut chip)?;
    calibrate(&mut chip)?;
    println!("Kalibrasyondan sonra:");
    survey(&mut chip)?;
    let started = Instant::now();
    let mac = eeprom.mac();
    let station = match Station::join(chip, mac, network.beacon, master_key) {
        Ok(station) => station,
        Err((e, chip)) => {
            log::error!("join: {e}, {:?}", chip.tx_counters());
            println!("HATA: {}", explain(&e));
            println!("  Gönderilen: {:?}", chip.tx_counters());
            finish(chip);
            return Ok(None);
        }
    };
    println!(
        "BAĞLANDI ({} ms), WPA2 anahtarları kuruldu.",
        started.elapsed().as_millis()
    );
    Ok(Some((station, mac)))
}

/// Corrects the receiver with the help of whatever is on the air.
fn calibrate(chip: &mut Chip<Adapter>) -> Result<(), Error> {
    let started = Instant::now();
    chip.start_iq_calibration()?;
    while started.elapsed() < CALIBRATION_TIMEOUT {
        chip.receive_data(Instant::now() + Duration::from_millis(50))?;
        if chip.finish_iq_calibration()? {
            println!(
                "Alıcı kalibre edildi ({} ms)",
                started.elapsed().as_millis()
            );
            return Ok(());
        }
    }
    println!("UYARI: alıcı kalibrasyonu bitmedi");
    Ok(())
}

/// Counts everyone's data frames by rate, without looking inside.
fn survey(chip: &mut Chip<Adapter>) -> Result<(), Error> {
    let mut rates: BTreeMap<u8, (u32, u32)> = BTreeMap::new();
    let mut stream = Stream::default();
    chip.listen_to_all(true)?;
    let deadline = Instant::now() + SURVEY_TIME;
    while Instant::now() < deadline {
        let Some(data) = chip.receive_data(deadline)? else {
            break;
        };
        for rx in stream.push(&data).iter().filter_map(|p| Received::parse(p)) {
            if rx.frame.first().is_none_or(|t| t & 0x0c != 0x08) {
                continue;
            }
            let count = rates.entry(rx.rate).or_default();
            if rx.damaged() {
                count.1 += 1;
            } else {
                count.0 += 1;
            }
        }
    }
    chip.listen_to_all(false)?;
    log::info!("survey: {rates:?}");
    if rates.is_empty() {
        println!("  hiç veri karesi yok");
    }
    for (code, (good, damaged)) in rates {
        println!("  {} Mbps: {good} sağlam, {damaged} bozuk", rate_name(code));
    }
    Ok(())
}

pub fn finish(chip: Chip<Adapter>) {
    if let Err(e) = chip.cold_reset().and_then(Adapter::reconnect) {
        println!("Adaptör sıfırlanamadı: {e}. Çıkarıp takın.");
    }
}

/// Stays connected until the goal or a failure.
fn hold(mut station: Station<Adapter>, mac: Mac) -> (Chip<Adapter>, bool) {
    let started = Instant::now();
    let mut next_report = started + REPORT_INTERVAL;
    let mut next_discover = started;
    let (mut asked, mut offers) = (0u32, 0u32);
    let result = loop {
        let now = Instant::now();
        if now >= started + GOAL {
            break Ok(());
        }
        if now >= next_discover {
            // Alternates between both kinds of answer, so that both keys
            // are used.
            let frame = dhcp::discover(mac, asked, asked % 2 == 1);
            asked += 1;
            next_discover = now
                + if offers < 2 {
                    DISCOVER_INTERVAL
                } else {
                    REPORT_INTERVAL
                };
            if let Err(e) = station.send(&frame) {
                break Err(e);
            }
        }
        if now >= next_report {
            next_report += REPORT_INTERVAL;
            report(&station, started, offers, asked);
        }
        match station.receive(next_discover.min(next_report)) {
            Ok(Some(frame)) => {
                if let Some(ip) = (0..asked).rev().find_map(|t| dhcp::offer(&frame, t)) {
                    if offers == 0 {
                        println!(
                            "Modem cevap verdi, önerilen adres {ip}. Şifreli trafik iki yönde de çalışıyor."
                        );
                    }
                    offers += 1;
                }
            }
            Ok(None) => {}
            Err(e) => break Err(e),
        }
    };
    report(&station, started, offers, asked);
    log::info!("{:?} {:?}", station.counters(), station.tx_counters());
    let passed = match result {
        Err(e) => {
            log::error!("connection lost: {e}");
            println!(
                "HATA: {} saniye sonra koptu: {}",
                started.elapsed().as_secs(),
                explain(&e)
            );
            false
        }
        Ok(()) if offers == 0 => {
            println!("HATA: 10 dakika bağlı kaldı ama modem DHCP'ye hiç cevap vermedi");
            false
        }
        Ok(()) => {
            println!("AŞAMA 3 GEÇTİ: 10 dakika kopmadı");
            true
        }
    };
    (station.leave(), passed)
}

fn report(station: &Station<Adapter>, started: Instant, offers: u32, asked: u32) {
    let (c, tx) = (station.counters(), station.tx_counters());
    let s = started.elapsed().as_secs();
    println!(
        "{:02}:{:02}  {} dBm, beacon {}, alınan {}, çözülemeyen {}, tekrar {}, \
         gönderilen {} (onaylı {}, kayıp {}), DHCP {offers}/{asked}, grup anahtarı {}",
        s / 60,
        s % 60,
        c.signal_dbm,
        c.beacons,
        c.received,
        c.undecryptable,
        c.replayed,
        tx.sent,
        tx.acked,
        tx.failed + tx.unknown,
        c.group_updates
    );
}

fn choose(list: Vec<Heard>) -> Option<Heard> {
    let (usable, other): (Vec<_>, Vec<_>) = list
        .into_iter()
        .partition(|n| station::check(&n.beacon).is_ok());
    println!();
    for n in &other {
        let why = station::check(&n.beacon).err();
        println!(
            "  -  {} (kullanılamıyor: {})",
            n.beacon.name(),
            why.map_or(String::new(), |e| explain(&e))
        );
    }
    if usable.is_empty() {
        println!("HATA: Bağlanılabilecek ağ duyulmadı");
        return None;
    }
    for (i, n) in usable.iter().enumerate() {
        println!(
            "{:>3}  {}  ({} dBm, kanal {})",
            i + 1,
            n.beacon.name(),
            n.signal_dbm,
            n.channel
        );
    }
    loop {
        print!("Ağ numarası: ");
        let _ = stdout().flush();
        let mut line = String::new();
        if !stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            println!();
            return None;
        }
        if let Ok(n) = line.trim().parse::<usize>()
            && (1..=usable.len()).contains(&n)
        {
            return usable.into_iter().nth(n - 1);
        }
        println!("1 ile {} arasında bir numara yazın.", usable.len());
    }
}

/// Asks for the password on the terminal, without showing or logging it.
fn ask_key(ssid: &[u8]) -> Option<[u8; 32]> {
    loop {
        let password = match rpassword::prompt_password("Wi-Fi parolası (yazarken görünmez): ") {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => return None,
            Err(e) => {
                println!("HATA: parola okunamadı: {e}");
                return None;
            }
        };
        if (8..=63).contains(&password.len()) {
            return Some(wpa::master_key(password.as_bytes(), ssid));
        }
        println!("WPA2 parolası 8 ile 63 karakter arasında olur. Vazgeçmek için boş bırakın.");
    }
}

pub fn explain(e: &StationError) -> String {
    match e {
        StationError::Driver(e) => e.to_string(),
        StationError::Unsupported(u) => match u {
            wpa::Unsupported::NoRsn => "WPA2 yok",
            wpa::Unsupported::GroupCipher | wpa::Unsupported::PairwiseCipher => {
                "AES yerine eski TKIP şifrelemesi"
            }
            wpa::Unsupported::KeyManagement => "WPA2 parolası yerine WPA3 ya da kurumsal giriş",
            wpa::Unsupported::ManagementProtection => "zorunlu yönetim çerçevesi koruması",
        }
        .into(),
        StationError::Rates => "desteklenmeyen hız zorunlu".into(),
        StationError::NoAnswer(what) => format!("modem cevap vermedi ({what})"),
        StationError::Refused { what, status } => {
            format!("modem reddetti ({what}, kod {status})")
        }
        StationError::Handshake { answered: true } => {
            "anahtar kabul edilmedi, parola büyük ihtimalle yanlış".into()
        }
        StationError::Handshake { answered: false } => "modem anahtar değişimini başlatmadı".into(),
        StationError::Disconnected { reason } => format!("modem bağlantıyı kesti (neden {reason})"),
        StationError::BeaconsLost => "modem artık duyulmuyor".into(),
        StationError::KeyExhausted => "paket numaraları bitti".into(),
    }
}
