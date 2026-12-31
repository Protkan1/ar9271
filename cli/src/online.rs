//! Stage 5: gives macOS the network, and keeps it up.

use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use ar9271_core::eeprom::Eeprom;
use ar9271_core::radio;
use ar9271_core::station::{Offer, Station, StationError};
use ar9271_core::usb::{Adapter, Error};
use ar9271_core::wpa;

use crate::bridge::{Bridge, MIN_FRAME, read_frame, write_frame};
use crate::connect::{Network, explain, find, finish, join, pick};
use crate::helper::{from_stdin, is_root};
use crate::service;

const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_LAST: Duration = Duration::from_secs(60);
/// Between looks for the adapter and the network at startup.
const SEARCH_INTERVAL: Duration = Duration::from_secs(5);
/// A connection that lasted this long was a good one.
const STABLE: Duration = Duration::from_secs(60);
/// Attempts in a row before macOS gets its own card back.
const TRIES: u32 = 4;
/// About ten beacons. The radio is restarted then.
const SILENCE: Duration = Duration::from_secs(1);
/// Frames taken from one side before the other gets its turn.
const BATCH: usize = 32;
const BUSY: Duration = Duration::from_millis(200);
const WAIT_BUSY: Duration = Duration::from_millis(1);
const WAIT_IDLE: Duration = Duration::from_millis(5);

/// Set by Ctrl+C, when the terminal closes, or at shutdown.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

fn stop_on_signals() {
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        let handler: extern "C" fn(libc::c_int) = stop;
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
}

fn pause(time: Duration) {
    let until = Instant::now() + time;
    while Instant::now() < until && !stopped() {
        sleep(Duration::from_millis(100));
    }
}

/// Runs until Ctrl+C.
pub fn connect() -> Result<bool, Error> {
    if is_root() {
        println!("HATA: sudo olmadan çalıştırın. Gerektiğinde parolanızı kendisi sorar.");
        return Ok(false);
    }
    if service::installed() {
        println!("Zaten açılışta kendiliğinden bağlanıyor. Kaldırmak için: ar9271 uninstall");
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
    stop_on_signals();
    println!("Durdurmak için Control + C.");
    keep_online(&mut bridge, network, key);
    println!("\nKapatılıyor, Mac kendi kartına dönüyor.");
    Ok(stopped())
}

/// The driver of the background service, without privileges. Gets the
/// network's key and name over its input, waits for the adapter and the
/// network, and ends when either is gone for good.
pub fn drive() -> ExitCode {
    stop_on_signals();
    let result = from_stdin().and_then(|mut stream| {
        let secret = read_frame(&mut stream)?.ok_or(io::ErrorKind::UnexpectedEof)?;
        let (key, ssid) = secret
            .split_first_chunk::<32>()
            .ok_or(io::ErrorKind::InvalidData)?;
        let Some(network) = search(ssid) else {
            return Ok(());
        };
        let mut hello = [0; MIN_FRAME];
        hello[..6].copy_from_slice(&network.own.0);
        write_frame(&mut stream, &hello)?;
        if let Some(mut bridge) = Bridge::over(stream)? {
            keep_online(&mut bridge, network, *key);
        }
        Ok(())
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("HATA: {e}");
            ExitCode::FAILURE
        }
    }
}

fn search(ssid: &[u8]) -> Option<Network> {
    let mut told = String::new();
    while !stopped() {
        let problem = match find(ssid) {
            Ok(Some(network)) => return Some(network),
            Ok(None) => "Ağ duyulmuyor, bekleniyor.".to_owned(),
            Err(Error::NotFound) => "Adaptör takılı değil, bekleniyor.".to_owned(),
            Err(e) => format!("HATA: {e}"),
        };
        if problem != told {
            println!("{problem}");
            told = problem;
        }
        pause(SEARCH_INTERVAL);
    }
    None
}

enum Lost {
    Network(StationError),
    Bridge(io::Error),
}

/// Joins the network again and again, until it is stopped or gone.
fn keep_online(bridge: &mut Bridge, mut network: Network, key: [u8; 32]) {
    let mut announced = false;
    let mut failures = 0;
    let mut delay = RETRY_FIRST;
    while !stopped() {
        match join(&network, key, Offer::FULL, false) {
            Ok(Some((mut station, eeprom))) => {
                let started = Instant::now();
                let up = if announced {
                    Ok(())
                } else {
                    announced = true;
                    bridge.network_up().map_err(Lost::Bridge)
                };
                let channel = network.heard.channel;
                let result = up.and_then(|()| serve(&mut station, bridge, &eeprom, channel));
                log::info!("{:?} {:?}", station.counters(), station.tx_counters());
                if matches!(result, Err(Lost::Network(_)))
                    && let Err(e) = station.log_state()
                {
                    log::error!("no state: {e}");
                }
                finish(station.leave());
                if started.elapsed() > STABLE {
                    delay = RETRY_FIRST;
                }
                failures = 0;
                match result {
                    Ok(()) => return,
                    Err(Lost::Bridge(e)) => {
                        println!("Ağ arabirimi kapandı: {e}");
                        return;
                    }
                    Err(Lost::Network(e)) => {
                        log::error!("connection lost: {e}");
                        println!("Bağlantı koptu: {}", explain(&e));
                    }
                }
            }
            // A wrong password will not become right.
            Ok(None) if !announced => return,
            Ok(None) => failures += 1,
            Err(e) => {
                log::error!("{e}");
                println!("HATA: {e}");
                failures += 1;
            }
        }
        if failures >= TRIES {
            println!("Ağa ulaşılamıyor.");
            return;
        }
        println!("{} saniye sonra yeniden denenecek.", delay.as_secs());
        pause(delay);
        delay = (delay * 2).min(RETRY_LAST);
        // Access points move to other channels.
        if failures > 0
            && !stopped()
            && let Ok(Some(found)) = find(&network.heard.beacon.ssid)
        {
            network = found;
        }
    }
}

/// Moves frames both ways until it is stopped or something fails.
fn serve(
    station: &mut Station<Adapter>,
    bridge: &mut Bridge,
    eeprom: &Eeprom,
    channel: u8,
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
                .restart_radio(eeprom, radio::frequency(channel).unwrap())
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
