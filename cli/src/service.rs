//! Stage 7: connects by itself when the Mac starts.
//!
//! launchd starts `ar9271 daemon` as root. That process keeps the interface
//! and starts the driver as `nobody`, which is the part that handles what
//! comes over the air. The network's key is in a file that only root can
//! read. It is the key derived from the password, not the password itself.
//!
//! The System keychain would be worse: an entry that a service can use
//! without a question on the screen has to trust the `security` program, and
//! then any user can read it with that program.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use ar9271_core::rx::readable;
use ar9271_core::usb::Error;
use zeroize::Zeroizing;

use crate::bridge::{Kind, as_root, read_record, write_record};
use crate::control::{self, Nearby};
use crate::helper::{Pair, address, from_stdin, is_root, parse_mac, relay, system};
use crate::secret::{Lock, PASSWORD_LEN, Secret};

const LABEL: &str = "io.github.ar9271";
const TARGET: &str = "system/io.github.ar9271";
const DIRECTORY: &str = "/Library/PrivilegedHelperTools";
pub const PROGRAM: &str = "/Library/PrivilegedHelperTools/ar9271";
/// The version before, in case the new one cannot connect.
const PREVIOUS: &str = "/Library/PrivilegedHelperTools/ar9271.previous";
/// So that the commands work in any folder.
const LINK: &str = "/usr/local/bin/ar9271";
const PLIST: &str = "/Library/LaunchDaemons/io.github.ar9271.plist";
/// The icon in the menu bar, for everybody who logs in.
const ICON_LABEL: &str = "io.github.ar9271.icon";
const ICON_PLIST: &str = "/Library/LaunchAgents/io.github.ar9271.icon.plist";
/// launchd opens it as root. Only root can change what is there.
const LOG: &str = "/Library/Logs/ar9271.log";
/// More is thrown away.
const MAX_LOG: u64 = 1_000_000;
const LOG_LINES: usize = 40;
const LOG_CHECK: Duration = Duration::from_secs(60);
const NETWORKS: &str = "/Library/Application Support/ar9271.networks";
/// Passwords of the networks among them; WPA3 needs them. Apart, so that an
/// earlier version can still read the other file.
const PASSWORDS: &str = "/Library/Application Support/ar9271.passwords";
/// Stands there in place of a key.
const SEE_PASSWORDS: [u8; 32] = [0; 32];
/// The first version's only network.
const OLD_KEY: &str = "/Library/Application Support/ar9271.key";
pub const SOCKET: &str = "/var/run/ar9271.sock";
const LAUNCHCTL: &str = "/bin/launchctl";

const ROOT: u32 = 0;
const ADMIN: u32 = 80;
const MAX_NETWORKS: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// The driver needs about this long to join after its start.
const CONNECT_PATIENCE: Duration = Duration::from_secs(10);
const SCAN_TIMEOUT: Duration = Duration::from_secs(20);
const JOIN_TIMEOUT: Duration = Duration::from_secs(60);
const CUT_TIMEOUT: Duration = Duration::from_secs(30);
/// The `nobody` user and group.
const NOBODY: u32 = -2i32 as u32;
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// Long enough for the driver to reset the adapter.
const DRIVER_EXIT: Duration = Duration::from_secs(12);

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

/// Sets the service up and has it join a network. If it is there already,
/// only the program is replaced.
pub fn install() -> Result<bool, Error> {
    if is_root() {
        println!("HATA: sudo olmadan çalıştırın. Gerektiğinde parolanızı kendisi sorar.");
        return Ok(false);
    }
    let update = installed();
    if update {
        println!("Zaten kurulu, bu sürüme güncelleniyor. Kayıtlı ağlar kalıyor.");
    }

    println!("\nŞimdi Wi-Fi'ın değil, bu Mac'in parolası sorulacak: kurulum için.");
    if !run_as_root("install-root", &[]) {
        return Ok(false);
    }
    println!(
        "{}: Mac her açıldığında kendiliğinden bağlanacak{}",
        if update { "GÜNCELLENDİ" } else { "KURULDU" },
        if update {
            ", şimdi de bağlanıyor."
        } else {
            "."
        }
    );
    println!("Ana menü için her klasörde şunu yazın: ar9271");
    if update {
        return Ok(true);
    }
    // The service does all that has to do with the radio, and confines it.
    println!("\nŞimdi bağlanılacak ağı seçin.");
    control::connect()
}

pub fn uninstall() -> Result<bool, Error> {
    if !installed() {
        println!("Kurulu değil.");
        return Ok(false);
    }
    let done = run_as_root("uninstall-root", &[]);
    if done {
        println!("KALDIRILDI: program, ayarı ve kayıtlı ağlar silindi.");
    }
    Ok(done)
}

pub fn show_log() -> Result<bool, Error> {
    let log = match fs::read(LOG) {
        Ok(log) => String::from_utf8_lossy(&log).into_owned(),
        Err(e) => {
            println!("HATA: günlük okunamadı: {e}");
            return Ok(false);
        }
    };
    let lines: Vec<_> = log.lines().collect();
    for line in &lines[lines.len().saturating_sub(LOG_LINES)..] {
        // The driver writes there too, and must not steer this terminal.
        println!("{}", readable(line.as_bytes()));
    }
    Ok(true)
}

/// Whether this very program is the installed one.
pub fn is_installed_program() -> bool {
    std::env::current_exe()
        .and_then(fs::canonicalize)
        .is_ok_and(|program| program == Path::new(PROGRAM))
}

pub fn has_previous() -> bool {
    Path::new(PREVIOUS).exists()
}

/// Goes back to the version before the last update. Works without a network.
pub fn rollback() -> Result<bool, Error> {
    if !installed() || !has_previous() {
        println!("HATA: önceki sürüm yok.");
        return Ok(false);
    }
    println!("Şimdi bu Mac'in parolası sorulacak: önceki sürüme dönmek için.");
    let done = run_as_root("rollback-root", &[]);
    if done {
        println!("ÖNCEKİ SÜRÜME DÖNÜLDÜ. Şimdi bağlanıyor.");
    }
    Ok(done)
}

/// Swaps the two, so that doing it again undoes it.
pub fn rollback_root() -> ExitCode {
    report(require_root().and_then(|()| {
        let previous = fs::read(PREVIOUS)?;
        let current = fs::read(PROGRAM)?;
        stop_service();
        write(PREVIOUS, 0o755, &current)?;
        write(PROGRAM, 0o755, &previous)?;
        start_service()
    }))
}

fn run_as_root(command: &str, secret: &[u8]) -> bool {
    let result = std::env::current_exe().and_then(|program| {
        let (mut child, mut stream) = as_root(&program, &[command])?;
        // Fails if sudo refused, which the exit status tells as well.
        let _ = write_record(&mut stream, Kind::Network, secret);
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
        let record = read_record(&mut from_stdin()?)?;
        let Some((Kind::Network, secret)) = record else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if installed() {
            stop_service();
        } else {
            let secret = Zeroizing::new(secret);
            // Nothing yet, as a rule.
            let networks = match secret.is_empty() {
                true => Vec::new(),
                false => vec![Secret::parse(&secret).ok_or(io::ErrorKind::InvalidData)?],
            };
            save(&networks)?;
        }
        set_up()
    }))
}

pub fn uninstall_root() -> ExitCode {
    report(require_root().and_then(|()| {
        stop_service();
        let mut left = Vec::new();
        // Each may be missing after an interrupted installation.
        for file in [
            PLIST, ICON_PLIST, PROGRAM, PREVIOUS, NETWORKS, PASSWORDS, OLD_KEY, LOG, SOCKET,
        ] {
            // The second is left behind if the power went during `write`.
            for file in [file.to_string(), format!("{file}.new")] {
                if let Err(e) = remove(&file) {
                    left.push(format!("{file} ({e})"));
                }
            }
        }
        if fs::read_link(LINK).is_ok_and(|to| to == Path::new(PROGRAM)) {
            let _ = fs::remove_file(LINK);
        }
        match left.is_empty() {
            true => Ok(()),
            false => Err(io::Error::other(format!("silinemedi: {}", left.join(", ")))),
        }
    }))
}

/// Hands the secret of the network that is joined, and no other, to whoever
/// could become root. The socket is not enough for that, since any program
/// of an administrator can open it.
pub fn password_root() -> ExitCode {
    report(require_root().and_then(|()| {
        let mut stream = from_stdin()?;
        let joined = control::joined().map_err(io::Error::other)?;
        let (_, ssid) = joined.ok_or_else(|| io::Error::other("bağlı bir ağ yok"))?;
        let known = load()?.into_iter().find(|n| n.ssid == ssid);
        let known = known.ok_or_else(|| io::Error::other("bu ağ kayıtlı değil"))?;
        write_record(&mut stream, Kind::Network, &known.to_bytes())
    }))
}

fn set_up() -> io::Result<()> {
    if !Path::new(DIRECTORY).exists() {
        fs::create_dir(DIRECTORY)?;
        fs::set_permissions(DIRECTORY, Permissions::from_mode(0o755))?;
    }
    // Otherwise others could replace what root runs.
    let directory = fs::symlink_metadata(DIRECTORY)?;
    if !directory.is_dir() || directory.uid() != ROOT || directory.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{DIRECTORY} yalnızca root'un yazabildiği bir klasör değil"
        )));
    }
    // Copied by content, without the mark of downloaded files.
    let program = fs::read(std::env::current_exe()?)?;
    if let Ok(old) = fs::read(PROGRAM)
        && old != program
    {
        write(PREVIOUS, 0o755, &old)?;
    }
    write(PROGRAM, 0o755, &program)?;
    write(PLIST, 0o644, plist().as_bytes())?;
    write(ICON_PLIST, 0o644, icon_plist().as_bytes())?;
    // Only for convenience.
    if fs::symlink_metadata(LINK).is_err()
        && let Some(folder) = Path::new(LINK).parent()
        && let Err(e) = fs::create_dir_all(folder).and_then(|()| symlink(PROGRAM, LINK))
    {
        println!("UYARI: {LINK} oluşturulamadı: {e}");
    }
    start_service()
}

fn start_service() -> io::Result<()> {
    system(LAUNCHCTL, &["bootstrap", "system", PLIST])?;
    // The connection does not depend on it.
    if let Some(user) = user()
        && Path::new(ICON_PLIST).exists()
        && let Err(e) = system(LAUNCHCTL, &["bootstrap", &user, ICON_PLIST])
    {
        println!("UYARI: menü çubuğu simgesi oturum yeniden açılınca gelecek ({e})");
    }
    Ok(())
}

/// Where launchd keeps the programs of the user who asked for this.
fn user() -> Option<String> {
    let id: u32 = std::env::var("SUDO_UID").ok()?.parse().ok()?;
    (id != ROOT).then(|| format!("gui/{id}"))
}

fn stop_service() {
    if let Some(user) = user() {
        let _ = system(LAUNCHCTL, &["bootout", &format!("{user}/{ICON_LABEL}")]);
    }
    let _ = system(LAUNCHCTL, &["bootout", TARGET]);
    let deadline = Instant::now() + CUT_TIMEOUT;
    while system(LAUNCHCTL, &["print", TARGET]).is_ok() && Instant::now() < deadline {
        sleep(Duration::from_millis(200));
    }
}

/// Deletes a file, if it is there.
fn remove(path: &str) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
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
    file.set_permissions(Permissions::from_mode(mode))?;
    // Before the old one goes, in case the power does.
    file.sync_all()?;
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

fn icon_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{ICON_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{PROGRAM}</string>
        <string>icon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// Each network after its length: the key, then the name. Networks without
/// encryption are only known until the Mac restarts, since it would join
/// anybody who uses their name.
fn save(networks: &[Secret]) -> io::Result<()> {
    // Large enough from the start, since growing would leave copies behind.
    let mut data = Zeroizing::new(Vec::with_capacity(networks.len() * 65));
    let mut passwords = Zeroizing::new(Vec::with_capacity(networks.len() * 98));
    for network in networks {
        let key = match &network.lock {
            Lock::Open => continue,
            Lock::Wpa2(key, _) => &**key,
            Lock::Wpa3(_) => &SEE_PASSWORDS,
        };
        if let Some(password) = network.lock.password() {
            for part in [&network.ssid, password] {
                passwords.push(part.len() as u8);
                passwords.extend(part);
            }
        }
        data.push((key.len() + network.ssid.len()) as u8);
        data.extend(key);
        data.extend(&network.ssid);
    }
    if passwords.is_empty() {
        remove(PASSWORDS)?;
    } else {
        write(PASSWORDS, 0o600, &passwords)?;
    }
    write(NETWORKS, 0o600, &data)?;
    remove(OLD_KEY)
}

fn load() -> io::Result<Vec<Secret>> {
    let data = match fs::read(NETWORKS) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let old = parse_saved(&Zeroizing::new(fs::read(OLD_KEY)?), &[]);
            return old
                .map(|s| vec![s])
                .ok_or(io::ErrorKind::InvalidData.into());
        }
        data => Zeroizing::new(data?),
    };
    let passwords = match fs::read(PASSWORDS) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Zeroizing::default(),
        result => Zeroizing::new(result?),
    };
    parse_networks(&data, &passwords).ok_or(io::ErrorKind::InvalidData.into())
}

fn parse_saved(network: &[u8], passwords: &[u8]) -> Option<Secret> {
    let (key, ssid) = network.split_first_chunk::<32>()?;
    if !(1..=32).contains(&ssid.len()) {
        return None;
    }
    let password = find_password(passwords, ssid).map(|p| p.to_vec().into());
    let lock = match *key {
        SEE_PASSWORDS => Lock::Wpa3(password?),
        key => Lock::Wpa2(key.into(), password),
    };
    Some(Secret {
        lock,
        ssid: ssid.to_vec(),
    })
}

fn find_password<'a>(mut data: &'a [u8], ssid: &[u8]) -> Option<&'a [u8]> {
    loop {
        let mut part = || {
            let (len, rest) = data.split_first()?;
            let (part, rest) = rest.split_at_checked(usize::from(*len))?;
            data = rest;
            Some(part)
        };
        let (name, password) = (part()?, part()?);
        if name == ssid {
            return PASSWORD_LEN.contains(&password.len()).then_some(password);
        }
    }
}

fn parse_networks(mut data: &[u8], passwords: &[u8]) -> Option<Vec<Secret>> {
    let mut networks = Vec::new();
    while let Some((len, rest)) = data.split_first() {
        let (network, rest) = rest.split_at_checked(usize::from(*len))?;
        match parse_saved(network, passwords) {
            Some(secret) => networks.push(secret),
            // Its password is lost, but the others are not.
            None if network.starts_with(&SEE_PASSWORDS) => {}
            None => return None,
        }
        data = rest;
    }
    Some(networks)
}

/// Whether a network that was joined could also be saved.
type Saved = Result<(), String>;

/// What the service and its commands share.
struct Service {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The preferred one first.
    networks: Vec<Secret>,
    /// A network that was just asked for, tried alone.
    candidate: Option<Secret>,
    /// How that went: its name, or the problem.
    verdict: Option<Result<Saved, String>>,
    /// Until somebody asks to connect, or the Mac starts again.
    disconnected: bool,
    /// Something else needs the adapter for a moment.
    held: bool,
    /// There is a driver.
    running: bool,
    /// When it started.
    since: Option<Instant>,
    joined: Option<Vec<u8>>,
    problem: Option<String>,
    to_driver: Option<Arc<Mutex<UnixStream>>>,
    heard: Vec<Nearby>,
    /// The list is complete.
    looked: bool,
}

const IMITATION: &str = "bu adla daha güvenli bir ağınız kayıtlı. Aynı adla daha zayıf korunan \
    bir ağ sahte olabilir, bu yüzden bağlanılmadı. Ağın ayarını siz değiştirdiyseniz önce kaydı \
    silin: ar9271 forget";

impl State {
    /// A network with the name of a known one but less security. It must not
    /// take its place in the list either.
    fn is_imitation(&self, network: &Secret) -> bool {
        let mut known = self.networks.iter();
        known.any(|n| n.ssid == network.ssid && network.lock.is_weaker_than(&n.lock))
    }

    /// Strength of the lock and name of the network that is joined.
    fn joined(&self) -> Option<(u8, Vec<u8>)> {
        let network = self
            .networks
            .iter()
            .find(|n| Some(&n.ssid) == self.joined.as_ref())?;
        Some((network.lock.strength(), network.ssid.clone()))
    }

    /// Takes the password of the network that is joined, if it makes the key
    /// that is in use. `None` if it is about something else.
    fn learn(&mut self, network: &Secret) -> Option<io::Result<()>> {
        let joined = self.joined.as_ref() == Some(&network.ssid);
        let mut known = self.networks.iter_mut();
        let known = known.find(|n| joined && n.ssid == network.ssid)?;
        if !known.lock.same_key(&network.lock) || network.lock.password().is_none() {
            return None;
        }
        known.lock = network.lock.clone();
        Some(save(&self.networks))
    }

    fn remember(&mut self, network: Secret) -> io::Result<()> {
        self.networks.retain(|n| n.ssid != network.ssid);
        self.networks.insert(0, network);
        self.networks.truncate(MAX_NETWORKS);
        save(&self.networks)
    }
}

impl Service {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes something and lets everybody look.
    fn change(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());
        self.changed.notify_all();
    }

    /// Waits for a condition, and tells whether it came true.
    fn wait(&self, timeout: Duration, done: impl Fn(&State) -> bool) -> bool {
        let state = self.lock();
        let result = self
            .changed
            .wait_timeout_while(state, timeout, |s| !done(s))
            .unwrap_or_else(PoisonError::into_inner);
        !result.1.timed_out()
    }

    /// Ends the current driver and waits until it is gone.
    fn cut(&self) -> bool {
        let driver = DRIVER.load(Ordering::SeqCst);
        if driver >= 0 {
            // SAFETY: at worst another stream of ours ends, and starts again.
            unsafe { libc::shutdown(driver, libc::SHUT_RDWR) };
        }
        self.wait(CUT_TIMEOUT, |s| !s.running)
    }

    /// Keeps drivers running, whenever there is something to connect to.
    fn run(&self) {
        while !stopped() {
            let mut state = self.lock();
            let idle = |s: &State| {
                s.held || s.candidate.is_none() && (s.disconnected || s.networks.is_empty())
            };
            if idle(&state) {
                let wait = Duration::from_millis(500);
                drop(self.changed.wait_timeout(state, wait));
                continue;
            }
            let candidate = state.candidate.clone();
            let networks = match &candidate {
                Some(candidate) => vec![candidate.clone()],
                None => state.networks.clone(),
            };
            state.running = true;
            state.since = Some(Instant::now());
            state.problem = None;
            drop(state);

            let result = self.session(&networks, candidate.is_some());
            self.change(|s| {
                if let Err(e) = result {
                    println!("HATA: {e}");
                    s.problem = Some(e.to_string());
                }
                s.running = false;
                s.joined = None;
                s.to_driver = None;
                // Still there, so it was not joined.
                if candidate.is_some() && s.candidate == candidate {
                    s.candidate = None;
                    let problem = s.problem.clone();
                    s.verdict = Some(Err(problem.unwrap_or("bağlanılamadı".into())));
                }
            });
            // Unless somebody waits for the next one.
            let until = Instant::now() + RESTART_DELAY;
            while Instant::now() < until && !stopped() && self.lock().candidate.is_none() {
                sleep(Duration::from_millis(100));
            }
        }
    }

    /// One run of the driver, with an interface while it is connected.
    fn session(&self, networks: &[Secret], once: bool) -> io::Result<()> {
        let args: &[&str] = if once { &["drive", "once"] } else { &["drive"] };
        let (mut stream, _driver) = start(args)?;
        {
            // Asked for before there was a driver to cut.
            let state = self.lock();
            if !once && (state.candidate.is_some() || state.disconnected || state.held) {
                return Ok(());
            }
        }
        for network in networks {
            write_record(&mut stream, Kind::Wanted, &network.wanted().to_bytes())?;
        }
        write_record(&mut stream, Kind::Wanted, &[])?;
        // Comes once the adapter and a network are there.
        let hello = match read_record(&mut stream) {
            Ok(Some((Kind::Hello, hello))) => hello,
            Ok(Some((kind, data))) => {
                self.heard(kind, &data);
                return Ok(());
            }
            // Cut off, or it gave up.
            Ok(None) | Err(_) => return Ok(()),
        };
        // If somebody took the driver over, they get no more than this one.
        let (&which, mac) = hello.split_last().ok_or(io::ErrorKind::InvalidData)?;
        let network = networks.get(usize::from(which));
        let network = network.ok_or(io::ErrorKind::InvalidData)?;
        let mac: Vec<_> = mac.iter().map(|b| format!("{b:02x}")).collect();
        let mac = parse_mac(&mac.join(":")).ok_or(io::ErrorKind::InvalidData)?;
        write_record(&mut stream, Kind::Network, &network.for_driver().to_bytes())?;
        let writer = Arc::new(Mutex::new(stream.try_clone()?));
        self.change(|s| s.to_driver = Some(writer.clone()));
        relay(stream.try_clone()?, &writer, &mac, |kind, data| {
            self.heard(kind, data);
        })
    }

    /// Something from the driver other than frames.
    fn heard(&self, kind: Kind, data: &[u8]) {
        self.change(|s| match kind {
            Kind::Joined => {
                if let Some(candidate) = s.candidate.take_if(|c| c.ssid == data) {
                    let saved = s.remember(candidate).map_err(|e| e.to_string());
                    if let Err(e) = &saved {
                        println!("HATA: ağ kaydedilemedi: {e}");
                    }
                    s.verdict = Some(Ok(saved));
                }
                s.joined = Some(data.to_vec());
            }
            Kind::Problem => s.problem = Some(readable(data)),
            Kind::Nearby if data.is_empty() => s.looked = true,
            Kind::Nearby => {
                if s.heard.len() < 256
                    && let Some(mut nearby) = Nearby::parse(data)
                {
                    nearby.known = s.networks.iter().any(|n| nearby.opens_with(n));
                    s.heard.push(nearby);
                }
            }
            _ => {}
        });
    }

    /// Answers one command.
    fn serve(&self, stream: &mut UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        let Some((kind, data)) = read_record(stream)? else {
            return Ok(());
        };
        let answer = match kind {
            Kind::Status => {
                // A client that does not read must not hold the state up.
                let known: Vec<_> = {
                    let state = self.lock();
                    state.networks.iter().map(|n| n.ssid.clone()).collect()
                };
                for ssid in known {
                    write_record(stream, Kind::Network, &ssid)?;
                }
                if let Some((lock, ssid)) = self.lock().joined() {
                    write_record(stream, Kind::Joined, &[&[lock], &ssid[..]].concat())?;
                }
                Ok(self.status())
            }
            Kind::Scan => self.look().and_then(|list| {
                for nearby in list {
                    write_record(stream, Kind::Nearby, &nearby.to_bytes())
                        .map_err(|e| e.to_string())?;
                }
                Ok(String::new())
            }),
            Kind::Disconnect => {
                self.change(|s| s.disconnected = true);
                match self.cut() {
                    true => Ok("BAĞLANTI KESİLDİ. Yeniden bağlanmak için: ar9271 connect".into()),
                    false => Err("bağlantı kesilemedi".into()),
                }
            }
            Kind::Join => {
                let known = self
                    .lock()
                    .networks
                    .iter()
                    .find(|n| n.ssid == data)
                    .cloned();
                known
                    .ok_or("bu ağ kayıtlı değil".into())
                    .and_then(|n| self.join(n))
            }
            Kind::Network => Secret::parse(&Zeroizing::new(data))
                .ok_or("geçersiz ağ".into())
                .and_then(|n| {
                    let learnt = {
                        let mut state = self.lock();
                        if state.is_imitation(&n) {
                            return Err(IMITATION.into());
                        }
                        state.learn(&n)
                    };
                    match learnt {
                        Some(Ok(())) => Ok("Zaten bağlı, parola kaydedildi.".into()),
                        Some(Err(e)) => Err(format!("parola kaydedilemedi: {e}")),
                        None => self.join(n),
                    }
                }),
            Kind::Forget => {
                let mut state = self.lock();
                let before = state.networks.clone();
                state.networks.retain(|n| n.ssid != data);
                let saved = save(&state.networks);
                if saved.is_err() {
                    state.networks = before;
                }
                let saved = saved.map_err(|e| format!("ağ silinemedi: {e}"));
                let current = state.joined.as_ref() == Some(&data);
                drop(state);
                if current {
                    self.cut();
                }
                saved.map(|()| "Silindi.".into())
            }
            _ => Err("bilinmeyen istek".into()),
        };
        match answer {
            Ok(text) => write_record(stream, Kind::Done, text.as_bytes()),
            Err(text) => write_record(stream, Kind::Problem, text.as_bytes()),
        }
    }

    fn status(&self) -> String {
        let state = self.lock();
        if let Some(ssid) = &state.joined {
            let name = readable(ssid);
            drop(state);
            return match address() {
                Some(address) => format!("BAĞLI: {name}, adres {address}"),
                None => format!("BAĞLI: {name}, adres bekleniyor"),
            };
        }
        if state.disconnected {
            return "BAĞLI DEĞİL: bağlantı kesildi. Bağlanmak için: ar9271 connect".into();
        }
        if state.networks.is_empty() {
            return "BAĞLI DEĞİL: kayıtlı ağ yok. Bağlanmak için: ar9271 connect".into();
        }
        "BAĞLI DEĞİL: kayıtlı ağlar ve adaptör aranıyor".into()
    }

    fn join(&self, network: Secret) -> Result<String, String> {
        let name = readable(&network.ssid);
        self.change(|s| {
            s.verdict = None;
            s.candidate = Some(network);
            // The current driver, if any. The next one tries the new network,
            // and cannot have started yet.
            let driver = DRIVER.load(Ordering::SeqCst);
            if s.running && driver >= 0 {
                // SAFETY: as in `cut`.
                unsafe { libc::shutdown(driver, libc::SHUT_RDWR) };
            }
        });
        let answered = self.wait(CUT_TIMEOUT + JOIN_TIMEOUT, |s| s.verdict.is_some());
        let mut state = self.lock();
        match state.verdict.take().filter(|_| answered) {
            Some(Ok(Err(e))) => {
                state.disconnected = false;
                Ok(format!(
                    "BAĞLANDI: {name}. Ama ağ KAYDEDİLEMEDİ, Mac yeniden başlayınca unutulur: {e}"
                ))
            }
            Some(Ok(Ok(()))) => {
                state.disconnected = false;
                let open = state.networks.first().is_some_and(|n| n.lock == Lock::Open);
                Ok(match open {
                    true => format!("BAĞLANDI: {name}. Şifresiz olduğu için kaydedilmedi."),
                    false => format!("BAĞLANDI: {name}. Ağ kaydedildi."),
                })
            }
            Some(Err(problem)) => Err(problem),
            None => {
                state.candidate = None;
                Err("bağlanma çok uzun sürdü".into())
            }
        }
    }

    fn look(&self) -> Result<Vec<Nearby>, String> {
        // A search must not cut a connection that is about to be made.
        let since = self.lock().since;
        let left = CONNECT_PATIENCE.saturating_sub(since.map_or(CONNECT_PATIENCE, |t| t.elapsed()));
        self.wait(left, |s| s.joined.is_some() || !s.running);
        let (joined, to_driver) = {
            let mut state = self.lock();
            state.heard.clear();
            state.looked = false;
            (state.joined.is_some(), state.to_driver.clone())
        };
        if joined && let Some(driver) = to_driver {
            let asked = driver
                .lock()
                .map_err(|_| io::ErrorKind::BrokenPipe.into())
                .and_then(|mut d| write_record(&mut *d, Kind::Scan, &[]));
            if asked.is_ok() && self.wait(SCAN_TIMEOUT, |s| s.looked) {
                return Ok(std::mem::take(&mut self.lock().heard));
            }
            return Err("tarama bitmedi, yeniden deneyin".into());
        }
        self.change(|s| s.held = true);
        let result = match self.cut() {
            true => self.survey().map_err(|e| e.to_string()),
            false => Err("adaptör meşgul".into()),
        };
        let mut state = self.lock();
        state.held = false;
        self.changed.notify_all();
        result?;
        match state.looked {
            true => Ok(std::mem::take(&mut state.heard)),
            false => Err(state.problem.take().unwrap_or("tarama başarısız".into())),
        }
    }

    /// Looks for networks while nothing is connected.
    fn survey(&self) -> io::Result<()> {
        let (mut stream, _driver) = start(&["survey"])?;
        stream.set_read_timeout(Some(SCAN_TIMEOUT))?;
        while let Some((kind, data)) = read_record(&mut stream)? {
            self.heard(kind, &data);
        }
        Ok(())
    }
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
    thread::spawn(|| {
        loop {
            limit_log();
            sleep(LOG_CHECK);
        }
    });
    Pair::destroy();
    let networks = load().unwrap_or_else(|e| {
        println!("HATA: kayıtlı ağlar okunamadı: {e}");
        Vec::new()
    });
    let service = Arc::new(Service {
        state: Mutex::new(State {
            networks,
            ..State::default()
        }),
        changed: Condvar::new(),
    });
    match listen() {
        Ok(listener) => {
            let service = service.clone();
            thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    // Somebody who hung up needs no answer.
                    let _ = service.serve(&mut stream);
                }
            });
        }
        Err(e) => println!("HATA: komutlar çalışmayacak: {e}"),
    }
    service.run();
    let _ = fs::remove_file(SOCKET);
    ExitCode::SUCCESS
}

/// Whatever is written there, it does not fill the disk. launchd opened it
/// for appending, so writing goes on at the new end.
fn limit_log() {
    if fs::metadata(LOG).is_ok_and(|m| m.len() > MAX_LOG)
        && let Ok(log) = OpenOptions::new().write(true).open(LOG)
    {
        let _ = log.set_len(0);
    }
}

/// Only administrators can open it, from the first moment on.
fn listen() -> io::Result<UnixListener> {
    let _ = fs::remove_file(SOCKET);
    // SAFETY: no preconditions. No other thread creates files yet.
    let mask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(SOCKET);
    // SAFETY: as above.
    unsafe { libc::umask(mask) };
    let listener = listener?;
    chown(SOCKET, Some(ROOT), Some(ADMIN))?;
    fs::set_permissions(SOCKET, Permissions::from_mode(0o660))?;
    Ok(listener)
}

/// Starts this program without privileges, connected to the stream.
fn start(args: &[&str]) -> io::Result<(UnixStream, Driver)> {
    let (stream, theirs) = UnixStream::pair()?;
    let driver = Command::new(PROGRAM)
        .args(args)
        .env_clear()
        .current_dir("/")
        .uid(NOBODY)
        .gid(NOBODY)
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .spawn()?;
    let driver = Driver(driver);
    DRIVER.store(stream.as_raw_fd(), Ordering::SeqCst);
    if stopped() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok((stream, driver))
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
    fn saved_networks() {
        let mut data = vec![33];
        data.extend([1; 33]);
        data.push(64);
        data.extend([2; 64]);
        let networks = parse_networks(&data, &[]).unwrap();
        assert_eq!(networks.len(), 2);
        assert_eq!(networks[1].ssid, [2; 32]);
        for len in 1..data.len() {
            assert_eq!(parse_networks(&data[..len], &[]).is_some(), len == 34);
        }
        assert!(parse_networks(&[], &[]).is_some_and(|n| n.is_empty()));

        // The second one is WPA3.
        let mut data = vec![33];
        data.extend([1; 33]);
        data.push(36);
        data.extend(SEE_PASSWORDS);
        data.extend(b"home");
        let passwords = b"\x04cafe\x09password1\x04home\x09password2";
        let networks = parse_networks(&data, passwords).unwrap();
        assert!(networks[1].lock == Lock::Wpa3(b"password2".to_vec().into()));
        assert!(networks[0].lock.password().is_none());
        // The first one is, by chance, in the other file as well.
        let both = [b"\x01\x01\x08password", &passwords[..]].concat();
        let networks = parse_networks(&data, &both).unwrap();
        assert!(networks[0].lock.password() == Some(b"password"));
        for len in 0..passwords.len() {
            let left = parse_networks(&data, &passwords[..len]).unwrap();
            assert_eq!(left.len(), 1);
        }
    }
}
