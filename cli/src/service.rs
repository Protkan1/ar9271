//! Stage 7: connects by itself when the Mac starts.
//!
//! launchd starts `ar9271 daemon` as root. That process keeps the interface
//! and starts the driver as `nobody`, which is the part that handles what
//! comes over the air. The network's key is in the System keychain, which
//! only root can read. It is the key derived from the password, not the
//! password itself.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use ar9271_core::station::Offer;
use ar9271_core::usb::Error;

use crate::bridge::{as_root, read_frame, write_frame};
use crate::connect::{finish, join, pick};
use crate::helper::{Pair, from_stdin, is_root, parse_mac, relay, system};

const LABEL: &str = "io.github.ar9271";
const TARGET: &str = "system/io.github.ar9271";
const DIRECTORY: &str = "/Library/PrivilegedHelperTools";
const PROGRAM: &str = "/Library/PrivilegedHelperTools/ar9271";
const PLIST: &str = "/Library/LaunchDaemons/io.github.ar9271.plist";
const LOG: &str = "/Library/Logs/ar9271.log";
const KEYCHAIN: &str = "/Library/Keychains/System.keychain";
const ITEM: &str = "ar9271";
const SECURITY: &str = "/usr/bin/security";
const LAUNCHCTL: &str = "/bin/launchctl";

/// The `nobody` user and group.
const NOBODY: u32 = -2i32 as u32;
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// Long enough for the driver to reset the adapter.
const DRIVER_EXIT: Duration = Duration::from_secs(12);
const MAX_SSID: usize = 32;

/// Set by launchd's request to stop, which also cuts this stream.
static STOP: AtomicBool = AtomicBool::new(false);
static DRIVER: AtomicI32 = AtomicI32::new(-1);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let driver = DRIVER.load(Ordering::SeqCst);
    if driver >= 0 {
        // SAFETY: allowed in a signal handler; the descriptor stays open
        // while it is in `DRIVER`.
        unsafe { libc::shutdown(driver, libc::SHUT_RDWR) };
    }
}

fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

pub fn installed() -> bool {
    Path::new(PLIST).exists()
}

/// Asks for the network, tries it, and sets the service up.
pub fn install() -> Result<bool, Error> {
    if is_root() {
        println!("HATA: sudo olmadan çalıştırın. Gerektiğinde parolanızı kendisi sorar.");
        return Ok(false);
    }
    if installed() {
        println!("Zaten kurulu. Ağı değiştirmek için önce kaldırın: ar9271 uninstall");
        return Ok(false);
    }
    let Some((network, key)) = pick()? else {
        return Ok(false);
    };
    println!("\nParola deneniyor.");
    let Some((station, _)) = join(&network, key, Offer::FULL, false)? else {
        return Ok(false);
    };
    finish(station.leave());

    println!("\nŞimdi Wi-Fi'ın değil, bu Mac'in parolası sorulacak: kurulum için.");
    let secret = [&key[..], &network.heard.beacon.ssid].concat();
    let done = run_as_root("install-root", Some(&secret));
    if done {
        println!("KURULDU: Mac her açıldığında kendiliğinden bağlanacak, şimdi de bağlanıyor.");
        println!("  Durumu görmek için: cat {LOG}");
        println!("  Kaldırmak için: ar9271 uninstall");
    }
    Ok(done)
}

pub fn uninstall() -> Result<bool, Error> {
    if !installed() {
        println!("Kurulu değil.");
        return Ok(false);
    }
    let done = run_as_root("uninstall-root", None);
    if done {
        println!("KALDIRILDI: program, ayarı ve kayıtlı anahtar silindi.");
    }
    Ok(done)
}

fn run_as_root(command: &str, secret: Option<&[u8]>) -> bool {
    let result = std::env::current_exe().and_then(|program| {
        let (mut child, mut stream) = as_root(&program, &[command])?;
        // Fails if sudo refused, which the exit status tells as well.
        let _ = write_frame(&mut stream, secret.unwrap_or_default());
        child.wait()
    });
    match result {
        Ok(status) => status.success(),
        Err(e) => {
            println!("HATA: {e}");
            false
        }
    }
}

fn report(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("HATA: {e}");
            ExitCode::FAILURE
        }
    }
}

fn require_root() -> io::Result<()> {
    match is_root() {
        true => Ok(()),
        false => Err(io::Error::other("bu komut elle çalıştırılmaz")),
    }
}

pub fn install_root() -> ExitCode {
    report(require_root().and_then(|()| {
        let secret = read_frame(&mut from_stdin()?)?.ok_or(io::ErrorKind::UnexpectedEof)?;
        check(&secret)?;
        let result = set_up(&secret);
        if result.is_err() {
            remove();
        }
        result
    }))
}

pub fn uninstall_root() -> ExitCode {
    report(require_root().map(|()| remove()))
}

/// Key, then network name.
fn check(secret: &[u8]) -> io::Result<()> {
    match (33..=32 + MAX_SSID).contains(&secret.len()) {
        true => Ok(()),
        false => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn set_up(secret: &[u8]) -> io::Result<()> {
    store(secret)?;
    // Only root can write there, so nobody else can replace what root runs.
    if !Path::new(DIRECTORY).exists() {
        fs::create_dir(DIRECTORY)?;
        fs::set_permissions(DIRECTORY, Permissions::from_mode(0o755))?;
    }
    // Copied by content, without the mark of downloaded files.
    write(PROGRAM, 0o755, &fs::read(std::env::current_exe()?)?)?;
    write(PLIST, 0o644, plist().as_bytes())?;
    system(LAUNCHCTL, &["bootstrap", "system", PLIST]).map(drop)
}

fn remove() {
    // Each may be missing after an interrupted installation.
    let _ = system(LAUNCHCTL, &["bootout", TARGET]);
    let deadline = Instant::now() + DRIVER_EXIT;
    while system(LAUNCHCTL, &["print", TARGET]).is_ok() && Instant::now() < deadline {
        sleep(Duration::from_millis(200));
    }
    for file in [PLIST, PROGRAM, LOG] {
        let _ = fs::remove_file(file);
    }
    let _ = system(SECURITY, &["delete-generic-password", "-s", ITEM, KEYCHAIN]);
}

/// Replaces a file as a whole.
fn write(path: &str, mode: u32, content: &[u8]) -> io::Result<()> {
    let new = format!("{path}.new");
    let _ = fs::remove_file(&new);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&new)?;
    file.write_all(content)?;
    fs::set_permissions(&new, Permissions::from_mode(mode))?;
    fs::rename(&new, path)
}

fn plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{PROGRAM}</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>ExitTimeOut</key>
    <integer>30</integer>
    <key>StandardOutPath</key>
    <string>{LOG}</string>
    <key>StandardErrorPath</key>
    <string>{LOG}</string>
</dict>
</plist>
"#
    )
}

fn store(secret: &[u8]) -> io::Result<()> {
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    // Over its input, as anybody can read the arguments of a process.
    let mut child = Command::new(SECURITY)
        .arg("-i")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        writeln!(
            input,
            "add-generic-password -U -a {ITEM} -s {ITEM} -w {hex} {KEYCHAIN}"
        )?;
    }
    child.wait()?;
    match load() {
        Ok(stored) if stored == secret => Ok(()),
        _ => Err(io::Error::other("anahtar, Anahtar Zinciri'ne yazılamadı")),
    }
}

fn load() -> io::Result<Vec<u8>> {
    let args = ["find-generic-password", "-s", ITEM, "-w", KEYCHAIN];
    let secret = from_hex(system(SECURITY, &args)?.trim()).ok_or(io::ErrorKind::InvalidData)?;
    check(&secret)?;
    Ok(secret)
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    let bytes = pairs
        .iter()
        .map(|[h, l]| Some(digit(*h)? << 4 | digit(*l)?));
    bytes.collect::<Option<_>>().filter(|_| rest.is_empty())
}

/// What launchd runs.
pub fn daemon() -> ExitCode {
    if let Err(e) = require_root() {
        return report(Err(e));
    }
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let handler: extern "C" fn(libc::c_int) = stop;
        // SAFETY: the handler only uses atomics and `shutdown`.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
    Pair::destroy();
    let secret = match load() {
        Ok(secret) => secret,
        Err(e) => {
            println!("HATA: anahtar okunamadı: {e}");
            // Starting again would not help.
            return ExitCode::SUCCESS;
        }
    };
    while !stopped() {
        if let Err(e) = session(&secret) {
            println!("HATA: {e}");
        }
        let until = Instant::now() + RESTART_DELAY;
        while Instant::now() < until && !stopped() {
            sleep(Duration::from_millis(100));
        }
    }
    ExitCode::SUCCESS
}

/// One run of the driver, with an interface while it is connected.
fn session(secret: &[u8]) -> io::Result<()> {
    let (mut stream, theirs) = UnixStream::pair()?;
    let driver = Command::new(PROGRAM)
        .arg("drive")
        .env_clear()
        .current_dir("/")
        .uid(NOBODY)
        .gid(NOBODY)
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .spawn()?;
    // Dropped in reverse order: the stream closes last.
    let _driver = Driver(driver);
    DRIVER.store(stream.as_raw_fd(), Ordering::SeqCst);
    if stopped() {
        return Ok(());
    }
    write_frame(&mut stream, secret)?;
    // Comes once the adapter and the network are there.
    let Some(hello) = read_frame(&mut stream)? else {
        return Ok(());
    };
    let mac = hello.get(..6).ok_or(io::ErrorKind::InvalidData)?;
    let mac: Vec<_> = mac.iter().map(|b| format!("{b:02x}")).collect();
    let mac = parse_mac(&mac.join(":")).ok_or(io::ErrorKind::InvalidData)?;
    relay(stream.try_clone()?, &mac)
}

/// Dropping it stops the process, gently at first.
struct Driver(Child);

impl Drop for Driver {
    fn drop(&mut self) {
        // The stream is about to close.
        DRIVER.store(-1, Ordering::SeqCst);
        // SAFETY: the process has not been waited for, so its number is
        // still its own.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + DRIVER_EXIT;
        while Instant::now() < deadline {
            if let Ok(Some(_)) | Err(_) = self.0.try_wait() {
                return;
            }
            sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex() {
        assert_eq!(from_hex("00ff1A"), Some(vec![0, 255, 26]));
        for bad in ["0", "0g", "+1", "é"] {
            assert_eq!(from_hex(bad), None);
        }
    }

    #[test]
    fn secrets() {
        assert!(check(&[0; 33]).is_ok());
        assert!(check(&[0; 64]).is_ok());
        assert!(check(&[0; 32]).is_err());
        assert!(check(&[0; 65]).is_err());
    }
}
