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

//! HTC (host/target communication) framing on the register pipes.
//! HTC fields are big-endian.

use std::fmt;

const HEADER_LEN: usize = 8;
const FLAG_TRAILER: u8 = 0x02;
const MSG_READY: u16 = 0x0001;
pub const MSG_CONNECT_SERVICE: u16 = 0x0002;
pub const MSG_CONNECT_SERVICE_RESPONSE: u16 = 0x0003;
pub const MSG_SETUP_COMPLETE: u16 = 0x0004;
pub const MSG_CONFIG_PIPE: u16 = 0x0005;
pub const MSG_CONFIG_PIPE_RESPONSE: u16 = 0x0006;

/// The target may prefix a message with this after a watchdog reset.
const WATCHDOG_PATTERN: [u8; 4] = [0x00, 0xc6, 0x00, 0x00];
/// Panic reports replace the HTC header and are little-endian.
const PANIC_EXCEPTION: [u8; 4] = 0x3322_1199u32.to_le_bytes();
const PANIC_BAD_ENDPOINT: [u8; 4] = 0x3322_1299u32.to_le_bytes();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Truncated;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panic {
    Exception { cause: u32, pc: u32, bad_vaddr: u32 },
    BadEndpoint(u32),
}

impl fmt::Display for Panic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Panic::Exception {
                cause,
                pc,
                bad_vaddr,
            } => write!(
                f,
                "exception cause={cause:#x} pc={pc:#010x} badvaddr={bad_vaddr:#010x}"
            ),
            Panic::BadEndpoint(id) => write!(f, "bad endpoint id {id:#x}"),
        }
    }
}

/// One message from the REG IN pipe.
#[derive(Debug, PartialEq, Eq)]
pub enum Message<'a> {
    Frame(Frame<'a>),
    Panic(Panic),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub endpoint: u8,
    /// Payload without the HTC header and trailer.
    pub payload: &'a [u8],
}

fn le32(b: &[u8], at: usize) -> Result<u32, Truncated> {
    let bytes = b.get(at..at + 4).ok_or(Truncated)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn be16(b: &[u8], at: usize) -> Result<u16, Truncated> {
    let bytes = b.get(at..at + 2).ok_or(Truncated)?;
    Ok(u16::from_be_bytes(bytes.try_into().unwrap()))
}

pub fn parse(buf: &[u8]) -> Result<Message<'_>, Truncated> {
    if buf.starts_with(&PANIC_EXCEPTION) {
        return Ok(Message::Panic(Panic::Exception {
            cause: le32(buf, 4)?,
            pc: le32(buf, 8)?,
            bad_vaddr: le32(buf, 12)?,
        }));
    }
    if buf.starts_with(&PANIC_BAD_ENDPOINT) {
        return Ok(Message::Panic(Panic::BadEndpoint(le32(buf, 4)?)));
    }

    let buf = buf.strip_prefix(&WATCHDOG_PATTERN).unwrap_or(buf);
    if buf.len() < HEADER_LEN {
        return Err(Truncated);
    }
    let len = be16(buf, 2)? as usize;
    let mut payload = buf.get(HEADER_LEN..HEADER_LEN + len).ok_or(Truncated)?;
    if buf[1] & FLAG_TRAILER != 0 {
        let keep = len.checked_sub(buf[4] as usize).ok_or(Truncated)?;
        payload = &payload[..keep];
    }
    Ok(Message::Frame(Frame {
        endpoint: buf[0],
        payload,
    }))
}

/// Builds a frame for `endpoint`.
pub fn frame(endpoint: u8, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).expect("HTC payload too long");
    let mut out = vec![endpoint, 0];
    out.extend(len.to_be_bytes());
    out.extend([0; 4]);
    out.extend(payload);
    out
}

/// Builds an HTC control message, which always goes to endpoint 0.
pub fn control(msg_id: u16, body: &[u8]) -> Vec<u8> {
    let mut payload = msg_id.to_be_bytes().to_vec();
    payload.extend(body);
    frame(0, &payload)
}

/// Splits an endpoint 0 payload into message id and body.
pub fn control_message(payload: &[u8]) -> Result<(u16, &[u8]), Truncated> {
    Ok((be16(payload, 0)?, &payload[2..]))
}

/// Body of a connect request. Pipes are USB endpoint numbers.
pub fn connect_request(service: u16, down_pipe: u8, up_pipe: u8) -> [u8; 8] {
    let [hi, lo] = service.to_be_bytes();
    [hi, lo, 0, 0, down_pipe, up_pipe, 0, 0]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectResponse {
    pub service: u16,
    /// 0 means success.
    pub status: u8,
    pub endpoint: u8,
}

impl ConnectResponse {
    pub fn parse(body: &[u8]) -> Result<Self, Truncated> {
        Ok(ConnectResponse {
            service: be16(body, 0)?,
            status: *body.get(2).ok_or(Truncated)?,
            endpoint: *body.get(3).ok_or(Truncated)?,
        })
    }
}

/// Sent once by the firmware when it has booted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ready {
    pub credits: u16,
    pub credit_size: u16,
    pub max_endpoints: u8,
}

impl Ready {
    /// Returns `None` if the frame is some other message.
    pub fn from_frame(frame: &Frame<'_>) -> Option<Result<Ready, Truncated>> {
        if frame.endpoint != 0 || be16(frame.payload, 0) != Ok(MSG_READY) {
            return None;
        }
        let p = frame.payload;
        Some((|| {
            Ok(Ready {
                credits: be16(p, 2)?,
                credit_size: be16(p, 4)?,
                max_endpoints: *p.get(6).ok_or(Truncated)?,
            })
        })())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY: [u8; 16] = [
        0, 0, 0, 8, 0, 0, 0, 0, // HTC header
        0, 1, 0, 33, 0x06, 0x40, 22, 0, // READY
    ];

    fn parsed(buf: &[u8]) -> Frame<'_> {
        match parse(buf) {
            Ok(Message::Frame(f)) => f,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn ready() {
        let want = Ready {
            credits: 33,
            credit_size: 1600,
            max_endpoints: 22,
        };
        assert_eq!(Ready::from_frame(&parsed(&READY)), Some(Ok(want)));

        let mut prefixed = WATCHDOG_PATTERN.to_vec();
        prefixed.extend(READY);
        assert_eq!(Ready::from_frame(&parsed(&prefixed)), Some(Ok(want)));
    }

    #[test]
    fn other_messages_are_not_ready() {
        let mut m = READY;
        m[9] = 3;
        assert_eq!(Ready::from_frame(&parsed(&m)), None);
        let mut m = READY;
        m[0] = 1;
        assert_eq!(Ready::from_frame(&parsed(&m)), None);
    }

    #[test]
    fn short_ready_is_an_error() {
        let buf = [0, 0, 0, 4, 0, 0, 0, 0, 0, 1, 0, 33];
        assert_eq!(Ready::from_frame(&parsed(&buf)), Some(Err(Truncated)));
    }

    #[test]
    fn every_truncation_is_rejected() {
        for n in 0..READY.len() {
            assert_eq!(parse(&READY[..n]), Err(Truncated), "len {n}");
        }
    }

    #[test]
    fn trailer_is_stripped() {
        let buf = [1, FLAG_TRAILER, 0, 4, 2, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd];
        assert_eq!(
            parsed(&buf),
            Frame {
                endpoint: 1,
                payload: &[0xaa, 0xbb]
            }
        );
        let mut bad = buf;
        bad[4] = 5;
        assert_eq!(parse(&bad), Err(Truncated));
    }

    #[test]
    fn panics() {
        let buf = [
            0x99, 0x11, 0x22, 0x33, 9, 0, 0, 0, 0, 0x30, 0x90, 0, 4, 0, 0, 0,
        ];
        assert_eq!(
            parse(&buf),
            Ok(Message::Panic(Panic::Exception {
                cause: 9,
                pc: 0x90_3000,
                bad_vaddr: 4
            }))
        );
        assert_eq!(
            parse(&[0x99, 0x12, 0x22, 0x33, 7, 0, 0, 0]),
            Ok(Message::Panic(Panic::BadEndpoint(7)))
        );
    }
}
