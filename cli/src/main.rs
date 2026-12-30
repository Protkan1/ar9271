use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ar9271_core::chip::{self, Chip};
use ar9271_core::eeprom::Eeprom;
use ar9271_core::firmware;
use ar9271_core::radio;
use ar9271_core::rx::{Beacon, Received, Stream};
use ar9271_core::usb::{Adapter, Error};

const USAGE: &str = "Kullanım: ar9271 <probe|info|scan> [-v]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (command, verbose): (fn() -> Result<bool, Error>, bool) =
        match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["probe"] => (probe, false),
            ["probe", "-v"] => (probe, true),
            ["info"] => (info, false),
            ["info", "-v"] => (info, true),
            ["scan"] => (scan, false),
            ["scan", "-v"] => (scan, true),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        };
    if verbose {
        env_logger::Builder::new()
            .filter_level(log::LevelFilter::Info)
            .filter_module("ar9271_core", log::LevelFilter::Debug)
            // PowerShell shows stderr as errors.
            .target(env_logger::Target::Stdout)
            .init();
    }
    match command() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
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

/// Stage 2: listens on every channel and lists the networks heard.
fn scan() -> Result<bool, Error> {
    let mut adapter = open_clean()?;
    adapter.boot(firmware::IMAGE)?;
    let mut chip = Chip::connect(adapter)?;
    chip.identify()?;
    chip.power_on()?;
    let eeprom = chip.read_eeprom()?;

    let started = Instant::now();
    chip.start_radio(&eeprom, radio::frequency(1).unwrap())?;
    println!("Telsiz açıldı ({} ms)", started.elapsed().as_millis());

    let mut networks: BTreeMap<[u8; 6], (Beacon, i32, u8)> = BTreeMap::new();
    let mut stream = Stream::default();
    let (mut good, mut damaged) = (0, 0);
    for channel in 1..=13 {
        chip.tune(&eeprom, radio::frequency(channel).unwrap())?;
        let (before_good, before_damaged) = (good, damaged);
        let deadline = Instant::now() + DWELL;
        while let Some(data) = chip.receive_data(deadline)? {
            for packet in stream.push(&data) {
                let Some(rx) = Received::parse(&packet) else {
                    log::warn!("unreadable packet of {} bytes", packet.len());
                    continue;
                };
                if rx.status != 0 {
                    damaged += 1;
                    continue;
                }
                good += 1;
                let Some(beacon) = Beacon::parse(&rx.frame) else {
                    continue;
                };
                // A strong network is also heard on neighbouring channels.
                let on = beacon.channel.unwrap_or(channel);
                let entry = networks
                    .entry(beacon.bssid.0)
                    .or_insert_with(|| (beacon.clone(), rx.signal_dbm, on));
                if rx.signal_dbm > entry.1 {
                    entry.1 = rx.signal_dbm;
                }
                if entry.0.ssid.is_empty() {
                    entry.0.ssid = beacon.ssid;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        let floor = match chip.noise_floor()? {
            Some(dbm) => format!("{dbm} dBm"),
            None => "ölçülüyor".into(),
        };
        println!(
            "Kanal {channel:2}: {} sağlam, {} bozuk çerçeve, gürültü {floor}",
            good - before_good,
            damaged - before_damaged
        );
    }

    let mut list: Vec<_> = networks.into_values().collect();
    list.sort_by_key(|(_, signal, _)| -signal);
    if !list.is_empty() {
        println!("\n{:>9}  {:>5}  {:<10}  Ağ", "Sinyal", "Kanal", "Güvenlik");
    }
    for (beacon, signal, channel) in &list {
        let name = beacon.name();
        let name = if name.is_empty() { "(gizli)" } else { &name };
        println!(
            "{signal:>5} dBm  {channel:>5}  {:<10}  {name}",
            beacon.security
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
