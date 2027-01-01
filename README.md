# ar9271

[![macOS build](https://github.com/Protkan1/ar9271/actions/workflows/macos.yml/badge.svg?branch=main)](https://github.com/Protkan1/ar9271/actions)

**A user-space Wi-Fi driver for macOS, written in Rust.** It brings USB adapters with the Atheros AR9271 chip, such as the TP-Link TL-WN722N v1, to macOS 14, which has no driver for them.

There is no kernel extension. An ordinary process talks to the chip over USB and does the work of a Wi-Fi driver itself: loading the firmware, tuning the radio, joining the network, encryption and 802.11n. macOS sees the result as an Ethernet interface, so Safari and every other app just work.

**English** | [Türkçe](README.tr.md) | [Website](https://protkan1.github.io/ar9271/)

<img src="docs/menu.png" width="489" alt="The menu in Terminal: status, saved networks and nine choices">

*The program speaks Turkish. The network name and address in the picture are made up.*

## What it does

- Joins WPA2, WPA3-Personal and open networks, and connects by itself when the Mac starts
- 802.11n with 40 MHz channels and aggregation in both directions
- IPv4 and IPv6, configured by macOS itself
- A menu in Terminal, single commands and a menu bar icon
- Shows the password and a QR code of the joined network, to bring a phone online
- Updates from the releases here, only when asked, and can go back to the previous version

## Speed

Measured through one home router with a 2.4 GHz network:

| Version of the driver | Download | Upload |
|---|---|---|
| First working connection | 0.7 Mbps | – |
| Receives aggregated frames | 40 Mbps | – |
| 40 MHz and sending aggregated frames | **76–83 Mbps** | **50 Mbps** |

## How it works

```mermaid
flowchart TB
    subgraph user["Logged-in user"]
        ui["Menu, commands,<br/>menu bar icon"]
    end
    subgraph root["root"]
        service["Service<br/>saved networks, virtual interface"]
    end
    subgraph nobody["nobody, in a sandbox"]
        driver["Driver<br/>802.11n, WPA2/WPA3, encryption"]
    end
    apps["Safari and other apps"] <--> macos["macOS network stack"]
    macos <-->|"feth, a virtual Ethernet cable"| service
    ui <-->|"Unix socket, administrators only"| service
    service <-->|"Ethernet frames"| driver
    driver <-->|"USB"| adapter["AR9271 adapter<br/>with its firmware"]
    adapter <-->|"2.4 GHz"| router["Wi-Fi router"]
```

| Layer | Files |
|---|---|
| USB, firmware upload, chip registers | `usb.rs`, `firmware.rs`, `htc.rs`, `chip.rs`, `eeprom.rs` |
| Radio: channels, power, calibration | `radio.rs`, `power.rs`, `tables.rs` |
| 802.11 frames, aggregation, reordering | `rx.rs`, `tx.rs`, `reorder.rs`, `station.rs` |
| WPA2, WPA3, frame encryption | `wpa.rs`, `sae.rs`, `ccmp.rs`, `bip.rs` |
| Bridge to macOS, service, updates | `cli/src/` |

### Problems worth telling

- **No packet loss, but only 0.7 Mbps.** Every frame arrived, and still the router stayed slow. A USB recording of the Linux driver on the same router showed why: that router sends single frames at 1 or 6 Mbps and uses high rates only for aggregated ones, and this driver was declining aggregation. Accepting it, with a reorder buffer, gave 40 Mbps.
- **Transfers that froze the adapter.** A USB transfer whose length is a multiple of 512 bytes ends with an empty packet, and the adapter hung on it. Four bytes of padding avoid that length.
- **One forged frame could stall a connection.** Simulated attacks showed that a fake frame could move the reorder window, so that real frames counted as old. Frames now have to prove genuine before they can move it, and a test guards that.

## Security

The code that handles what comes over the air is the most exposed, so it gets the fewest rights.

- **Separate processes.** The driver runs as `nobody` in a sandbox: no network of its own, no access to users' files, no starting programs, no writing files. Only the service is root, and it treats the driver as untrusted.
- **Few secrets.** The driver first learns only the names and security types of the saved networks. It gets the secret of a single network, the one it found. Keys are wiped from memory after use.
- **No downgrades.** A network saved with WPA3 is never joined with WPA2, and no open network can take the place of a protected one with the same name.
- **Stored passwords** are in a file that only root can read. It is not encrypted by itself, so turn FileVault on. Showing a password asks for the Mac's password.
- **Simulated attacks** run with every build against a fake access point: KRACK, FragAttacks, forged handshakes, forged disconnects, forged sequence numbers and 240,000 damaged frames.
- **Reviews.** The root part was reviewed twice, and a second AI model reviewed the whole code independently. Its findings are fixed, apart from signed updates, which are still to come, and moving the passwords to the system keychain, which would not protect them any better.

## Tests

About 90 tests run on every change. The cryptography is checked against the example values of the IEEE 802.11 standard, and register writes were compared with OpenBSD's driver running on the same simulated chip. On a real macOS machine in GitHub Actions, the bridge is tested with a simulated router: address, DNS, IPv6, a 60 MB download, crashes of the driver, installing and removing. Known vulnerabilities in the dependencies stop a release.

## Known limits

- Tried on real hardware with one adapter, one Intel computer with macOS 14 and two WPA2 access points. Open networks and WPA3 have only been tested against the simulated access point, and no attack has been tried over the air.
- Not yet tried with System Integrity Protection fully turned on.
- 2.4 GHz only, as the chip has no 5 GHz. No hidden networks, WEP, TKIP or company logins (802.1X).
- While the adapter is connected, the Mac's built-in Wi-Fi is turned off, because it disturbed reception. It is turned on again afterwards.
- It relies on `feth` and `ipconfig set`, which Apple does not offer for lasting use. A future macOS may break them.
- Updates are checked with HTTPS and SHA-256, but have no signature of their own yet. Their security rests on this GitHub account.

## Installing

You need an Intel Mac with macOS 14, the adapter, and some other connection for the download. The program is not signed by Apple.

```sh
curl -LO https://github.com/Protkan1/ar9271/releases/latest/download/ar9271-macos-x86_64.tar.gz
curl -LO https://github.com/Protkan1/ar9271/releases/latest/download/ar9271-macos-x86_64.tar.gz.sha256
shasum -a 256 -c ar9271-macos-x86_64.tar.gz.sha256
tar -xzf ar9271-macos-x86_64.tar.gz
./ar9271 install
```

After that, `ar9271` opens the menu and `ar9271 help` lists the commands. `ar9271 uninstall` removes the program, its settings and the saved networks.

To build it yourself, install Rust and run `cargo build --release`.

## Licence and thanks

[ISC](LICENSE), like the sources it builds on. The firmware has [its own licence](ar9271-core/firmware/LICENCE.open-ath9k-htc-firmware).

This driver would not exist without the work of others: **OpenBSD's** `athn` driver by Damien Bergamini and Stefan Sperling, **Linux's** `ath9k`, and Qualcomm Atheros, who opened the [firmware](https://github.com/qca/open-ath9k-htc-firmware).

It was developed together with an AI assistant, Claude. All tests on real hardware were done by hand.
