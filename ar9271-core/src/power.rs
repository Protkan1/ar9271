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

//! Transmit power: calibration curves and targets from the EEPROM.

use crate::eeprom::Eeprom;
use crate::radio::Channel;

/// Highest power per rate, in half dBm. 16 dBm leaves room for a 4 dBi
/// antenna under the 20 dBm EIRP limit that ETSI countries have at 2.4 GHz.
const LIMIT: i32 = 32;
/// The power table starts at -5 dBm.
const TABLE_OFFSET: i32 = 10;
const REGISTER_MAX: i32 = 63;

const CAL_START: usize = 120;
const PIERS: usize = 3;
const GAINS: usize = 2;
const POINTS: usize = 5;
const PIER_LEN: usize = 2 * GAINS * POINTS;
const TARGETS_START: usize = CAL_START + PIERS + PIERS * PIER_LEN;
const TARGETS: usize = 3;
const UNUSED: u8 = 0xff;
const LEGACY_LEN: usize = 5;
const HT_LEN: usize = 9;

pub const PDADC_VALUES: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub struct Power {
    pub overlap: u32,
    /// Analog gain settings that were calibrated, highest first.
    pub gains: [u32; GAINS],
    pub gain_count: u32,
    pub boundaries: [u32; 4],
    pub pdadcs: [u8; PDADC_VALUES],
    /// Register values for 1, 2, 5.5 and 11 Mbps.
    pub cck: [u32; 4],
    /// For 6 to 24, 36, 48 and 54 Mbps.
    pub ofdm: [u32; 4],
    pub ht20: [u32; 8],
    pub wide: Option<Wide>,
}

/// More register values for 40 MHz.
#[derive(Debug, PartialEq, Eq)]
pub struct Wide {
    pub ht40: [u32; 8],
    /// The same frame on both halves.
    pub duplicate: u32,
    pub extension_cck: u32,
    pub extension_ofdm: u32,
}

fn interpolate(x: i32, (x1, y1): (i32, i32), (x2, y2): (i32, i32)) -> i32 {
    if x1 == x2 {
        y1
    } else {
        y1 + (x - x1) * (y2 - y1) / (x2 - x1)
    }
}

/// Indices of the entries around `x`; equal at the ends of the table.
fn around(x: i32, table: impl Iterator<Item = u8>) -> (usize, usize) {
    let mut used = 0;
    let mut below = 0;
    for v in table {
        if v == UNUSED {
            break;
        }
        used += 1;
        if i32::from(v) <= x {
            below = used;
        }
    }
    match below {
        0 => (0, 0),
        n if n == used => (n - 1, n - 1),
        n => (n - 1, n),
    }
}

/// One gain setting at one frequency: power (half dBm) and detector voltage.
struct Curve<'a> {
    power: &'a [u8],
    voltage: &'a [u8],
}

impl Curve<'_> {
    fn voltage_at(&self, power: i32) -> i32 {
        let hi = self.power.iter().position(|p| i32::from(*p) > power);
        let (lo, hi) = match hi {
            Some(0) => (0, 0),
            Some(hi) => (hi - 1, hi),
            None => (POINTS - 1, POINTS - 1),
        };
        let point = |i: usize| (self.power[i].into(), self.voltage[i].into());
        // Stored in 8 bits by the reference drivers.
        interpolate(power, point(lo), point(hi)) & 0xff
    }
}

impl Power {
    pub fn new(eeprom: &Eeprom, channel: Channel) -> Self {
        let bytes = eeprom.bytes();
        let to_bin = |freq: u32| freq as i32 - 2300;
        let bin = to_bin(channel.center());
        let modal = eeprom.modal();

        let mask = modal.xpd_gain();
        let mut gains = [0; GAINS];
        let mut gain_count = 0;
        for i in (0..4).rev().filter(|i| mask & 1 << i != 0).take(GAINS) {
            gains[gain_count] = i;
            gain_count += 1;
        }

        let pier_freqs = &bytes[CAL_START..][..PIERS];
        let (lo, hi) = around(bin, pier_freqs.iter().copied());
        let curve = |pier: usize, gain: usize| {
            let data = &bytes[CAL_START + PIERS + pier * PIER_LEN..][..PIER_LEN];
            Curve {
                power: &data[gain * POINTS..][..POINTS],
                voltage: &data[(GAINS + gain) * POINTS..][..POINTS],
            }
        };
        let curves: Vec<_> = (0..gain_count.max(1))
            .map(|g| (curve(lo, g), curve(hi, g)))
            .collect();
        let overlap = modal.pd_gain_overlap();
        let (boundaries, pdadcs) = detector_table(
            bin,
            (pier_freqs[lo].into(), pier_freqs[hi].into()),
            &curves,
            overlap as i32,
        );

        let targets = |start: usize, len: usize, freq: u32| {
            let bin = to_bin(freq);
            let table = &bytes[start..][..TARGETS * len];
            let entry = |i: usize| &table[i * len..][..len];
            let (lo, hi) = around(bin, (0..TARGETS).map(|i| entry(i)[0]));
            move |rate: usize| {
                let point = |i: usize| {
                    let e = &table[i * len..][..len];
                    (e[0].into(), e[1 + rate].into())
                };
                let target = interpolate(bin, point(lo), point(hi));
                (target.min(LIMIT) + TABLE_OFFSET).clamp(0, REGISTER_MAX) as u32
            }
        };
        const CCK: usize = TARGETS_START;
        const OFDM: usize = CCK + TARGETS * LEGACY_LEN;
        const HT20: usize = OFDM + TARGETS * LEGACY_LEN;
        const HT40: usize = HT20 + TARGETS * HT_LEN;
        let primary = channel.primary();
        let cck = targets(CCK, LEGACY_LEN, primary);
        let ofdm = targets(OFDM, LEGACY_LEN, primary);
        let ht20 = targets(HT20, HT_LEN, primary);
        let wide = channel.is_wide().then(|| {
            let ht40 = targets(HT40, HT_LEN, channel.center());
            let more = if eeprom.version().1 >= 2 {
                modal.power_40mhz()
            } else {
                2
            };
            Wide {
                ht40: std::array::from_fn(|rate| (ht40(rate) + more).min(REGISTER_MAX as u32)),
                duplicate: ht40(0),
                extension_cck: targets(CCK, LEGACY_LEN, channel.extension())(0),
                extension_ofdm: targets(OFDM, LEGACY_LEN, channel.extension())(0),
            }
        });
        Power {
            overlap,
            gains,
            gain_count: gain_count.max(1) as u32,
            boundaries,
            pdadcs,
            cck: std::array::from_fn(cck),
            ofdm: std::array::from_fn(ofdm),
            ht20: std::array::from_fn(ht20),
            wide,
        }
    }
}

/// Builds the detector lookup table, one entry per dB, with the gain
/// settings' ranges one after the other.
fn detector_table(
    bin: i32,
    bins: (i32, i32),
    curves: &[(Curve, Curve)],
    overlap: i32,
) -> ([u32; 4], [u8; PDADC_VALUES]) {
    const LAST: usize = PDADC_VALUES - 1;
    let ranges: Vec<(i32, i32)> = curves
        .iter()
        .map(|(a, b)| {
            (
                a.power[0].max(b.power[0]).into(),
                a.power[POINTS - 1].min(b.power[POINTS - 1]).into(),
            )
        })
        .collect();

    let mut table: Vec<u8> = Vec::with_capacity(PDADC_VALUES);
    let mut boundaries: Vec<i32> = Vec::new();
    for (i, (a, b)) in curves.iter().enumerate() {
        let (min, max) = ranges[i];
        let boundary = match ranges.get(i + 1) {
            Some((next_min, _)) => (max + next_min) / 2 / 2,
            None => max / 2,
        }
        .min(REGISTER_MAX);

        let count = ((max - min) / 2 + 1).max(2);
        let voltage: Vec<i32> = (0..count)
            .map(|j| {
                let power = min + 2 * j;
                let (va, vb) = (a.voltage_at(power), b.voltage_at(power));
                interpolate(bin, (bins.0, va), (bins.1, vb)) & 0xff
            })
            .collect();
        let step = |hi: i32, lo: i32| if hi > lo { hi - lo } else { 1 };

        let mut at = match boundaries.last() {
            Some(previous) => previous - min / 2 - overlap + 1,
            None => -(min / 2),
        };
        boundaries.push(boundary);

        let first_step = step(voltage[1], voltage[0]);
        while at < 0 && table.len() < LAST {
            table.push((voltage[0] + at * first_step).clamp(0, 255) as u8);
            at += 1;
        }
        let target = boundary + overlap - min / 2;
        let measured = target.min(count);
        while at < measured && table.len() < LAST {
            table.push(voltage[at as usize] as u8);
            at += 1;
        }
        let last = voltage[voltage.len() - 1];
        let last_step = step(last, voltage[voltage.len() - 2]);
        while target >= measured && at <= target && table.len() < LAST {
            let value = last + (at - measured + 1) * last_step;
            table.push(value.clamp(0, 255) as u8);
            at += 1;
        }
    }
    let fill = table.last().copied().unwrap_or(0);
    table.resize(PDADC_VALUES, fill);
    let last = boundaries[boundaries.len() - 1];
    boundaries.resize(4, last);
    (
        std::array::from_fn(|i| boundaries[i] as u32),
        table.try_into().unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio::Second;

    #[test]
    fn neighbours() {
        let table = [112, 137, 172];
        let find = |x| around(x, table.into_iter());
        assert_eq!(find(100), (0, 0));
        assert_eq!(find(112), (0, 1));
        assert_eq!(find(142), (1, 2));
        assert_eq!(find(172), (2, 2));
        assert_eq!(around(150, [112, UNUSED, 0].into_iter()), (0, 0));
    }

    /// Real targets are above the limit; a blank EEPROM must not panic.
    #[test]
    fn limited_and_total() {
        let mut words = crate::eeprom::tests::sample();
        let set = |words: &mut Vec<u16>, at: usize, v: u8| {
            let old = words[at / 2].to_le_bytes();
            let mut new = old;
            new[at % 2] = v;
            words[at / 2] = u16::from_le_bytes(new);
            words[1] ^= u16::from_le_bytes(old) ^ u16::from_le_bytes(new);
        };
        let eeprom = Eeprom::parse(&words).unwrap();
        for number in [1, 7, 13, 14] {
            let channel = Channel::new(number).unwrap();
            Power::new(&eeprom, channel);
            for second in [Second::Above, Second::Below] {
                if let Some(channel) = channel.widen(second) {
                    assert!(Power::new(&eeprom, channel).wide.is_some());
                }
            }
        }
        for at in CAL_START..376 {
            set(&mut words, at, 0x60);
        }
        let eeprom = Eeprom::parse(&words).unwrap();
        let p = Power::new(&eeprom, Channel::new(7).unwrap());
        assert_eq!((p.cck, p.ofdm, p.ht20), ([42; 4], [42; 4], [42; 8]));
    }
}
