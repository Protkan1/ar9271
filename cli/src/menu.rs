//! What `ar9271` alone shows, so that nobody has to remember the commands.

use std::io::{IsTerminal, Write, stdin, stdout};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use ar9271_core::usb::Error;

use crate::update::{self, Version};
use crate::{control, service, share};

const ART: [&str; 7] = [
    r"    .-~~~~~~~-.    ",
    r"  .'  .-~~~-.  '.  ",
    r" /  .'  .-.  '.  \ ",
    r"   /   /   \   \   ",
    r"      '  o  '      ",
    r"         |         ",
    r"      ===#===      ",
];
const CYAN: &str = "\x1b[36m";
const YELLOW: &str = "\x1b[33m";
const BOLD: &str = "\x1b[1m";
const PLAIN: &str = "\x1b[0m";
/// The menu does not wait longer for the check. It goes on meanwhile.
const PATIENCE: Duration = Duration::from_millis(1500);

type Action = fn() -> Result<bool, Error>;
type Check = Result<Option<Version>, String>;

pub fn possible() -> bool {
    stdin().is_terminal() && stdout().is_terminal()
}

/// The result of the check for updates, once it is there.
struct Updates {
    receiver: Receiver<Check>,
    result: Option<Check>,
}

impl Updates {
    fn look() -> Self {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(update::newer()));
        Updates {
            receiver,
            result: None,
        }
    }

    fn get(&mut self) -> Option<&Check> {
        if self.result.is_none() {
            self.result = self.receiver.recv_timeout(PATIENCE).ok();
        }
        self.result.as_ref()
    }
}

struct Entry {
    text: String,
    action: Action,
    /// Another program is installed afterwards, or none.
    last: bool,
}

fn entries(new: Option<Version>, unknown: bool) -> Vec<Entry> {
    let mut list = Vec::new();
    let mut add = |text: &str, action: Action, last: bool| {
        list.push(Entry {
            text: text.into(),
            action,
            last,
        });
    };
    let installed = service::installed();
    if !service::is_installed_program() {
        let version = Version::current();
        let text = if installed {
            format!("Bu sürümü kur ({version})")
        } else {
            format!("Kur ({version}): Mac açılınca kendiliğinden bağlanır")
        };
        add(&text, service::install, true);
    }
    if installed {
        add("Bir ağa bağlan", control::connect, false);
        add("Yakındaki ağları göster", control::scan, false);
        add("Bağlantıyı kes", control::disconnect, false);
        add("Kayıtlı bir ağı sil", control::forget, false);
        add("Wi-Fi parolasını ve karekodunu göster", share::show, false);
    }
    if let Some(version) = new {
        add(&format!("GÜNCELLE: {version} hazır"), update::run, true);
    }
    if unknown {
        // Showing the menu again does it.
        add("Güncellemeyi yeniden denetle", again, false);
    }
    if installed {
        add("Son olayları göster", service::show_log, false);
    }
    if installed && service::has_previous() {
        add("Önceki sürüme dön", service::rollback, true);
    }
    if installed {
        add("Programı kaldır", uninstall, true);
    }
    list
}

fn again() -> Result<bool, Error> {
    println!("Durum ve güncelleme yeniden denetlenecek.");
    Ok(true)
}

fn uninstall() -> Result<bool, Error> {
    print!("Kayıtlı ağlar da silinecek. Emin misiniz? (e/h): ");
    match line().as_deref() {
        Some("e" | "E" | "evet") => service::uninstall(),
        _ => {
            println!("Vazgeçildi.");
            Ok(false)
        }
    }
}

fn line() -> Option<String> {
    let _ = stdout().flush();
    let mut line = String::new();
    let read = stdin().read_line(&mut line).is_ok_and(|n| n > 0);
    read.then(|| line.trim().to_string())
}

fn draw(updates: &mut Updates) -> Vec<Entry> {
    let (new, check) = match updates.get() {
        None => (None, "denetleniyor".into()),
        Some(Ok(None)) => (None, "en yeni sürüm bu".into()),
        Some(Ok(Some(v))) => (Some(*v), format!("{YELLOW}{v} hazır{PLAIN}")),
        Some(Err(_)) => (None, "denetlenemedi, internet yok mu?".into()),
    };
    let (state, known) = if service::installed() {
        let (state, known) = control::summary();
        (state.unwrap_or_else(|e| e), known.join(", "))
    } else {
        ("kurulu değil".into(), String::new())
    };
    let field = |name: &str, value: &str| format!("{CYAN}{name:<12}{PLAIN}{value}");
    let facts = [
        String::new(),
        format!("{BOLD}ar9271{PLAIN} {}", Version::current()),
        "----------------------------".into(),
        field("Durum", &state),
        field("Kayıtlı", if known.is_empty() { "-" } else { &known }),
        field("Güncelleme", &check),
        String::new(),
    ];
    println!();
    for (art, fact) in ART.iter().zip(&facts) {
        println!("{CYAN}{art}{PLAIN}  {fact}");
    }
    println!();
    let unknown = matches!(updates.result, Some(Err(_)) | None);
    let list = entries(new, unknown);
    for (i, entry) in list.iter().enumerate() {
        println!("  {BOLD}{}{PLAIN}  {}", i + 1, entry.text);
    }
    println!("  {BOLD}0{PLAIN}  Çıkış\n");
    list
}

pub fn run() -> Result<bool, Error> {
    let mut updates = Updates::look();
    loop {
        let list = draw(&mut updates);
        let entry = loop {
            print!("Seçiminiz: ");
            let Some(answer) = line() else {
                println!();
                return Ok(true);
            };
            match answer.parse::<usize>() {
                _ if answer.is_empty() || answer == "q" => return Ok(true),
                Ok(0) => return Ok(true),
                Ok(n) if n <= list.len() => break &list[n - 1],
                _ => println!("0 ile {} arasında bir numara yazın.", list.len()),
            }
        };
        println!();
        let done = (entry.action)().unwrap_or_else(|e| {
            println!("HATA: {e}");
            false
        });
        if done && entry.last {
            return Ok(true);
        }
        print!("\nMenüye dönmek için Enter'a basın.");
        if line().is_none() {
            return Ok(true);
        }
        // It may have failed for lack of a network.
        if matches!(updates.result, Some(Err(_))) {
            updates = Updates::look();
        }
    }
}
