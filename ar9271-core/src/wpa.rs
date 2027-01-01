//! WPA2- and WPA3-Personal: the 4-way handshake and group key updates,
//! station side. How WPA3 gets its master key is in `sae`.

use aes_kw::KekAes128;
use hmac::{Hmac, Mac as _};
use sha1::Sha1;

use p256::elliptic_curve::subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::bip::{IntegrityKey, cmac};
use crate::ccmp::{KEY_LEN, Key};
use crate::eeprom::Mac;
use crate::sae;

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

const TYPE_KEY: u8 = 3;
const DESCRIPTOR_RSN: u8 = 2;
const HEADER_LEN: usize = 4;
const FIXED_LEN: usize = HEADER_LEN + 95;
const MIC_AT: usize = 81;

/// RSN element body: CCMP for both ciphers, PSK, no extra capabilities.
pub const RSN_BODY: [u8; 20] = [
    1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 2, 0, 0,
];
/// The same with SAE and protected management frames, as WPA3 requires.
pub const RSN_BODY_SAE: [u8; 20] = [
    1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 8, 0xc0, 0,
];
/// "Hash to element" in the body of the RSN extension element.
pub const DIRECT: u8 = 0x20;

/// Where the master key comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// WPA2: the password itself.
    Psk,
    /// WPA3: an exchange that proves the password.
    Sae,
}

/// Which of them a network offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Methods {
    pub psk: bool,
    pub sae: bool,
}

impl Method {
    pub fn rsn_body(self) -> &'static [u8] {
        match self {
            Method::Psk => &RSN_BODY,
            Method::Sae => &RSN_BODY_SAE,
        }
    }

    /// Key descriptor version: AES key wrap with HMAC-SHA1, or "whatever
    /// the method says".
    fn version(self) -> u16 {
        match self {
            Method::Psk => 2,
            Method::Sae => 0,
        }
    }

    /// Integrity code of a whole EAPOL frame, whose MIC field counts as zero.
    fn code(self, key: &[u8; 16], frame: &[u8]) -> [u8; 16] {
        let parts = [&frame[..MIC_AT], &[0; 16], &frame[MIC_AT + 16..]];
        match self {
            Method::Psk => {
                let mut h = HmacSha1::new_from_slice(key).unwrap();
                parts.iter().for_each(|p| h.update(p));
                h.finalize().into_bytes()[..16].try_into().unwrap()
            }
            Method::Sae => cmac(key, &parts).finalize().into_bytes().into(),
        }
    }
}

/// Why a network cannot be joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    NoRsn,
    GroupCipher,
    PairwiseCipher,
    KeyManagement,
    ManagementProtection,
}

/// Reads an RSN element body from a beacon.
pub fn check_rsn(body: &[u8]) -> Result<Methods, Unsupported> {
    const CCMP: [u8; 4] = [0x00, 0x0f, 0xac, 4];
    const PSK: [u8; 4] = [0x00, 0x0f, 0xac, 2];
    const SAE: [u8; 4] = [0x00, 0x0f, 0xac, 8];
    const BIP: [u8; 4] = [0x00, 0x0f, 0xac, 6];
    const PROTECTION_REQUIRED: u8 = 0x40;
    const PROTECTION_CAPABLE: u8 = 0x80;
    let suite = |at: usize| body.get(at..at + 4);
    let list = |at: usize, size: usize| {
        let count = body.get(at..at + 2)?;
        let count = usize::from(u16::from_le_bytes([count[0], count[1]]));
        let end = at + 2 + size * count;
        Some((body.get(at + 2..end)?, end))
    };
    let has = |list: &[u8], suite: [u8; 4]| list.as_chunks::<4>().0.contains(&suite);
    if suite(2).ok_or(Unsupported::NoRsn)? != CCMP {
        return Err(Unsupported::GroupCipher);
    }
    let (pairwise, at) = list(6, 4).ok_or(Unsupported::PairwiseCipher)?;
    if !has(pairwise, CCMP) {
        return Err(Unsupported::PairwiseCipher);
    }
    let (methods, at) = list(at, 4).ok_or(Unsupported::KeyManagement)?;
    let protection = body.get(at).copied().unwrap_or(0);
    // After the capabilities and a list of earlier keys; BIP if left out.
    let management = list(at + 2, 16).and_then(|(_, at)| suite(at));
    let offered = Methods {
        psk: has(methods, PSK),
        sae: has(methods, SAE),
    };
    let usable = Methods {
        psk: offered.psk && protection & PROTECTION_REQUIRED == 0,
        sae: offered.sae
            && protection & PROTECTION_CAPABLE != 0
            && management.is_none_or(|m| m == BIP),
    };
    match (usable.psk || usable.sae, offered.psk || offered.sae) {
        (true, _) => Ok(usable),
        (false, true) => Err(Unsupported::ManagementProtection),
        (false, false) => Err(Unsupported::KeyManagement),
    }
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
    method: Method,
    master: &[u8; 32],
    (a, b): (Mac, Mac),
    (nonce_a, nonce_b): (&[u8; 32], &[u8; 32]),
) -> PairwiseKeys {
    let mut data = Vec::with_capacity(76);
    data.extend(a.0.min(b.0));
    data.extend(a.0.max(b.0));
    data.extend(nonce_a.min(nonce_b));
    data.extend(nonce_a.max(nonce_b));
    const LABEL: &[u8] = b"Pairwise key expansion";
    let mut out = Zeroizing::new([0; 60]);
    match method {
        Method::Psk => {
            for (i, block) in out.chunks_mut(20).enumerate() {
                let mut h = HmacSha1::new_from_slice(master).unwrap();
                h.update(LABEL);
                h.update(&[0]);
                h.update(&data);
                h.update(&[i as u8]);
                block.copy_from_slice(&h.finalize().into_bytes());
            }
        }
        Method::Sae => out[..48].copy_from_slice(&*sae::kdf::<48>(master, LABEL, &[&data])),
    }
    PairwiseKeys {
        confirmation: out[..16].try_into().unwrap(),
        encryption: out[16..32].try_into().unwrap(),
        temporal: out[32..48].try_into().unwrap(),
    }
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

    fn verify(&self, method: Method, key: &[u8; 16]) -> bool {
        let code = method.code(key, self.frame);
        code.ct_eq(&self.frame[MIC_AT..MIC_AT + 16]).into()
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
    method: Method,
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
    f.extend((info | MIC | method.version()).to_be_bytes());
    f.extend([0, 0]);
    f.extend(replay.to_be_bytes());
    f.extend(nonce);
    // IV, sequence, reserved, MIC.
    f.extend([0; 16 + 8 + 8 + 16]);
    f.extend((data.len() as u16).to_be_bytes());
    f.extend(data);
    let code = method.code(key, &f);
    f[MIC_AT..MIC_AT + 16].copy_from_slice(&code);
    f
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupKey {
    pub id: u8,
    pub key: Key<KEY_LEN>,
    pub sequence: u64,
}

/// What to do after a handshake message, in this order.
pub struct Action {
    /// EAPOL frame to send, before any key is installed.
    pub reply: Vec<u8>,
    pub pairwise: Option<Key<KEY_LEN>>,
    pub group: Option<GroupKey>,
    /// For management frames to everybody.
    pub integrity: Option<IntegrityKey>,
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

/// What the access point beacons about its security: the bodies of the RSN
/// element and its extension.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Announced {
    pub rsn: Vec<u8>,
    pub extension: Option<Vec<u8>>,
}

pub struct Supplicant {
    method: Method,
    /// Whether "hash to element" was used.
    direct: bool,
    master: Key<32>,
    own: Mac,
    bssid: Mac,
    announced: Announced,
    random: fn() -> [u8; 32],
    /// Nonces and keys of a handshake in progress.
    pending: Option<([u8; 32], [u8; 32], PairwiseKeys)>,
    current: Option<PairwiseKeys>,
    replay: Option<u64>,
}

impl Supplicant {
    pub fn new(
        (method, direct): (Method, bool),
        master: Key<32>,
        own: Mac,
        bssid: Mac,
        announced: Announced,
        random: fn() -> [u8; 32],
    ) -> Self {
        Supplicant {
            method,
            direct,
            master,
            own,
            bssid,
            announced,
            random,
            pending: None,
            current: None,
            replay: None,
        }
    }

    pub fn handle(&mut self, frame: &[u8]) -> Result<Action, WpaError> {
        let m = Message::parse(frame).ok_or(WpaError::Malformed)?;
        if m.info & VERSION_MASK != self.method.version()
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
        let keys = derive(
            self.method,
            &self.master,
            (self.own, self.bssid),
            (&m.nonce, &own_nonce),
        );
        // The same as in the association request.
        let body = self.method.rsn_body();
        let mut rsn = vec![48, body.len() as u8];
        rsn.extend(body);
        if self.direct {
            rsn.extend([244, 1, DIRECT]);
        }
        let reply = build(
            self.method,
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
            integrity: None,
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
        if !m.verify(self.method, &keys.confirmation) {
            return Err(WpaError::Integrity);
        }
        let data = m.decrypt(&keys.encryption).ok_or(WpaError::Integrity)?;
        let data = key_data(&data);
        let same = data.rsn == Some(&self.announced.rsn[..])
            && (self.method == Method::Psk
                || data.extension == self.announced.extension.as_deref());
        if !same {
            return Err(WpaError::RsnMismatch);
        }
        let (id, key) = data.group.ok_or(WpaError::NoGroupKey)?;
        self.replay = Some(m.replay);
        let reply = build(
            self.method,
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
            integrity: data.integrity,
        })
    }

    fn group(&mut self, m: &Message, version: u8) -> Result<Action, WpaError> {
        let keys = self.current.as_ref().ok_or(WpaError::Unexpected)?;
        if m.info & SECURE == 0 {
            return Err(WpaError::Unexpected);
        }
        if !m.verify(self.method, &keys.confirmation) {
            return Err(WpaError::Integrity);
        }
        let data = m.decrypt(&keys.encryption).ok_or(WpaError::Integrity)?;
        let data = key_data(&data);
        let (id, key) = data.group.ok_or(WpaError::NoGroupKey)?;
        self.replay = Some(m.replay);
        Ok(Action {
            reply: build(
                self.method,
                version,
                SECURE,
                m.replay,
                &[0; 32],
                &[],
                &keys.confirmation,
            ),
            pairwise: None,
            group: Some(GroupKey {
                id,
                key,
                sequence: m.sequence,
            }),
            integrity: data.integrity,
        })
    }
}

/// What the elements of key data say.
#[derive(Default)]
struct KeyData<'a> {
    rsn: Option<&'a [u8]>,
    extension: Option<&'a [u8]>,
    group: Option<(u8, Key<KEY_LEN>)>,
    integrity: Option<IntegrityKey>,
}

fn key_data(mut data: &[u8]) -> KeyData<'_> {
    let mut out = KeyData::default();
    while let [id, len, tail @ ..] = data {
        let Some((body, next)) = tail.split_at_checked(usize::from(*len)) else {
            break;
        };
        data = next;
        match (id, body) {
            (48, _) if out.rsn.is_none() => out.rsn = Some(body),
            (244, _) if out.extension.is_none() => out.extension = Some(body),
            (0xdd, [0x00, 0x0f, 0xac, 1, id, _, key @ ..]) => {
                let key = <[u8; KEY_LEN]>::try_from(key).ok();
                out.group = key.map(|key| (id & 3, key.into()));
            }
            (0xdd, [0x00, 0x0f, 0xac, 9, id, 0, rest @ ..]) if matches!(id, 4 | 5) => {
                if let Some((n, key)) = rest.split_first_chunk::<6>()
                    && let Ok(key) = <[u8; KEY_LEN]>::try_from(key)
                {
                    let last = u64::from_le_bytes([n[0], n[1], n[2], n[3], n[4], n[5], 0, 0]);
                    out.integrity = Some(IntegrityKey::new(key.into(), u16::from(*id), last));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const AP: Mac = Mac([2, 0, 0, 0, 0, 2]);
    const STA: Mac = Mac([2, 0, 0, 0, 0, 1]);

    /// Key for management frames, used seven times before.
    pub(crate) const INTEGRITY: [u8; 16] = [6; 16];

    /// The access point's side, for tests.
    pub(crate) struct Authenticator {
        method: Method,
        /// Body of the station's RSN extension element.
        pub direct: bool,
        master: [u8; 32],
        ap: Mac,
        sta: Mac,
        pub nonce: [u8; 32],
        keys: Option<PairwiseKeys>,
        pub replay: u64,
    }

    impl Authenticator {
        pub(crate) fn new(method: Method, master: [u8; 32], ap: Mac, sta: Mac) -> Self {
            Authenticator {
                method,
                direct: false,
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
            let mut f = build(
                self.method,
                2,
                info,
                self.replay,
                &self.nonce,
                &[],
                &[0; 16],
            );
            f[5..7].copy_from_slice(&(info | self.method.version()).to_be_bytes());
            f[MIC_AT..MIC_AT + 16].fill(0);
            f
        }

        /// Checks message 2 and returns the temporal key.
        /// Whether message 2 answers the last message 1.
        pub(crate) fn expects(&self, frame: &[u8]) -> bool {
            let m = Message::parse(frame).unwrap();
            let nonces = (&self.nonce, &m.nonce);
            let keys = derive(self.method, &self.master, (self.ap, self.sta), nonces);
            m.replay == self.replay && m.verify(self.method, &keys.confirmation)
        }

        pub(crate) fn second(&mut self, frame: &[u8]) -> [u8; 16] {
            let m = Message::parse(frame).unwrap();
            assert_eq!(m.info, PAIRWISE | MIC | self.method.version());
            assert_eq!(m.replay, self.replay);
            assert_eq!(m.data[2..22], *self.method.rsn_body());
            let extension: &[u8] = if self.direct { &[244, 1, DIRECT] } else { &[] };
            assert_eq!(m.data[22..], *extension);
            let keys = derive(
                self.method,
                &self.master,
                (self.ap, self.sta),
                (&self.nonce, &m.nonce),
            );
            assert!(m.verify(self.method, &keys.confirmation));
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
                self.method,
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
            if self.direct {
                data.extend([244, 1, DIRECT]);
            }
            if self.method == Method::Sae {
                data.extend([0xdd, 28, 0x00, 0x0f, 0xac, 9, 4, 0]);
                data.extend([7, 0, 0, 0, 0, 0]);
                data.extend(INTEGRITY);
            }
            self.keyed(PAIRWISE | INSTALL, self.nonce, data)
        }

        pub(crate) fn group(&mut self, id: u8, key: [u8; 16]) -> Vec<u8> {
            self.keyed(0, [0; 32], Self::group_element(id, key))
        }

        pub(crate) fn confirm(&self, frame: &[u8], pairwise: bool) {
            let m = Message::parse(frame).unwrap();
            let kind = if pairwise { PAIRWISE } else { 0 };
            assert_eq!(m.info, kind | MIC | SECURE | self.method.version());
            assert_eq!(m.replay, self.replay);
            assert!(m.verify(self.method, &self.keys.as_ref().unwrap().confirmation));
        }
    }

    fn pair() -> (Supplicant, Authenticator) {
        pair_with(Method::Psk)
    }

    fn pair_with(method: Method) -> (Supplicant, Authenticator) {
        let master = master_key(b"password", b"IEEE");
        let announced = Announced {
            rsn: method.rsn_body().to_vec(),
            extension: None,
        };
        let sta = Supplicant::new((method, false), master.clone(), STA, AP, announced, || {
            [0x55; 32]
        });
        (sta, Authenticator::new(method, *master, AP, STA))
    }

    /// Values computed independently with Python's hashlib and hmac.
    #[test]
    fn key_derivation() {
        let master = master_key(b"password", b"IEEE");
        assert_eq!(
            master[..8],
            [0xf4, 0x2c, 0x6f, 0xc5, 0x2d, 0xf0, 0xeb, 0xef]
        );
        let k = derive(Method::Psk, &master, (STA, AP), (&[0xaa; 32], &[0x55; 32]));
        assert_eq!(k.confirmation[..4], [0xe4, 0x10, 0x17, 0x95]);
        assert_eq!(k.encryption[..4], [0x3a, 0x68, 0xdc, 0xf9]);
        assert_eq!(k.temporal[..4], [0x8c, 0x04, 0xc5, 0x99]);
        let nonces = (&[0xaa; 32], &[0x55; 32]);
        let k = derive(Method::Sae, &[3; 32], (STA, AP), nonces);
        assert_eq!(k.confirmation[..4], [0xac, 0xc5, 0xdd, 0xba]);
        assert_eq!(k.encryption[..4], [0x98, 0xc6, 0x1e, 0x3c]);
        assert_eq!(k.temporal[..4], [0x5d, 0xf9, 0x9a, 0x0d]);
    }

    #[test]
    fn handshake_and_group_update() {
        let (mut sta, mut ap) = pair();
        let first = ap.first();
        let second = sta.handle(&first).unwrap();
        assert_eq!(second.pairwise, None);
        assert_eq!(sta.handle(&first).unwrap().reply, second.reply);
        let temporal = ap.second(&second.reply);

        let third = ap.third(&RSN_BODY, 1, [9; 16]);
        let done = sta.handle(&third).unwrap();
        assert_eq!(done.pairwise, Some(temporal.into()));
        assert_eq!(done.group.as_ref().unwrap().key[..], [9; 16]);
        ap.confirm(&done.reply, true);
        assert_eq!(sta.handle(&third).err(), Some(WpaError::Replay));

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
        assert_eq!(sta.handle(&downgrade).err(), Some(WpaError::RsnMismatch));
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
        let psk = (Method::Psk, false);
        let mut wrong = Supplicant::new(psk, [1; 32].into(), STA, AP, Announced::default(), || {
            [0x55; 32]
        });
        let reply = wrong.handle(&first).unwrap().reply;
        let m = Message::parse(&reply).unwrap();
        assert!(!m.verify(Method::Psk, &ap.keys.as_ref().unwrap().confirmation));
    }

    #[test]
    fn handshake_of_wpa3() {
        let (mut sta, mut ap) = pair_with(Method::Sae);
        let second = sta.handle(&ap.first()).unwrap();
        let temporal = ap.second(&second.reply);
        // The other method's descriptor is refused.
        let (mut old, _) = pair();
        assert_eq!(old.handle(&ap.first()).err(), Some(WpaError::Unexpected));

        // The extension element was not in the beacon, or is missing.
        ap.direct = true;
        let third = ap.third(&RSN_BODY_SAE, 1, [9; 16]);
        assert_eq!(sta.handle(&third).err(), Some(WpaError::RsnMismatch));
        ap.direct = false;
        sta.announced.extension = Some(vec![DIRECT]);
        let third = ap.third(&RSN_BODY_SAE, 1, [9; 16]);
        assert_eq!(sta.handle(&third).err(), Some(WpaError::RsnMismatch));
        sta.announced.extension = None;

        let third = ap.third(&RSN_BODY_SAE, 1, [9; 16]);
        for at in 0..third.len() {
            let mut bad = third.clone();
            bad[at] ^= 4;
            assert!(sta.handle(&bad).is_err(), "byte {at}");
        }
        let done = sta.handle(&third).unwrap();
        ap.confirm(&done.reply, true);
        assert_eq!(done.pairwise, Some(temporal.into()));
        assert!(done.integrity.unwrap().same_key(&INTEGRITY));
    }

    #[test]
    fn network_requirements() {
        let only = |sae: bool| Methods { psk: !sae, sae };
        assert_eq!(check_rsn(&RSN_BODY), Ok(only(false)));
        assert_eq!(check_rsn(&RSN_BODY_SAE), Ok(only(true)));
        // Both, with the management cipher spelled out.
        let mut both = RSN_BODY[..12].to_vec();
        both.extend([2, 0, 0, 0x0f, 0xac, 2, 0, 0x0f, 0xac, 8, 0x80, 0]);
        let offered = Methods {
            psk: true,
            sae: true,
        };
        assert_eq!(check_rsn(&both), Ok(offered));
        both.extend([0, 0, 0, 0x0f, 0xac, 6]);
        assert_eq!(check_rsn(&both), Ok(offered));
        *both.last_mut().unwrap() = 11;
        assert_eq!(check_rsn(&both), Ok(only(false)));
        let with = |at: usize, v: u8| {
            let mut b = RSN_BODY;
            b[at] = v;
            check_rsn(&b)
        };
        assert_eq!(with(5, 2), Err(Unsupported::GroupCipher));
        assert_eq!(with(11, 2), Err(Unsupported::PairwiseCipher));
        assert_eq!(with(17, 1), Err(Unsupported::KeyManagement));
        assert_eq!(with(17, 8), Err(Unsupported::ManagementProtection));
        assert_eq!(with(18, 0x80), Ok(only(false)));
        assert_eq!(with(18, 0xc0), Err(Unsupported::ManagementProtection));
        for len in 0..18 {
            assert!(check_rsn(&RSN_BODY[..len]).is_err());
        }
    }
}
