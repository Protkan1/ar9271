//! CCMP (AES-CCM) protection of data frames, done in software.

use aes::Aes128;
use ccm::aead::{AeadInPlace, KeyInit};
use ccm::consts::{U8, U13};
use zeroize::Zeroizing;

type Cipher = ccm::Ccm<Aes128, U8, U13>;

/// Wiped from memory when it is no longer needed.
pub type Key<const N: usize> = Zeroizing<[u8; N]>;

pub const KEY_LEN: usize = 16;
const HEADER_LEN: usize = 8;
const MIC_LEN: usize = 8;
/// What `TxKey::protect` adds to a frame.
pub const OVERHEAD: usize = HEADER_LEN + MIC_LEN;
const EXTENDED_IV: u8 = 0x20;
const PN_MAX: u64 = (1 << 48) - 1;

/// Number of `RxKey`'s counter for management frames.
const MANAGEMENT: usize = 16;

fn is_management(header: &[u8]) -> bool {
    header[0] & 0x0c == 0
}

fn has_quality(header: &[u8]) -> bool {
    header[0] & 0x8c == 0x88
}

/// Length of a data or management frame's 802.11 header.
pub fn header_len(frame: &[u8]) -> Option<usize> {
    let [_, fc1, ..] = *frame else { return None };
    let four_addresses = if fc1 & 0x03 == 0x03 { 6 } else { 0 };
    let qos = if has_quality(frame) { 2 } else { 0 };
    let len = 24 + four_addresses + qos;
    (frame.len() >= len).then_some(len)
}

pub fn tid(header: &[u8]) -> u8 {
    if has_quality(header) {
        header[header.len() - 2] & 0x0f
    } else {
        0
    }
}

fn nonce(header: &[u8], pn: u64) -> [u8; 13] {
    let mut n = [0; 13];
    n[0] = if is_management(header) {
        0x10
    } else {
        tid(header)
    };
    n[1..7].copy_from_slice(&header[10..16]);
    n[7..].copy_from_slice(&pn.to_be_bytes()[2..]);
    n
}

/// The header with everything masked that may change on the way.
fn additional_data(header: &[u8]) -> Vec<u8> {
    let mut a = header.to_vec();
    if !is_management(header) {
        a[0] &= !0x70;
    }
    a[1] = a[1] & !0x38 | 0x40;
    a.drain(2..4);
    a[20] &= 0x0f;
    a[21] = 0;
    if has_quality(header) {
        let at = a.len() - 2;
        a[at] &= 0x0f;
        a[at + 1] = 0;
    }
    a
}

fn cipher(key: &[u8; KEY_LEN]) -> Cipher {
    Cipher::new(key.into())
}

pub struct TxKey {
    key: Key<KEY_LEN>,
    id: u8,
    pn: u64,
}

impl TxKey {
    pub fn new(key: Key<KEY_LEN>, id: u8) -> Self {
        TxKey { key, id, pn: 0 }
    }

    /// Protects a frame, or gives `None` once every packet number is used.
    pub fn protect(&mut self, header: &[u8], body: &[u8]) -> Option<Vec<u8>> {
        if self.pn >= PN_MAX {
            return None;
        }
        self.pn += 1;
        let p = self.pn.to_le_bytes();
        let mut out = header.to_vec();
        out[1] |= 0x40;
        out.extend([
            p[0],
            p[1],
            0,
            EXTENDED_IV | self.id << 6,
            p[2],
            p[3],
            p[4],
            p[5],
        ]);
        let start = out.len();
        out.extend(body);
        let mic = cipher(&self.key)
            .encrypt_in_place_detached(
                &nonce(header, self.pn).into(),
                &additional_data(header),
                &mut out[start..],
            )
            .ok()?;
        out.extend(mic);
        Some(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcmpError {
    Malformed,
    Replay,
    Integrity,
}

/// Key id of a protected frame.
pub fn key_id(frame: &[u8], header_len: usize) -> Option<u8> {
    let iv = *frame.get(header_len + 3)?;
    (iv & EXTENDED_IV != 0).then_some(iv >> 6)
}

pub struct RxKey {
    key: Key<KEY_LEN>,
    /// Highest packet number accepted, per TID, then in management frames.
    last: [u64; MANAGEMENT + 1],
    first: u64,
    highest: u64,
    opened: u64,
}

impl RxKey {
    /// `sequence` is the last packet number already used with this key.
    pub fn new(key: Key<KEY_LEN>, sequence: u64) -> Self {
        RxKey {
            key,
            last: [sequence; MANAGEMENT + 1],
            first: sequence,
            highest: sequence,
            opened: 0,
        }
    }

    /// Frames that were sent and have not come. Those of another TID may
    /// still come late.
    pub fn lost(&self) -> u64 {
        (self.highest - self.first).saturating_sub(self.opened)
    }

    pub fn same_key(&self, key: &[u8; KEY_LEN]) -> bool {
        *self.key == *key
    }

    /// Whether `open` would accept a frame. Changes nothing.
    pub fn is_genuine(&self, frame: &[u8], header_len: usize) -> bool {
        self.decrypt(frame, header_len).is_ok()
    }

    /// Opens a protected frame and returns its body.
    pub fn open(&mut self, frame: &[u8], header_len: usize) -> Result<Vec<u8>, CcmpError> {
        let (counter, pn, body) = self.decrypt(frame, header_len)?;
        self.last[counter] = pn;
        self.highest = self.highest.max(pn);
        self.opened += 1;
        Ok(body)
    }

    /// Counter, packet number and body of a frame that is not repeated.
    fn decrypt(&self, frame: &[u8], header_len: usize) -> Result<(usize, u64, Vec<u8>), CcmpError> {
        let (header, rest) = frame
            .split_at_checked(header_len)
            .ok_or(CcmpError::Malformed)?;
        if rest.len() < HEADER_LEN + MIC_LEN || rest[3] & EXTENDED_IV == 0 {
            return Err(CcmpError::Malformed);
        }
        let pn = u64::from_le_bytes([rest[0], rest[1], rest[4], rest[5], rest[6], rest[7], 0, 0]);
        let counter = if is_management(header) {
            MANAGEMENT
        } else {
            usize::from(tid(header))
        };
        if pn <= self.last[counter] {
            return Err(CcmpError::Replay);
        }
        let (body, mic) = rest[HEADER_LEN..].split_at(rest.len() - HEADER_LEN - MIC_LEN);
        let mut body = body.to_vec();
        cipher(&self.key)
            .decrypt_in_place_detached(
                &nonce(header, pn).into(),
                &additional_data(header),
                &mut body,
                mic.into(),
            )
            .map_err(|_| CcmpError::Integrity)?;
        Ok((counter, pn, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Test vector of IEEE 802.11, annex on CCMP.
    #[test]
    fn standard_vector() {
        let key: [u8; 16] = hex("c97c1f67ce371185514a8a19f2bdd52f").try_into().unwrap();
        let header = hex("0848c32c0fd2e128a57c5030f1844408abaea5b8fcba8033");
        let plain = hex("f8ba1a55d02f85ae967bb62fb6cda8eb7e78a050");
        let mut tx = TxKey::new(key.into(), 0);
        tx.pn = 0xb503_9776_e70c - 1;
        let sealed = tx.protect(&header, &plain).unwrap();
        assert_eq!(
            sealed[24..],
            hex("0ce70020769703b5 f3d0a2fe9a3dbf2342a643e43246e80c3c04d019 7845ce0b16f97623")
        );
        let mut rx = RxKey::new(key.into(), 0);
        assert_eq!(rx.open(&sealed, 24).unwrap(), plain);
        assert_eq!(rx.open(&sealed, 24), Err(CcmpError::Replay));
    }

    /// Input of IEEE 802.11-2012, M.9.2; the result from Python's
    /// `cryptography`.
    #[test]
    fn management_frame() {
        let key: [u8; 16] = hex("66ed21042f9f26d7115706e40414cf2e").try_into().unwrap();
        let header = hex("c00000000200000001000200000000000200000000006000");
        let sealed = TxKey::new(key.into(), 0).protect(&header, &[2, 0]).unwrap();
        assert_eq!(sealed[1], 0x40);
        assert_eq!(sealed[32..], hex("1d07cafd0409bb8bafef"));
        let mut rx = RxKey::new(key.into(), 0);
        assert_eq!(rx.open(&sealed, 24).unwrap(), [2, 0]);
        assert_eq!(rx.open(&sealed, 24), Err(CcmpError::Replay));
        // Another kind of frame with the same content.
        for kind in [0xa0, 0xd0, 0x08, 0x88] {
            let mut bad = sealed.clone();
            bad[0] = kind;
            assert!(RxKey::new(key.into(), 0).open(&bad, 24).is_err());
        }
    }

    #[test]
    fn skipped_numbers_are_counted() {
        let mut header = [0; 24];
        header[..2].copy_from_slice(&[0x08, 0x42]);
        let mut tx = TxKey::new([1; 16].into(), 0);
        let mut rx = RxKey::new([1; 16].into(), 0);
        for i in 1..=10 {
            let sealed = tx.protect(&header, b"x").unwrap();
            if ![3, 4, 8].contains(&i) {
                rx.open(&sealed, 24).unwrap();
            }
        }
        assert_eq!(rx.lost(), 3);

        // Another TID overtakes, which is no loss.
        header[0] = 0x88;
        let mut qos = header.to_vec();
        qos.extend([5, 0]);
        let slow = tx.protect(&header.map(|b| b & !0x80), b"x").unwrap();
        let fast = tx.protect(&qos, b"x").unwrap();
        rx.open(&fast, 26).unwrap();
        assert_eq!(rx.lost(), 4);
        rx.open(&slow, 24).unwrap();
        assert_eq!(rx.lost(), 3);
    }

    #[test]
    fn tampering_is_rejected() {
        let mut header = vec![0x88, 0x42, 0, 0];
        header.extend(1..=18u8);
        header.extend([0x50, 0x01, 0x05, 0x00]);
        assert_eq!(header_len(&header), Some(26));
        let sealed = TxKey::new([7; 16].into(), 0)
            .protect(&header, b"hello")
            .unwrap();
        for at in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[at] ^= 1;
            let opened = RxKey::new([7; 16].into(), 0).open(&bad, 26);
            // Duration, and the key id and reserved bits of the CCMP header,
            // are not covered; neither is the sequence number.
            let uncovered = [2, 3, 23, 25, 28, 29].contains(&at);
            assert_eq!(opened.is_ok(), uncovered, "byte {at}");
        }
        for len in 0..sealed.len() {
            assert!(
                RxKey::new([7; 16].into(), 0)
                    .open(&sealed[..len], 26)
                    .is_err()
            );
        }
    }
}
