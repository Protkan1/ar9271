// Protocol constants and message layouts derived from OpenBSD
// sys/dev/usb/if_athn_usb.{c,h}, under this licence:
//
// Copyright (c) 2011 Damien Bergamini <damien.bergamini@free.fr>
// Copyright (c) 2018 Stefan Sperling <stsp@openbsd.org>
//
// Permission to use, copy, modify, and distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.

//! Received frames: the USB stream, the firmware's status header, beacons.

use crate::eeprom::Mac;
use crate::htc::{self, Message};
use crate::radio::Second;

const STREAM_TAG: u16 = 0x4e00;
const STREAM_HEADER: usize = 4;
/// Larger lengths can only be a stream that lost its framing.
const MAX_PACKET: usize = 4096;
const STATUS_LEN: usize = 40;
const FCS_LEN: usize = 4;
/// The firmware reports signal strength relative to this, in dBm.
const NOISE_FLOOR: i32 = -95;

/// Cuts the bulk stream into packets, which may span transfers.
#[derive(Debug, Default)]
pub struct Stream {
    partial: Vec<u8>,
    missing: usize,
    padding: usize,
}

impl Stream {
    /// Feeds one transfer and returns the packets it completes.
    pub fn push(&mut self, mut data: &[u8]) -> Vec<Vec<u8>> {
        let mut packets = Vec::new();
        if self.missing > 0 {
            let take = self.missing.min(data.len());
            self.partial.extend(&data[..take]);
            self.missing -= take;
            if self.missing > 0 {
                return packets;
            }
            packets.push(std::mem::take(&mut self.partial));
            data = data.get(take + self.padding..).unwrap_or(&[]);
        }
        while data.len() >= STREAM_HEADER {
            let len = usize::from(u16::from_le_bytes([data[0], data[1]]));
            let tag = u16::from_le_bytes([data[2], data[3]]);
            if tag != STREAM_TAG || len > MAX_PACKET {
                log::warn!("lost the receive stream: {:02x?}", &data[..STREAM_HEADER]);
                break;
            }
            data = &data[STREAM_HEADER..];
            if len > data.len() {
                self.partial = data.to_vec();
                self.missing = len - data.len();
                self.padding = len.next_multiple_of(4) - len;
                break;
            }
            packets.push(data[..len].to_vec());
            data = data.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        }
        packets
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// Error bits, see `damaged`.
    pub status: u8,
    pub signal_dbm: i32,
    /// Hardware rate code.
    pub rate: u8,
    /// It came over 40 MHz.
    pub wide: bool,
    /// 802.11 frame without checksum.
    pub frame: Vec<u8>,
}

/// Checksum, demodulation and FIFO errors. The other bits report decryption,
/// which the hardware is told not to do.
const DAMAGED: u8 = 0x07;
const WIDE: u8 = 0x08;

impl Received {
    pub fn damaged(&self) -> bool {
        self.status & DAMAGED != 0
    }

    pub fn parse(packet: &[u8]) -> Option<Self> {
        let Ok(Message::Frame(message)) = htc::parse(packet) else {
            return None;
        };
        let (status, frame) = message.payload.split_at_checked(STATUS_LEN)?;
        let len = usize::from(u16::from_be_bytes([status[8], status[9]]));
        let frame = frame.get(..len.checked_sub(FCS_LEN)?)?;
        Some(Received {
            status: status[10],
            signal_dbm: i32::from(status[12] as i8) + NOISE_FLOOR,
            rate: status[20],
            wide: status[26] & WIDE != 0,
            frame: frame.to_vec(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Open,
    Wep,
    Wpa,
    Wpa2,
    Wpa2Wpa3,
    Wpa3,
    Enterprise,
}

impl std::fmt::Display for Security {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(match self {
            Security::Open => "open",
            Security::Wep => "WEP",
            Security::Wpa => "WPA",
            Security::Wpa2 => "WPA2",
            Security::Wpa2Wpa3 => "WPA2/WPA3",
            Security::Wpa3 => "WPA3",
            Security::Enterprise => "Enterprise",
        })
    }
}

/// What a beacon or probe response says about its network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beacon {
    pub bssid: Mac,
    /// Empty for a hidden network.
    pub ssid: Vec<u8>,
    pub channel: Option<u8>,
    pub security: Security,
    /// Body of the RSN element.
    pub rsn: Option<Vec<u8>>,
    /// Body of its extension element.
    pub rsn_extension: Option<Vec<u8>>,
    /// In units of 500 kbps; the highest bit marks required ones.
    pub rates: Vec<u8>,
    pub capabilities: u16,
    /// 802.11b stations are around, so faster frames need protection.
    pub protection: bool,
    pub high_throughput: Option<HighThroughput>,
}

/// What a network says about its 802.11n.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HighThroughput {
    pub capabilities: u16,
    /// Single-stream rates, one bit each from MCS 0.
    pub rates: u8,
    /// The other half of its 40 MHz, while it uses them.
    pub second: Option<Second>,
}

impl HighThroughput {
    pub const WIDE: u16 = 0x0002;
    pub const SHORT_GUARD_20: u16 = 0x0020;
    pub const SHORT_GUARD_40: u16 = 0x0040;

    fn parse(capabilities: &[u8], operation: &[u8]) -> Option<Self> {
        const ANY_WIDTH: u8 = 0x04;
        let [c0, c1, _, rates, ..] = *capabilities else {
            return None;
        };
        let capabilities = u16::from_le_bytes([c0, c1]);
        let wide = capabilities & Self::WIDE != 0;
        let second = match operation.get(1).filter(|o| wide && *o & ANY_WIDTH != 0) {
            Some(o) if o & 0x03 == 1 => Some(Second::Above),
            Some(o) if o & 0x03 == 3 => Some(Second::Below),
            _ => None,
        };
        Some(HighThroughput {
            capabilities,
            rates,
            second,
        })
    }
}

impl Beacon {
    pub fn parse(frame: &[u8]) -> Option<Self> {
        const FIXED: usize = 24 + 12;
        const PRIVACY: u8 = 0x10;
        if !matches!(frame.first()?, 0x80 | 0x50) || frame.len() < FIXED {
            return None;
        }
        let mut beacon = Beacon {
            bssid: Mac(frame[16..22].try_into().unwrap()),
            ssid: Vec::new(),
            channel: None,
            security: if frame[34] & PRIVACY != 0 {
                Security::Wep
            } else {
                Security::Open
            },
            rsn: None,
            rsn_extension: None,
            rates: Vec::new(),
            capabilities: u16::from_le_bytes([frame[34], frame[35]]),
            protection: false,
            high_throughput: None,
        };
        let (mut capabilities, mut operation) = (&[][..], &[][..]);
        let mut rest = &frame[FIXED..];
        while let [id, len, tail @ ..] = rest {
            let Some((body, next)) = tail.split_at_checked(usize::from(*len)) else {
                break;
            };
            rest = next;
            match id {
                45 => capabilities = body,
                61 => operation = body,
                _ => {}
            }
            match (id, body) {
                (0, ssid) if ssid.iter().any(|b| *b != 0) => beacon.ssid = ssid.to_vec(),
                (3, [channel]) => beacon.channel = Some(*channel),
                (61, [channel, ..]) if beacon.channel.is_none() => beacon.channel = Some(*channel),
                (1 | 50, _) => beacon.rates.extend(body),
                (42, [erp, ..]) => beacon.protection = erp & 0x02 != 0,
                (48, _) => beacon.rsn = Some(body.to_vec()),
                (244, _) => beacon.rsn_extension = Some(body.to_vec()),
                (221, [0x00, 0x50, 0xf2, 0x01, ..]) => beacon.security = Security::Wpa,
                _ => {}
            }
        }
        beacon.high_throughput = HighThroughput::parse(capabilities, operation);
        if let Some(rsn) = &beacon.rsn {
            beacon.security = rsn_security(rsn);
        }
        Some(beacon)
    }

    pub fn name(&self) -> String {
        readable(&self.ssid)
    }

    /// Without any encryption.
    pub fn is_open(&self) -> bool {
        self.security == Security::Open
    }

    /// The other half of the network's channel, if it has 40 MHz.
    pub fn second(&self) -> Option<Second> {
        self.high_throughput?.second
    }
}

/// A network name as text; control characters are escaped, since anyone can
/// broadcast anything.
pub fn readable(ssid: &[u8]) -> String {
    let text = String::from_utf8_lossy(ssid);
    text.chars()
        .flat_map(|c| {
            let escaped = c.is_control().then(|| c.escape_unicode());
            let plain = escaped.is_none().then_some(c);
            escaped.into_iter().flatten().chain(plain)
        })
        .collect()
}

/// Security from an RSN element, by its key management suites.
fn rsn_security(body: &[u8]) -> Security {
    let suites = || {
        let ciphers = usize::from(u16::from_le_bytes([*body.get(6)?, *body.get(7)?]));
        let at = 8 + 4 * ciphers;
        let count = usize::from(u16::from_le_bytes([*body.get(at)?, *body.get(at + 1)?]));
        body.get(at + 2..at + 2 + 4 * count)
    };
    let (mut psk, mut sae) = (false, false);
    for suite in suites().unwrap_or(&[]).as_chunks::<4>().0 {
        match suite {
            [0x00, 0x0f, 0xac, 2 | 4 | 6] => psk = true,
            [0x00, 0x0f, 0xac, 8 | 9 | 24 | 25] => sae = true,
            _ => {}
        }
    }
    match (psk, sae) {
        (true, true) => Security::Wpa2Wpa3,
        (true, false) => Security::Wpa2,
        (false, true) => Security::Wpa3,
        (false, false) => Security::Enterprise,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_packet(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u16).to_le_bytes().to_vec();
        out.extend(STREAM_TAG.to_le_bytes());
        out.extend(body);
        out.resize(out.len().next_multiple_of(4), 0);
        out
    }

    #[test]
    fn stream_survives_any_split() {
        let bodies: Vec<Vec<u8>> = [1, 2, 3, 4, 0, 57, 300]
            .iter()
            .map(|n| (0..*n).map(|i| i as u8).collect())
            .collect();
        let all: Vec<u8> = bodies.iter().flat_map(|b| stream_packet(b)).collect();
        assert_eq!(Stream::default().push(&all), bodies);

        // The firmware only splits inside a packet.
        let mut at = 0;
        for body in &bodies {
            for cut in at + STREAM_HEADER + 1..at + STREAM_HEADER + body.len() {
                let mut stream = Stream::default();
                let mut got = stream.push(&all[..cut]);
                got.extend(stream.push(&all[cut..]));
                assert_eq!(got, bodies, "cut at {cut}");
            }
            at += stream_packet(body).len();
        }
    }

    #[test]
    fn stream_recovers_after_garbage() {
        let mut stream = Stream::default();
        assert!(stream.push(&[1, 0, 0xde, 0xad, 9, 9, 9, 9]).is_empty());
        assert_eq!(stream.push(&stream_packet(b"ok")), [b"ok".to_vec()]);
    }

    fn beacon(elements: &[u8], privacy: bool) -> Vec<u8> {
        let mut f = vec![0x80, 0];
        f.extend([0; 2]);
        f.extend([0xff; 6]);
        f.extend([2, 0, 0, 0, 0, 1]);
        f.extend([2, 0, 0, 0, 0, 2]);
        f.extend([0; 2]);
        f.extend([0; 8]);
        f.extend([100, 0, if privacy { 0x11 } else { 0x01 }, 0]);
        f.extend(elements);
        f
    }

    const RSN_PSK: [u8; 22] = [
        48, 20, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 2, 0, 0,
    ];

    #[test]
    fn beacon_fields() {
        let mut elements = b"\x00\x04test\x03\x01\x06".to_vec();
        elements.extend(b"\x01\x02\x82\x84\x2a\x01\x02\x32\x01\x0c");
        elements.extend(RSN_PSK);
        let b = Beacon::parse(&beacon(&elements, true)).unwrap();
        assert_eq!(b.rates, [0x82, 0x84, 12]);
        assert_eq!(b.rsn.as_deref(), Some(&RSN_PSK[2..]));
        assert_eq!((b.capabilities, b.protection), (0x11, true));
        assert_eq!(b.name(), "test");
        assert_eq!(b.bssid, Mac([2, 0, 0, 0, 0, 2]));
        assert_eq!((b.channel, b.security), (Some(6), Security::Wpa2));

        let mut sae = RSN_PSK;
        sae[19] = 8;
        let b = Beacon::parse(&beacon(&sae, true)).unwrap();
        assert_eq!((b.name().as_str(), b.security), ("", Security::Wpa3));

        let b = Beacon::parse(&beacon(b"\x00\x03\0\0\0", false)).unwrap();
        assert_eq!((b.ssid.len(), b.security), (0, Security::Open));
    }

    #[test]
    fn widths() {
        let parse = |capabilities: u8, operation: u8| {
            let mut elements = vec![45, 26, capabilities, 0x19, 0x17, 0xff];
            elements.extend([0; 22]);
            elements.extend([61, 22, 11, operation]);
            elements.extend([0; 20]);
            Beacon::parse(&beacon(&elements, false)).unwrap()
        };
        let b = parse(0xef, 0x07);
        assert_eq!((b.second(), b.channel), (Some(Second::Below), Some(11)));
        let ht = b.high_throughput.unwrap();
        assert_eq!((ht.capabilities, ht.rates), (0x19ef, 0xff));
        assert_eq!(parse(0xef, 0x05).second(), Some(Second::Above));
        // Only 20 MHz for now, or ever.
        assert_eq!(parse(0xef, 0x03).second(), None);
        assert_eq!(parse(0xed, 0x07).second(), None);
        assert_eq!(parse(0xef, 0x04).second(), None);
    }

    #[test]
    fn hostile_beacons_do_not_panic() {
        let b = Beacon::parse(&beacon(b"\x00\x05a\x1b[2J", true)).unwrap();
        assert_eq!(b.name(), "a\\u{1b}[2J");
        let mut elements = b"\x00\x04test".to_vec();
        elements.extend(RSN_PSK);
        let full = beacon(&elements, true);
        for len in 0..full.len() {
            let _ = Beacon::parse(&full[..len]);
        }
        for len in 0..RSN_PSK.len() - 2 {
            rsn_security(&RSN_PSK[2..2 + len]);
        }
        rsn_security(&[0xff; 40]);
    }

    #[test]
    fn status_header() {
        let frame = beacon(b"\x00\x01x", false);
        let mut payload = vec![0u8; STATUS_LEN];
        payload[8..10].copy_from_slice(&((frame.len() + FCS_LEN) as u16).to_be_bytes());
        payload[12] = 40;
        payload.extend(&frame);
        payload.extend([0xaa; FCS_LEN]);
        let r = Received::parse(&htc::frame(3, &payload)).unwrap();
        assert_eq!((r.status, r.signal_dbm), (0, -55));
        assert_eq!(r.frame, frame);
        payload.truncate(60);
        assert_eq!(Received::parse(&htc::frame(3, &payload)), None);
    }
}
