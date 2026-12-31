//! An update from the real releases. Runs after one was published, with a
//! program that was built to believe it is older.
#![cfg(target_os = "macos")]

#[path = "../src/bridge.rs"]
#[allow(dead_code)]
mod bridge;

use std::path::Path;
use std::process::Command;

fn run(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    println!("{args:?}: {text}");
    text
}

#[test]
#[ignore = "installs a published version on the machine"]
fn updates_itself() {
    let program = env!("CARGO_BIN_EXE_ar9271");
    let link = "/usr/local/bin/ar9271";
    let secret = [&[1][..], &[0xa5; 32], b"test network"].concat();
    let (mut child, mut stream) = bridge::as_root(Path::new(program), &["install-root"]).unwrap();
    bridge::write_record(&mut stream, bridge::Kind::Network, &secret).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(run(link, &["version"]).trim(), "0.0.1");

    assert!(run(link, &["update"]).contains("GÜNCELLENDİ"));
    assert_eq!(run(link, &["version"]).trim(), env!("CARGO_PKG_VERSION"));
    assert!(run(link, &["status"]).contains("Kayıtlı ağlar: test network"));
    assert!(run(link, &["update"]).contains("En yeni sürüm kurulu"));

    assert!(run(link, &["rollback"]).contains("DÖNÜLDÜ"));
    assert_eq!(run(link, &["version"]).trim(), "0.0.1");
    let (mut child, _stream) = bridge::as_root(Path::new(program), &["uninstall-root"]).unwrap();
    assert!(child.wait().unwrap().success());
}
