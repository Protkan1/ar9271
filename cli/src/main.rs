use std::process::ExitCode;

use ar9271_core::chip::{self, Chip};
use ar9271_core::eeprom::Eeprom;
use ar9271_core::firmware;
use ar9271_core::usb::{Adapter, Error};

const USAGE: &str = "Kullanım: ar9271 <probe|info> [-v]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (command, verbose): (fn() -> Result<bool, Error>, bool) =
        match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["probe"] => (probe, false),
            ["probe", "-v"] => (probe, true),
            ["info"] => (info, false),
            ["info", "-v"] => (info, true),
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
