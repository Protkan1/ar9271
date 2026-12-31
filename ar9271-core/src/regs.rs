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

//! Register addresses and bits, with OpenBSD's names (`athnreg.h`,
//! `ar5008reg.h`, `ar9280reg.h`, `ar9285reg.h`). Only what the driver uses.

/// A bit field within a register.
#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub mask: u32,
    pub shift: u32,
}

impl Field {
    /// The field's bits for `value`; excess bits are dropped.
    pub const fn val(self, value: u32) -> u32 {
        value << self.shift & self.mask
    }

    pub const fn get(self, register: u32) -> u32 {
        (register & self.mask) >> self.shift
    }

    /// `register` with this field replaced.
    pub const fn set(self, register: u32, value: u32) -> u32 {
        register & !self.mask | self.val(value)
    }
}

const fn field(mask: u32, shift: u32) -> Field {
    Field { mask, shift }
}

pub const AR9271_AN_RF2G3_CCOMP: Field = field(0xfff, 0);
pub const AR9271_AN_RF2G3_DB1: Field = field(0xe00000, 21);
pub const AR9271_AN_RF2G3_OB_CCK: Field = field(0x1c0000, 18);
pub const AR9271_AN_RF2G3_OB_PSK: Field = field(0x38000, 15);
pub const AR9271_AN_RF2G3_OB_QAM: Field = field(0x7000, 12);
pub const AR9271_AN_RF2G4_DB2: Field = field(0xe0000000, 29);
pub const AR9280_PHY_CCA_THRESH62: Field = field(0xff000, 12);
pub const AR9280_PHY_MINCCA_PWR: Field = field(0x1ff00000, 20);
pub const AR9280_PHY_RXGAIN_TXRX_ATTEN: Field = field(0x3f80, 7);
pub const AR9280_PHY_RXGAIN_TXRX_MARGIN: Field = field(0x1fc000, 14);
pub const AR9285_AN_RF2G7_PADRVGN2TAB0: Field = field(0xe0000000, 29);
pub const AR9285_AN_RF2G8_PADRVGN2TAB0: Field = field(0x1c000, 14);
pub const AR9285_PHY_ANT_DIV_ALT_GAINTB: Field = field(0x20000000, 29);
pub const AR9285_PHY_ANT_DIV_ALT_LNACONF: Field = field(0x6000000, 25);
pub const AR9285_PHY_ANT_DIV_CTL: Field = field(0x1000000, 24);
pub const AR9285_PHY_ANT_DIV_CTL_ALL: Field = field(0x7f000000, 24);
pub const AR9285_PHY_ANT_DIV_MAIN_GAINTB: Field = field(0x40000000, 30);
pub const AR9285_PHY_ANT_DIV_MAIN_LNACONF: Field = field(0x18000000, 27);
pub const AR_AES_MUTE_MASK1_FC0_MGMT: Field = field(0xff0000, 16);
pub const AR_AES_MUTE_MASK1_FC1_MGMT: Field = field(0xff000000, 24);
pub const AR_BSS_ID1_AID: Field = field(0x7ff0000, 16);
pub const AR_CFG_LED_ASSOC_CTL: Field = field(0xc00, 10);
pub const AR_CFG_LED_BLINK_THRESH_SEL: Field = field(0x70, 4);
pub const AR_CFG_LED_MODE_SEL: Field = field(0x380, 7);
pub const AR_CST_TIMEOUT_LIMIT: Field = field(0xffff0000, 16);
pub const AR_D_LCL_IFS_AIFS: Field = field(0xff00000, 20);
pub const AR_D_LCL_IFS_CWMAX: Field = field(0xffc00, 10);
pub const AR_D_LCL_IFS_CWMIN: Field = field(0x3ff, 0);
pub const AR_D_MISC_ARB_LOCKOUT_CNTRL: Field = field(0x60000, 17);
pub const AR_D_MISC_BKOFF_THRESH: Field = field(0x3f, 0);
pub const AR_D_RETRY_LIMIT_FR_SH: Field = field(0xf, 0);
pub const AR_D_RETRY_LIMIT_STA_LG: Field = field(0xfc000, 14);
pub const AR_D_RETRY_LIMIT_STA_SH: Field = field(0x3f00, 8);
pub const AR_GTXTO_TIMEOUT_LIMIT: Field = field(0xffff0000, 16);
pub const AR_MIRT_RATE_THRES: Field = field(0xffff, 0);
pub const AR_PHY_DESIRED_SZ_ADC: Field = field(0xff, 0);
pub const AR_PHY_EXT_CCA0_THRESH62: Field = field(0xff, 0);
pub const AR_PHY_GAIN_2GHZ_XATTEN1_DB: Field = field(0x3f, 0);
pub const AR_PHY_GAIN_2GHZ_XATTEN1_MARGIN: Field = field(0x1f000, 12);
pub const AR_PHY_GAIN_2GHZ_XATTEN2_DB: Field = field(0xfc0, 6);
pub const AR_PHY_GAIN_2GHZ_XATTEN2_MARGIN: Field = field(0x3e0000, 17);
pub const AR_PHY_HALFGI_DSC_EXP: Field = field(0xf, 0);
pub const AR_PHY_HALFGI_DSC_MAN: Field = field(0x7fff0, 4);
pub const AR_PHY_RF_CTL4_FRAME_XPAA_ON: Field = field(0xff, 0);
pub const AR_PHY_RF_CTL4_FRAME_XPAB_ON: Field = field(0xff00, 8);
pub const AR_PHY_RF_CTL4_TX_END_XPAA_OFF: Field = field(0xff0000, 16);
pub const AR_PHY_RF_CTL4_TX_END_XPAB_OFF: Field = field(0xff000000, 24);
pub const AR_PHY_RX_DELAY_DELAY: Field = field(0x3fff, 0);
pub const AR_PHY_SETTLING_SWITCH: Field = field(0x3f80, 7);
pub const AR_PHY_TIMING3_DSC_EXP: Field = field(0x1e000, 13);
pub const AR_PHY_TIMING3_DSC_MAN: Field = field(0xfffe0000, 17);
pub const AR_PHY_TIMING_CTRL4_IQCAL_LOG_COUNT_MAX: Field = field(0xf000, 12);
pub const AR_PHY_TIMING_CTRL4_IQCORR_Q_I_COFF: Field = field(0x7e0, 5);
pub const AR_PHY_TIMING_CTRL4_IQCORR_Q_Q_COFF: Field = field(0x1f, 0);
pub const AR_PHY_TPCRG1_NUM_PD_GAIN: Field = field(0xc000, 14);
pub const AR_PHY_TPCRG1_PD_GAIN_1: Field = field(0x30000, 16);
pub const AR_PHY_TPCRG1_PD_GAIN_2: Field = field(0xc0000, 18);
pub const AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_1: Field = field(0x3f0, 4);
pub const AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_2: Field = field(0xfc00, 10);
pub const AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_3: Field = field(0x3f0000, 16);
pub const AR_PHY_TPCRG5_PD_GAIN_BOUNDARY_4: Field = field(0xfc00000, 22);
pub const AR_PHY_TPCRG5_PD_GAIN_OVERLAP: Field = field(0xf, 0);
pub const AR_PHY_TX_END_DATA_START: Field = field(0xff, 0);
pub const AR_PHY_TX_END_PA_ON: Field = field(0xff00, 8);
pub const AR_PHY_TX_END_TO_A2_RX_ON: Field = field(0xff0000, 16);
pub const AR_QOS_NO_ACK_BIT_OFF: Field = field(0x7f, 4);
pub const AR_QOS_NO_ACK_BYTE_OFF: Field = field(0x180, 7);
pub const AR_QOS_NO_ACK_TWO_BIT: Field = field(0xf, 0);
pub const AR_RIMT_FIRST: Field = field(0xffff0000, 16);
pub const AR_RIMT_LAST: Field = field(0xffff, 0);
pub const AR_RSSI_THR_BM_THR: Field = field(0xff00, 8);
pub const AR_RTC_9160_PLL_DIV: Field = field(0x3ff, 0);
pub const AR_RTC_9160_PLL_REFDIV: Field = field(0x3c00, 10);
pub const AR_RXCFG_DMASZ: Field = field(0x7, 0);
pub const AR_TIME_OUT_ACK: Field = field(0x3fff, 0);
pub const AR_TIME_OUT_CTS: Field = field(0x3fff0000, 16);
pub const AR_TIMT_FIRST: Field = field(0xffff0000, 16);
pub const AR_TIMT_LAST: Field = field(0xffff, 0);
pub const AR_TXCFG_DMASZ: Field = field(0x7, 0);
pub const AR_TXCFG_FTRIG: Field = field(0x3f0, 4);
pub const AR_USEC_USEC: Field = field(0x7f, 0);

pub const AR9271_AN_RF2G6_OFFS_6_0: u32 = 0x7f00000;
pub const AR9271_CLOCK_CONTROL: u32 = 0x50040;
pub const AR9271_GATE_MAC_CTL: u32 = 0x4000;
pub const AR9271_RADIO_RF_RST: u32 = 0x20;
pub const AR9271_RESET_POWER_DOWN_CONTROL: u32 = 0x50044;
pub const AR9280_BMODE: u32 = 0x20000000;
pub const AR9280_FRACMODE: u32 = 0x10000000;
pub const AR9280_PHY_SYNTH_CONTROL: u32 = 0x9874;
pub const AR9285_AN_RF2G1: u32 = 0x7820;
pub const AR9285_AN_RF2G1_ENPACAL: u32 = 0x800;
pub const AR9285_AN_RF2G1_PDPADRV1: u32 = 0x2000000;
pub const AR9285_AN_RF2G1_PDPADRV2: u32 = 0x1000000;
pub const AR9285_AN_RF2G1_PDPAOUT: u32 = 0x800000;
pub const AR9285_AN_RF2G2: u32 = 0x7824;
pub const AR9285_AN_RF2G2_OFFCAL: u32 = 0x1000;
pub const AR9285_AN_RF2G3: u32 = 0x7828;
pub const AR9285_AN_RF2G4: u32 = 0x782c;
pub const AR9285_AN_RF2G6: u32 = 0x7834;
pub const AR9285_AN_RF2G7: u32 = 0x7838;
pub const AR9285_AN_RF2G7_PWDDB: u32 = 0x2;
pub const AR9285_AN_RF2G8: u32 = 0x783c;
pub const AR9285_AN_RF2G9: u32 = 0x7840;
pub const AR9285_AN_RXTXBB1: u32 = 0x7854;
pub const AR9285_AN_RXTXBB1_PDDACIF: u32 = 0x100;
pub const AR9285_AN_RXTXBB1_PDRXTXBB1: u32 = 0x20;
pub const AR9285_AN_RXTXBB1_PDV2I: u32 = 0x80;
pub const AR9285_AN_RXTXBB1_SPARE9: u32 = 0x1;
pub const AR9285_AN_TOP2: u32 = 0x7868;
pub const AR9285_AN_TOP2_DEFAULT: u32 = 0xca0358a0;
pub const AR9285_AN_TOP3: u32 = 0x786c;
pub const AR9285_AN_TOP3_PWDDAC: u32 = 0x800000;
pub const AR_2040_MODE: u32 = 0x8318;
pub const AR_2040_JOINED_RX_CLEAR: u32 = 0x1;
pub const AR_AES_MUTE_MASK1: u32 = 0x8060;
pub const AR_AHB_MODE: u32 = 0x4024;
pub const AR_AHB_PREFETCH_RD_EN: u32 = 0x4;
pub const AR_BASE_PHY_ACTIVE_DELAY: u32 = 0x64;
pub const AR_BSSMSKL: u32 = 0x80e0;
pub const AR_BSSMSKU: u32 = 0x80e4;
pub const AR_BSS_ID0: u32 = 0x8008;
pub const AR_BSS_ID1: u32 = 0x800c;
pub const AR_CFG: u32 = 0x14;
pub const AR_CFG_LED: u32 = 0x1f04;
pub const AR_CFG_LED_BLINK_SLOW: u32 = 0x8;
pub const AR_CFG_SCLK_32KHZ: u32 = 0x3;
pub const AR_CFG_SWRB: u32 = 0x8;
pub const AR_CFG_SWTB: u32 = 0x2;
pub const AR_CR: u32 = 0x8;
pub const AR_CR_RXE: u32 = 0x4;
pub const AR_CST: u32 = 0x6c;
pub const AR_DEF_ANTENNA: u32 = 0x8058;
pub const AR_DIAG_DECRYPT_DIS: u32 = 0x10;
pub const AR_DIAG_ENCRYPT_DIS: u32 = 0x8;
pub const AR_DIAG_RX_ABORT: u32 = 0x2000000;
pub const AR_DIAG_RX_DIS: u32 = 0x20;
pub const AR_DIAG_SW: u32 = 0x8048;
pub const AR_DMASZ_128B: u32 = 0x5;
pub const AR_D_GBL_IFS_SIFS: u32 = 0x1030;
pub const AR_D_GBL_IFS_SLOT: u32 = 0x1070;
pub const AR_D_MISC_ARB_LOCKOUT_CNTRL_GLOBAL: u32 = 0x2;
pub const AR_D_MISC_BEACON_USE: u32 = 0x10000;
pub const AR_D_MISC_CW_BKOFF_EN: u32 = 0x1000;
pub const AR_D_MISC_FRAG_WAIT_EN: u32 = 0x100;
pub const AR_D_MISC_POST_FR_BKOFF_DIS: u32 = 0x200000;
pub const AR_FILT_CCK: u32 = 0x8128;
pub const AR_FILT_OFDM: u32 = 0x8124;
pub const AR_GPIO_INPUT_EN_VAL: u32 = 0x4054;
pub const AR_GPIO_JTAG_DISABLE: u32 = 0x20000;
pub const AR_GTXTO: u32 = 0x64;
pub const AR_IMR: u32 = 0xa0;
pub const AR_IMR_BCNMISC: u32 = 0x800000;
pub const AR_IMR_GENTMR: u32 = 0x10000000;
pub const AR_IMR_RXEOL: u32 = 0x10;
pub const AR_IMR_RXERR: u32 = 0x4;
pub const AR_IMR_RXINTM: u32 = 0x80000000;
pub const AR_IMR_RXMINTR: u32 = 0x1000000;
pub const AR_IMR_RXORN: u32 = 0x20;
pub const AR_IMR_S0: u32 = 0xa4;
pub const AR_IMR_S1: u32 = 0xa8;
pub const AR_IMR_S2: u32 = 0xac;
pub const AR_IMR_S2_GTT: u32 = 0x800000;
pub const AR_IMR_TXDESC: u32 = 0x80;
pub const AR_IMR_TXEOL: u32 = 0x400;
pub const AR_INTR_SYNC_CAUSE: u32 = 0x4028;
pub const AR_INTR_SYNC_DEFAULT: u32 = 0x23f60;
pub const AR_INTR_SYNC_ENABLE: u32 = 0x402c;
pub const AR_INTR_SYNC_MASK: u32 = 0x4034;
pub const AR_ISR: u32 = 0x80;
pub const AR_MCAST_FIL0: u32 = 0x8040;
pub const AR_MCAST_FIL1: u32 = 0x8044;
pub const AR_MIBC: u32 = 0x40;
pub const AR_MIC_QOS_CONTROL: u32 = 0x8118;
pub const AR_MIC_QOS_SELECT: u32 = 0x811c;
pub const AR_MIRT: u32 = 0x20;
pub const AR_NUM_DCU: u32 = 0xa;
pub const AR_OBS: u32 = 0x4080;
pub const AR_PCU_MIC_NEW_LOC_ENA: u32 = 0x4;
pub const AR_PCU_MISC: u32 = 0x8120;
pub const AR_PHY_ACTIVE: u32 = 0x981c;
pub const AR_PHY_ACTIVE_DIS: u32 = 0x0;
pub const AR_PHY_ACTIVE_EN: u32 = 0x1;
pub const AR_PHY_ADC_CTL: u32 = 0x982c;
pub const AR_PHY_ADC_CTL_OFF_PWDADC: u32 = 0x8000;
pub const AR_PHY_ADC_SERIAL_CTL: u32 = 0x9830;
pub const AR_PHY_AGC_CONTROL: u32 = 0x9860;
pub const AR_PHY_AGC_CONTROL_CAL: u32 = 0x1;
pub const AR_PHY_AGC_CONTROL_FLTR_CAL: u32 = 0x10000;
pub const AR_PHY_AGC_CONTROL_NF: u32 = 0x2;
pub const AR_PHY_CALMODE: u32 = 0x99f0;
pub const AR_PHY_CALMODE_IQ: u32 = 0x0;
pub const AR_PHY_CAL_CHAINMASK: u32 = 0xa39c;
pub const AR_PHY_CCK_DETECT: u32 = 0xa208;
pub const AR_PHY_CCK_DETECT_BB_ENABLE_ANT_FAST_DIV: u32 = 0x2000;
pub const AR_PHY_CCK_TX_CTRL: u32 = 0xa204;
pub const AR_PHY_CCK_TX_CTRL_JAPAN: u32 = 0x10;
pub const AR_PHY_CL_CAL_CTL: u32 = 0xa358;
pub const AR_PHY_CL_CAL_ENABLE: u32 = 0x2;
pub const AR_PHY_DESIRED_SZ: u32 = 0x9850;
pub const AR_PHY_ERR: u32 = 0x810c;
pub const AR_PHY_ERR_1: u32 = 0x812c;
pub const AR_PHY_ERR_2: u32 = 0x8134;
pub const AR_PHY_ERR_CCK_TIMING: u32 = 0x2000000;
pub const AR_PHY_ERR_MASK_1: u32 = 0x8130;
pub const AR_PHY_ERR_MASK_2: u32 = 0x8138;
pub const AR_PHY_ERR_OFDM_TIMING: u32 = 0x20000;
pub const AR_PHY_EXT_CCA0: u32 = 0x99b8;
pub const AR_PHY_FC_ENABLE_DAC_FIFO: u32 = 0x800;
pub const AR_PHY_FC_HT_EN: u32 = 0x40;
pub const AR_PHY_FC_DYN2040_EN: u32 = 0x4;
pub const AR_PHY_FC_DYN2040_PRI_CH: u32 = 0x10;
pub const AR_PHY_FC_SHORT_GI_40: u32 = 0x80;
pub const AR_PHY_FC_SINGLE_HT_LTF1: u32 = 0x200;
pub const AR_PHY_FC_WALSH: u32 = 0x100;
pub const AR_PHY_FORCE_CLKEN_CCK: u32 = 0xa22c;
pub const AR_PHY_FORCE_CLKEN_CCK_MRC_MUX: u32 = 0x40;
pub const AR_PHY_GAIN_2GHZ: u32 = 0xa20c;
pub const AR_PHY_HALFGI: u32 = 0x99d0;
pub const AR_PHY_MODE: u32 = 0xa200;
pub const AR_PHY_MODE_DYNAMIC: u32 = 0x4;
pub const AR_PHY_MULTICHAIN_GAIN_CTL: u32 = 0x99ac;
pub const AR_PHY_PDADC_TBL_BASE: u32 = 0xa280;
pub const AR_PHY_POWER_TX_RATE1: u32 = 0x9934;
pub const AR_PHY_POWER_TX_RATE2: u32 = 0x9938;
pub const AR_PHY_POWER_TX_RATE3: u32 = 0xa234;
pub const AR_PHY_POWER_TX_RATE4: u32 = 0xa238;
pub const AR_PHY_POWER_TX_RATE5: u32 = 0xa38c;
pub const AR_PHY_POWER_TX_RATE6: u32 = 0xa390;
pub const AR_PHY_POWER_TX_RATE7: u32 = 0xa3cc;
pub const AR_PHY_POWER_TX_RATE8: u32 = 0xa3d0;
pub const AR_PHY_POWER_TX_RATE9: u32 = 0xa3d4;
pub const AR_PHY_POWER_TX_RATE_MAX: u32 = 0x993c;
pub const AR_PHY_RFBUS_GRANT: u32 = 0x9c20;
pub const AR_PHY_RFBUS_GRANT_EN: u32 = 0x1;
pub const AR_PHY_RFBUS_REQ: u32 = 0x997c;
pub const AR_PHY_RFBUS_REQ_EN: u32 = 0x1;
pub const AR_PHY_RF_CTL2: u32 = 0x9824;
pub const AR_PHY_RF_CTL3: u32 = 0x9828;
pub const AR_PHY_RF_CTL4: u32 = 0x9834;
pub const AR_PHY_RXGAIN: u32 = 0x9848;
pub const AR_PHY_RX_CHAINMASK: u32 = 0x99a4;
pub const AR_PHY_RX_DELAY: u32 = 0x9914;
pub const AR_PHY_SEL_EXTERNAL_RADIO: u32 = 0x1;
pub const AR_PHY_SEL_INTERNAL_ADDAC: u32 = 0x0;
pub const AR_PHY_SETTLING: u32 = 0x9844;
pub const AR_PHY_SWITCH_CHAIN_0: u32 = 0x9960;
pub const AR_PHY_SWITCH_COM: u32 = 0x9964;
pub const AR_PHY_TIMING3: u32 = 0x9814;
pub const AR_PHY_TIMING_CTRL4_0: u32 = 0x9920;
pub const AR_PHY_TIMING_CTRL4_DO_CAL: u32 = 0x10000;
pub const AR_PHY_TIMING_CTRL4_IQCORR_ENABLE: u32 = 0x800;
pub const AR_PHY_TPCRG1: u32 = 0xa258;
pub const AR_PHY_TPCRG1_PD_CAL_ENABLE: u32 = 0x400000;
pub const AR_PHY_TPCRG5: u32 = 0xa26c;
pub const AR_PHY_TURBO: u32 = 0x9804;
pub const AR_QOS_NO_ACK: u32 = 0x8108;
pub const AR_Q_MISC_BEACON_USE: u32 = 0x80;
pub const AR_Q_MISC_CBR_INCR_DIS0: u32 = 0x40;
pub const AR_Q_MISC_CBR_INCR_DIS1: u32 = 0x20;
pub const AR_Q_MISC_DCU_EARLY_TERM_REQ: u32 = 0x800;
pub const AR_Q_MISC_FSP_DBA_GATED: u32 = 0x2;
pub const AR_RIMT: u32 = 0x2c;
pub const AR_RSSI_THR: u32 = 0x8018;
pub const AR_RTC_FORCE_DERIVED_CLK: u32 = 0x2;
pub const AR_RTC_FORCE_WAKE: u32 = 0x704c;
pub const AR_RTC_FORCE_WAKE_EN: u32 = 0x1;
pub const AR_RTC_PLL_CONTROL: u32 = 0x7014;
pub const AR_RTC_SLEEP_CLK: u32 = 0x7048;
pub const AR_RTC_STATUS: u32 = 0x7044;
pub const AR_RTC_STATUS_M: u32 = 0xf;
pub const AR_RTC_STATUS_ON: u32 = 0x2;
pub const AR_RXCFG: u32 = 0x34;
pub const AR_RXCFG_ZLFDMA: u32 = 0x10;
pub const AR_RXFIFO_CFG: u32 = 0x8114;
pub const AR_RX_FILTER: u32 = 0x803c;
pub const AR_RX_FILTER_BCAST: u32 = 0x4;
pub const AR_RX_FILTER_BEACON: u32 = 0x10;
pub const AR_RX_FILTER_COMPR_BAR: u32 = 0x400;
pub const AR_RX_FILTER_MCAST: u32 = 0x2;
pub const AR_RX_FILTER_UCAST: u32 = 0x1;
pub const AR_SELFGEN_MASK: u32 = 0x832c;
pub const AR_STA_ID0: u32 = 0x8000;
pub const AR_STA_ID1: u32 = 0x8004;
pub const AR_STA_ID1_ADHOC: u32 = 0x20000;
pub const AR_STA_ID1_BASE_RATE_11B: u32 = 0x2000000;
pub const AR_STA_ID1_CRPT_MIC_ENABLE: u32 = 0x8000000;
pub const AR_STA_ID1_KSRCH_MODE: u32 = 0x10000000;
pub const AR_STA_ID1_PRESERVE_SEQNUM: u32 = 0x20000000;
pub const AR_STA_ID1_PWR_SAV: u32 = 0x40000;
pub const AR_STA_ID1_RTS_USE_DEF: u32 = 0x800000;
pub const AR_STA_ID1_STA_AP: u32 = 0x10000;
pub const AR_TIME_OUT: u32 = 0x8014;
pub const AR_TIMT: u32 = 0x28;
pub const AR_TXCFG: u32 = 0x30;
pub const AR_TXCFG_FTRIG_256B: u32 = 0x4;
pub const AR_TXOP_0_3: u32 = 0x81f0;
pub const AR_TXOP_12_15: u32 = 0x81fc;
pub const AR_TXOP_4_7: u32 = 0x81f4;
pub const AR_TXOP_8_11: u32 = 0x81f8;
pub const AR_TXOP_X: u32 = 0x81ec;
pub const AR_TXOP_X_VAL: u32 = 0xff;
pub const AR_USEC: u32 = 0x801c;
