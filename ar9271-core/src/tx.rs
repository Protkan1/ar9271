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

//! Station setup in the firmware and the transmit path.

use std::time::{Duration, Instant};

use crate::chip::{Chip, Transport};
use crate::eeprom::Mac;
use crate::htc;
use crate::regs::*;
use crate::usb::Error;

const WMI_NODE_CREATE: u16 = 0x010;
const WMI_VAP_CREATE: u16 = 0x013;
const WMI_RC_RATE_UPDATE: u16 = 0x017;
const WMI_TARGET_IC_UPDATE: u16 = 0x018;
const WMI_TX_AGGR_ENABLE: u16 = 0x019;
const WMI_INT_STATS: u16 = 0x01c;
const WMI_TX_STATS: u16 = 0x01d;
const WMI_RX_STATS: u16 = 0x01e;
const EVENT_FATAL: u16 = 0x1003;
const EVENT_TX_TIMEOUT: u16 = 0x1004;
const EVENT_TX_STATUS: u16 = 0x1007;

const STREAM_TAG: u16 = 0x697e;
const OPMODE_STATION: u8 = 1;
/// The only interface.
const VAP: u8 = 0;
/// Stands for ourselves; carries management frames.
const NODE_OWN: u8 = 0;
const NODE_AP: u8 = 1;
const NO_KEY: u8 = 0xff;
const TYPE_BUNDLED: u8 = 1;
const TYPE_NORMAL: u8 = 2;
const PROTECT_CTS: u32 = 1;
/// Both bytes of a threshold above any frame's length, so RTS stays off.
const RTS_OFF: u8 = 0x09;
const MAX_RATES: usize = 30;
const CAP_WIDE: u32 = 0x02;
const CAP_SHORT_GUARD: u32 = 0x04;
const CAP_HIGH_THROUGHPUT: u32 = 0x08;
const ACKED: u8 = 1;

/// Positions in `Chip::data_endpoints`.
const MANAGEMENT: usize = 3;
const BEST_EFFORT: usize = 4;

/// Below the firmware's 33 credits, which management shares.
pub(crate) const MAX_IN_FLIGHT: usize = 24;
const STATUS_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxCounters {
    pub sent: u64,
    pub acked: u64,
    pub failed: u64,
    /// No status came back.
    pub unknown: u64,
}

/// The firmware's own receive statistics since its start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FirmwareCounters {
    pub rx_interrupts: u32,
    /// The receive FIFO overflowed.
    pub rx_overruns: u32,
    /// The hardware ran out of receive buffers.
    pub rx_out_of_buffers: u32,
    /// The firmware had no memory for a new buffer.
    pub rx_no_memory: u32,
    /// Frames handed to USB, and those that USB finished.
    pub rx_sent: u32,
    pub rx_done: u32,
}

#[derive(Debug, Default)]
pub(crate) struct TxState {
    cookie: u8,
    /// Cookies whose status has not arrived, oldest first.
    pending: Vec<(u8, Instant)>,
    counters: TxCounters,
}

impl TxState {
    /// Takes a WMI event: id, sequence number, body.
    pub(crate) fn event(&mut self, payload: &[u8]) {
        let [i0, i1, _, _, body @ ..] = payload else {
            return;
        };
        match u16::from_be_bytes([*i0, *i1]) {
            EVENT_TX_STATUS => self.status(body),
            id @ (EVENT_FATAL | EVENT_TX_TIMEOUT) => log::warn!("firmware event {id:#06x}"),
            id => log::debug!("ignoring event {id:#06x}"),
        }
    }

    /// Gives up on frames whose status is overdue. The firmware drops
    /// statuses when it has too many.
    fn expire(&mut self, now: Instant) {
        let overdue = |sent: Instant| now.saturating_duration_since(sent) >= STATUS_TIMEOUT;
        let count = self.pending.iter().take_while(|p| overdue(p.1)).count();
        if count > 0 {
            log::warn!("no transmit status for {count} frames");
            self.pending.drain(..count);
            self.counters.unknown += count as u64;
        }
    }

    fn status(&mut self, body: &[u8]) {
        let [count, list @ ..] = body else { return };
        for [cookie, _, flags] in list.as_chunks::<3>().0.iter().take((*count).into()) {
            let Some(at) = self.pending.iter().position(|(c, _)| c == cookie) else {
                continue;
            };
            self.pending.remove(at);
            if flags & ACKED != 0 {
                self.counters.acked += 1;
            } else {
                self.counters.failed += 1;
            }
        }
    }
}

/// Stream tag, HTC header and data header in front of a frame.
const DATA_OVERHEAD: usize = 4 + 8 + 12;
const USB_PACKET: usize = 512;

/// Whether a data frame of this length would fill its last USB packet, so
/// that only an empty packet could end the transfer. The adapter seems to
/// stop taking data after one, and Linux never sends any.
pub(crate) fn fills_packet(frame_len: usize) -> bool {
    (DATA_OVERHEAD + frame_len).is_multiple_of(USB_PACKET)
}

/// What the access point takes. The firmware picks from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rates {
    /// In units of 500 kbps, at least four.
    pub legacy: Vec<u8>,
    /// MCS numbers, none without 802.11n.
    pub high_throughput: Vec<u8>,
    pub wide: bool,
    pub short_guard: bool,
}

fn packet(endpoint: u8, header: &[u8], frame: &[u8]) -> Vec<u8> {
    let message = htc::frame(endpoint, &[header, frame].concat());
    let mut out = (message.len() as u16).to_le_bytes().to_vec();
    out.extend(STREAM_TAG.to_le_bytes());
    out.extend(message);
    out
}

impl<T: Transport> Chip<T> {
    /// Creates the station interface. Only once per firmware start.
    pub(crate) fn create_station(&mut self, own: Mac) -> Result<(), Error> {
        let mut vap = vec![VAP, OPMODE_STATION];
        vap.extend(own.0);
        // Capabilities, then a 16-bit threshold and padding. The firmware
        // source does not show whether its compiler packs structures, so
        // these bytes, like the aggregate length below, suit both layouts.
        vap.extend([0, RTS_OFF, RTS_OFF, RTS_OFF]);
        self.command(WMI_VAP_CREATE, &vap, "interface creation")?;
        self.create_node(NODE_OWN, own, Mac([0; 6]))?;

        let mut limits = 0xffffu32.to_be_bytes().to_vec();
        // Aggregate length, no Bluetooth coexistence, one transmit chain.
        limits.extend([20, 0, 1, 0]);
        self.command(WMI_TARGET_IC_UPDATE, &limits, "firmware limits")?;
        Ok(())
    }

    fn create_node(&mut self, index: u8, mac: Mac, bssid: Mac) -> Result<(), Error> {
        let mut node = mac.0.to_vec();
        node.extend(bssid.0);
        node.extend([index, VAP, u8::from(index == NODE_OWN)]);
        // Flags, HT capabilities, largest aggregate, padding.
        node.extend([0, 0, 0, 0, 0xff, 0xff, 0xff]);
        self.command(WMI_NODE_CREATE, &node, "node creation")
            .map(drop)
    }

    /// Adds the access point as the peer of data frames.
    pub(crate) fn create_peer(&mut self, bssid: Mac, rates: &Rates) -> Result<(), Error> {
        self.create_node(NODE_AP, bssid, bssid)?;
        self.set_rates(rates)
    }

    pub(crate) fn set_rates(&mut self, rates: &Rates) -> Result<(), Error> {
        let mut capabilities = 0;
        if !rates.high_throughput.is_empty() {
            capabilities |= CAP_HIGH_THROUGHPUT;
            capabilities |= if rates.wide { CAP_WIDE } else { 0 };
            capabilities |= if rates.short_guard {
                CAP_SHORT_GUARD
            } else {
                0
            };
        }
        let mut body = vec![NODE_AP, 1, 0, 0];
        body.extend(capabilities.to_be_bytes());
        for list in [&rates.legacy, &rates.high_throughput] {
            body.push(list.len() as u8);
            body.extend(list);
            body.resize(body.len() + MAX_RATES - list.len(), 0);
        }
        self.command(WMI_RC_RATE_UPDATE, &body, "rate setup")
            .map(drop)
    }

    /// Lets the firmware put frames of a TID into bundles, or stops that.
    pub(crate) fn bundle(&mut self, tid: u8, on: bool) -> Result<(), Error> {
        self.command(
            WMI_TX_AGGR_ENABLE,
            &[NODE_AP, tid, on.into(), 0],
            "bundling",
        )
        .map(drop)
    }

    /// Tells the MAC which network it belongs to.
    pub(crate) fn set_bss(&mut self, bssid: Mac, association: u16) -> Result<(), Error> {
        let b = bssid.0;
        self.write(&[
            (AR_BSS_ID0, u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            (
                AR_BSS_ID1,
                u32::from(u16::from_le_bytes([b[4], b[5]]))
                    | AR_BSS_ID1_AID.val(u32::from(association & 0x3fff)),
            ),
        ])
    }

    pub(crate) fn send_management(&mut self, frame: &[u8]) -> Result<(), Error> {
        let cookie = self.next_cookie()?;
        let header = [NODE_OWN, VAP, 0, 0, 0, NO_KEY, cookie, 0];
        let endpoint = self.data_endpoints()[MANAGEMENT];
        self.transmit(cookie, &packet(endpoint, &header, frame))
    }

    /// Once a TID is bundled, all its frames must be.
    pub(crate) fn send_data(
        &mut self,
        frame: &[u8],
        tid: u8,
        bundled: bool,
        protect: bool,
    ) -> Result<(), Error> {
        let cookie = self.next_cookie()?;
        let kind = if bundled { TYPE_BUNDLED } else { TYPE_NORMAL };
        let mut header = vec![kind, NODE_AP, VAP, tid];
        header.extend(if protect { PROTECT_CTS } else { 0 }.to_be_bytes());
        header.extend([0, NO_KEY, cookie, 0]);
        let endpoint = self.data_endpoints()[BEST_EFFORT];
        self.transmit(cookie, &packet(endpoint, &header, frame))
    }

    fn transmit(&mut self, cookie: u8, packet: &[u8]) -> Result<(), Error> {
        self.transport.send_data(packet)?;
        self.tx.pending.push((cookie, Instant::now()));
        self.tx.counters.sent += 1;
        Ok(())
    }

    /// Waits for room in the firmware and picks the next frame's cookie.
    fn next_cookie(&mut self) -> Result<u8, Error> {
        self.poll_events(Instant::now())?;
        while self.tx.pending.len() >= MAX_IN_FLIGHT {
            self.poll_events(self.tx.pending[0].1 + STATUS_TIMEOUT)?;
            self.tx.expire(Instant::now());
        }
        self.tx.cookie = self.tx.cookie.wrapping_add(1);
        Ok(self.tx.cookie)
    }

    /// Handles queued firmware events, or waits for one until the deadline.
    /// The firmware stalls when nobody reads them.
    pub(crate) fn poll_events(&mut self, deadline: Instant) -> Result<bool, Error> {
        let mut any = false;
        let mut until = deadline;
        while let Some((endpoint, payload)) = self.transport.receive(until)? {
            if endpoint == self.wmi_endpoint {
                self.tx.event(&payload);
            }
            any = true;
            until = Instant::now();
        }
        Ok(any)
    }

    pub fn firmware_counters(&mut self) -> Result<FirmwareCounters, Error> {
        const WHAT: &str = "firmware statistics";
        let mut get = |id| -> Result<[u32; 3], Error> {
            let body = self.command(id, &[], WHAT)?;
            let words = body.as_chunks::<4>().0;
            let word = |i: usize| words.get(i).map(|w| u32::from_be_bytes(*w));
            match (word(0), word(1), word(2)) {
                (Some(a), Some(b), Some(c)) => Ok([a, b, c]),
                _ => Err(Error::BadReply(WHAT)),
            }
        };
        let [rx_interrupts, rx_overruns, rx_out_of_buffers] = get(WMI_INT_STATS)?;
        let [rx_no_memory, rx_sent, rx_done] = get(WMI_RX_STATS)?;
        Ok(FirmwareCounters {
            rx_interrupts,
            rx_overruns,
            rx_out_of_buffers,
            rx_no_memory,
            rx_sent,
            rx_done,
        })
    }

    /// Whether a frame can be sent without waiting for earlier ones.
    pub(crate) fn has_room(&mut self) -> Result<bool, Error> {
        self.poll_events(Instant::now())?;
        self.tx.expire(Instant::now());
        Ok(self.tx.pending.len() < MAX_IN_FLIGHT)
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.tx.pending.is_empty()
    }

    /// The firmware's own transmit statistics, as it sends them.
    pub(crate) fn transmit_statistics(&mut self) -> Result<Vec<u32>, Error> {
        let body = self.command(WMI_TX_STATS, &[], "transmit statistics")?;
        let words = body.as_chunks::<4>().0.iter();
        Ok(words.map(|w| u32::from_be_bytes(*w)).collect())
    }

    /// Gives up on frames whose status will not come any more.
    pub(crate) fn forget_pending(&mut self) {
        self.tx.counters.unknown += self.tx.pending.len() as u64;
        self.tx.pending.clear();
    }

    pub fn tx_counters(&self) -> TxCounters {
        self.tx.counters
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_are_matched_by_cookie() {
        let mut tx = TxState {
            pending: [1, 2, 3].map(|c| (c, Instant::now())).to_vec(),
            ..TxState::default()
        };
        // The event always has room for twelve; only two are valid here.
        let mut event = vec![0x10, 0x07, 0, 0, 2, 2, 0x50, 1, 9, 0x50, 1];
        event.extend([3, 0x50, 1]);
        tx.event(&event);
        let left: Vec<u8> = tx.pending.iter().map(|p| p.0).collect();
        assert_eq!(left, [1, 3]);
        assert_eq!((tx.counters.acked, tx.counters.failed), (1, 0));
        tx.event(&[0x10, 0x07, 0, 0, 200, 3, 0x50, 0]);
        assert_eq!((tx.counters.acked, tx.counters.failed), (1, 1));
        for len in 0..5 {
            tx.event(&event[..len]);
        }
        tx.expire(Instant::now());
        assert_eq!((tx.pending.len(), tx.counters.unknown), (1, 0));
        tx.expire(Instant::now() + STATUS_TIMEOUT);
        assert_eq!((tx.pending.len(), tx.counters.unknown), (0, 1));
    }

    #[test]
    fn full_packets() {
        for len in 0..1600 {
            let whole = packet(5, &[0; 12], &vec![0; len]).len();
            assert_eq!(fills_packet(len), whole.is_multiple_of(512));
        }
    }

    #[test]
    fn packet_layout() {
        assert_eq!(
            packet(5, &[1, 2], &[3]),
            [11, 0, 0x7e, 0x69, 5, 0, 0, 3, 0, 0, 0, 0, 1, 2, 3]
        );
    }
}
