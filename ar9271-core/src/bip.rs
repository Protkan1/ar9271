//! BIP: proves that management frames for everybody come from somebody in
//! the network. They are not encrypted.

use aes::Aes128;
use cmac::{Cmac, Mac as _};

use crate::ccmp::{KEY_LEN, Key};

const HEADER_LEN: usize = 24;
/// Element at the end: key id, packet number, code.
const ELEMENT: [u8; 2] = [76, 16];
const ELEMENT_LEN: usize = 18;
const CODE_LEN: usize = 8;

pub(crate) fn cmac(key: &[u8; KEY_LEN], parts: &[&[u8]]) -> Cmac<Aes128> {
    let mut c = Cmac::new(key.into());
    for part in parts {
        c.update(part);
    }
    c
}

fn code(key: &[u8; KEY_LEN], frame: &[u8]) -> Cmac<Aes128> {
    let control = [frame[0], frame[1] & !0x38];
    let covered = &frame[HEADER_LEN..frame.len() - CODE_LEN];
    cmac(key, &[&control, &frame[4..22], covered, &[0; CODE_LEN]])
}

pub struct IntegrityKey {
    key: Key<KEY_LEN>,
    id: u16,
    last: u64,
}

impl IntegrityKey {
    /// `sequence` is the last packet number already used with this key.
    pub fn new(key: Key<KEY_LEN>, id: u16, sequence: u64) -> Self {
        IntegrityKey {
            key,
            id,
            last: sequence,
        }
    }

    pub fn key(&self) -> &[u8; KEY_LEN] {
        &self.key
    }

    pub fn same_key(&self, key: &[u8; KEY_LEN]) -> bool {
        *self.key == *key
    }

    /// Body of a genuine frame that did not come before.
    pub fn open<'a>(&mut self, frame: &'a [u8]) -> Option<&'a [u8]> {
        let end = frame.len().checked_sub(ELEMENT_LEN)?;
        let body = frame.get(HEADER_LEN..end)?;
        let [i, l, k0, k1, n @ ..] = &frame[end..] else {
            return None;
        };
        if [*i, *l] != ELEMENT || u16::from_le_bytes([*k0, *k1]) != self.id {
            return None;
        }
        let number = u64::from_le_bytes([n[0], n[1], n[2], n[3], n[4], n[5], 0, 0]);
        if number <= self.last {
            return None;
        }
        code(&self.key, frame).verify_truncated_left(&n[6..]).ok()?;
        self.last = number;
        Some(body)
    }
}

/// The access point's side, for tests.
#[cfg(test)]
pub(crate) fn protect(key: &[u8; KEY_LEN], id: u16, number: u64, frame: &[u8]) -> Vec<u8> {
    let mut out = frame.to_vec();
    out.extend(ELEMENT);
    out.extend(id.to_le_bytes());
    out.extend(&number.to_le_bytes()[..6]);
    out.extend([0; CODE_LEN]);
    let code = code(key, &out).finalize().into_bytes();
    let at = out.len() - CODE_LEN;
    out[at..].copy_from_slice(&code[..CODE_LEN]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Input of IEEE 802.11-2012, M.9.1; the code from Python's
    /// `cryptography`.
    #[test]
    fn broadcast_goodbye() {
        let key = [
            0x4e, 0xa9, 0x54, 0x3e, 0x09, 0xcf, 0x2b, 0x1e, 0xca, 0x66, 0xff, 0xc5, 0x8b, 0xde,
            0xcb, 0xcf,
        ];
        let mut frame = vec![0xc0, 0, 0, 0];
        frame.extend([0xff; 6]);
        frame.extend([2, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 9, 0, 2, 0]);
        let sealed = protect(&key, 4, 4, &frame);
        assert_eq!(
            sealed[36..],
            [0x48, 0xdf, 0xbf, 0xa7, 0xb8, 0x27, 0x88, 0x72]
        );
        let with = |last| IntegrityKey::new(key.into(), 4, last);
        let mut k = with(3);
        assert_eq!(k.open(&sealed), Some(&[2, 0][..]));
        assert_eq!(k.open(&sealed), None);
        for at in (0..sealed.len()).filter(|at| ![2, 3, 22, 23].contains(at)) {
            let mut bad = sealed.clone();
            bad[at] ^= 1;
            assert_eq!(with(3).open(&bad), None, "byte {at}");
        }
        for len in 0..sealed.len() {
            assert_eq!(with(3).open(&sealed[..len]), None);
        }
    }
}
