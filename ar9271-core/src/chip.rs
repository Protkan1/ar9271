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

//! The running firmware: HTC services, register access and chip power-on.

use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::eeprom::{self, Eeprom};
use crate::htc::{self, ConnectResponse};
use crate::radio::Channel;
use crate::tx::TxState;
use crate::usb::{EP_REG_IN, EP_REG_OUT, EP_WLAN_RX, EP_WLAN_TX, Error};

/// Carries HTC frames to and from the firmware's register pipes.
pub trait Transport {
    fn send(&mut self, frame: &[u8]) -> Result<(), Error>;
    /// Next (endpoint, payload), or `None` once the deadline has passed.
    fn receive(&mut self, deadline: Instant) -> Result<Option<(u8, Vec<u8>)>, Error>;
    /// Queues one packet for the air.
    fn send_data(&mut self, packet: &[u8]) -> Result<(), Error>;
    /// Next piece of the receive stream, or `None` once the deadline has passed.
    fn receive_data(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, Error>;
}

const REPLY_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_TIMEOUT: Duration = Duration::from_secs(1);

const TX_CREDITS: u8 = 33;

const SVC_WMI_CONTROL: u16 = 0x0100;
/// Beacon, CAB, U-APSD, management, then data BE, BK, VI, VO.
const DATA_SERVICES: [u16; 8] = [
    0x0101, 0x0102, 0x0103, 0x0104, 0x0107, 0x0108, 0x0106, 0x0105,
];

const WMI_REG_READ: u16 = 0x014;
const WMI_REG_WRITE: u16 = 0x015;
const WMI_EVENT: u16 = 0x1000;
/// Both limits keep commands off exact multiples of 64 bytes.
const MAX_READS: usize = 8;
const MAX_WRITES: usize = 32;

const AR_EEPROM_BASE: u32 = 0x2000;
const AR_RC: u32 = 0x4000;
const AR_RC_AHB: u32 = 0x0000_0001;
const AR_RC_HOSTIF: u32 = 0x0000_0100;
const AR_SREV: u32 = 0x4020;
const AR_SREV_VERSION_9271: u32 = 0x140;
const AR_INTR_SYNC_CAUSE: u32 = 0x4028;
const AR_INTR_SYNC_ENABLE: u32 = 0x402c;
const AR_INTR_SYNC_TIMEOUTS: u32 = 0x0000_3000;
const AR_RTC_RC: u32 = 0x7000;
const AR_RTC_RC_MAC_WARM: u32 = 0x1;
const AR_RTC_RC_MAC_COLD: u32 = 0x2;
const AR_RTC_RESET: u32 = 0x7040;
const AR_RTC_STATUS: u32 = 0x7044;
const AR_RTC_STATUS_M: u32 = 0xf;
const AR_RTC_STATUS_ON: u32 = 0x2;
const AR_RTC_FORCE_WAKE: u32 = 0x704c;
const AR_RTC_FORCE_WAKE_EN: u32 = 0x1;
const AR_RTC_FORCE_WAKE_ON_INT: u32 = 0x2;
/// SoC registers, from open-ath9k-htc-firmware `k2/reg_defs.h`.
const RST_WDT_TIMER_CTRL: u32 = 0x5_0008;
const WDT_ACTION_RESET: u32 = 0x3;
const RST_WDT_TIMER: u32 = 0x5_000c;
const RST_STATUS: u32 = 0x5_004c;
const AR_STA_ID1: u32 = 0x8004;
const AR_STA_ID1_PWR_SAV: u32 = 0x0004_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipId {
    pub revision: u32,
}

pub struct Chip<T> {
    pub(crate) transport: T,
    pub(crate) wmi_endpoint: u8,
    /// Endpoints of `DATA_SERVICES`, in the same order.
    data_endpoints: [u8; DATA_SERVICES.len()],
    sequence: u16,
    pub(crate) tx: TxState,
    /// What the radio is set to.
    pub(crate) channel: Channel,
}

impl<T: Transport> Chip<T> {
    /// Connects the firmware's services. READY must have been received.
    pub fn connect(mut transport: T) -> Result<Self, Error> {
        let t = &mut transport;
        let wmi_endpoint = connect_wmi(t)?;
        let mut data_endpoints = [0; DATA_SERVICES.len()];
        for (endpoint, service) in data_endpoints.iter_mut().zip(DATA_SERVICES) {
            *endpoint = connect_service(t, service, EP_WLAN_RX, EP_WLAN_TX)?;
        }
        log::info!("endpoints: WMI {wmi_endpoint}, data {data_endpoints:?}");

        t.send(&htc::control(
            htc::MSG_CONFIG_PIPE,
            &[EP_WLAN_TX, TX_CREDITS],
        ))?;
        wait_control(t, htc::MSG_CONFIG_PIPE_RESPONSE, "pipe configuration")?;
        t.send(&htc::control(htc::MSG_SETUP_COMPLETE, &[]))?;

        Ok(Chip {
            transport,
            wmi_endpoint,
            data_endpoints,
            sequence: 0,
            tx: TxState::default(),
            channel: Channel::default(),
        })
    }

    /// Resets the whole chip and returns the transport, which is about to
    /// lose its device.
    pub fn cold_reset(mut self) -> Result<T, Error> {
        cold_reset(&mut self.transport, self.wmi_endpoint)?;
        Ok(self.transport)
    }

    /// A chip whose services are already connected.
    #[cfg(test)]
    pub(crate) fn for_tests(transport: T) -> Self {
        Chip {
            transport,
            wmi_endpoint: 1,
            data_endpoints: [2, 3, 4, 5, 6, 7, 8, 9],
            sequence: 0,
            tx: TxState::default(),
            channel: Channel::default(),
        }
    }

    pub fn data_endpoints(&self) -> &[u8] {
        &self.data_endpoints
    }

    /// Sends a WMI command and returns the body of its reply.
    pub(crate) fn command(
        &mut self,
        id: u16,
        body: &[u8],
        what: &'static str,
    ) -> Result<Vec<u8>, Error> {
        self.sequence = self.sequence.wrapping_add(1);
        let [i0, i1] = id.to_be_bytes();
        let [s0, s1] = self.sequence.to_be_bytes();
        let header = [i0, i1, s0, s1];
        self.transport
            .send(&htc::frame(self.wmi_endpoint, &[&header, body].concat()))?;

        let deadline = Instant::now() + REPLY_TIMEOUT;
        while let Some((endpoint, payload)) = self.transport.receive(deadline)? {
            if endpoint == self.wmi_endpoint && payload.starts_with(&header) {
                return Ok(payload[header.len()..].to_vec());
            }
            let event = payload
                .get(..2)
                .is_some_and(|b| u16::from_be_bytes([b[0], b[1]]) & WMI_EVENT != 0);
            if endpoint == self.wmi_endpoint && event {
                self.tx.event(&payload);
            } else {
                log::debug!("ignoring message on endpoint {endpoint}");
            }
        }
        Err(Error::NoReply(what))
    }

    pub fn read_many(&mut self, addresses: &[u32]) -> Result<Vec<u32>, Error> {
        const WHAT: &str = "register read";
        let mut values = Vec::with_capacity(addresses.len());
        for chunk in addresses.chunks(MAX_READS) {
            let body: Vec<u8> = chunk.iter().flat_map(|a| a.to_be_bytes()).collect();
            let reply = self.command(WMI_REG_READ, &body, WHAT)?;
            let reply = reply.get(..body.len()).ok_or(Error::BadReply(WHAT))?;
            values.extend(
                reply
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32::from_be_bytes(*b)),
            );
        }
        Ok(values)
    }

    pub fn read(&mut self, address: u32) -> Result<u32, Error> {
        Ok(self.read_many(&[address])?[0])
    }

    /// Writes (address, value) pairs in order.
    pub fn write(&mut self, writes: &[(u32, u32)]) -> Result<(), Error> {
        for chunk in writes.chunks(MAX_WRITES) {
            self.command(WMI_REG_WRITE, &write_body(chunk), "register write")?;
        }
        Ok(())
    }

    pub(crate) fn poll(
        &mut self,
        address: u32,
        mask: u32,
        want: u32,
        what: &'static str,
    ) -> Result<(), Error> {
        let deadline = Instant::now() + POLL_TIMEOUT;
        loop {
            let value = self.read(address)?;
            if value & mask == want {
                return Ok(());
            }
            if Instant::now() >= deadline {
                log::warn!("{what}: register {address:#06x} stuck at {value:#010x}");
                return Err(Error::ResetTimeout(what));
            }
        }
    }

    pub fn identify(&mut self) -> Result<ChipId, Error> {
        let srev = self.read(AR_SREV)?;
        log::info!("SREV {srev:#010x}");
        // New-style ids have 0xff in the low byte.
        if srev & 0xff != 0xff || (srev & 0xfffc_0000) >> 12 != AR_SREV_VERSION_9271 {
            return Err(Error::WrongChip { srev });
        }
        Ok(ChipId {
            revision: (srev >> 8) & 0xf,
        })
    }

    /// Resets the RTC and MAC, and leaves the chip awake.
    pub fn power_on(&mut self) -> Result<(), Error> {
        const WAKE: u32 = AR_RTC_FORCE_WAKE_EN | AR_RTC_FORCE_WAKE_ON_INT;
        self.write(&[
            (AR_RTC_FORCE_WAKE, WAKE),
            // Stops DMA.
            (AR_RC, AR_RC_AHB),
            (AR_RTC_RESET, 0),
        ])?;
        sleep(Duration::from_micros(2));
        self.write(&[(AR_RC, 0), (AR_RTC_RESET, 1)])?;
        self.poll(AR_RTC_STATUS, AR_RTC_STATUS_M, AR_RTC_STATUS_ON, "RTC wake")?;
        self.reset_mac()?;

        let id1 = self.read(AR_STA_ID1)?;
        self.write(&[(AR_STA_ID1, id1 & !AR_STA_ID1_PWR_SAV)])
    }

    /// Warm reset of the MAC and baseband.
    pub(crate) fn reset_mac(&mut self) -> Result<(), Error> {
        const WAKE: u32 = AR_RTC_FORCE_WAKE_EN | AR_RTC_FORCE_WAKE_ON_INT;
        self.write(&[(AR_RTC_FORCE_WAKE, WAKE)])?;
        if self.read(AR_INTR_SYNC_CAUSE)? & AR_INTR_SYNC_TIMEOUTS != 0 {
            self.write(&[(AR_INTR_SYNC_ENABLE, 0), (AR_RC, AR_RC_HOSTIF | AR_RC_AHB)])?;
        } else {
            self.write(&[(AR_RC, AR_RC_AHB)])?;
        }
        self.write(&[(AR_RTC_RC, AR_RTC_RC_MAC_WARM)])?;
        sleep(Duration::from_micros(100));
        self.write(&[(AR_RTC_RC, 0)])?;
        self.poll(
            AR_RTC_RC,
            AR_RTC_RC_MAC_WARM | AR_RTC_RC_MAC_COLD,
            0,
            "MAC reset",
        )?;
        self.write(&[(AR_RC, 0)])
    }

    pub fn receive_data(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, Error> {
        self.transport.receive_data(deadline)
    }

    pub fn read_eeprom(&mut self) -> Result<Eeprom, Error> {
        let addresses: Vec<u32> = (0..eeprom::WORDS as u32)
            .map(|i| AR_EEPROM_BASE + (eeprom::START + i) * 4)
            .collect();
        // Each ROM word sits in the low half of its own register.
        let words: Vec<u16> = self
            .read_many(&addresses)?
            .iter()
            .map(|v| *v as u16)
            .collect();
        Eeprom::parse(&words).map_err(Error::Eeprom)
    }
}

/// Resets a chip whose firmware was left running by an earlier program.
pub fn reset_stale<T: Transport>(mut transport: T) -> Result<T, Error> {
    let wmi_endpoint = connect_wmi(&mut transport)?;
    cold_reset(&mut transport, wmi_endpoint)?;
    Ok(transport)
}

/// Fires the watchdog. Clearing the status register first makes the boot ROM
/// treat it as a cold start and set USB up again; the firmware's own reboot
/// command (0xffffffff) does not, and leaves every endpoint but 0 dead.
fn cold_reset(transport: &mut impl Transport, wmi_endpoint: u8) -> Result<(), Error> {
    let body = write_body(&[
        (RST_STATUS, 0),
        (RST_WDT_TIMER_CTRL, WDT_ACTION_RESET),
        (RST_WDT_TIMER, 0x100),
    ]);
    let [i0, i1] = WMI_REG_WRITE.to_be_bytes();
    // No reply will come, so the sequence number does not matter.
    let payload = [&[i0, i1, 0xff, 0xff], &body[..]].concat();
    transport.send(&htc::frame(wmi_endpoint, &payload))
}

fn write_body(writes: &[(u32, u32)]) -> Vec<u8> {
    writes
        .iter()
        .flat_map(|(a, v)| [a.to_be_bytes(), v.to_be_bytes()].concat())
        .collect()
}

fn connect_wmi(transport: &mut impl Transport) -> Result<u8, Error> {
    connect_service(transport, SVC_WMI_CONTROL, EP_REG_IN, EP_REG_OUT)
}

fn connect_service(
    transport: &mut impl Transport,
    service: u16,
    down: u8,
    up: u8,
) -> Result<u8, Error> {
    const WHAT: &str = "service connection";
    // The firmware wants endpoint numbers without the direction bit.
    let request = htc::connect_request(service, down & 0xf, up & 0xf);
    transport.send(&htc::control(htc::MSG_CONNECT_SERVICE, &request))?;
    let body = wait_control(transport, htc::MSG_CONNECT_SERVICE_RESPONSE, WHAT)?;
    let r = ConnectResponse::parse(&body).map_err(|_| Error::BadReply(WHAT))?;
    if r.service != service {
        return Err(Error::BadReply(WHAT));
    }
    if r.status != 0 || r.endpoint == 0 {
        return Err(Error::ServiceRefused {
            service,
            status: r.status,
        });
    }
    Ok(r.endpoint)
}

/// Waits for one kind of HTC control message and returns its body.
fn wait_control(
    transport: &mut impl Transport,
    msg_id: u16,
    what: &'static str,
) -> Result<Vec<u8>, Error> {
    let deadline = Instant::now() + REPLY_TIMEOUT;
    while let Some((endpoint, payload)) = transport.receive(deadline)? {
        if endpoint == 0
            && let Ok((id, body)) = htc::control_message(&payload)
            && id == msg_id
        {
            return Ok(body.to_vec());
        }
        log::debug!("ignoring message on endpoint {endpoint}");
    }
    Err(Error::NoReply(what))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::*;
    use crate::htc::Message;

    /// Stands in for the firmware and the registers behind it.
    struct FakeChip {
        registers: HashMap<u32, u32>,
        replies: VecDeque<(u8, Vec<u8>)>,
        next_endpoint: u8,
        writes: Vec<(u32, u32)>,
        refuse: Option<u16>,
        setup_complete: bool,
    }

    impl FakeChip {
        fn new() -> Self {
            let mut registers = HashMap::from([(AR_SREV, 0x0014_01ff), (AR_STA_ID1, 0x0004_0010)]);
            for (i, w) in eeprom::tests::sample().into_iter().enumerate() {
                registers.insert(0x2100 + 4 * i as u32, w.into());
            }
            FakeChip {
                registers,
                replies: VecDeque::new(),
                next_endpoint: 1,
                writes: Vec::new(),
                refuse: None,
                setup_complete: false,
            }
        }

        fn control(&mut self, payload: &[u8]) {
            let reply = |id: u16, body: &[u8]| [&id.to_be_bytes(), body].concat();
            match htc::control_message(payload).unwrap() {
                (htc::MSG_CONNECT_SERVICE, body) => {
                    let service = u16::from_be_bytes([body[0], body[1]]);
                    let pipes = if service == SVC_WMI_CONTROL {
                        [3, 4]
                    } else {
                        [2, 1]
                    };
                    assert_eq!(body[4..6], pipes);
                    let status = u8::from(self.refuse == Some(service));
                    let rsp = [body[0], body[1], status, self.next_endpoint, 0, 0, 0, 0];
                    self.next_endpoint += 1;
                    self.replies
                        .push_back((0, reply(htc::MSG_CONNECT_SERVICE_RESPONSE, &rsp)));
                }
                (htc::MSG_CONFIG_PIPE, body) => {
                    assert_eq!(body, [1, 33]);
                    self.replies
                        .push_back((0, reply(htc::MSG_CONFIG_PIPE_RESPONSE, &[1, 0])));
                }
                (htc::MSG_SETUP_COMPLETE, _) => self.setup_complete = true,
                other => panic!("{other:?}"),
            }
        }

        fn wmi(&mut self, payload: &[u8]) {
            assert!(self.setup_complete);
            let words: Vec<u32> = payload[4..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_be_bytes(*b))
                .collect();
            let mut out = payload[..4].to_vec();
            match u16::from_be_bytes([payload[0], payload[1]]) {
                WMI_REG_READ => {
                    for a in words {
                        let v = self.registers.get(&a).copied().unwrap_or(0);
                        out.extend(v.to_be_bytes());
                    }
                }
                WMI_REG_WRITE => {
                    for w in words.as_chunks::<2>().0 {
                        self.writes.push((w[0], w[1]));
                        self.registers.insert(w[0], w[1]);
                        if (w[0], w[1]) == (AR_RTC_RESET, 1) {
                            self.registers.insert(AR_RTC_STATUS, AR_RTC_STATUS_ON);
                        }
                    }
                }
                other => panic!("command {other:#x}"),
            }
            // An event and a stale reply that must both be skipped.
            self.replies.push_back((1, vec![0x10, 0x07, 0, 0, 0]));
            let mut stale = out.clone();
            stale[3] = stale[3].wrapping_sub(1);
            self.replies.push_back((1, stale));
            self.replies.push_back((1, out));
        }
    }

    impl Transport for FakeChip {
        fn send(&mut self, frame: &[u8]) -> Result<(), Error> {
            assert!(!frame.len().is_multiple_of(64));
            match htc::parse(frame).unwrap() {
                Message::Frame(f) if f.endpoint == 0 => self.control(f.payload),
                Message::Frame(f) => {
                    assert_eq!(f.endpoint, 1);
                    self.wmi(f.payload);
                }
                other => panic!("{other:?}"),
            }
            Ok(())
        }

        fn receive(&mut self, _: Instant) -> Result<Option<(u8, Vec<u8>)>, Error> {
            Ok(self.replies.pop_front())
        }

        fn send_data(&mut self, _: &[u8]) -> Result<(), Error> {
            panic!("nothing should be sent yet")
        }

        fn receive_data(&mut self, _: Instant) -> Result<Option<Vec<u8>>, Error> {
            Ok(None)
        }
    }

    #[test]
    fn full_bring_up() {
        let mut chip = Chip::connect(FakeChip::new()).unwrap();
        assert_eq!(chip.data_endpoints(), [2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(chip.identify().unwrap(), ChipId { revision: 1 });
        chip.power_on().unwrap();
        assert_eq!(
            chip.read_eeprom().unwrap().mac().to_string(),
            "02:00:12:34:56:78"
        );
        let fake = chip.transport;
        assert_eq!(fake.registers[&AR_STA_ID1], 0x10);
        assert_eq!(fake.registers[&AR_RC], 0);
    }

    #[test]
    fn cold_reset_clears_status_before_firing() {
        let expected = [(0x5004c, 0), (0x50008, 3), (0x5000c, 0x100)];
        let chip = Chip::connect(FakeChip::new()).unwrap();
        assert_eq!(chip.cold_reset().unwrap().writes, expected);

        let mut stale = FakeChip::new();
        stale.setup_complete = true;
        assert_eq!(reset_stale(stale).unwrap().writes, expected);
    }

    #[test]
    fn long_writes_are_split_and_ordered() {
        let mut chip = Chip::connect(FakeChip::new()).unwrap();
        let writes: Vec<_> = (0..70).map(|i| (0x9800 + i * 4, i)).collect();
        chip.write(&writes).unwrap();
        assert_eq!(chip.transport.writes, writes);
    }

    #[test]
    fn failures_are_reported() {
        let mut fake = FakeChip::new();
        fake.refuse = Some(0x0104);
        assert!(matches!(
            Chip::connect(fake),
            Err(Error::ServiceRefused {
                service: 0x0104,
                status: 1
            })
        ));

        let mut fake = FakeChip::new();
        fake.registers.insert(AR_SREV, 0xdead_beef);
        let mut chip = Chip::connect(fake).unwrap();
        assert!(matches!(chip.identify(), Err(Error::WrongChip { .. })));
    }
}
