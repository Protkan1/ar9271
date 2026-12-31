//! Stage 5: gives macOS the network, and keeps it up.

use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use ar9271_core::eeprom::Eeprom;
use ar9271_core::station::{self, Offer, Station, StationError};
use ar9271_core::usb::{Adapter, Error};
use ar9271_core::wpa;
use zeroize::Zeroizing;

use crate::bridge::{Bridge, Kind, read_record, write_record};
use crate::confine::confine;
use crate::connect::{Network, explain, finish, join, nearby, pick};
use crate::control::Nearby;
use crate::helper::{from_stdin, is_root};
use crate::secret::Secret;
use crate::{SHORT_DWELL, listen, service};

const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_LAST: Duration = Duration::from_secs(60);
/// Between looks for the adapter and the network at startup.
const SEARCH_INTERVAL: Duration = Duration::from_secs(5);
/// A connection that lasted this long was a good one.
const STABLE: Duration = Duration::from_secs(60);
/// Looks for a network that was just asked for.
const SEARCHES: u32 = 2;
/// Attempts in a row before macOS gets its own card back.
const TRIES: u32 = 4;
/// About ten beacons. The radio is restarted then.
const SILENCE: Duration = Duration::from_secs(1);
/// Frames taken from one side before the other gets its turn.
const BATCH: usize = 32;
const SHORTEST_NAP: Duration = Duration::from_secs(20);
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
        println!("HATA: önce bağlantıyı kesin: ar9271 disconnect");
        return Ok(false);
    }
    let Some((network, secret)) = pick()? else {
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
    keep_online(&mut bridge, network, &secret);
    println!("\nKapatılıyor, Mac kendi kartına dönüyor.");
    Ok(stopped())
}

/// The driver of the background service, without privileges. Gets the known
/// networks over its input, waits for the adapter and one of them, and ends
/// when either is gone for good. With `once` it does not wait.
pub fn drive(once: bool) -> ExitCode {
    stop_on_signals();
    let result = from_stdin().and_then(|mut stream| {
        confine()?;
        let mut known = Vec::new();
        loop {
            match read_record(&mut stream)? {
                Some((Kind::Network, data)) if data.is_empty() => break,
                Some((Kind::Network, data)) => {
                    let data = Zeroizing::new(data);
                    known.push(Secret::parse(&data).ok_or(io::ErrorKind::InvalidData)?);
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        let (network, secret) = match search(&known, once) {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(()),
            Err(problem) => return write_record(&mut stream, Kind::Problem, problem.as_bytes()),
        };
        write_record(&mut stream, Kind::Hello, &network.own.0)?;
        if let Some(mut bridge) = Bridge::over(stream)? {
            keep_online(&mut bridge, network, secret);
        }
        Ok(())
    });
    end(result)
}

/// Looks for networks once, for the service.
pub fn survey() -> ExitCode {
    stop_on_signals();
    let stream = from_stdin().and_then(|stream| confine().map(|()| stream));
    end(stream.and_then(|mut stream| match nearby() {
        Ok((list, _)) => {
            for heard in &list {
                write_record(&mut stream, Kind::Nearby, &Nearby::from(heard).to_bytes())?;
            }
            write_record(&mut stream, Kind::Nearby, &[])
        }
        Err(e) => write_record(&mut stream, Kind::Problem, problem(&e).as_bytes()),
    }))
}

fn end(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("HATA: {e}");
            ExitCode::FAILURE
        }
    }
}

fn problem(e: &Error) -> String {
    match e {
        Error::NotFound => "adaptör takılı değil".into(),
        e => e.to_string(),
    }
}

/// The first of the known networks that is there.
fn choose(known: &[Secret]) -> Result<Option<(Network, &Secret)>, Error> {
    let (list, own) = nearby()?;
    Ok(known.iter().find_map(|secret| {
        let usable =
            |n: &&crate::Heard| secret.matches(&n.beacon) && station::check(&n.beacon).is_ok();
        let heard = list.iter().find(usable)?.clone();
        Some((Network { heard, own }, secret))
    }))
}

/// Waits for a known network, or tells what is missing if `once`.
fn search(known: &[Secret], once: bool) -> Result<Option<(Network, &Secret)>, String> {
    let mut told = String::new();
    let mut tries = 0;
    while !stopped() {
        let problem = match choose(known) {
            Ok(Some(found)) => return Ok(Some(found)),
            Ok(None) => "ağ duyulmuyor".into(),
            Err(e) => problem(&e),
        };
        tries += 1;
        if once && tries >= SEARCHES {
            return Err(problem);
        }
        if problem != told {
            println!("Bekleniyor: {problem}.");
            told = problem;
        }
        pause(if once { RETRY_FIRST } else { SEARCH_INTERVAL });
    }
    Ok(None)
}

/// Date and time for the log.
fn clock() -> String {
    // SAFETY: both pointers are to local variables, and an all-zero `tm` is
    // valid.
    let t = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&raw const now, &raw mut t);
        t
    };
    format!(
        "{:02}.{:02}. {:02}:{:02}:{:02}",
        t.tm_mday,
        t.tm_mon + 1,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}

/// Notices when the Mac slept: `Instant` stands still then.
struct Nap(SystemTime, Instant);

impl Nap {
    fn new() -> Self {
        Nap(SystemTime::now(), Instant::now())
    }

    fn over(&mut self) -> Option<Duration> {
        let slept = self.0.elapsed().ok()?.checked_sub(self.1.elapsed())?;
        if slept < SHORTEST_NAP {
            return None;
        }
        *self = Nap::new();
        Some(slept)
    }
}

enum Lost {
    Network(StationError),
    Bridge(io::Error),
}

/// Joins the network again and again, until it is stopped or gone.
fn keep_online(bridge: &mut Bridge, mut network: Network, secret: &Secret) {
    let mut announced = false;
    let mut failures = 0;
    let mut delay = RETRY_FIRST;
    // 40 MHz need cleaner air, so they get one chance.
    let mut narrow = false;
    while !stopped() {
        if narrow && let Some(ht) = &mut network.heard.beacon.high_throughput {
            ht.second = None;
        }
        println!("[{}]", clock());
        match join(&network, secret, Offer::FULL, false) {
            Ok(Ok((mut station, eeprom))) => {
                let started = Instant::now();
                let up = if announced {
                    Ok(())
                } else {
                    announced = true;
                    let told = bridge.tell(Kind::Joined, &secret.ssid);
                    told.and_then(|()| bridge.tell(Kind::Up, &[]))
                        .map_err(Lost::Bridge)
                };
                let result = up.and_then(|()| serve(&mut station, bridge, &eeprom));
                log::info!("{:?} {:?}", station.counters(), station.tx_counters());
                if matches!(result, Err(Lost::Network(_)))
                    && let Err(e) = station.log_state()
                {
                    log::error!("no state: {e}");
                }
                finish(station.leave());
                if started.elapsed() > STABLE {
                    delay = RETRY_FIRST;
                } else {
                    narrow = true;
                }
                failures = 0;
                match result {
                    Ok(()) => return,
                    Err(Lost::Bridge(e)) => {
                        println!("[{}] Ağ arabirimi kapandı: {e}", clock());
                        return;
                    }
                    Err(Lost::Network(e)) => {
                        log::error!("connection lost: {e}");
                        println!("[{}] Bağlantı koptu: {}", clock(), explain(&e));
                    }
                }
            }
            // A wrong password will not become right.
            Ok(Err(why)) if !announced => {
                let _ = bridge.tell(Kind::Problem, why.as_bytes());
                return;
            }
            Ok(Err(_)) => {
                narrow = true;
                failures += 1;
            }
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
            && let Ok(Some((found, _))) = choose(std::slice::from_ref(secret))
        {
            network = found;
        }
    }
}

/// Moves frames both ways until it is stopped or something fails.
fn serve(station: &mut Station<Adapter>, bridge: &mut Bridge, eeprom: &Eeprom) -> Result<(), Lost> {
    let mut last_frame = Instant::now();
    let mut last_restart = Instant::now();
    let mut nap = Nap::new();
    while !stopped() {
        if let Some(slept) = nap.over() {
            println!(
                "[{}] Mac yaklaşık {} dakika uyumuş.",
                clock(),
                slept.as_secs().div_ceil(60)
            );
        }
        if station.silence() > SILENCE && last_restart.elapsed() > SILENCE {
            println!(
                "[{}] Modem {} ms duyulmadı, telsiz yeniden başlatılıyor.",
                clock(),
                station.silence().as_millis()
            );
            station.restart_radio(eeprom).map_err(Lost::Network)?;
            last_restart = Instant::now();
        }
        for _ in 0..BATCH {
            // Listening goes on while earlier frames are on their way.
            if !station.has_room().map_err(Lost::Network)? {
                break;
            }
            let frame = match bridge.next().map_err(Lost::Bridge)? {
                Some((Kind::Frame, frame)) => frame,
                Some((Kind::Scan, _)) => {
                    look_around(station, bridge, eeprom)?;
                    break;
                }
                Some(_) => continue,
                None => break,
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

/// Looks for networks on all channels while the connection waits.
fn look_around(
    station: &mut Station<Adapter>,
    bridge: &mut Bridge,
    eeprom: &Eeprom,
) -> Result<(), Lost> {
    let network = |e: Error| Lost::Network(e.into());
    station.suspend().map_err(Lost::Network)?;
    let list = listen(station.chip(), eeprom, SHORT_DWELL, false).map_err(network)?;
    station.resume(eeprom).map_err(Lost::Network)?;
    for heard in &list {
        let nearby = Nearby::from(heard).to_bytes();
        bridge.tell(Kind::Nearby, &nearby).map_err(Lost::Bridge)?;
    }
    bridge.tell(Kind::Nearby, &[]).map_err(Lost::Bridge)
}
