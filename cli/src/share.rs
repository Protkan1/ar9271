//! Shows the password of the network that is joined, and a QR code with which
//! a phone joins it as well.

use std::io::{IsTerminal, Write, stdin, stdout};

use ar9271_core::rx::readable;
use ar9271_core::usb::Error;
use qrcodegen::{QrCode, QrCodeEcc};
use zeroize::Zeroizing;

use crate::bridge::{Kind, as_root, read_record};
use crate::connect::ask_password;
use crate::control;
use crate::secret::{Lock, Secret};

/// A second screen, which leaves nothing behind in the window.
const ENTER: &str = "\x1b[?1049h\x1b[2J\x1b[H";
const LEAVE: &str = "\x1b[?1049l";
/// Light space around the code that readers need.
const MARGIN: i32 = 4;

pub fn show() -> Result<bool, Error> {
    match secret() {
        Ok(Some(secret)) => Ok(draw(&secret)),
        Ok(None) => Ok(false),
        Err(e) => {
            println!("HATA: {e}");
            Ok(false)
        }
    }
}

fn secret() -> Result<Option<Secret>, String> {
    if !stdin().is_terminal() || !stdout().is_terminal() {
        return Err("bu komut yalnızca Terminal penceresinde çalışır".into());
    }
    let joined = control::joined()?;
    let (strength, ssid) = joined.ok_or("önce bir ağa bağlanın")?;
    if strength == Lock::Open.strength() {
        let lock = Lock::Open;
        return Ok(Some(Secret { lock, ssid }));
    }
    println!("Wi-Fi parolasını yalnızca yönetici görebilir, bu yüzden bu Mac'in parolası sorulur.");
    let Some(secret) = ask_root().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if secret.lock.password().is_some() {
        return Ok(Some(secret));
    }
    println!(
        "\n\"{}\" eski bir sürümle eklenmiş, o sürümler parolanın kendisini saklamıyordu.\n\
         Bir kez yazın, doğruysa kaydedilir.",
        readable(&secret.ssid)
    );
    while let Some(password) = ask_password() {
        let lock = Lock::new(false, &password, &secret.ssid);
        if !lock.same_key(&secret.lock) {
            println!("Bu ağın parolası bu değil.");
            continue;
        }
        let ssid = secret.ssid;
        let secret = Secret { lock, ssid };
        control::join_new(&secret)?;
        return Ok(Some(secret));
    }
    Ok(None)
}

/// `None` if that was refused, which the other process has explained.
fn ask_root() -> std::io::Result<Option<Secret>> {
    let program = std::env::current_exe()?;
    let (mut child, mut stream) = as_root(&program, &["password-root"])?;
    let record = read_record(&mut stream);
    child.wait()?;
    Ok(match record? {
        Some((Kind::Network, data)) => Secret::parse(&Zeroizing::new(data)),
        _ => None,
    })
}

/// The text that phones understand, unless the name is no text.
fn code(secret: &Secret) -> Option<Zeroizing<String>> {
    let escape = |text: &[u8]| {
        let mut out = Zeroizing::new(String::with_capacity(2 * text.len()));
        for c in std::str::from_utf8(text).ok()?.chars() {
            if "\\;,:\"".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        Some(out)
    };
    let name = escape(&secret.ssid)?;
    Some(Zeroizing::new(match secret.lock.password() {
        // Also for WPA3; the devices find out themselves.
        Some(password) => format!("WIFI:T:WPA;S:{};P:{};;", *name, *escape(password)?),
        None => format!("WIFI:T:nopass;S:{};;", *name),
    }))
}

/// Two rows of the code in each line, in black and white whatever the colors
/// of the window are.
fn lines(code: &QrCode) -> Vec<String> {
    let end = code.size() + MARGIN;
    let color = |x, y| if code.get_module(x, y) { 16 } else { 231 };
    (-MARGIN..end)
        .step_by(2)
        .map(|y| {
            let cells = (-MARGIN..end)
                .map(|x| format!("\x1b[38;5;{};48;5;{}m▀", color(x, y), color(x, y + 1)));
            cells.collect::<String>() + "\x1b[0m"
        })
        .collect()
}

fn draw(secret: &Secret) -> bool {
    let code = code(secret).and_then(|text| QrCode::encode_text(&text, QrCodeEcc::Low).ok());
    let password = secret.lock.password();
    let password = password.map_or("yok, ağ şifresiz".into(), readable);
    let password = Zeroizing::new(password);
    // Leaving with Control + C would keep the second screen.
    // SAFETY: ignoring a signal installs no handler.
    let before = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    print!("{ENTER}");
    match &code {
        Some(code) => lines(code).iter().for_each(|line| println!("{line}")),
        None => println!("Bu ağın adı karekoda yazılamıyor."),
    }
    println!("Ağ:     {}", readable(&secret.ssid));
    println!("Parola: {}", *password);
    print!("Kapatmak için Enter'a basın. Karekod sığmadıysa pencereyi büyütüp yeniden deneyin.");
    let _ = stdout().flush();
    let _ = stdin().read_line(&mut String::new());
    print!("{LEAVE}");
    let _ = stdout().flush();
    // SAFETY: puts back what was there.
    unsafe { libc::signal(libc::SIGINT, before) };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        let secret = |lock, ssid: &[u8]| Secret {
            lock,
            ssid: ssid.to_vec(),
        };
        let text = |s: &Secret| code(s).map(|c| c.to_string());
        let home = secret(Lock::new(false, r#"a;b,c:d\"e"#, b"net;1"), b"net;1");
        assert_eq!(
            text(&home).unwrap(),
            r#"WIFI:T:WPA;S:net\;1;P:a\;b\,c\:d\\\"e;;"#
        );
        let cafe = secret(Lock::Open, "kahve ☕".as_bytes());
        assert_eq!(text(&cafe).unwrap(), "WIFI:T:nopass;S:kahve ☕;;");
        assert_eq!(text(&secret(Lock::Open, &[0xff])), None);

        // The longest that there can be.
        let long = secret(Lock::new(true, &";".repeat(63), &[b';'; 32]), &[b';'; 32]);
        let qr = QrCode::encode_text(&text(&long).unwrap(), QrCodeEcc::Low).unwrap();
        let lines = lines(&qr);
        assert_eq!(lines.len() as i32, (qr.size() + 2 * MARGIN + 1) / 2);
        for line in &lines {
            assert_eq!(line.matches('▀').count() as i32, qr.size() + 2 * MARGIN);
        }
    }
}
