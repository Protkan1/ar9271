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
const MODAL_START: usize = 52;
const MODAL_LEN: usize = 68;

const CAP_2GHZ: u8 = 0x02;
/// Set when 802.11n is *disabled*.
const CAP_NO_11N_2GHZ_20: u8 = 0x20;
const CAP_NO_11N_2GHZ_40: u8 = 0x08;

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

    pub fn has_11n_40mhz(&self) -> bool {
        self.bytes[6] & CAP_NO_11N_2GHZ_40 == 0
    }

    pub fn regulatory_domain(&self) -> u16 {
        self.u16(8)
    }

    pub fn mac(&self) -> Mac {
        Mac(self.bytes[12..18].try_into().unwrap())
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn high_power(&self) -> bool {
        self.bytes[31] == 1
    }

    pub fn modal(&self) -> Modal {
        Modal(self.bytes[MODAL_START..][..MODAL_LEN].try_into().unwrap())
    }

    pub fn rx_mask(&self) -> u8 {
        self.bytes[18]
    }

    pub fn tx_mask(&self) -> u8 {
        self.bytes[19]
    }
}

/// Analog settings of the 2.4 GHz radio (`ar9285_modal_eep_header`).
#[derive(Debug, Clone)]
pub struct Modal([u8; MODAL_LEN]);

impl Modal {
    fn u16(&self, at: usize) -> u32 {
        u16::from_le_bytes([self.0[at], self.0[at + 1]]).into()
    }

    fn u32(&self, at: usize) -> u32 {
        self.u16(at) | self.u16(at + 2) << 16
    }

    pub fn ant_ctrl_chain(&self) -> u32 {
        self.u32(0)
    }
    pub fn ant_ctrl_common(&self) -> u32 {
        self.u32(4)
    }
    pub fn switch_settling(&self) -> u32 {
        self.0[9].into()
    }
    pub fn tx_rx_atten(&self) -> u32 {
        self.0[10].into()
    }
    pub fn rx_tx_margin(&self) -> u32 {
        self.0[11].into()
    }
    pub fn adc_desired_size(&self) -> u32 {
        self.0[12].into()
    }
    pub fn tx_end_to_xpa_off(&self) -> u32 {
        self.0[15].into()
    }
    pub fn tx_end_to_rx_on(&self) -> u32 {
        self.0[16].into()
    }
    pub fn tx_frame_to_xpa_on(&self) -> u32 {
        self.0[17].into()
    }
    pub fn thresh62(&self) -> u32 {
        self.0[18].into()
    }
    pub fn iq_cal_i(&self) -> u32 {
        self.0[22].into()
    }
    pub fn iq_cal_q(&self) -> u32 {
        self.0[23].into()
    }
    pub fn tx_frame_to_data_start(&self) -> u32 {
        self.0[28].into()
    }
    pub fn tx_frame_to_pa_on(&self) -> u32 {
        self.0[29].into()
    }
    /// Extra power for 40 MHz, in half dB.
    pub fn power_40mhz(&self) -> u32 {
        self.0[30].into()
    }
    pub fn switch_settling_40mhz(&self) -> u32 {
        self.0[33].into()
    }
    pub fn bsw_atten(&self) -> u32 {
        self.0[31].into()
    }
    pub fn bsw_margin(&self) -> u32 {
        self.0[32].into()
    }
    pub fn xatten2_db(&self) -> u32 {
        self.0[34].into()
    }
    pub fn xatten2_margin(&self) -> u32 {
        self.0[35].into()
    }
    pub fn version(&self) -> u32 {
        self.0[37].into()
    }
    /// Bit mask of the calibrated power detector gains.
    pub fn xpd_gain(&self) -> u32 {
        self.0[20].into()
    }
    pub fn pd_gain_overlap(&self) -> u32 {
        self.0[24].into()
    }
    pub fn ob_234(&self) -> u32 {
        self.u16(38)
    }
    pub fn db1_234(&self) -> u32 {
        self.u16(40)
    }

    /// Output stage bias: OB for CCK, PSK and QAM, then DB1 and DB2.
    pub fn bias(&self) -> ([u32; 3], u32, u32) {
        let [ob, db1, db2] = [25, 26, 36].map(|i| u32::from(self.0[i]));
        match self.version() {
            0 => ([ob; 3], db1, db1),
            v => {
                let (cck, psk) = (ob & 0xf, ob >> 4);
                let qam = if v >= 2 { self.ob_234() & 0xf } else { psk };
                ([cck, psk, qam], db1 & 0xf, db2 & 0xf)
            }
        }
    }

    /// Whether any interfering frequency is listed.
    pub fn has_spurs(&self) -> bool {
        const NONE: u32 = 0x8000;
        self.u16(48) != NONE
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
