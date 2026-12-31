//! WPA2-Personal: the 4-way handshake and group key updates, station side.

use aes_kw::KekAes128;
use hmac::{Hmac, Mac as _};
use sha1::Sha1;

use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::ccmp::{KEY_LEN, Key};
use crate::eeprom::Mac;

type HmacSha1 = Hmac<Sha1>;

pub const ETHERTYPE_EAPOL: u16 = 0x888e;

const PAIRWISE: u16 = 1 << 3;
const INSTALL: u16 = 1 << 6;
const ACK: u16 = 1 << 7;
const MIC: u16 = 1 << 8;
const SECURE: u16 = 1 << 9;
const ERROR: u16 = 1 << 10;
const REQUEST: u16 = 1 << 11;
const ENCRYPTED: u16 = 1 << 12;
const VERSION_MASK: u16 = 7;
/// HMAC-SHA1 for integrity and AES key wrap.
const VERSION_AES: u16 = 2;

const TYPE_KEY: u8 = 3;
const DESCRIPTOR_RSN: u8 = 2;
const HEADER_LEN: usize = 4;
const FIXED_LEN: usize = HEADER_LEN + 95;
const MIC_AT: usize = 81;

/// RSN element body: CCMP for both ciphers, PSK, no extra capabilities.
pub const RSN_BODY: [u8; 20] = [
    1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 2, 0, 0,
];

/// Why a network cannot be joined with WPA2-Personal and CCMP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    NoRsn,
    GroupCipher,
    PairwiseCipher,
    KeyManagement,
    ManagementProtection,
}

/// Checks an RSN element body from a beacon.
pub fn check_rsn(body: &[u8]) -> Result<(), Unsupported> {
    let suite = |at: usize| body.get(at..at + 4);
    let list = |at: usize| {
        let count = body.get(at..at + 2)?;
        let count = usize::from(u16::from_le_bytes([count[0], count[1]]));
        let end = at + 2 + 4 * count;
        Some((body.get(at + 2..end)?, end))
    };
    let has = |list: &[u8], suite: [u8; 4]| list.as_chunks::<4>().0.contains(&suite);
    if suite(2).ok_or(Unsupported::NoRsn)? != [0x00, 0x0f, 0xac, 4] {
        return Err(Unsupported::GroupCipher);
    }
    let (pairwise, at) = list(6).ok_or(Unsupported::PairwiseCipher)?;
    if !has(pairwise, [0x00, 0x0f, 0xac, 4]) {
        return Err(Unsupported::PairwiseCipher);
    }
    let (akms, at) = list(at).ok_or(Unsupported::KeyManagement)?;
    if !has(akms, [0x00, 0x0f, 0xac, 2]) {
        return Err(Unsupported::KeyManagement);
    }
    // Management frame protection required.
    if body.get(at).is_some_and(|c| c & 0x40 != 0) {
        return Err(Unsupported::ManagementProtection);
    }
    Ok(())
}

/// Pairwise master key from a passphrase.
pub fn master_key(passphrase: &[u8], ssid: &[u8]) -> Key<32> {
    let mut key = Key::default();
    pbkdf2::pbkdf2_hmac::<Sha1>(passphrase, ssid, 4096, &mut *key);
    key
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
struct PairwiseKeys {
    confirmation: [u8; 16],
    encryption: [u8; 16],
    temporal: [u8; KEY_LEN],
}

fn derive(
    master: &[u8; 32],
    (a, b): (Mac, Mac),
    (nonce_a, nonce_b): (&[u8; 32], &[u8; 32]),
) -> PairwiseKeys {
    let mut data = Vec::with_capacity(76);
    data.extend(a.0.min(b.0));
    data.extend(a.0.max(b.0));
    data.extend(nonce_a.min(nonce_b));
    data.extend(nonce_a.max(nonce_b));
    let mut out = Zeroizing::new([0; 60]);
    for (i, block) in out.chunks_mut(20).enumerate() {
        let mut h = HmacSha1::new_from_slice(master).unwrap();
        h.update(b"Pairwise key expansion\0");
        h.update(&data);
        h.update(&[i as u8]);
        block.copy_from_slice(&h.finalize().into_bytes());
    }
    PairwiseKeys {
        confirmation: out[..16].try_into().unwrap(),
        encryption: out[16..32].try_into().unwrap(),
        temporal: out[32..48].try_into().unwrap(),
    }
}

/// Integrity code of a whole EAPOL frame, whose MIC field counts as zero.
fn integrity(key: &[u8; 16], frame: &[u8]) -> HmacSha1 {
    let mut h = HmacSha1::new_from_slice(key).unwrap();
    h.update(&frame[..MIC_AT]);
    h.update(&[0; 16]);
    h.update(&frame[MIC_AT + 16..]);
    h
}

struct Message<'a> {
    /// The frame without anything after its declared length.
    frame: &'a [u8],
    info: u16,
    replay: u64,
    nonce: [u8; 32],
    sequence: u64,
    data: &'a [u8],
}

impl<'a> Message<'a> {
    fn parse(frame: &'a [u8]) -> Option<Self> {
        let be16 = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]);
        if frame.len() < FIXED_LEN || frame[1] != TYPE_KEY || frame[4] != DESCRIPTOR_RSN {
            return None;
        }
        let frame = frame.get(..HEADER_LEN + usize::from(be16(2)))?;
        if frame.len() < FIXED_LEN {
            return None;
        }
        let data = frame.get(FIXED_LEN..FIXED_LEN + usize::from(be16(97)))?;
        let mut sequence = [0; 8];
        sequence[..6].copy_from_slice(&frame[65..71]);
        Some(Message {
            frame,
            info: be16(5),
            replay: u64::from_be_bytes(frame[9..17].try_into().unwrap()),
            nonce: frame[17..49].try_into().unwrap(),
            sequence: u64::from_le_bytes(sequence),
            data,
        })
    }

    fn verify(&self, key: &[u8; 16]) -> bool {
        integrity(key, self.frame)
            .verify_truncated_left(&self.frame[MIC_AT..MIC_AT + 16])
            .is_ok()
    }

    /// Unwraps the key data.
    fn decrypt(&self, key: &[u8; 16]) -> Option<Zeroizing<Vec<u8>>> {
        if self.info & ENCRYPTED == 0 {
            return None;
        }
        let mut out = Zeroizing::new(vec![0; self.data.len().checked_sub(8)?]);
        KekAes128::from(*key).unwrap(self.data, &mut out).ok()?;
        Some(out)
    }
}

fn build(
    version: u8,
    info: u16,
    replay: u64,
    nonce: &[u8; 32],
    data: &[u8],
    key: &[u8; 16],
) -> Vec<u8> {
    let mut f = vec![version, TYPE_KEY];
    f.extend(((95 + data.len()) as u16).to_be_bytes());
    f.push(DESCRIPTOR_RSN);
    f.extend((info | MIC | VERSION_AES).to_be_bytes());
    f.extend([0, 0]);
    f.extend(replay.to_be_bytes());
    f.extend(nonce);
    // IV, sequence, reserved, MIC.
    f.extend([0; 16 + 8 + 8 + 16]);
    f.extend((data.len() as u16).to_be_bytes());
    f.extend(data);
    let mic = integrity(key, &f).finalize().into_bytes();
    f[MIC_AT..MIC_AT + 16].copy_from_slice(&mic[..16]);
    f
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupKey {
    pub id: u8,
    pub key: Key<KEY_LEN>,
    pub sequence: u64,
}

/// What to do after a handshake message, in this order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    /// EAPOL frame to send, before any key is installed.
    pub reply: Vec<u8>,
    pub pairwise: Option<Key<KEY_LEN>>,
    pub group: Option<GroupKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WpaError {
    Malformed,
    Unexpected,
    Replay,
    Integrity,
    /// The access point announces other security than it beacons.
    RsnMismatch,
    NoGroupKey,
}

pub struct Supplicant {
    master: Key<32>,
    own: Mac,
    bssid: Mac,
    /// RSN element body from the beacon.
    beacon_rsn: Vec<u8>,
    random: fn() -> [u8; 32],
    /// Nonces and keys of a handshake in progress.
    pending: Option<([u8; 32], [u8; 32], PairwiseKeys)>,
    current: Option<PairwiseKeys>,
    replay: Option<u64>,
}

impl Supplicant {
    pub fn new(
        master: Key<32>,
        own: Mac,
        bssid: Mac,
        beacon_rsn: Vec<u8>,
        random: fn() -> [u8; 32],
    ) -> Self {
        Supplicant {
            master,
            own,
            bssid,
            beacon_rsn,
            random,
            pending: None,
            current: None,
            replay: None,
        }
    }

    pub fn handle(&mut self, frame: &[u8]) -> Result<Action, WpaError> {
        let m = Message::parse(frame).ok_or(WpaError::Malformed)?;
        if m.info & VERSION_MASK != VERSION_AES
            || m.info & ACK == 0
            || m.info & (ERROR | REQUEST) != 0
        {
            return Err(WpaError::Unexpected);
        }
        // Later messages are authenticated; the counter must grow.
        if self.replay.is_some_and(|last| m.replay <= last) {
            return Err(WpaError::Replay);
        }
        match (m.info & PAIRWISE != 0, m.info & MIC != 0) {
            (true, false) => Ok(self.first(&m, frame[0])),
            (true, true) => self.third(&m, frame[0]),
            (false, true) => self.group(&m, frame[0]),
            (false, false) => Err(WpaError::Unexpected),
        }
    }

    fn first(&mut self, m: &Message, version: u8) -> Action {
        // A repeated message 1 must get the same answer.
        let own_nonce = match &self.pending {
            Some((theirs, ours, _)) if *theirs == m.nonce => *ours,
            _ => (self.random)(),
        };
        let keys = derive(&self.master, (self.own, self.bssid), (&m.nonce, &own_nonce));
        let mut rsn = vec![48, RSN_BODY.len() as u8];
        rsn.extend(RSN_BODY);
        let reply = build(
            version,
            PAIRWISE,
            m.replay,
            &own_nonce,
            &rsn,
            &keys.confirmation,
        );
        self.pending = Some((m.nonce, own_nonce, keys));
        Action {
            reply,
            pairwise: None,
            group: None,
        }
    }

    fn third(&mut self, m: &Message, version: u8) -> Result<Action, WpaError> {
        if m.info & (INSTALL | SECURE) != INSTALL | SECURE {
            return Err(WpaError::Unexpected);
        }
        let (their_nonce, _, keys) = self.pending.as_ref().ok_or(WpaError::Unexpected)?;
        if *their_nonce != m.nonce {
            return Err(WpaError::Unexpected);
        }
        if !m.verify(&keys.confirmation) {
            return Err(WpaError::Integrity);
        }
        let data = m.decrypt(&keys.encryption).ok_or(WpaError::Integrity)?;
        let (rsn, group) = key_data(&data);
        if rsn != Some(&self.beacon_rsn[..]) {
            return Err(WpaError::RsnMismatch);
        }
        let (id, key) = group.ok_or(WpaError::NoGroupKey)?;
        self.replay = Some(m.replay);
        let reply = build(
            version,
            PAIRWISE | SECURE,
            m.replay,
            &[0; 32],
            &[],
            &keys.confirmation,
        );
        // Installing a key again would reset its packet numbers (KRACK).
        let new = self
            .current
            .as_ref()
            .is_none_or(|c| c.temporal != keys.temporal);
        let temporal = Key::from(keys.temporal);
        if new {
            self.current = Some(keys.clone());
        }
        Ok(Action {
            reply,
            pairwise: new.then_some(temporal),
            group: Some(GroupKey {
                id,
                key,
                sequence: m.sequence,
            }),
        })
    }

    fn group(&mut self, m: &Message, version: u8) -> Result<Action, WpaError> {
        let keys = self.current.as_ref().ok_or(WpaError::Unexpected)?;
        if m.info & SECURE == 0 {
            return Err(WpaError::Unexpected);
        }
        if !m.verify(&keys.confirmation) {
            return Err(WpaError::Integrity);
        }
        let data = m.decrypt(&keys.encryption).ok_or(WpaError::Integrity)?;
        let (id, key) = key_data(&data).1.ok_or(WpaError::NoGroupKey)?;
        self.replay = Some(m.replay);
        Ok(Action {
            reply: build(version, SECURE, m.replay, &[0; 32], &[], &keys.confirmation),
            pairwise: None,
            group: Some(GroupKey {
                id,
                key,
                sequence: m.sequence,
            }),
        })
    }
}

type IdentifiedKey = (u8, Key<KEY_LEN>);

/// RSN element body and group key among the elements of key data.
fn key_data(mut data: &[u8]) -> (Option<&[u8]>, Option<IdentifiedKey>) {
    let (mut rsn, mut group) = (None, None);
    while let [id, len, tail @ ..] = data {
        let Some((body, next)) = tail.split_at_checked(usize::from(*len)) else {
            break;
        };
        data = next;
        match (id, body) {
            (48, _) if rsn.is_none() => rsn = Some(body),
            (0xdd, [0x00, 0x0f, 0xac, 1, id, _, key @ ..]) => {
                let key = <[u8; KEY_LEN]>::try_from(key).ok();
                group = key.map(|key| (id & 3, key.into()));
            }
            _ => {}
        }
    }
    (rsn, group)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const AP: Mac = Mac([2, 0, 0, 0, 0, 2]);
    const STA: Mac = Mac([2, 0, 0, 0, 0, 1]);

    /// The access point's side, for tests.
    pub(crate) struct Authenticator {
        master: [u8; 32],
        ap: Mac,
        sta: Mac,
        pub nonce: [u8; 32],
        keys: Option<PairwiseKeys>,
        pub replay: u64,
    }

    impl Authenticator {
        pub(crate) fn new(master: [u8; 32], ap: Mac, sta: Mac) -> Self {
            Authenticator {
                master,
                ap,
                sta,
                nonce: [0xaa; 32],
                keys: None,
                replay: 0,
            }
        }

        pub(crate) fn first(&mut self) -> Vec<u8> {
            self.replay += 1;
            let info = PAIRWISE | ACK;
            let mut f = build(2, info, self.replay, &self.nonce, &[], &[0; 16]);
            f[5..7].copy_from_slice(&(info | VERSION_AES).to_be_bytes());
            f[MIC_AT..MIC_AT + 16].fill(0);
            f
        }

        /// Checks message 2 and returns the temporal key.
        pub(crate) fn second(&mut self, frame: &[u8]) -> [u8; 16] {
            let m = Message::parse(frame).unwrap();
            assert_eq!(m.info, PAIRWISE | MIC | VERSION_AES);
            assert_eq!(m.replay, self.replay);
            assert_eq!(m.data[2..], RSN_BODY);
            let keys = derive(&self.master, (self.ap, self.sta), (&self.nonce, &m.nonce));
            assert!(m.verify(&keys.confirmation));
            let temporal = keys.temporal;
            self.keys = Some(keys);
            temporal
        }

        fn keyed(&mut self, info: u16, nonce: [u8; 32], mut data: Vec<u8>) -> Vec<u8> {
            self.replay += 1;
            let keys = self.keys.as_ref().unwrap();
            if !data.len().is_multiple_of(8) {
                data.push(0xdd);
                data.resize(data.len().next_multiple_of(8), 0);
            }
            let mut wrapped = vec![0; data.len() + 8];
            KekAes128::from(keys.encryption)
                .wrap(&data, &mut wrapped)
                .unwrap();
            build(
                2,
                info | ACK | SECURE | ENCRYPTED,
                self.replay,
                &nonce,
                &wrapped,
                &keys.confirmation,
            )
        }

        fn group_element(id: u8, key: [u8; 16]) -> Vec<u8> {
            let mut e = vec![0xdd, 22, 0x00, 0x0f, 0xac, 1, id, 0];
            e.extend(key);
            e
        }

        pub(crate) fn third(&mut self, rsn: &[u8], id: u8, group: [u8; 16]) -> Vec<u8> {
            let mut data = vec![48, rsn.len() as u8];
            data.extend(rsn);
            data.extend(Self::group_element(id, group));
            self.keyed(PAIRWISE | INSTALL, self.nonce, data)
        }

        pub(crate) fn group(&mut self, id: u8, key: [u8; 16]) -> Vec<u8> {
            self.keyed(0, [0; 32], Self::group_element(id, key))
        }

        pub(crate) fn confirm(&self, frame: &[u8], pairwise: bool) {
            let m = Message::parse(frame).unwrap();
            let kind = if pairwise { PAIRWISE } else { 0 };
            assert_eq!(m.info, kind | MIC | SECURE | VERSION_AES);
            assert_eq!(m.replay, self.replay);
            assert!(m.verify(&self.keys.as_ref().unwrap().confirmation));
        }
    }

    fn pair() -> (Supplicant, Authenticator) {
        let master = master_key(b"password", b"IEEE");
        (
            Supplicant::new(master.clone(), STA, AP, RSN_BODY.to_vec(), || [0x55; 32]),
            Authenticator::new(*master, AP, STA),
        )
    }

    /// Values computed independently with Python's hashlib and hmac.
    #[test]
    fn key_derivation() {
        let master = master_key(b"password", b"IEEE");
        assert_eq!(
            master[..8],
            [0xf4, 0x2c, 0x6f, 0xc5, 0x2d, 0xf0, 0xeb, 0xef]
        );
        let k = derive(&master, (STA, AP), (&[0xaa; 32], &[0x55; 32]));
        assert_eq!(k.confirmation[..4], [0xe4, 0x10, 0x17, 0x95]);
        assert_eq!(k.encryption[..4], [0x3a, 0x68, 0xdc, 0xf9]);
        assert_eq!(k.temporal[..4], [0x8c, 0x04, 0xc5, 0x99]);
    }

    #[test]
    fn handshake_and_group_update() {
        let (mut sta, mut ap) = pair();
        let first = ap.first();
        let second = sta.handle(&first).unwrap();
        assert_eq!(second.pairwise, None);
        assert_eq!(sta.handle(&first).unwrap(), second);
        let temporal = ap.second(&second.reply);

        let third = ap.third(&RSN_BODY, 1, [9; 16]);
        let done = sta.handle(&third).unwrap();
        assert_eq!(done.pairwise, Some(temporal.into()));
        assert_eq!(done.group.as_ref().unwrap().key[..], [9; 16]);
        ap.confirm(&done.reply, true);
        assert_eq!(sta.handle(&third), Err(WpaError::Replay));

        // A new message 3 is answered, but installs nothing twice.
        let again = ap.third(&RSN_BODY, 1, [9; 16]);
        let done = sta.handle(&again).unwrap();
        ap.confirm(&done.reply, true);
        assert_eq!(done.pairwise, None);

        let update = ap.group(2, [8; 16]);
        let done = sta.handle(&update).unwrap();
        ap.confirm(&done.reply, false);
        assert_eq!((done.pairwise, done.group.unwrap().id), (None, 2));
    }

    #[test]
    fn attacks_are_rejected() {
        let (mut sta, mut ap) = pair();
        let first = ap.first();
        let second = sta.handle(&first).unwrap();
        ap.second(&second.reply);
        let mut other_rsn = RSN_BODY;
        other_rsn[18] = 1;
        let downgrade = ap.third(&other_rsn, 1, [9; 16]);
        assert_eq!(sta.handle(&downgrade), Err(WpaError::RsnMismatch));
        let third = ap.third(&RSN_BODY, 1, [9; 16]);
        for at in 0..third.len() {
            let mut bad = third.clone();
            bad[at] ^= 4;
            assert!(sta.handle(&bad).is_err(), "byte {at}");
        }
        for len in 0..third.len() {
            assert!(sta.handle(&third[..len]).is_err());
        }
        assert!(sta.handle(&third).is_ok());

        // A wrong password shows as a bad MIC on message 2.
        let mut wrong = Supplicant::new([1; 32].into(), STA, AP, vec![], || [0x55; 32]);
        let reply = wrong.handle(&first).unwrap().reply;
        let m = Message::parse(&reply).unwrap();
        assert!(!m.verify(&ap.keys.as_ref().unwrap().confirmation));
    }

    #[test]
    fn network_requirements() {
        assert_eq!(check_rsn(&RSN_BODY), Ok(()));
        let with = |at: usize, v: u8| {
            let mut b = RSN_BODY;
            b[at] = v;
            check_rsn(&b)
        };
        assert_eq!(with(5, 2), Err(Unsupported::GroupCipher));
        assert_eq!(with(11, 2), Err(Unsupported::PairwiseCipher));
        assert_eq!(with(17, 8), Err(Unsupported::KeyManagement));
        assert_eq!(with(18, 0x80), Ok(()));
        assert_eq!(with(18, 0xc0), Err(Unsupported::ManagementProtection));
        for len in 0..18 {
            assert!(check_rsn(&RSN_BODY[..len]).is_err());
        }
    }
}
