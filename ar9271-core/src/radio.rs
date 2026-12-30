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

//! Radio bring-up and tuning, 2.4 GHz and 20 MHz only. Follows OpenBSD's
//! `athn_hw_reset` and friends step by step: the chip reports no error when a
//! register is wrong, it just stays deaf.

use std::thread::sleep;
use std::time::Duration;

use crate::chip::{Chip, Transport};
use crate::eeprom::{Eeprom, Modal};
use crate::power::Power;
use crate::regs::*;
use crate::tables;
use crate::usb::Error;

const WMI_DISABLE_INTR: u16 = 0x004;
const WMI_ENABLE_INTR: u16 = 0x005;
const WMI_ATH_INIT: u16 = 0x006;
const WMI_DRAIN_TXQ_ALL: u16 = 0x00b;
const WMI_START_RECV: u16 = 0x00c;
const WMI_STOP_RECV: u16 = 0x00d;
const WMI_FLUSH_RECV: u16 = 0x00e;
const WMI_SET_MODE: u16 = 0x00f;
const MODE_11NG: u16 = 1;

/// MAC clock for 2.4 GHz OFDM, in MHz.
const CLOCK_MHZ: u32 = 44;
const SIFS_US: u32 = 10;
const SLOT_US: u32 = 20;
const TIMEOUT_US: u32 = 64;

const QUEUES: u32 = 8;
const QUEUE_PSPOLL: u32 = 1;
const QUEUE_UAPSD: u32 = 5;
const QUEUE_CAB: u32 = 6;
const QUEUE_BEACON: u32 = 7;

const fn retry_limit(q: u32) -> u32 {
    0x1080 + q * 4
}
const fn qmisc(q: u32) -> u32 {
    0x09c0 + q * 4
}
const fn dmisc(q: u32) -> u32 {
    0x1100 + q * 4
}
const fn local_ifs(q: u32) -> u32 {
    0x1040 + q * 4
}
const fn qcu_mask(d: u32) -> u32 {
    0x1000 + d * 4
}
const fn phy(i: u32) -> u32 {
    0x9800 + i * 4
}
const AR_PHY_CCA0: u32 = 0x9864;
/// Power of both halves, and their product.
const CAL_MEASUREMENTS: [u32; 3] = [0x9c10, 0x9c14, 0x9c18];
/// Chain 0 registers repeat here for chain 1.
const CHAIN1: u32 = 0x1000;

fn is_analog(address: u32) -> bool {
    (0x7800..=0x78b4).contains(&address)
}

fn us(n: u64) {
    sleep(Duration::from_micros(n));
}

/// 2.4 GHz channel number to frequency in MHz.
pub fn frequency(channel: u8) -> Option<u32> {
    match channel {
        1..=13 => Some(2407 + 5 * u32::from(channel)),
        14 => Some(2484),
        _ => None,
    }
}

/// (exponent, mantissa) of a coefficient scaled by 2^24.
fn delta_slope(coeff: u32) -> (u32, u32) {
    let exp = 14 + 24 - coeff.ilog2();
    let man = coeff + (1 << (24 - exp - 1));
    (exp - 16, man >> (24 - exp))
}

/// Correction factors from the calibration's sums, as register fields.
fn iq_correction(power_i: u32, power_q: u32, product: i32) -> Option<(u32, u32)> {
    let i_denominator = (power_i / 2 + power_q / 2) / 128;
    let q_denominator = power_q / 64;
    if i_denominator == 0 || q_denominator == 0 {
        return None;
    }
    let i = product.unsigned_abs() / i_denominator;
    let i = if product < 0 { i } else { 0x40 - (i & 0x3f) };
    let q = i64::from(power_i / q_denominator) - 64;
    Some((i & 0x3f, q.clamp(-16, 15) as u32 & 0x1f))
}

impl<T: Transport> Chip<T> {
    /// Brings the radio up on `freq` and starts receiving.
    pub fn start_radio(&mut self, eeprom: &Eeprom, freq: u32) -> Result<(), Error> {
        self.wake()?;
        self.simple_command(WMI_FLUSH_RECV)?;
        self.reset_radio(eeprom, freq, true)?;
        self.set_mode()?;
        self.simple_command(WMI_ATH_INIT)?;
        self.simple_command(WMI_START_RECV)?;
        self.start_receive()
    }

    /// Moves a running radio to another frequency.
    pub fn tune(&mut self, eeprom: &Eeprom, freq: u32) -> Result<(), Error> {
        self.simple_command(WMI_DISABLE_INTR)?;
        self.simple_command(WMI_DRAIN_TXQ_ALL)?;
        self.simple_command(WMI_STOP_RECV)?;
        if let Err(e) = self.change_channel(eeprom, freq) {
            log::warn!("quick channel change failed ({e}), resetting the radio");
            self.reset_radio(eeprom, freq, false)?;
            self.change_channel(eeprom, freq)?;
        }
        self.load_ani()?;
        self.simple_command(WMI_START_RECV)?;
        self.start_receive()?;
        self.set_mode()?;
        self.simple_command(WMI_ENABLE_INTR)?;
        // The old channel's noise floor does not apply here.
        self.set(AR_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_NF)
    }

    fn simple_command(&mut self, id: u16) -> Result<(), Error> {
        self.command(id, &[], "WMI command").map(drop)
    }

    fn set_mode(&mut self) -> Result<(), Error> {
        self.command(WMI_SET_MODE, &MODE_11NG.to_be_bytes(), "WMI set mode")
            .map(drop)
    }

    fn modify(&mut self, address: u32, f: impl FnOnce(u32) -> u32) -> Result<(), Error> {
        let value = self.read(address)?;
        self.write(&[(address, f(value))])
    }

    fn set(&mut self, address: u32, bits: u32) -> Result<(), Error> {
        self.modify(address, |v| v | bits)
    }

    fn clear(&mut self, address: u32, bits: u32) -> Result<(), Error> {
        self.modify(address, |v| v & !bits)
    }

    /// Writes a table, giving analog registers time to settle.
    fn write_table(&mut self, table: impl Iterator<Item = (u32, u32)>) -> Result<(), Error> {
        let mut batch = Vec::new();
        for (address, value) in table {
            batch.push((address, value));
            if is_analog(address) {
                self.write(&batch)?;
                batch.clear();
                us(100);
            }
        }
        self.write(&batch)
    }

    fn wake(&mut self) -> Result<(), Error> {
        self.set(AR_RTC_FORCE_WAKE, AR_RTC_FORCE_WAKE_EN)?;
        us(50);
        self.poll(AR_RTC_STATUS, AR_RTC_STATUS_M, AR_RTC_STATUS_ON, "wake-up")?;
        self.clear(AR_STA_ID1, AR_STA_ID1_PWR_SAV)
    }

    fn reset_radio(&mut self, eeprom: &Eeprom, freq: u32, init: bool) -> Result<(), Error> {
        let modal = eeprom.modal();
        self.wake()?;

        let antenna = self.read(AR_DEF_ANTENNA)?.max(1);
        let sta_id1 = self.read(AR_STA_ID1)? & AR_STA_ID1_BASE_RATE_11B;
        let led = self.read(AR_CFG_LED)?
            & (AR_CFG_LED_ASSOC_CTL.mask
                | AR_CFG_LED_MODE_SEL.mask
                | AR_CFG_LED_BLINK_THRESH_SEL.mask
                | AR_CFG_LED_BLINK_SLOW);

        self.write(&[(AR_PHY_ACTIVE, AR_PHY_ACTIVE_DIS)])?;
        if init {
            self.write(&[(AR9271_RESET_POWER_DOWN_CONTROL, AR9271_RADIO_RF_RST)])?;
            us(50);
        }
        self.reset_mac()?;
        self.wake()?;

        let pll = AR_RTC_9160_PLL_REFDIV.val(0x05) | AR_RTC_9160_PLL_DIV.val(0x2c);
        self.write(&[(AR_RTC_PLL_CONTROL, pll)])?;
        us(500);
        // Core clock at 117 MHz.
        self.write(&[(AR9271_CLOCK_CONTROL, 0x304)])?;
        us(100);
        self.write(&[
            (AR_RTC_SLEEP_CLK, AR_RTC_FORCE_DERIVED_CLK),
            (AR_PHY_MODE, AR_PHY_MODE_DYNAMIC),
        ])?;
        if init {
            self.write(&[(AR9271_RESET_POWER_DOWN_CONTROL, AR9271_GATE_MAC_CTL)])?;
            us(50);
        }
        self.set(AR_GPIO_INPUT_EN_VAL, AR_GPIO_JTAG_DISABLE)?;

        self.write_initial_values(eeprom, freq)?;

        // Leave the subtype of management frames unmasked for CCMP.
        self.modify(AR_AES_MUTE_MASK1, |v| {
            let v = AR_AES_MUTE_MASK1_FC0_MGMT.set(v, 0xff);
            AR_AES_MUTE_MASK1_FC1_MGMT.set(v, !0x38)
        })?;
        self.set_delta_slope(freq)?;
        self.clear_spur_mitigation()?;
        self.apply_eeprom(&modal, eeprom.version().1)?;

        let mac = eeprom.mac().0;
        self.write(&[
            (
                AR_STA_ID0,
                u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]),
            ),
            (
                AR_STA_ID1,
                u32::from(u16::from_le_bytes([mac[4], mac[5]]))
                    | sta_id1
                    | AR_STA_ID1_RTS_USE_DEF
                    | AR_STA_ID1_CRPT_MIC_ENABLE,
            ),
        ])?;
        self.set_station_mode()?;
        self.write(&[
            (AR_BSSMSKL, 0xffff_ffff),
            (AR_BSSMSKU, 0xffff),
            (AR_DEF_ANTENNA, antenna),
            (AR_BSS_ID0, 0),
            (AR_BSS_ID1, 0),
            (AR_ISR, 0xffff_ffff),
            (AR_RSSI_THR, AR_RSSI_THR_BM_THR.val(7)),
        ])?;
        self.set_synthesizer(freq)?;

        let masks: Vec<_> = (0..AR_NUM_DCU).map(|i| (qcu_mask(i), 1 << i)).collect();
        self.write(&masks)?;
        self.init_queues()?;

        self.write(&[(
            AR_IMR,
            AR_IMR_TXDESC
                | AR_IMR_TXEOL
                | AR_IMR_RXERR
                | AR_IMR_RXEOL
                | AR_IMR_RXORN
                | AR_IMR_RXMINTR
                | AR_IMR_RXINTM
                | AR_IMR_GENTMR
                | AR_IMR_BCNMISC,
        )])?;
        self.set(AR_IMR_S2, AR_IMR_S2_GTT)?;
        self.write(&[
            (AR_INTR_SYNC_CAUSE, 0xffff_ffff),
            (AR_INTR_SYNC_ENABLE, AR_INTR_SYNC_DEFAULT),
            (AR_INTR_SYNC_MASK, 0),
            (AR_MIC_QOS_CONTROL, 0x100aa),
            (AR_MIC_QOS_SELECT, 0x3210),
            (
                AR_QOS_NO_ACK,
                AR_QOS_NO_ACK_TWO_BIT.val(2)
                    | AR_QOS_NO_ACK_BIT_OFF.val(5)
                    | AR_QOS_NO_ACK_BYTE_OFF.val(0),
            ),
            (AR_TXOP_X, AR_TXOP_X_VAL),
            (AR_TXOP_0_3, 0xffff_ffff),
            (AR_TXOP_4_7, 0xffff_ffff),
            (AR_TXOP_8_11, 0xffff_ffff),
            (AR_TXOP_12_15, 0xffff_ffff),
        ])?;
        self.set(AR_PCU_MISC, AR_PCU_MIC_NEW_LOC_ENA)?;
        self.set_timing()?;
        self.set(AR_STA_ID1, AR_STA_ID1_PRESERVE_SEQNUM)?;
        self.init_dma()?;

        self.write(&[
            // Lets the observation bus show MAC interrupts.
            (AR_OBS, 8),
            (AR_RIMT, AR_RIMT_FIRST.val(2000) | AR_RIMT_LAST.val(500)),
            (AR_TIMT, AR_TIMT_FIRST.val(2000) | AR_TIMT_LAST.val(500)),
            (AR_MIRT, AR_MIRT_RATE_THRES.val(2000)),
        ])?;

        let settle = self.synthesizer_delay()?;
        self.write(&[(AR_PHY_ACTIVE, AR_PHY_ACTIVE_EN)])?;
        us(settle);
        self.calibrate()?;

        self.write(&[
            (AR_CFG_LED, led | AR_CFG_SCLK_32KHZ),
            (AR_CFG, AR_CFG_SWRB | AR_CFG_SWTB),
        ])
    }

    fn write_initial_values(&mut self, eeprom: &Eeprom, freq: u32) -> Result<(), Error> {
        self.write(&[
            (phy(0), 0x0000_0007),
            (AR_PHY_ADC_SERIAL_CTL, AR_PHY_SEL_EXTERNAL_RADIO),
            (AR_PHY_ADC_SERIAL_CTL, AR_PHY_SEL_INTERNAL_ADDAC),
        ])?;
        self.write_table(tables::MODES_2G20.iter().copied())?;
        let gain = if eeprom.high_power() {
            &tables::TX_GAIN_HIGH_POWER
        } else {
            &tables::TX_GAIN
        };
        self.write_table(
            tables::TX_GAIN_REGS
                .iter()
                .copied()
                .zip(gain.iter().copied()),
        )?;
        self.write_table(tables::COMMON.iter().copied())?;

        // Keep the receiver off until everything is set up.
        self.set(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT)?;
        self.set_phy()?;
        self.write(&[
            (AR_PHY_RX_CHAINMASK, eeprom.rx_mask().into()),
            (AR_PHY_CAL_CHAINMASK, eeprom.rx_mask().into()),
            (AR_SELFGEN_MASK, eeprom.tx_mask().into()),
        ])?;
        self.set_power(eeprom, freq)
    }

    fn set_phy(&mut self) -> Result<(), Error> {
        let fifo = self.read(AR_PHY_TURBO)? & AR_PHY_FC_ENABLE_DAC_FIFO;
        self.write(&[
            (
                AR_PHY_TURBO,
                fifo | AR_PHY_FC_HT_EN
                    | AR_PHY_FC_SHORT_GI_40
                    | AR_PHY_FC_SINGLE_HT_LTF1
                    | AR_PHY_FC_WALSH,
            ),
            (AR_2040_MODE, 0),
            (AR_GTXTO, AR_GTXTO_TIMEOUT_LIMIT.val(25)),
            (AR_CST, AR_CST_TIMEOUT_LIMIT.val(15)),
        ])
    }

    fn set_delta_slope(&mut self, freq: u32) -> Result<(), Error> {
        let coeff = (100 << 24) / freq;
        let (exp, man) = delta_slope(coeff);
        self.modify(AR_PHY_TIMING3, |v| {
            AR_PHY_TIMING3_DSC_MAN.set(AR_PHY_TIMING3_DSC_EXP.set(v, exp), man)
        })?;
        // A short guard interval scales the coefficient by 9/10.
        let (exp, man) = delta_slope(9 * coeff / 10);
        self.modify(AR_PHY_HALFGI, |v| {
            AR_PHY_HALFGI_DSC_MAN.set(AR_PHY_HALFGI_DSC_EXP.set(v, exp), man)
        })
    }

    fn clear_spur_mitigation(&mut self) -> Result<(), Error> {
        self.clear(AR_PHY_FORCE_CLKEN_CCK, AR_PHY_FORCE_CLKEN_CCK_MRC_MUX)
    }

    fn apply_eeprom(&mut self, m: &Modal, minor: u16) -> Result<(), Error> {
        if m.has_spurs() {
            log::warn!("EEPROM lists spur frequencies; mitigation is not implemented");
        }
        self.write(&[
            (AR_PHY_SWITCH_COM, m.ant_ctrl_common()),
            (AR_PHY_SWITCH_CHAIN_0, m.ant_ctrl_chain()),
        ])?;
        self.modify(AR_PHY_TIMING_CTRL4_0, |v| {
            let v = AR_PHY_TIMING_CTRL4_IQCORR_Q_I_COFF.set(v, m.iq_cal_i());
            AR_PHY_TIMING_CTRL4_IQCORR_Q_Q_COFF.set(v, m.iq_cal_q())
        })?;
        if minor >= 3 {
            for chain in [0, CHAIN1] {
                self.modify(AR_PHY_GAIN_2GHZ + chain, |v| {
                    let v = AR_PHY_GAIN_2GHZ_XATTEN1_MARGIN.set(v, m.bsw_margin());
                    let v = AR_PHY_GAIN_2GHZ_XATTEN1_DB.set(v, m.bsw_atten());
                    let v = AR_PHY_GAIN_2GHZ_XATTEN2_MARGIN.set(v, m.xatten2_margin());
                    AR_PHY_GAIN_2GHZ_XATTEN2_DB.set(v, m.xatten2_db())
                })?;
            }
        }
        let atten = if minor >= 3 { m.tx_rx_atten() } else { 23 };
        for chain in [0, CHAIN1] {
            self.modify(AR_PHY_RXGAIN + chain, |v| {
                let v = AR9280_PHY_RXGAIN_TXRX_ATTEN.set(v, atten);
                AR9280_PHY_RXGAIN_TXRX_MARGIN.set(v, m.rx_tx_margin())
            })?;
        }
        if m.version() >= 3 {
            let (ob, db1) = (m.ob_234(), m.db1_234());
            self.modify(AR_PHY_MULTICHAIN_GAIN_CTL, |v| {
                let v = AR9285_PHY_ANT_DIV_CTL_ALL.set(v, 0);
                let v = AR9285_PHY_ANT_DIV_CTL.set(v, ob >> 12 & 1);
                let v = AR9285_PHY_ANT_DIV_ALT_LNACONF.set(v, db1 >> 12 & 3);
                let v = AR9285_PHY_ANT_DIV_MAIN_LNACONF.set(v, db1 >> 14 & 3);
                let v = AR9285_PHY_ANT_DIV_ALT_GAINTB.set(v, ob >> 13 & 1);
                AR9285_PHY_ANT_DIV_MAIN_GAINTB.set(v, ob >> 14 & 1)
            })?;
            self.modify(AR_PHY_CCK_DETECT, |v| {
                if ob & 1 << 15 != 0 {
                    v | AR_PHY_CCK_DETECT_BB_ENABLE_ANT_FAST_DIV
                } else {
                    v & !AR_PHY_CCK_DETECT_BB_ENABLE_ANT_FAST_DIV
                }
            })?;
        }
        let (ob, db1, db2) = m.bias();
        self.modify(AR9285_AN_RF2G3, |v| {
            let v = AR9271_AN_RF2G3_OB_CCK.set(v, ob[0]);
            let v = AR9271_AN_RF2G3_OB_PSK.set(v, ob[1]);
            let v = AR9271_AN_RF2G3_OB_QAM.set(v, ob[2]);
            AR9271_AN_RF2G3_DB1.set(v, db1)
        })?;
        us(100);
        self.modify(AR9285_AN_RF2G4, |v| AR9271_AN_RF2G4_DB2.set(v, db2))?;
        us(100);
        self.modify(AR_PHY_SETTLING, |v| {
            AR_PHY_SETTLING_SWITCH.set(v, m.switch_settling())
        })?;
        self.modify(AR_PHY_DESIRED_SZ, |v| {
            AR_PHY_DESIRED_SZ_ADC.set(v, m.adc_desired_size())
        })?;
        self.write(&[(
            AR_PHY_RF_CTL4,
            AR_PHY_RF_CTL4_TX_END_XPAA_OFF.val(m.tx_end_to_xpa_off())
                | AR_PHY_RF_CTL4_TX_END_XPAB_OFF.val(m.tx_end_to_xpa_off())
                | AR_PHY_RF_CTL4_FRAME_XPAA_ON.val(m.tx_frame_to_xpa_on())
                | AR_PHY_RF_CTL4_FRAME_XPAB_ON.val(m.tx_frame_to_xpa_on()),
        )])?;
        self.modify(AR_PHY_RF_CTL3, |v| {
            AR_PHY_TX_END_TO_A2_RX_ON.set(v, m.tx_end_to_rx_on())
        })?;
        self.modify(AR_PHY_CCA0, |v| {
            AR9280_PHY_CCA_THRESH62.set(v, m.thresh62())
        })?;
        self.modify(AR_PHY_EXT_CCA0, |v| {
            AR_PHY_EXT_CCA0_THRESH62.set(v, m.thresh62())
        })?;
        if minor >= 2 {
            self.modify(AR_PHY_RF_CTL2, |v| {
                let v = AR_PHY_TX_END_PA_ON.set(v, m.tx_frame_to_pa_on());
                AR_PHY_TX_END_DATA_START.set(v, m.tx_frame_to_data_start())
            })?;
        }
        Ok(())
    }

    fn set_power(&mut self, eeprom: &Eeprom, freq: u32) -> Result<(), Error> {
        let p = Power::new(eeprom, freq);
        self.modify(AR_PHY_TPCRG1, |v| {
            let v = AR_PHY_TPCRG1_NUM_PD_GAIN.set(v, p.gain_count - 1);
            let v = AR_PHY_TPCRG1_PD_GAIN_1.set(v, p.gains[0]);
            AR_PHY_TPCRG1_PD_GAIN_2.set(v, p.gains[1])
        })?;
        let mut writes = vec![(
            AR_PHY_TPCRG5,
            AR_PHY_TPCRG5_PD_GAIN_OVERLAP.val(p.overlap)
                | AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_1.val(p.boundaries[0])
                | AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_2.val(p.boundaries[1])
                | AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_3.val(p.boundaries[2])
                | AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_4.val(p.boundaries[3]),
        )];
        writes.extend(
            (AR_PHY_PDADC_TBL_BASE..)
                .step_by(4)
                .zip(p.pdadcs.as_chunks::<4>().0)
                .map(|(address, values)| (address, u32::from_le_bytes(*values))),
        );
        // Lowest byte first.
        let rates = |v: [u32; 4]| v[0] | v[1] << 8 | v[2] << 16 | v[3] << 24;
        let (cck, ofdm, ht) = (p.cck, p.ofdm, p.ht20);
        // Rates 7 to 9 are for 40 MHz, which is not used.
        writes.extend([
            (AR_PHY_POWER_TX_RATE1, rates([ofdm[0]; 4])),
            (AR_PHY_POWER_TX_RATE2, rates(ofdm)),
            (
                AR_PHY_POWER_TX_RATE3,
                rates([cck[0], ofdm[0], cck[1], cck[1]]),
            ),
            (
                AR_PHY_POWER_TX_RATE4,
                rates([cck[2], cck[2], cck[3], cck[3]]),
            ),
            (AR_PHY_POWER_TX_RATE5, rates([ht[0], ht[1], ht[2], ht[3]])),
            (AR_PHY_POWER_TX_RATE6, rates([ht[4], ht[5], ht[6], ht[7]])),
            // No per-packet power control.
            (AR_PHY_POWER_TX_RATE_MAX, 63),
        ]);
        self.write(&writes)
    }

    fn set_station_mode(&mut self) -> Result<(), Error> {
        self.modify(AR_STA_ID1, |v| {
            v & !(AR_STA_ID1_ADHOC | AR_STA_ID1_STA_AP) | AR_STA_ID1_KSRCH_MODE
        })
    }

    fn set_synthesizer(&mut self, freq: u32) -> Result<(), Error> {
        let keep = self.read(AR9280_PHY_SYNTH_CONTROL)? & !0x3fff_ffff;
        let japan = if freq == 2484 {
            AR_PHY_CCK_TX_CTRL_JAPAN
        } else {
            0
        };
        self.modify(AR_PHY_CCK_TX_CTRL, |v| {
            v & !AR_PHY_CCK_TX_CTRL_JAPAN | japan
        })?;
        self.write(&[(
            AR9280_PHY_SYNTH_CONTROL,
            keep | ((freq << 16) / 15) | AR9280_BMODE | AR9280_FRACMODE,
        )])
    }

    fn init_queues(&mut self) -> Result<(), Error> {
        for q in 0..QUEUES {
            self.write(&[
                (
                    retry_limit(q),
                    AR_D_RETRY_LIMIT_STA_SH.val(32)
                        | AR_D_RETRY_LIMIT_STA_LG.val(32)
                        | AR_D_RETRY_LIMIT_FR_SH.val(10),
                ),
                (qmisc(q), AR_Q_MISC_DCU_EARLY_TERM_REQ),
                (
                    dmisc(q),
                    AR_D_MISC_BKOFF_THRESH.val(2) | AR_D_MISC_CW_BKOFF_EN | AR_D_MISC_FRAG_WAIT_EN,
                ),
            ])?;
        }
        let lockout = AR_D_MISC_ARB_LOCKOUT_CNTRL.val(AR_D_MISC_ARB_LOCKOUT_CNTRL_GLOBAL);
        self.set(
            qmisc(QUEUE_BEACON),
            AR_Q_MISC_FSP_DBA_GATED | AR_Q_MISC_BEACON_USE | AR_Q_MISC_CBR_INCR_DIS1,
        )?;
        self.set(
            dmisc(QUEUE_BEACON),
            lockout | AR_D_MISC_BEACON_USE | AR_D_MISC_POST_FR_BKOFF_DIS,
        )?;
        self.write(&[(
            local_ifs(QUEUE_BEACON),
            AR_D_LCL_IFS_CWMIN.val(0) | AR_D_LCL_IFS_CWMAX.val(0) | AR_D_LCL_IFS_AIFS.val(1),
        )])?;
        self.set(
            qmisc(QUEUE_CAB),
            AR_Q_MISC_FSP_DBA_GATED | AR_Q_MISC_CBR_INCR_DIS1 | AR_Q_MISC_CBR_INCR_DIS0,
        )?;
        self.set(dmisc(QUEUE_CAB), lockout)?;
        self.set(qmisc(QUEUE_PSPOLL), AR_Q_MISC_CBR_INCR_DIS1)?;
        self.set(dmisc(QUEUE_UAPSD), AR_D_MISC_POST_FR_BKOFF_DIS)?;
        self.write(&[(AR_IMR_S0, 0x00ff_0000), (AR_IMR_S1, 0x00df_0000)])
    }

    fn set_timing(&mut self) -> Result<(), Error> {
        self.write(&[
            (AR_D_GBL_IFS_SIFS, (SIFS_US - 2) * CLOCK_MHZ),
            (AR_D_GBL_IFS_SLOT, SLOT_US * CLOCK_MHZ),
        ])?;
        self.modify(AR_TIME_OUT, |v| {
            AR_TIME_OUT_ACK.set(v, TIMEOUT_US * CLOCK_MHZ)
        })?;
        // Longer than the ACK timeout, as a workaround for early CTS timeouts.
        let cts = TIMEOUT_US + 48 - SIFS_US - SLOT_US;
        self.modify(AR_TIME_OUT, |v| AR_TIME_OUT_CTS.set(v, cts * CLOCK_MHZ))?;
        self.modify(AR_USEC, |v| AR_USEC_USEC.set(v, CLOCK_MHZ - 1))
    }

    fn init_dma(&mut self) -> Result<(), Error> {
        self.set(AR_AHB_MODE, AR_AHB_PREFETCH_RD_EN)?;
        self.modify(AR_TXCFG, |v| {
            let v = AR_TXCFG_DMASZ.set(v, AR_DMASZ_128B);
            AR_TXCFG_FTRIG.set(v, AR_TXCFG_FTRIG_256B)
        })?;
        self.modify(AR_RXCFG, |v| AR_RXCFG_DMASZ.set(v, AR_DMASZ_128B))?;
        self.write(&[(AR_RXFIFO_CFG, 512)])
    }

    /// Time for the synthesizer to settle, in microseconds.
    fn synthesizer_delay(&mut self) -> Result<u64, Error> {
        let delay = AR_PHY_RX_DELAY_DELAY.get(self.read(AR_PHY_RX_DELAY)?) / 10;
        Ok(u64::from(AR_BASE_PHY_ACTIVE_DELAY + delay))
    }

    fn calibrate(&mut self) -> Result<(), Error> {
        // Carrier leakage.
        self.set(AR_PHY_CL_CAL_CTL, AR_PHY_CL_CAL_ENABLE)?;
        self.clear(AR_PHY_ADC_CTL, AR_PHY_ADC_CTL_OFF_PWDADC)?;
        self.set(AR_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_FLTR_CAL)?;
        self.set(AR_PHY_TPCRG1, AR_PHY_TPCRG1_PD_CAL_ENABLE)?;
        self.set(AR_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_CAL)?;
        self.poll(AR_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_CAL, 0, "calibration")?;
        self.set(AR_PHY_ADC_CTL, AR_PHY_ADC_CTL_OFF_PWDADC)?;
        self.clear(AR_PHY_CL_CAL_CTL, AR_PHY_CL_CAL_ENABLE)?;
        self.clear(AR_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_FLTR_CAL)?;

        self.calibrate_amplifier()?;
        self.set(AR_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_NF)
    }

    fn calibrate_amplifier(&mut self) -> Result<(), Error> {
        const SAVED: [u32; 7] = [
            AR9285_AN_TOP3,
            AR9285_AN_RXTXBB1,
            AR9285_AN_RF2G1,
            AR9285_AN_RF2G2,
            AR9285_AN_TOP2,
            AR9285_AN_RF2G8,
            AR9285_AN_RF2G7,
        ];
        let saved = self.read_many(&SAVED)?;

        self.clear(AR9285_AN_RF2G6, 1)?;
        self.set(phy(2), 1 << 27)?;
        self.set(AR9285_AN_TOP3, AR9285_AN_TOP3_PWDDAC)?;
        self.set(AR9285_AN_RXTXBB1, AR9285_AN_RXTXBB1_PDRXTXBB1)?;
        self.set(AR9285_AN_RXTXBB1, AR9285_AN_RXTXBB1_PDV2I)?;
        self.set(AR9285_AN_RXTXBB1, AR9285_AN_RXTXBB1_PDDACIF)?;
        self.clear(AR9285_AN_RF2G2, AR9285_AN_RF2G2_OFFCAL)?;
        self.clear(AR9285_AN_RF2G7, AR9285_AN_RF2G7_PWDDB)?;
        self.clear(AR9285_AN_RF2G1, AR9285_AN_RF2G1_ENPACAL)?;
        self.clear(AR9285_AN_RF2G1, AR9285_AN_RF2G1_PDPADRV1)?;
        self.clear(AR9285_AN_RF2G1, AR9285_AN_RF2G1_PDPADRV2)?;
        self.clear(AR9285_AN_RF2G1, AR9285_AN_RF2G1_PDPAOUT)?;
        self.modify(AR9285_AN_RF2G8, |v| AR9285_AN_RF2G8_PADRVGN2TAB0.set(v, 7))?;
        self.modify(AR9285_AN_RF2G7, |v| AR9285_AN_RF2G7_PADRVGN2TAB0.set(v, 0))?;
        let compensation = self.read(AR9285_AN_RF2G3)?;
        self.write(&[
            (
                AR9285_AN_RF2G3,
                AR9271_AN_RF2G3_CCOMP.set(compensation, 0xfff),
            ),
            (AR9285_AN_TOP2, AR9285_AN_TOP2_DEFAULT),
        ])?;
        us(30);

        // Search the offset from its highest bit down.
        self.clear(AR9285_AN_RF2G6, AR9271_AN_RF2G6_OFFS_6_0)?;
        for i in (1..=6).rev() {
            let bit = 1 << (20 + i);
            let value = self.read(AR9285_AN_RF2G6)? | bit;
            self.write(&[(AR9285_AN_RF2G6, value)])?;
            us(1);
            let keep = self.read(AR9285_AN_RF2G9)? & AR9285_AN_RXTXBB1_SPARE9 != 0;
            self.write(&[(AR9285_AN_RF2G6, if keep { value } else { value & !bit })])?;
        }

        self.set(AR9285_AN_RF2G6, 1)?;
        self.clear(phy(2), 1 << 27)?;
        let restore: Vec<_> = SAVED.into_iter().zip(saved).collect();
        self.write(&restore)?;
        self.write(&[(AR9285_AN_RF2G3, compensation)])
    }

    fn change_channel(&mut self, eeprom: &Eeprom, freq: u32) -> Result<(), Error> {
        self.write(&[(AR_PHY_RFBUS_REQ, AR_PHY_RFBUS_REQ_EN)])?;
        self.poll(
            AR_PHY_RFBUS_GRANT,
            AR_PHY_RFBUS_GRANT_EN,
            AR_PHY_RFBUS_GRANT_EN,
            "RF bus grant",
        )?;
        self.set_phy()?;
        self.set_synthesizer(freq)?;
        self.set_power(eeprom, freq)?;
        us(self.synthesizer_delay()?);
        self.write(&[(AR_PHY_RFBUS_REQ, 0)])?;
        self.set_delta_slope(freq)?;
        self.clear_spur_mitigation()
    }

    /// Initial noise immunity settings.
    fn load_ani(&mut self) -> Result<(), Error> {
        self.write(&tables::ANI)
    }

    fn start_receive(&mut self) -> Result<(), Error> {
        self.write(&[
            (AR_CR, AR_CR_RXE),
            (
                AR_RX_FILTER,
                AR_RX_FILTER_UCAST
                    | AR_RX_FILTER_BCAST
                    | AR_RX_FILTER_MCAST
                    | AR_RX_FILTER_COMPR_BAR
                    | AR_RX_FILTER_BEACON,
            ),
            (AR_PHY_ERR, 0),
        ])?;
        self.clear(AR_RXCFG, AR_RXCFG_ZLFDMA)?;
        self.write(&[(AR_BSSMSKL, 0xffff_ffff), (AR_BSSMSKU, 0xffff)])?;
        self.set_station_mode()?;
        self.write(&[
            (AR_MCAST_FIL0, 0xffff_ffff),
            (AR_MCAST_FIL1, 0xffff_ffff),
            (AR_FILT_OFDM, 0),
            (AR_FILT_CCK, 0),
            (AR_MIBC, 0),
            (AR_PHY_ERR_MASK_1, AR_PHY_ERR_OFDM_TIMING),
            (AR_PHY_ERR_MASK_2, AR_PHY_ERR_CCK_TIMING),
            (AR_PHY_ERR_1, 0),
            (AR_PHY_ERR_2, 0),
        ])?;
        self.set(AR_DIAG_SW, AR_DIAG_ENCRYPT_DIS | AR_DIAG_DECRYPT_DIS)?;
        self.clear(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT)
    }

    /// Starts measuring the imbalance between the receiver's two halves,
    /// which spoils the fast rates. It needs frames to be received.
    pub fn start_iq_calibration(&mut self) -> Result<(), Error> {
        self.modify(AR_PHY_TIMING_CTRL4_0, |v| {
            AR_PHY_TIMING_CTRL4_IQCAL_LOG_COUNT_MAX.set(v, 10)
        })?;
        self.write(&[(AR_PHY_CALMODE, AR_PHY_CALMODE_IQ)])?;
        self.set(AR_PHY_TIMING_CTRL4_0, AR_PHY_TIMING_CTRL4_DO_CAL)
    }

    /// Applies the measured correction. `false` while still measuring.
    pub fn finish_iq_calibration(&mut self) -> Result<bool, Error> {
        if self.read(AR_PHY_TIMING_CTRL4_0)? & AR_PHY_TIMING_CTRL4_DO_CAL != 0 {
            return Ok(false);
        }
        let measured = self.read_many(&CAL_MEASUREMENTS)?;
        let (i, q, product) = (measured[0], measured[1], measured[2] as i32);
        let correction = iq_correction(i, q, product);
        log::info!("IQ calibration: {i:#x} {q:#x} {product}, correction {correction:?}");
        if let Some((i, q)) = correction {
            self.modify(AR_PHY_TIMING_CTRL4_0, |v| {
                let v = AR_PHY_TIMING_CTRL4_IQCORR_Q_I_COFF.set(v, i);
                AR_PHY_TIMING_CTRL4_IQCORR_Q_Q_COFF.set(v, q)
            })?;
        }
        self.set(AR_PHY_TIMING_CTRL4_0, AR_PHY_TIMING_CTRL4_IQCORR_ENABLE)?;
        Ok(true)
    }

    /// Also receives frames meant for others, or stops doing so.
    pub fn listen_to_all(&mut self, all: bool) -> Result<(), Error> {
        self.modify(AR_RX_FILTER, |v| {
            if all {
                v | AR_RX_FILTER_PROM
            } else {
                v & !AR_RX_FILTER_PROM
            }
        })
    }

    /// Measured noise floor in dBm, once its calibration has finished.
    pub fn noise_floor(&mut self) -> Result<Option<i32>, Error> {
        if self.read(AR_PHY_AGC_CONTROL)? & AR_PHY_AGC_CONTROL_NF != 0 {
            return Ok(None);
        }
        let raw = AR9280_PHY_MINCCA_PWR.get(self.read(AR_PHY_CCA0)?) as i32;
        Ok(Some((raw ^ 0x100) - 0x100))
    }

    /// Registers worth seeing when nothing is received.
    pub fn dump_receiver(&mut self) -> Result<Vec<(&'static str, u32)>, Error> {
        const REGISTERS: [(&str, u32); 14] = [
            ("CR", AR_CR),
            ("RXCFG", AR_RXCFG),
            ("IMR", AR_IMR),
            ("ISR", AR_ISR),
            ("RX_FILTER", AR_RX_FILTER),
            ("DIAG_SW", AR_DIAG_SW),
            ("RTC_STATUS", AR_RTC_STATUS),
            ("PLL", AR_RTC_PLL_CONTROL),
            ("PHY_ACTIVE", AR_PHY_ACTIVE),
            ("PHY_MODE", AR_PHY_MODE),
            ("SYNTH", AR9280_PHY_SYNTH_CONTROL),
            ("AGC", AR_PHY_AGC_CONTROL),
            ("CCA", AR_PHY_CCA0),
            ("RX_CLEAR", 0x80f4),
        ];
        let values = self.read_many(&REGISTERS.map(|r| r.1))?;
        Ok(REGISTERS.iter().map(|r| r.0).zip(values).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels() {
        assert_eq!(frequency(1), Some(2412));
        assert_eq!(frequency(13), Some(2472));
        assert_eq!(frequency(14), Some(2484));
        assert_eq!(frequency(0), None);
        assert_eq!(frequency(15), None);
    }

    type IqCase = ((u32, u32, i32), Option<(u32, u32)>);
    const IQ_CASES: [IqCase; 6] = [
        ((305419896, 301989888, 1048576), Some((0, 0))),
        ((305419896, 301989888, -3145728), Some((1, 0))),
        ((16777216, 33554432, 0), Some((0, 16))),
        ((50331648, 16777216, 2147483647), Some((1, 15))),
        ((1000000, 1010000, -15000), Some((1, 31))),
        ((63, 63, 5), None),
    ];

    /// Values computed with OpenBSD's `ar5008_calib_iq`.
    #[test]
    fn iq_corrections() {
        for (measured, expected) in IQ_CASES {
            assert_eq!(iq_correction(measured.0, measured.1, measured.2), expected);
        }
    }

    #[test]
    fn delta_slopes() {
        // From OpenBSD's athn_get_delta_slope.
        let coeff = (100 << 24) / 2412;
        assert_eq!(delta_slope(coeff), (3, 21737));
        assert_eq!(delta_slope(9 * coeff / 10), (3, 19563));
    }
}
