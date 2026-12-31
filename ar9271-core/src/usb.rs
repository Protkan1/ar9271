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

//! USB access: finding the adapter, booting the firmware, resetting it.

use std::fmt;
use std::thread::sleep;
use std::time::{Duration, Instant};

use nusb::descriptors::{ConfigurationDescriptor, TransferType};
use nusb::transfer::{
    Buffer, Bulk, Completion, ControlIn, ControlOut, ControlType, In, Interrupt, Out, Recipient,
    TransferError,
};
use nusb::{Device, DeviceInfo, Endpoint, Interface, MaybeFuture};

use crate::chip::Transport;
use crate::eeprom::EepromError;
use crate::firmware;
use crate::htc::{self, Frame, Message, Panic, Ready};

pub const VENDOR_ID: u16 = 0x0cf3;
pub const PRODUCT_ID: u16 = 0x9271;

pub const EP_WLAN_TX: u8 = 0x01;
pub const EP_WLAN_RX: u8 = 0x82;
pub const EP_REG_IN: u8 = 0x83;
pub const EP_REG_OUT: u8 = 0x04;

/// Running firmware reports this `bcdDevice` in a live device descriptor
/// (open-ath9k-htc-firmware, `bGet_descriptor_patch`). The copy cached by the
/// OS keeps the boot ROM's value.
const FW_BCD_DEVICE: u16 = 0xffff;

const USB_TIMEOUT: Duration = Duration::from_secs(1);
const READY_TIMEOUT: Duration = Duration::from_secs(3);
const INTERFACE_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_POLL: Duration = Duration::from_millis(500);
const REG_IN_READS: usize = 16;
/// One packet, so that every message ends a read.
const REG_IN_READ_LEN: usize = 64;
const WLAN_READS: usize = 8;
const WLAN_READ_LEN: usize = 16 * 1024;
const WLAN_WRITES: usize = 8;
const WLAN_PACKET: usize = 512;

#[derive(Debug)]
pub enum Error {
    NotFound,
    Usb(&'static str, nusb::Error),
    Transfer(&'static str, TransferError),
    MissingEndpoint(u8),
    EndpointType(u8, TransferType),
    BadDescriptor,
    NoReady { ignored_messages: usize },
    BadReady,
    FirmwarePanic(Panic),
    ResetFailed,
    NoReply(&'static str),
    BadReply(&'static str),
    ServiceRefused { service: u16, status: u8 },
    WrongChip { srev: u32 },
    ResetTimeout(&'static str),
    Eeprom(EepromError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotFound => write!(f, "adapter {VENDOR_ID:04x}:{PRODUCT_ID:04x} not found"),
            Error::Usb(what, e) => write!(f, "{what}: {e}"),
            Error::Transfer(what, e) => write!(f, "{what}: {e}"),
            Error::MissingEndpoint(a) => write!(f, "endpoint {a:#04x} is missing"),
            Error::EndpointType(a, t) => write!(f, "endpoint {a:#04x} has unusable type {t:?}"),
            Error::BadDescriptor => write!(f, "short device descriptor"),
            Error::NoReady { ignored_messages } => write!(
                f,
                "no HTC READY within {} s ({ignored_messages} other messages)",
                READY_TIMEOUT.as_secs()
            ),
            Error::BadReady => write!(f, "malformed HTC READY"),
            Error::FirmwarePanic(p) => write!(f, "firmware panic: {p}"),
            Error::ResetFailed => write!(f, "adapter did not come back after a reset; replug it"),
            Error::NoReply(what) => write!(f, "no reply to {what}"),
            Error::BadReply(what) => write!(f, "malformed reply to {what}"),
            Error::ServiceRefused { service, status } => {
                write!(
                    f,
                    "firmware refused service {service:#06x}, status {status}"
                )
            }
            Error::WrongChip { srev } => write!(f, "not an AR9271, SREV={srev:#010x}"),
            Error::ResetTimeout(what) => write!(f, "chip reset timed out: {what}"),
            Error::Eeprom(e) => write!(f, "EEPROM: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// An endpoint whose type (bulk or interrupt) is only known at run time.
enum Pipe<Dir: nusb::transfer::EndpointDirection> {
    Bulk(Endpoint<Bulk, Dir>),
    Interrupt(Endpoint<Interrupt, Dir>),
}

macro_rules! on_pipe {
    ($pipe:expr, $ep:ident => $body:expr) => {
        match $pipe {
            Pipe::Bulk($ep) => $body,
            Pipe::Interrupt($ep) => $body,
        }
    };
}

impl<Dir: nusb::transfer::EndpointDirection> Pipe<Dir> {
    fn open(iface: &Interface, address: u8) -> Result<Self, Error> {
        let kind = iface
            .descriptor()
            .and_then(|d| d.endpoints().find(|e| e.address() == address))
            .ok_or(Error::MissingEndpoint(address))?
            .transfer_type();
        let usb = |e| Error::Usb("open endpoint", e);
        match kind {
            TransferType::Bulk => iface.endpoint(address).map(Pipe::Bulk).map_err(usb),
            TransferType::Interrupt => iface.endpoint(address).map(Pipe::Interrupt).map_err(usb),
            other => Err(Error::EndpointType(address, other)),
        }
    }
}

impl Pipe<In> {
    /// Keeps `count` reads of `len` bytes queued.
    fn fill(&mut self, count: usize, len: usize) {
        on_pipe!(self, ep => while ep.pending() < count {
            ep.submit(Buffer::new(len));
        })
    }

    fn wait(&mut self, timeout: Duration) -> Option<Completion> {
        on_pipe!(self, ep => ep.wait_next_complete(timeout))
    }
}

impl Pipe<Out> {
    /// Queues a write behind at most `count` others, and reports how the
    /// earlier ones went.
    fn queue(&mut self, data: &[u8], count: usize) -> Result<(), (usize, TransferError)> {
        on_pipe!(self, ep => {
            while ep.pending() > 0 {
                let full = ep.pending() >= count;
                let timeout = if full { USB_TIMEOUT } else { Duration::ZERO };
                match ep.wait_next_complete(timeout) {
                    Some(done) => done.status.map_err(|e| (done.buffer.len(), e))?,
                    None if full => {
                        ep.cancel_all();
                        return Err((data.len(), TransferError::Cancelled));
                    }
                    None => break,
                }
            }
            ep.submit(data.into());
        });
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), TransferError> {
        on_pipe!(self, ep => ep.transfer_blocking(data.into(), USB_TIMEOUT).status)
    }
}

/// An opened adapter. Dropping it leaves the firmware running; the next open
/// can tell, and `Chip::cold_reset` gets back to the boot ROM.
pub struct Adapter {
    device: Device,
    iface: Interface,
    reg_in: Pipe<In>,
    wlan_in: Pipe<In>,
    reg_out: Pipe<Out>,
    wlan_out: Pipe<Out>,
}

fn find() -> Result<DeviceInfo, Error> {
    nusb::list_devices()
        .wait()
        .map_err(|e| Error::Usb("list devices", e))?
        .find(|d| d.vendor_id() == VENDOR_ID && d.product_id() == PRODUCT_ID)
        .ok_or(Error::NotFound)
}

/// macOS leaves vendor-specific devices unconfigured when no driver matches,
/// and publishes the interfaces shortly after the configuration is set.
/// Claims interface 0, configuring the device first if that is needed.
///
/// macOS leaves a vendor-specific device without a driver unconfigured, and
/// then has no interface to claim. The device itself may still report a
/// configuration, so only the missing interface is a reliable sign.
fn claim(device: &Device) -> Result<Interface, Error> {
    let missing = match device.claim_interface(0).wait() {
        Err(e) if e.kind() == nusb::ErrorKind::NotFound => e,
        result => return result.map_err(|e| Error::Usb("claim interface", e)),
    };
    let value = device
        .configurations()
        .next()
        .map_or(1, |c: ConfigurationDescriptor| c.configuration_value());
    log::info!(
        "no interface, device reports configuration {:?}, selecting {value}",
        device
            .active_configuration()
            .map(|c| c.configuration_value())
            .ok()
    );

    // Selecting the current value again may do nothing, so go through 0 if a
    // plain selection does not help.
    for sequence in [&[value][..], &[0, value]] {
        for &v in sequence {
            match device.set_configuration(v).wait() {
                Ok(()) => log::info!("configuration {v} selected"),
                Err(e) if v == 0 => log::warn!("could not deselect the configuration: {e}"),
                Err(e) => return Err(Error::Usb("set configuration", e)),
            }
        }
        // The interface shows up a moment later.
        let deadline = Instant::now() + INTERFACE_TIMEOUT;
        while Instant::now() < deadline {
            match device.claim_interface(0).wait() {
                Err(e) if e.kind() == nusb::ErrorKind::NotFound => {
                    sleep(Duration::from_millis(50));
                }
                result => return result.map_err(|e| Error::Usb("claim interface", e)),
            }
        }
        log::warn!("still no interface after {sequence:?}");
    }
    Err(Error::Usb("claim interface", missing))
}

impl Adapter {
    /// Opens the adapter in whatever state it is in.
    pub fn open() -> Result<Self, Error> {
        Self::open_with(false)
    }

    fn open_with(reselect: bool) -> Result<Self, Error> {
        let device = find()?
            .open()
            .wait()
            .map_err(|e| Error::Usb("open device", e))?;
        let iface = claim(&device)?;
        // The boot ROM only sets its endpoints up when a configuration or
        // interface is selected, and the OS may not notice that it restarted.
        if reselect && let Err(e) = iface.set_alt_setting(0).wait() {
            log::warn!("could not reselect the interface: {e}");
        }
        let reg_in = Pipe::open(&iface, EP_REG_IN)?;
        let wlan_in = Pipe::open(&iface, EP_WLAN_RX)?;
        let reg_out = Pipe::open(&iface, EP_REG_OUT)?;
        let wlan_out = Pipe::open(&iface, EP_WLAN_TX)?;
        Ok(Adapter {
            device,
            iface,
            reg_in,
            wlan_in,
            reg_out,
            wlan_out,
        })
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Asks the chip itself, not the OS cache, whether firmware is running.
    pub fn firmware_running(&self) -> Result<bool, Error> {
        let descriptor = self
            .iface
            .control_in(
                ControlIn {
                    control_type: ControlType::Standard,
                    recipient: Recipient::Device,
                    request: 0x06, // GET_DESCRIPTOR
                    value: 0x0100, // device descriptor
                    index: 0,
                    length: 18,
                },
                USB_TIMEOUT,
            )
            .wait()
            .map_err(|e| Error::Transfer("read device descriptor", e))?;
        let bcd = descriptor.get(12..14).ok_or(Error::BadDescriptor)?;
        let bcd = u16::from_le_bytes([bcd[0], bcd[1]]);
        log::info!("live bcdDevice {bcd:#06x}");
        Ok(bcd == FW_BCD_DEVICE)
    }

    /// Loads and starts the firmware. The boot ROM must be running.
    pub fn boot(&mut self, image: &[u8]) -> Result<Ready, Error> {
        for (value, data) in firmware::chunks(image) {
            self.vendor_out(firmware::REQ_DOWNLOAD, value, data)
                .map_err(|e| Error::Transfer("download firmware", e))?;
        }
        // Queue the reads first: READY is sent only once.
        self.reg_in.fill(REG_IN_READS, REG_IN_READ_LEN);
        self.vendor_out(firmware::REQ_DOWNLOAD_COMPLETE, firmware::ENTRY_VALUE, &[])
            .map_err(|e| Error::Transfer("start firmware", e))?;
        self.wait_ready()
    }

    fn vendor_out(&self, request: u8, value: u16, data: &[u8]) -> Result<(), TransferError> {
        self.iface
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index: 0,
                    data,
                },
                USB_TIMEOUT,
            )
            .wait()
    }

    fn wait_ready(&mut self) -> Result<Ready, Error> {
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut ignored_messages = 0;
        while let Some((endpoint, payload)) = self.receive(deadline)? {
            let frame = Frame {
                endpoint,
                payload: &payload,
            };
            if let Some(ready) = Ready::from_frame(&frame) {
                return ready.map_err(|_| Error::BadReady);
            }
            ignored_messages += 1;
        }
        Err(Error::NoReady { ignored_messages })
    }

    /// Waits for the boot ROM after `Chip::cold_reset`.
    pub fn reconnect(self) -> Result<Self, Error> {
        drop(self);
        let start = Instant::now();
        loop {
            sleep(RECONNECT_POLL);
            let ms = start.elapsed().as_millis();
            match Adapter::open_with(true).and_then(|a| Ok((a.firmware_running()?, a))) {
                Ok((false, adapter)) => {
                    log::info!("boot ROM back after {ms} ms");
                    return Ok(adapter);
                }
                Ok((true, _)) => log::info!("{ms} ms: firmware still running"),
                Err(e) => log::info!("{ms} ms: {e}"),
            }
            if start.elapsed() >= RECONNECT_TIMEOUT {
                return Err(Error::ResetFailed);
            }
        }
    }
}

impl Transport for Adapter {
    fn send(&mut self, data: &[u8]) -> Result<(), Error> {
        // The firmware does not see the end of a command that fills its last
        // packet (open-ath9k-htc-firmware, `usb_reg_out_patch`).
        assert!(!data.len().is_multiple_of(64), "unsendable command length");
        log::debug!("REG OUT {data:02x?}");
        self.reg_out
            .write(data)
            .map_err(|e| Error::Transfer("write REG OUT", e))
    }

    fn send_data(&mut self, packet: &[u8]) -> Result<(), Error> {
        // Only a short packet ends a transfer.
        let empty = packet.len().is_multiple_of(WLAN_PACKET).then_some(&[][..]);
        for data in [packet].into_iter().chain(empty) {
            self.wlan_out.queue(data, WLAN_WRITES).map_err(|(len, e)| {
                log::error!("writing {len} bytes: {e}");
                Error::Transfer("write WLAN TX", e)
            })?;
        }
        Ok(())
    }

    fn receive_data(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, Error> {
        self.wlan_in.fill(WLAN_READS, WLAN_READ_LEN);
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(done) = self.wlan_in.wait(left) else {
            return Ok(None);
        };
        done.status
            .map_err(|e| Error::Transfer("read WLAN RX", e))?;
        Ok(Some(done.buffer[..done.actual_len].to_vec()))
    }

    fn receive(&mut self, deadline: Instant) -> Result<Option<(u8, Vec<u8>)>, Error> {
        loop {
            self.reg_in.fill(REG_IN_READS, REG_IN_READ_LEN);
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(done) = self.reg_in.wait(left) else {
                return Ok(None);
            };
            done.status.map_err(|e| Error::Transfer("read REG IN", e))?;
            let data = &done.buffer[..done.actual_len];
            log::debug!("REG IN {data:02x?}");
            match htc::parse(data) {
                Ok(Message::Panic(p)) => return Err(Error::FirmwarePanic(p)),
                Ok(Message::Frame(f)) => return Ok(Some((f.endpoint, f.payload.to_vec()))),
                Err(_) => log::warn!("ignoring malformed message {data:02x?}"),
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }
}
