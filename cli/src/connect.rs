//! Joins a network, and gives it to macOS.

use std::collections::HashSet;
use std::io::{Write, stdin, stdout};
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::thread::sleep;
use std::time::{Duration, Instant};

use ar9271_core::chip::Chip;
use ar9271_core::eeprom::{Eeprom, Mac};
use ar9271_core::radio;
use ar9271_core::station::{self, Offer, Station, StationError};
use ar9271_core::usb::{Adapter, Error};
use ar9271_core::wpa;

#[cfg(target_os = "macos")]
use crate::bridge::Bridge;
use crate::{Heard, listen, start};
#[cfg(target_os = "macos")]
use limits::*;

const CALIBRATION_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "macos")]
mod limits {
    use std::time::Duration;

    pub const RETRY_FIRST: Duration = Duration::from_secs(2);
    pub const RETRY_LAST: Duration = Duration::from_secs(60);
    /// A connection that lasted this long was a good one.
    pub const STABLE: Duration = Duration::from_secs(60);
    /// About ten beacons. The radio is restarted then.
    pub const SILENCE: Duration = Duration::from_secs(1);
    /// Frames taken from one side before the other gets its turn.
    pub const BATCH: usize = 32;
    pub const BUSY: Duration = Duration::from_millis(200);
    pub const WAIT_BUSY: Duration = Duration::from_millis(1);
    pub const WAIT_IDLE: Duration = Duration::from_millis(5);
}

/// The chosen network and the adapter's own address.
pub struct Network {
    pub heard: Heard,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub own: Mac,
}

/// Lets the user pick a network and asks for its password.
pub fn pick() -> Result<Option<(Network, [u8; 32])>, Error> {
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

    let own = eeprom.mac();
    Ok(Some((
        Network {
            heard: network,
            own,
        },
        master_key,
    )))
}

/// Joins a network. Failures are already told.
pub fn join(
    network: &Network,
    master_key: [u8; 32],
    offer: Offer,
    calibrated: bool,
) -> Result<Option<(Station<Adapter>, Eeprom)>, Error> {
    println!("Bağlanılıyor...");
    let network = &network.heard;
    let (mut chip, eeprom) = start(network.channel)?;
    chip.tune(&eeprom, radio::frequency(network.channel).unwrap())?;
    if calibrated {
        calibrate(&mut chip)?;
    }
    let started = Instant::now();
    let mac = eeprom.mac();
    let station = match Station::join(chip, mac, network.beacon.clone(), master_key, offer) {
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
    Ok(Some((station, eeprom)))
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

/// Set by Ctrl+C, or when the terminal closes.
#[cfg(target_os = "macos")]
static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[cfg(not(target_os = "macos"))]
pub fn connect() -> Result<bool, Error> {
    println!("HATA: bu komut yalnızca macOS'ta çalışır");
    Ok(false)
}

/// Gives macOS the network, until Ctrl+C.
#[cfg(target_os = "macos")]
pub fn connect() -> Result<bool, Error> {
    // SAFETY: no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        println!("HATA: sudo olmadan çalıştırın. Gerektiğinde parolanızı kendisi sorar.");
        return Ok(false);
    }
    let Some((network, key)) = pick()? else {
        return Ok(false);
    };
    println!("\nŞimdi Wi-Fi'ın değil, bu Mac'in parolası sorulacak: ağ arabirimi eklemek için.");
    let mac = network.own.0;
    let bridge = std::env::current_exe().and_then(|program| Bridge::start(&program, mac));
    let mut bridge = match bridge {
        Ok(Some(bridge)) => bridge,
        Ok(None) => {
            println!("HATA: ağ arabirimi açılamadı");
            return Ok(false);
        }
        Err(e) => {
            println!("HATA: ağ arabirimi açılamadı: {e}");
            return Ok(false);
        }
    };
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        let handler: extern "C" fn(libc::c_int) = stop;
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }

    let frequency = radio::frequency(network.heard.channel).unwrap();
    let mut announced = false;
    let mut pause = RETRY_FIRST;
    while !stopped() {
        match join(&network, key, Offer::FULL, false) {
            Ok(Some((mut station, eeprom))) => {
                let result = if announced {
                    Ok(())
                } else {
                    println!("Mac adres istiyor. Durdurmak için Control + C.");
                    announced = true;
                    bridge.network_up().map_err(Lost::Bridge)
                };
                let started = Instant::now();
                let result =
                    result.and_then(|()| serve(&mut station, &mut bridge, &eeprom, frequency));
                log::info!("{:?} {:?}", station.counters(), station.tx_counters());
                if matches!(result, Err(Lost::Network(_)))
                    && let Err(e) = station.log_state()
                {
                    log::error!("no state: {e}");
                }
                finish(station.leave());
                if started.elapsed() > STABLE {
                    pause = RETRY_FIRST;
                }
                match result {
                    Ok(()) => break,
                    Err(Lost::Bridge(e)) => {
                        println!("HATA: ağ arabirimi kapandı: {e}");
                        return Ok(false);
                    }
                    Err(Lost::Network(e)) => {
                        log::error!("connection lost: {e}");
                        println!("Bağlantı koptu: {}", explain(&e));
                    }
                }
            }
            // Without a first success, trying again would not help.
            Ok(None) if !announced => return Ok(false),
            Ok(None) => {}
            Err(e) if !announced => return Err(e),
            Err(e) => {
                log::error!("{e}");
                println!("HATA: {e}");
            }
        }
        if stopped() {
            break;
        }
        println!("{} saniye sonra yeniden denenecek.", pause.as_secs());
        let until = Instant::now() + pause;
        while Instant::now() < until && !stopped() {
            sleep(Duration::from_millis(100));
        }
        pause = (pause * 2).min(RETRY_LAST);
    }
    println!("\nKapatılıyor, Mac kendi kartına dönüyor.");
    Ok(true)
}

#[cfg(target_os = "macos")]
enum Lost {
    Network(StationError),
    Bridge(std::io::Error),
}

/// Moves frames both ways until Ctrl+C or a failure.
#[cfg(target_os = "macos")]
fn serve(
    station: &mut Station<Adapter>,
    bridge: &mut Bridge,
    eeprom: &Eeprom,
    frequency: u32,
) -> Result<(), Lost> {
    let mut last_frame = Instant::now();
    let mut last_restart = Instant::now();
    while !stopped() {
        if station.silence() > SILENCE && last_restart.elapsed() > SILENCE {
            println!(
                "Modem {} ms duyulmadı, telsiz yeniden başlatılıyor.",
                station.silence().as_millis()
            );
            station
                .restart_radio(eeprom, frequency)
                .map_err(Lost::Network)?;
            last_restart = Instant::now();
        }
        for _ in 0..BATCH {
            // Listening goes on while earlier frames are on their way.
            if !station.has_room().map_err(Lost::Network)? {
                break;
            }
            let Some(frame) = bridge.next().map_err(Lost::Bridge)? else {
                break;
            };
            // Only the driver itself talks to the access point about keys.
            if frame[12..14] != wpa::ETHERTYPE_EAPOL.to_be_bytes() {
                station.send(&frame).map_err(Lost::Network)?;
            }
            last_frame = Instant::now();
        }
        // Frames from macOS wait this long at most.
        let now = Instant::now();
        let wait = if now - last_frame < BUSY {
            WAIT_BUSY
        } else {
            WAIT_IDLE
        };
        let mut until = now + wait;
        for _ in 0..BATCH {
            let Some(frame) = station.receive(until).map_err(Lost::Network)? else {
                break;
            };
            bridge.send(&frame).map_err(Lost::Bridge)?;
            last_frame = Instant::now();
            until = last_frame;
        }
    }
    Ok(())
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
