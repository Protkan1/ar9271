//! Choosing and joining a network.

#[cfg(not(target_os = "macos"))]
use std::collections::HashSet;
use std::io::{Write, stdin, stdout};
use std::time::{Duration, Instant};

use ar9271_core::chip::Chip;
use ar9271_core::eeprom::{Eeprom, Mac};
use ar9271_core::radio::Channel;
#[cfg(not(target_os = "macos"))]
use ar9271_core::station;
use ar9271_core::station::{Offer, Station, StationError};
use ar9271_core::usb::{Adapter, Error};
use ar9271_core::wpa;
use zeroize::Zeroizing;

#[cfg(not(target_os = "macos"))]
use crate::secret::{Kinds, ask_lock};
use crate::secret::{Lock, PASSWORD_LEN, Secret};
use crate::{DWELL, Heard, listen, start};

const CALIBRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// The chosen network and the adapter's own address.
pub struct Network {
    pub heard: Heard,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub own: Mac,
}

/// Lets the user pick a network and asks for its password, if it has one. On
/// a Mac the service looks for networks, and `control` asks.
#[cfg(not(target_os = "macos"))]
pub fn pick() -> Result<Option<(Network, Secret)>, Error> {
    println!("Ağlar aranıyor...");
    let (mut chip, eeprom) = start(1)?;
    let mut list = listen(&mut chip, &eeprom, DWELL, true)?;
    // Nobody reads the adapter while the user types, so leave it idle.
    chip.cold_reset()?.reconnect()?;

    let mut names = HashSet::new();
    list.retain(|n| {
        let name = (n.beacon.ssid.clone(), Kinds::from(&n.beacon));
        !n.beacon.ssid.is_empty() && names.insert(name)
    });
    let Some(network) = choose(list) else {
        return Ok(None);
    };
    let ssid = network.beacon.ssid.clone();
    let Some(lock) = ask_lock((&network.beacon).into(), &ssid) else {
        return Ok(None);
    };

    let own = eeprom.mac();
    Ok(Some((
        Network {
            heard: network,
            own,
        },
        Secret { lock, ssid },
    )))
}

/// Everything heard nearby, strongest first, and the adapter's address.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn nearby() -> Result<(Vec<Heard>, Mac), Error> {
    let (mut chip, eeprom) = start(1)?;
    let list = listen(&mut chip, &eeprom, DWELL, false)?;
    chip.cold_reset()?.reconnect()?;
    Ok((list, eeprom.mac()))
}

/// Joins a network, or tells why that failed.
pub fn join(
    network: &Network,
    secret: &Secret,
    offer: Offer,
    calibrated: bool,
) -> Result<Result<(Station<Adapter>, Eeprom), String>, Error> {
    println!("Bağlanılıyor...");
    let network = &network.heard;
    let (mut chip, eeprom) = start(network.channel)?;
    let narrow = Channel::new(network.channel).unwrap();
    let wide = network.beacon.second();
    let wide = wide.filter(|_| offer.high_throughput && eeprom.has_11n_40mhz());
    let channel = wide.and_then(|half| narrow.widen(half)).unwrap_or(narrow);
    log::info!("{channel:?}, {:?}", network.beacon.high_throughput);
    chip.tune(&eeprom, channel)?;
    if calibrated {
        calibrate(&mut chip)?;
    }
    let access = secret.access();
    let started = Instant::now();
    let mac = eeprom.mac();
    let station = match Station::join(chip, mac, network.beacon.clone(), &access, offer) {
        Ok(station) => station,
        Err((e, chip)) => {
            log::error!("join: {e}, {:?}", chip.tx_counters());
            let why = explain(&e);
            println!("HATA: {why}");
            finish(chip);
            return Ok(Err(why));
        }
    };
    println!(
        "BAĞLANDI ({} ms), {}, {} MHz.",
        started.elapsed().as_millis(),
        match &secret.lock {
            Lock::Open => "ŞİFRESİZ".into(),
            lock => format!("{} anahtarları kuruldu", lock.name()),
        },
        if channel.is_wide() { 40 } else { 20 }
    );
    Ok(Ok((station, eeprom)))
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

pub fn finish(chip: Chip<Adapter>) {
    if let Err(e) = chip.cold_reset().and_then(Adapter::reconnect) {
        println!("Adaptör sıfırlanamadı: {e}. Çıkarıp takın.");
    }
}

#[cfg(not(target_os = "macos"))]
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
            "{:>3}  {}  ({} dBm, kanal {}{})",
            i + 1,
            n.beacon.name(),
            n.signal_dbm,
            n.channel,
            if n.beacon.is_open() {
                ", ŞİFRESİZ"
            } else {
                ""
            }
        );
    }
    let n = ask_number("Ağ numarası: ", usable.len())?;
    usable.into_iter().nth(n)
}

/// Position in a list of `count`, which the user sees numbered from 1.
pub fn ask_number(question: &str, count: usize) -> Option<usize> {
    loop {
        print!("{question}");
        let _ = stdout().flush();
        let mut line = String::new();
        if !stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            println!();
            return None;
        }
        if let Ok(n) = line.trim().parse::<usize>()
            && (1..=count).contains(&n)
        {
            return Some(n - 1);
        }
        println!("1 ile {count} arasında bir numara yazın. Vazgeçmek için Control + C.");
    }
}

pub const OPEN_WARNING: &str = "Bu ağ şifresiz: yakındaki herkes trafiğinizi izleyebilir. \
     HTTPS kullanan sitelerin içeriği görünmez, ama hangi sitelere girdiğiniz görünür.";

pub fn accept_open() -> bool {
    println!("{OPEN_WARNING}");
    print!("Yine de bağlanılsın mı? (e/h): ");
    let _ = stdout().flush();
    let mut line = String::new();
    let read = stdin().read_line(&mut line).is_ok();
    read && matches!(line.trim(), "e" | "E" | "evet")
}

/// Asks for the password on the terminal, without showing or logging it.
pub fn ask_password() -> Option<Zeroizing<String>> {
    loop {
        let password = match rpassword::prompt_password("Wi-Fi parolası (yazarken görünmez): ") {
            Ok(p) if !p.is_empty() => Zeroizing::new(p),
            Ok(_) => return None,
            Err(e) => {
                println!("HATA: parola okunamadı: {e}");
                return None;
            }
        };
        if PASSWORD_LEN.contains(&password.len()) {
            return Some(password);
        }
        println!("Wi-Fi parolası 8 ile 63 karakter arasında olur. Vazgeçmek için boş bırakın.");
    }
}

pub fn explain(e: &StationError) -> String {
    match e {
        StationError::Driver(e) => e.to_string(),
        StationError::Unsupported(u) => match u {
            wpa::Unsupported::NoRsn => "WPA2 ya da WPA3 yok",
            wpa::Unsupported::GroupCipher | wpa::Unsupported::PairwiseCipher => {
                "AES yerine eski TKIP şifrelemesi"
            }
            wpa::Unsupported::KeyManagement => "parola yerine kurumsal giriş",
            wpa::Unsupported::ManagementProtection => "desteklenmeyen bir WPA3 türü",
        }
        .into(),
        StationError::OtherSecurity => {
            "bu adla başka bir şifreleme kullanan bir ağ var, güvenlik için bağlanılmadı".into()
        }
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
