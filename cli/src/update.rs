//! New versions, from the releases of the project on GitHub.
//!
//! Looking for one is all that happens without being asked. The download
//! runs without privileges, over HTTPS only, and the new program then
//! installs itself like one that was copied by hand.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ar9271_core::usb::Error;

/// The build recipe can pretend to be older, to test an update.
const CURRENT: &str = match option_env!("AR9271_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
const RELEASES: &str = "https://github.com/Protkan1/ar9271/releases";
const ARCHIVE: &str = "ar9271-macos-x86_64.tar.gz";
const PROGRAM: &str = "ar9271";
const CURL: &str = "/usr/bin/curl";
const TAR: &str = "/usr/bin/tar";
const SHASUM: &str = "/usr/bin/shasum";
const CHECK_SECONDS: &str = "5";
const DOWNLOAD_SECONDS: &str = "120";
const MAX_BYTES: &str = "20000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Version(version))
    }

    pub fn current() -> Self {
        Self::parse(CURRENT).expect("set at build time")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

pub fn show() -> Result<bool, Error> {
    println!("{}", Version::current());
    Ok(true)
}

fn output(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let why = String::from_utf8_lossy(&output.stderr);
        Err(why.trim().to_string())
    }
}

/// `-q` leaves the user's own curl settings out.
fn curl(seconds: &str, args: &[&str]) -> Result<String, String> {
    const ALWAYS: [&str; 7] = [
        "-q",
        "-sS",
        "--fail",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
    ];
    output(
        CURL,
        &[&ALWAYS[..], &["--max-time", seconds], args].concat(),
    )
}

/// The page of the latest release has its version in the address.
fn version_in(address: &str) -> Option<Version> {
    let tag = address.trim().strip_prefix(RELEASES)?;
    Version::parse(tag.strip_prefix("/tag/v")?)
}

/// The latest version, if it is newer than this program.
pub fn newer() -> Result<Option<Version>, String> {
    let latest = format!("{RELEASES}/latest");
    let args = ["-o", "/dev/null", "-w", "%{redirect_url}", &latest];
    let address = curl(CHECK_SECONDS, &args)?;
    let version = version_in(&address).ok_or("yayınlanmış sürüm bulunamadı")?;
    Ok((version > Version::current()).then_some(version))
}

/// A folder that only this user can open, gone afterwards.
struct Folder(PathBuf);

impl Folder {
    fn new() -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("ar9271-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Folder(path))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `shasum` and the published file both start with the digest.
fn same_digest(ours: &str, published: &str) -> bool {
    let digest = |text: &str| text.split_whitespace().next().map(str::to_ascii_lowercase);
    let is_digest = |d: &String| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit());
    let ours = digest(ours).filter(is_digest);
    ours.is_some() && ours == digest(published)
}

/// Downloads a version, checks it, and gives the program in it.
fn fetch(version: Version, folder: &Path) -> Result<PathBuf, String> {
    let path = |name: &str| folder.join(name).to_string_lossy().into_owned();
    let address = format!("{RELEASES}/download/v{version}/{ARCHIVE}");
    let archive = path(ARCHIVE);
    let get = ["-L", "--max-filesize", MAX_BYTES];
    curl(
        DOWNLOAD_SECONDS,
        &[&get[..], &["-o", &archive, &address]].concat(),
    )?;
    let published = curl(
        DOWNLOAD_SECONDS,
        &[&get[..], &[&format!("{address}.sha256")]].concat(),
    )?;
    let ours = output(SHASUM, &["-a", "256", &archive])?;
    if !same_digest(&ours, &published) {
        return Err("inen dosya bozuk, kurulmadı".into());
    }
    output(TAR, &["-xzf", &archive, "-C", &path(""), PROGRAM])?;
    let program = path(PROGRAM);
    let told = output(&program, &["version"])?;
    if Version::parse(told.trim()) != Some(version) {
        return Err("inen program beklenen sürüm değil, kurulmadı".into());
    }
    Ok(program.into())
}

pub fn run() -> Result<bool, Error> {
    println!("Yeni sürüm aranıyor...");
    let version = match newer() {
        Ok(Some(version)) => version,
        Ok(None) => {
            println!("En yeni sürüm kurulu: {}", Version::current());
            return Ok(true);
        }
        Err(e) => {
            println!("HATA: güncelleme denetlenemedi: {e}");
            return Ok(false);
        }
    };
    println!("{} → {version} indiriliyor...", Version::current());
    let result = Folder::new().map_err(|e| e.to_string()).and_then(|folder| {
        let program = fetch(version, &folder.0)?;
        println!("İndi ve doğrulandı.\n");
        Command::new(program)
            .arg("install")
            .status()
            .map_err(|e| e.to_string())
    });
    match result {
        Ok(status) => Ok(status.success()),
        Err(e) => {
            println!("HATA: {e}");
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let v = |text| Version::parse(text);
        assert!(v("0.10.0") > v("0.9.9") && v("1.0.0") > v("0.10.0"));
        assert_eq!(v("1.2.3").unwrap().to_string(), "1.2.3");
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.+2.3",
            "1..3",
            "1.2.99999999999",
        ] {
            assert_eq!(v(bad), None, "{bad}");
        }
        Version::current();
    }

    #[test]
    fn addresses() {
        let page = |rest: &str| version_in(&format!("{RELEASES}{rest}"));
        assert_eq!(page("/tag/v0.2.0\n"), Version::parse("0.2.0"));
        assert_eq!(page(""), None);
        assert_eq!(page("/tag/v0.2.0/../../x"), None);
        assert_eq!(version_in("https://example.com/releases/tag/v9.0.0"), None);
    }

    #[test]
    fn digests() {
        let a = "a".repeat(64);
        assert!(same_digest(
            &format!("{a}  /tmp/x"),
            &format!("{}  x\n", a.to_uppercase())
        ));
        assert!(!same_digest(&a, &"b".repeat(64)));
        assert!(!same_digest("", ""));
        assert!(!same_digest("abc", "abc"));
    }
}
