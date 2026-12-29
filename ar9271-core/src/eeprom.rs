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

//! Calibration data and MAC address, in the AR9285 single-stream layout.

use std::fmt;

/// Position in the ROM and size of the image, in 16-bit words.
pub const START: u32 = 64;
pub const WORDS: usize = 188;

const VERSION_MAJOR: u16 = 0xe;
const HEADER_WORDS: usize = 16;

const CAP_2GHZ: u8 = 0x02;
/// Set when 802.11n is *disabled*.
const CAP_NO_11N_2GHZ_20: u8 = 0x20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EepromError {
    Length(u16),
    Checksum(u16),
    Version(u16),
    Mac(Mac),
}

impl fmt::Display for EepromError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EepromError::Length(n) => write!(f, "bad length {n}"),
            EepromError::Checksum(s) => write!(f, "bad checksum {s:#06x}"),
            EepromError::Version(v) => write!(f, "unsupported version {v:#06x}"),
            EepromError::Mac(m) => write!(f, "invalid MAC address {m}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

/// A validated EEPROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eeprom {
    bytes: Vec<u8>,
}

impl Eeprom {
    pub fn parse(words: &[u16]) -> Result<Self, EepromError> {
        // The header gives its length in bytes; the checksum covers that much.
        let length = words.first().copied().unwrap_or(0);
        let count = usize::from(length) / 2;
        if !(HEADER_WORDS..=words.len()).contains(&count) {
            return Err(EepromError::Length(length));
        }
        let sum = words[..count].iter().fold(0, |s, w| s ^ w);
        if sum != 0xffff {
            return Err(EepromError::Checksum(sum));
        }
        let version = words[2];
        if version >> 12 != VERSION_MAJOR || version & 0xfff == 0 {
            return Err(EepromError::Version(version));
        }
        let eeprom = Eeprom {
            bytes: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let mac = eeprom.mac();
        if mac.0 == [0; 6] || mac.0[0] & 1 != 0 {
            return Err(EepromError::Mac(mac));
        }
        Ok(eeprom)
    }

    fn u16(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.bytes[at], self.bytes[at + 1]])
    }

    pub fn version(&self) -> (u16, u16) {
        (self.u16(4) >> 12, self.u16(4) & 0xfff)
    }

    pub fn has_2ghz(&self) -> bool {
        self.bytes[6] & CAP_2GHZ != 0
    }

    pub fn has_11n_20mhz(&self) -> bool {
        self.bytes[6] & CAP_NO_11N_2GHZ_20 == 0
    }

    pub fn regulatory_domain(&self) -> u16 {
        self.u16(8)
    }

    pub fn mac(&self) -> Mac {
        Mac(self.bytes[12..18].try_into().unwrap())
    }

    pub fn rx_mask(&self) -> u8 {
        self.bytes[18]
    }

    pub fn tx_mask(&self) -> u8 {
        self.bytes[19]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A made-up image with a valid checksum.
    pub(crate) fn sample() -> Vec<u16> {
        let mut w = vec![0u16; WORDS];
        w[0] = (WORDS * 2) as u16;
        w[2] = 0xe00a;
        w[3] = 0x0002;
        w[4] = 0x0060;
        w[6..9].copy_from_slice(&[0x0002, 0x3412, 0x7856]);
        w[9] = 0x0101;
        w[1] = 0xffff ^ w.iter().fold(0, |s, x| s ^ x);
        w
    }

    #[test]
    fn fields() {
        let e = Eeprom::parse(&sample()).unwrap();
        assert_eq!(e.mac().to_string(), "02:00:12:34:56:78");
        assert_eq!(e.version(), (14, 10));
        assert_eq!(e.regulatory_domain(), 0x60);
        assert_eq!((e.rx_mask(), e.tx_mask()), (1, 1));
        assert!(e.has_2ghz() && e.has_11n_20mhz());
    }

    #[test]
    fn corruption_is_rejected() {
        let mut w = sample();
        w[100] ^= 4;
        assert_eq!(Eeprom::parse(&w), Err(EepromError::Checksum(0xfffb)));
        for length in [0, 30, 378, 0xffff] {
            let mut w = sample();
            w[0] = length;
            assert_eq!(Eeprom::parse(&w), Err(EepromError::Length(length)));
        }
        assert_eq!(Eeprom::parse(&[]), Err(EepromError::Length(0)));
    }

    #[test]
    fn multicast_mac_is_rejected() {
        let mut w = sample();
        w[6] ^= 1;
        w[1] ^= 1;
        assert!(matches!(Eeprom::parse(&w), Err(EepromError::Mac(_))));
    }
}
