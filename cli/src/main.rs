#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod bridge;
#[cfg(target_os = "macos")]
mod confine;
mod connect;
#[cfg(target_os = "macos")]
mod control;
#[cfg(target_os = "macos")]
mod helper;
#[cfg(target_os = "macos")]
mod icon;
#[cfg(target_os = "macos")]
mod menu;
#[cfg(not(target_os = "macos"))]
mod net;
#[cfg(target_os = "macos")]
mod online;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod secret;
#[cfg(target_os = "macos")]
mod service;
#[cfg(target_os = "macos")]
mod share;
#[cfg(not(target_os = "macos"))]
mod speed;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod update;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ar9271_core::chip::{self, Chip};
use ar9271_core::eeprom::Eeprom;
use ar9271_core::firmware;
use ar9271_core::radio::Channel;
use ar9271_core::rx::{Beacon, Received, Stream};
use ar9271_core::usb::{Adapter, Error};

#[cfg(target_os = "macos")]
const USAGE: &str = "Kullanım:
  ar9271              ana menü
  ar9271 scan         yakındaki ağları tarar
  ar9271 connect      ağ seçtirir, parolasını sorar ve bağlanır
  ar9271 disconnect   bağlantıyı keser
  ar9271 status       bağlı mı, hangi ağa
  ar9271 forget       kayıtlı bir ağı siler
  ar9271 share        bağlı olunan ağın parolasını ve karekodunu gösterir
  ar9271 install      kurar ya da günceller: açılışta kendiliğinden bağlanır
  ar9271 update       yeni sürüm varsa indirir ve kurar
  ar9271 rollback     önceki sürüme döner
  ar9271 version      bu programın sürümü
  ar9271 log          son olaylar, sorun ararken
  ar9271 uninstall    kaldırır
Kurulu değilken, sorun ararken: ar9271 <probe|info|scan> [-v]";
#[cfg(not(target_os = "macos"))]
const USAGE: &str = "Kullanım: ar9271 <probe|info|scan|test> [-v]";

/// Written with `-v`, in the current directory.
const LOG: &str = "ar9271.log";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "macos")]
    // What this program starts by itself.
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["bridge", mac] => return helper::run(mac),
        ["daemon"] => return service::daemon(),
        ["drive"] => return online::drive(false),
        ["drive", "once"] => return online::drive(true),
        ["confined"] => return confine::check(),
        ["survey"] => return online::survey(),
        ["install-root"] => return service::install_root(),
        ["uninstall-root"] => return service::uninstall_root(),
        ["password-root"] => return service::password_root(),
        ["icon"] => return icon::run(),
        ["rollback-root"] => return service::rollback_root(),
        _ => {}
    }
    let (command, verbose): (fn() -> Result<bool, Error>, bool) =
        match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            #[cfg(target_os = "macos")]
            [] if menu::possible() => (menu::run, false),
            #[cfg(target_os = "macos")]
            ["update"] => (update::run, false),
            #[cfg(target_os = "macos")]
            ["rollback"] => (service::rollback, false),
            #[cfg(target_os = "macos")]
            ["log"] => (service::show_log, false),
            #[cfg(unix)]
            ["version"] => (update::show, false),
            ["probe"] => (probe, false),
            ["probe", "-v"] => (probe, true),
            ["info"] => (info, false),
            ["info", "-v"] => (info, true),
            #[cfg(target_os = "macos")]
            ["scan"] if service::installed() => (control::scan, false),
            ["scan"] => (scan, false),
            ["scan", "-v"] => (scan, true),
            #[cfg(target_os = "macos")]
            ["connect"] => (control::connect, false),
            #[cfg(target_os = "macos")]
            ["disconnect"] => (control::disconnect, false),
            #[cfg(target_os = "macos")]
            ["status"] => (control::status, false),
            #[cfg(target_os = "macos")]
            ["share"] => (share::show, false),
            #[cfg(target_os = "macos")]
            ["forget"] => (control::forget, false),
            #[cfg(target_os = "macos")]
            ["install"] => (service::install, false),
            #[cfg(target_os = "macos")]
            ["uninstall"] => (service::uninstall, false),
            #[cfg(not(target_os = "macos"))]
            ["test"] => (speed::test, false),
            #[cfg(not(target_os = "macos"))]
            ["test", "-v"] => (speed::test, true),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        };
    if verbose {
        let log = match File::create(LOG) {
            Ok(file) => file,
            Err(e) => {
                println!("HATA: {LOG} açılamadı: {e}");
                return ExitCode::FAILURE;
            }
        };
        let started = Instant::now();
        env_logger::Builder::new()
            .filter_level(log::LevelFilter::Info)
            .filter_module("ar9271_core", log::LevelFilter::Debug)
            .format(move |out, r| {
                let t = started.elapsed().as_secs_f64();
                writeln!(out, "{t:9.3} {} {}", r.level(), r.args())
            })
            .target(env_logger::Target::Pipe(Box::new(log)))
            .init();
    }
    // These use the adapter in this very process.
    #[cfg(target_os = "macos")]
    if matches!(
        args.first().map(String::as_str),
        Some("probe" | "info" | "scan")
    ) && !(args[0] == "scan" && args.len() == 1 && service::installed())
        && let Err(e) = confine::confine()
    {
        println!("HATA: {e}");
        return ExitCode::FAILURE;
    }
    match command() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            log::error!("{e}");
            println!("HATA: {e}");
            if matches!(e, Error::NotFound) {
                println!("Adaptör takılı mı?");
                // Windows hides devices that have no driver at all.
                #[cfg(windows)]
                println!("Takılıysa WinUSB sürücüsü eksik olabilir: ZADIG.md");
            }
            ExitCode::FAILURE
        }
    }
}

/// Opens the adapter with the boot ROM running.
fn open_clean() -> Result<Adapter, Error> {
    let adapter = Adapter::open()?;
    if !adapter.firmware_running()? {
        return Ok(adapter);
    }
    println!("Eski firmware hâlâ çalışıyor, sıfırlanıyor...");
    let adapter = chip::reset_stale(adapter).inspect_err(|_| {
        println!("Eski firmware cevap vermiyor. Adaptörü çıkarıp takın, sonra tekrar deneyin.");
    })?;
    adapter.reconnect()
}

fn probe() -> Result<bool, Error> {
    let mut adapter = open_clean()?;
    print_descriptors(&adapter);
    println!("Çip açılış durumunda (firmware yüklü değil)");

    println!("Firmware yükleniyor: {} bayt", firmware::IMAGE.len());
    let ready = adapter.boot(firmware::IMAGE)?;
    println!(
        "HTC READY: credits={} credit_size={} max_endpoints={}",
        ready.credits, ready.credit_size, ready.max_endpoints
    );
    println!(
        "Firmware imzası görünüyor: {}",
        yes_no(adapter.firmware_running()?)
    );

    Chip::connect(adapter)?.cold_reset()?.reconnect()?;
    println!("Çip temiz sıfırlandı");
    Ok(true)
}

/// Stage 1 passes when every cold start reads the same EEPROM.
const ROUNDS: usize = 3;

fn info() -> Result<bool, Error> {
    let mut adapter = open_clean()?;
    let mut first: Option<Eeprom> = None;
    let mut same = true;
    for round in 1..=ROUNDS {
        adapter.boot(firmware::IMAGE)?;
        let mut chip = Chip::connect(adapter)?;
        let id = chip.identify()?;
        chip.power_on()?;
        let eeprom = chip.read_eeprom()?;
        println!(
            "Tur {round}/{ROUNDS}: AR9271 rev {} MAC {}",
            id.revision,
            eeprom.mac()
        );
        match &first {
            None => {
                print_eeprom(&eeprom);
                first = Some(eeprom);
            }
            Some(f) => same &= *f == eeprom,
        }
        adapter = chip.cold_reset()?.reconnect()?;
    }
    if same {
        println!("AŞAMA 1 GEÇTİ: {ROUNDS} turda da aynı EEPROM ve MAC okundu");
    } else {
        println!("HATA: turlar arasında EEPROM farklı okundu");
    }
    Ok(same)
}

/// Long enough for two beacons at the usual 102 ms interval.
const DWELL: Duration = Duration::from_millis(300);
/// While a connection waits. Two beacons as well, since one is easily lost.
#[cfg(target_os = "macos")]
const SHORT_DWELL: Duration = Duration::from_millis(230);

/// A network and how well it is heard.
#[derive(Clone)]
struct Heard {
    beacon: Beacon,
    signal_dbm: i32,
    channel: u8,
}

/// Opens the adapter and brings the radio up on a channel.
fn start(channel: u8) -> Result<(Chip<Adapter>, Eeprom), Error> {
    let mut adapter = open_clean()?;
    adapter.boot(firmware::IMAGE)?;
    let mut chip = Chip::connect(adapter)?;
    chip.identify()?;
    chip.power_on()?;
    let eeprom = chip.read_eeprom()?;
    chip.start_radio(&eeprom, Channel::new(channel).unwrap())?;
    Ok((chip, eeprom))
}

/// Listens on every channel. Networks come strongest first.
fn listen(
    chip: &mut Chip<Adapter>,
    eeprom: &Eeprom,
    dwell: Duration,
    show: bool,
) -> Result<Vec<Heard>, Error> {
    let mut networks: BTreeMap<[u8; 6], Heard> = BTreeMap::new();
    let mut stream = Stream::default();
    let mut counts = String::new();
    for channel in 1..=13 {
        chip.tune(eeprom, Channel::new(channel).unwrap())?;
        let (mut good, mut damaged, mut strongest) = (0, 0, i32::MIN);
        let deadline = Instant::now() + dwell;
        while let Some(data) = chip.receive_data(deadline)? {
            for packet in stream.push(&data) {
                let Some(rx) = Received::parse(&packet) else {
                    log::warn!("unreadable packet of {} bytes", packet.len());
                    continue;
                };
                strongest = strongest.max(rx.signal_dbm);
                if rx.damaged() {
                    damaged += 1;
                    continue;
                }
                good += 1;
                let Some(beacon) = Beacon::parse(&rx.frame) else {
                    continue;
                };
                let entry = networks.entry(beacon.bssid.0).or_insert_with(|| Heard {
                    beacon: beacon.clone(),
                    signal_dbm: rx.signal_dbm,
                    // A strong network is also heard on neighbouring channels.
                    channel: beacon.channel.unwrap_or(channel),
                });
                entry.signal_dbm = entry.signal_dbm.max(rx.signal_dbm);
                if entry.beacon.ssid.is_empty() {
                    entry.beacon.ssid = beacon.ssid;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        if !show {
            counts += &format!("\n  {channel}: {good}/{damaged}");
            if good + damaged > 0 {
                counts += &format!(", en güçlüsü {strongest} dBm");
            }
            continue;
        }
        let floor = match chip.noise_floor()? {
            Some(dbm) => format!("{dbm} dBm"),
            None => "ölçülüyor".into(),
        };
        println!("Kanal {channel:2}: {good} sağlam, {damaged} bozuk çerçeve, gürültü {floor}");
    }
    let mut list: Vec<_> = networks.into_values().collect();
    list.sort_by_key(|n| -n.signal_dbm);
    if !show {
        println!("Tarama, kanal: sağlam/bozuk çerçeve{counts}");
        for n in &list {
            if let Err(e) = ar9271_core::station::check(&n.beacon) {
                println!(
                    "  {} ({} dBm, kanal {}) kullanılamıyor: {}, hızlar {:02x?}",
                    n.beacon.name(),
                    n.signal_dbm,
                    n.channel,
                    connect::explain(&e),
                    n.beacon.rates
                );
            }
        }
    }
    Ok(list)
}

/// Stage 2: lists the networks heard.
fn scan() -> Result<bool, Error> {
    let (mut chip, eeprom) = start(1)?;
    let list = listen(&mut chip, &eeprom, DWELL, true)?;
    if !list.is_empty() {
        println!("\n{:>9}  {:>5}  {:<10}  Ağ", "Sinyal", "Kanal", "Güvenlik");
    }
    for n in &list {
        let name = n.beacon.name();
        let name = if name.is_empty() { "(gizli)" } else { &name };
        println!(
            "{:>5} dBm  {:>5}  {:<10}  {name}",
            n.signal_dbm, n.channel, n.beacon.security
        );
    }
    println!();
    if list.is_empty() {
        println!("Hiç ağ duyulmadı. Alıcının durumu:");
        for (name, value) in chip.dump_receiver()? {
            println!("  {name:<11} {value:#010x}");
        }
        println!("HATA: Aşama 2 geçmedi");
    } else {
        println!("AŞAMA 2 GEÇTİ: {} ağ duyuldu", list.len());
    }
    chip.cold_reset()?.reconnect()?;
    Ok(!list.is_empty())
}

fn print_eeprom(e: &Eeprom) {
    let (major, minor) = e.version();
    println!("  EEPROM sürüm {major}.{minor}, sağlama doğru");
    println!(
        "  Bölge kodu {:#06x}, tx zinciri {:#x}, rx zinciri {:#x}",
        e.regulatory_domain(),
        e.tx_mask(),
        e.rx_mask()
    );
    println!(
        "  2.4 GHz: {}, 802.11n: {}",
        yes_no(e.has_2ghz()),
        yes_no(e.has_11n_20mhz())
    );
}

fn yes_no(v: bool) -> &'static str {
    if v { "evet" } else { "HAYIR" }
}

fn print_descriptors(adapter: &Adapter) {
    let device = adapter.device();
    let d = device.device_descriptor();
    println!(
        "Adaptör {:04x}:{:04x} bcdDevice={:04x} sınıf={:02x} hız={:?}",
        d.vendor_id(),
        d.product_id(),
        d.device_version(),
        d.class(),
        device.speed()
    );
    for config in device.configurations() {
        println!("  Yapılandırma {}", config.configuration_value());
        for alt in config.interface_alt_settings() {
            println!(
                "    Arayüz {} alt={} sınıf={:02x}",
                alt.interface_number(),
                alt.alternate_setting(),
                alt.class()
            );
            for ep in alt.endpoints() {
                println!(
                    "      Uç {:#04x} {:?} paket={} aralık={}",
                    ep.address(),
                    ep.transfer_type(),
                    ep.max_packet_size(),
                    ep.interval()
                );
            }
        }
    }
}
