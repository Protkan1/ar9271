//! WPA3-Personal: simultaneous authentication of equals (SAE, "dragonfly")
//! with group 19, station side. IEEE 802.11-2020, 12.4.
//!
//! Unlike with WPA2, whoever records this exchange cannot try passwords on
//! the recording. Each guess needs a new exchange with the access point.

use hmac::{Hmac, Mac as _};
use p256::elliptic_curve::PrimeField;
use p256::elliptic_curve::bigint::{Encoding, NonZero, U256};
use p256::elliptic_curve::generic_array::GenericArray;
use p256::elliptic_curve::group::Group;
use p256::elliptic_curve::hash2curve::{FromOkm, GroupDigest, MapToCurve};
use p256::elliptic_curve::point::DecompressPoint;
use p256::elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use p256::elliptic_curve::subtle::{Choice, ConditionallySelectable, ConstantTimeEq};
use p256::{AffinePoint, EncodedPoint, NistP256, ProjectivePoint, Scalar};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::ccmp::Key;
use crate::eeprom::Mac;

type HmacSha256 = Hmac<Sha256>;

/// NIST P-256, the only one that every WPA3 device must have.
pub const GROUP: u16 = 19;
const PRIME: U256 =
    U256::from_be_hex("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");
const ORDER: U256 =
    U256::from_be_hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
/// Always this many, so that the time tells nothing about the password. The
/// chance that none of them fits is 1 in 2^40.
const ROUNDS: u8 = 40;
pub(crate) const COMMIT_LEN: usize = 32 + 64;

fn hmac(key: &[u8], parts: &[&[u8]]) -> Zeroizing<[u8; 32]> {
    let mut h = HmacSha256::new_from_slice(key).unwrap();
    for part in parts {
        h.update(part);
    }
    Zeroizing::new(h.finalize().into_bytes().into())
}

/// KDF-SHA256 of IEEE 802.11-2020, 12.7.1.7.2.
pub(crate) fn kdf<const N: usize>(
    key: &[u8],
    label: &[u8],
    context: &[&[u8]],
) -> Zeroizing<[u8; N]> {
    let mut out = Zeroizing::new([0; N]);
    let bits = ((N * 8) as u16).to_le_bytes();
    let context = Zeroizing::new(context.concat());
    for (i, block) in out.chunks_mut(32).enumerate() {
        let i = (i as u16 + 1).to_le_bytes();
        block.copy_from_slice(&hmac(key, &[&i, label, &context, &bits])[..block.len()]);
    }
    out
}

/// Both addresses, the higher one first.
fn addresses(a: Mac, b: Mac) -> [u8; 12] {
    let mut out = [0; 12];
    out[..6].copy_from_slice(&a.0.max(b.0));
    out[6..].copy_from_slice(&a.0.min(b.0));
    out
}

/// A password for one network name, as the point that "hash to element"
/// derives from it. It is as good as the password for this network.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordPoint(ProjectivePoint);

impl PasswordPoint {
    pub fn new(ssid: &[u8], password: &[u8]) -> Self {
        Self::with_identifier(ssid, password, b"")
    }

    fn with_identifier(ssid: &[u8], password: &[u8], identifier: &[u8]) -> Self {
        let seed = hmac(ssid, &[password, identifier]);
        let point = |label: &[u8]| {
            // HKDF-Expand to 48 bytes.
            let first = hmac(&*seed, &[label, &[1]]);
            let second = hmac(&*seed, &[&*first, label, &[2]]);
            let mut okm = GenericArray::default();
            okm[..32].copy_from_slice(&*first);
            okm[32..].copy_from_slice(&second[..16]);
            let u = <NistP256 as GroupDigest>::FieldElement::from_okm(&okm);
            okm.zeroize();
            u.map_to_curve()
        };
        PasswordPoint(point(b"SAE Hash to Element u1 P1") + point(b"SAE Hash to Element u2 P2"))
    }

    fn element(&self, own: Mac, peer: Mac) -> ProjectivePoint {
        let value = U256::from_be_slice(&*hmac(&[0; 32], &[&addresses(own, peer)]));
        let below_order = NonZero::new(ORDER.wrapping_sub(&U256::ONE)).unwrap();
        let value = value.rem(&below_order).wrapping_add(&U256::ONE);
        self.0 * scalar(&value.to_be_bytes()).unwrap()
    }
}

impl Drop for PasswordPoint {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// A password for one network name.
#[derive(Clone, PartialEq, Eq)]
pub struct Password {
    text: Zeroizing<Vec<u8>>,
    point: PasswordPoint,
}

impl Password {
    pub fn new(ssid: &[u8], text: &[u8]) -> Self {
        Password {
            text: Zeroizing::new(text.to_vec()),
            point: PasswordPoint::new(ssid, text),
        }
    }

    pub fn text(&self) -> &[u8] {
        &self.text
    }

    /// Begins an exchange, with "hash to element" if the network has it.
    pub fn start(
        &self,
        direct: bool,
        own: Mac,
        peer: Mac,
        random: fn() -> [u8; 32],
    ) -> Option<Exchange> {
        match direct {
            true => Some(Exchange::direct(&self.point, own, peer, random)),
            false => Exchange::hunting(&self.text, own, peer, random),
        }
    }
}

/// The older way to turn a password into a point, "hunting and pecking".
fn hunt(password: &[u8], own: Mac, peer: Mac) -> Option<ProjectivePoint> {
    let addresses = addresses(own, peer);
    let mut found = Choice::from(0);
    let mut element = AffinePoint::IDENTITY;
    for counter in 1..=ROUNDS {
        let seed = hmac(&addresses, &[password, &[counter]]);
        let x = kdf::<32>(&*seed, b"SAE Hunting and Pecking", &[&PRIME.to_be_bytes()]);
        // Not below the prime once in 2^32 times; then there is no point.
        let point = AffinePoint::decompress((&*x).into(), Choice::from(seed[31] & 1));
        let candidate = AffinePoint::conditional_select(
            &AffinePoint::IDENTITY,
            &point.unwrap_or(AffinePoint::IDENTITY),
            point.is_some(),
        );
        element.conditional_assign(&candidate, point.is_some() & !found);
        found |= point.is_some();
    }
    bool::from(found).then(|| element.into())
}

fn scalar(bytes: &[u8]) -> Option<Scalar> {
    Scalar::from_repr(*GenericArray::from_slice(bytes)).into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaeError {
    /// No answer to this can be right, or it was made to find something out.
    Malformed,
    /// The access point does not know the password, or we do not.
    WrongPassword,
}

/// Scalar and element, as they go over the air.
pub(crate) type Commit = [u8; COMMIT_LEN];

/// An exchange that has only just begun.
pub struct Exchange {
    element: ProjectivePoint,
    random: Scalar,
    scalar: Scalar,
    commit: Commit,
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.element.zeroize();
        self.random.zeroize();
    }
}

impl Exchange {
    /// With "hash to element", which networks announce.
    pub fn direct(password: &PasswordPoint, own: Mac, peer: Mac, random: fn() -> [u8; 32]) -> Self {
        Self::random(password.element(own, peer), random)
    }

    /// The older way. `None` is as good as impossible.
    pub fn hunting(password: &[u8], own: Mac, peer: Mac, random: fn() -> [u8; 32]) -> Option<Self> {
        Some(Self::random(hunt(password, own, peer)?, random))
    }

    fn random(element: ProjectivePoint, random: fn() -> [u8; 32]) -> Self {
        // One attempt in 2^32 fails.
        let number = || loop {
            let bytes = Zeroizing::new(random());
            if let Some(s) = scalar(&*bytes).filter(|s| *s != Scalar::ZERO && *s != Scalar::ONE) {
                return s;
            }
        };
        loop {
            if let Some(exchange) = Self::new(element, number(), number()) {
                return exchange;
            }
        }
    }

    fn new(element: ProjectivePoint, random: Scalar, mut mask: Scalar) -> Option<Self> {
        let sum = random + mask;
        let masked = encode(&-(element * mask));
        mask.zeroize();
        if sum == Scalar::ZERO || sum == Scalar::ONE {
            return None;
        }
        let mut commit = [0; COMMIT_LEN];
        commit[..32].copy_from_slice(&sum.to_repr());
        commit[32..].copy_from_slice(&masked?);
        Some(Exchange {
            element,
            random,
            scalar: sum,
            commit,
        })
    }

    /// What to send, after the group number.
    pub fn commit(&self) -> &Commit {
        &self.commit
    }

    /// Takes the access point's commit, without the group number.
    pub fn answer(&self, theirs: &[u8]) -> Result<Shared, SaeError> {
        let theirs: Commit = theirs.try_into().map_err(|_| SaeError::Malformed)?;
        // Our own message coming back would authenticate us with ourselves.
        if theirs[..32] == self.commit[..32] || theirs[32..] == self.commit[32..] {
            return Err(SaeError::Malformed);
        }
        let their_scalar = scalar(&theirs[..32])
            .filter(|s| *s != Scalar::ZERO && *s != Scalar::ONE)
            .ok_or(SaeError::Malformed)?;
        // Only points on the curve.
        let point = EncodedPoint::from_untagged_bytes(GenericArray::from_slice(&theirs[32..]));
        let point: Option<ProjectivePoint> = ProjectivePoint::from_encoded_point(&point).into();
        let point = point.ok_or(SaeError::Malformed)?;

        let mut secret = (self.element * their_scalar + point) * self.random;
        let x = encode(&secret).map(Zeroizing::new);
        secret.zeroize();
        let x = x.ok_or(SaeError::Malformed)?;
        let seed = hmac(&[0; 32], &[&x[..32]]);
        let sum = (self.scalar + their_scalar).to_repr();
        let keys = kdf::<64>(&*seed, b"SAE KCK and PMK", &[&sum]);
        Ok(Shared {
            confirmation: keys[..32].try_into().unwrap(),
            master: <[u8; 32]>::try_from(&keys[32..]).unwrap().into(),
            ours: self.commit,
            theirs,
        })
    }
}

/// Coordinates of a point, unless it is the one at infinity.
fn encode(point: &ProjectivePoint) -> Option<[u8; 64]> {
    if bool::from(point.is_identity()) {
        return None;
    }
    let encoded = point.to_affine().to_encoded_point(false);
    encoded.as_bytes()[1..].try_into().ok()
}

/// Both commits are there. Nothing here may be used before `verify`.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Shared {
    confirmation: [u8; 32],
    master: Key<32>,
    #[zeroize(skip)]
    ours: Commit,
    #[zeroize(skip)]
    theirs: Commit,
}

impl Shared {
    fn code(&self, counter: [u8; 2], from: &Commit, to: &Commit) -> [u8; 32] {
        *hmac(&self.confirmation, &[&counter, from, to])
    }

    /// Body of our confirm message.
    pub fn confirm(&self, counter: u16) -> [u8; 34] {
        let counter = counter.to_le_bytes();
        let mut out = [0; 34];
        out[..2].copy_from_slice(&counter);
        out[2..].copy_from_slice(&self.code(counter, &self.ours, &self.theirs));
        out
    }

    /// Checks the access point's confirm message, which only somebody who
    /// knows the password can make, and gives the master key.
    pub fn verify(&self, body: &[u8]) -> Result<Key<32>, SaeError> {
        let (counter, code) = body
            .split_first_chunk::<2>()
            .filter(|(_, code)| code.len() == 32)
            .ok_or(SaeError::Malformed)?;
        let right = self.code(*counter, &self.theirs, &self.ours);
        match bool::from(right[..].ct_eq(code)) {
            true => Ok(self.master.clone()),
            false => Err(SaeError::WrongPassword),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Mac = Mac([0x4d, 0x3f, 0x2f, 0xff, 0xe3, 0x87]);
    const B: Mac = Mac([0xa5, 0xd8, 0xaa, 0x95, 0x8e, 0x3c]);

    fn hex<const N: usize>(text: &str) -> [u8; N] {
        let digits: Vec<u8> = text
            .bytes()
            .filter_map(|b| (b as char).to_digit(16).map(|d| d as u8))
            .collect();
        let bytes: Vec<u8> = digits.chunks(2).map(|d| d[0] << 4 | d[1]).collect();
        bytes.try_into().unwrap()
    }

    fn random() -> [u8; 32] {
        let mut out = [0; 32];
        getrandom::fill(&mut out).unwrap();
        out
    }

    /// IEEE 802.11-2020, J.10.
    #[test]
    fn standard_vector() {
        let element = hunt(b"mekmitasdigoat", A, B).unwrap();
        let number = |text| scalar(&hex::<32>(text)).unwrap();
        let exchange = Exchange::new(
            element,
            number("992465fd3daa3c60aa6565b7f62a2a7f2e12dd12f198faf4fbed89d7ff1ace94"),
            number("9507a90f777a044d6a0830b91ea3d5dd70bece44e1acffb86983b5e1bf9fb322"),
        )
        .unwrap();
        let ours: Commit = hex(concat!(
            "2e2c0f0db52440ad146d96711 4ce005ce1eab0aa2c2e5c2871b774f6c2575c65",
            "d5ad9e00829707aa36ba8b859738fc961d08243505f47c035376d7ac4bc8d7b9",
            "5083bf43827d0fc31ed778dd3671fd21a46d1091d64b6f9a1e1272621325dbe1"
        ));
        assert_eq!(*exchange.commit(), ours);
        let theirs: Commit = hex(concat!(
            "591b96f3397fb945100848e7b550543b6720d88337ee93fc49fd6df7e08b5223",
            "e71b9bb048d3873f20556953a96c91536fd8ee6ca9b4a68a148b056a909be03e",
            "83ae208f60f8ef5537858074db06687032399862999b511e0a1552a5fea317c2"
        ));
        let shared = exchange.answer(&theirs).unwrap();
        let kck = hex("1e733f6d9bd532562873043388 31b09a39406d121017073a5c30db36f36cb81a");
        assert_eq!(shared.confirmation, kck);
        let pmk: [u8; 32] = hex("4e4dfab1a2dd8ac1a91790f953faaa452ae5c6873ab75b63605ba663f8a7fe59");
        assert_eq!(*shared.master, pmk);
    }

    /// IEEE 802.11-2020, J.10, hash to element.
    #[test]
    fn standard_point() {
        let point = PasswordPoint::with_identifier(b"byteme", b"mekmitasdigoat", b"psk4internet");
        let (a, b) = (
            Mac([0x00, 0x09, 0x5b, 0x66, 0xec, 0x1e]),
            Mac([0x00, 0x0b, 0x6b, 0xd9, 0x02, 0x46]),
        );
        let want = hex(concat!(
            "c93049b9e64000f848201649e999f2b5c22dea69b5632c9df4d633b8aa1f6c1e",
            "73634e94b53d82e7383a8d258199d9dc1a5ee8269d060382ccbf33e614ff59a0"
        ));
        assert_eq!(encode(&point.element(a, b)), Some(want));
        assert_eq!(encode(&point.element(b, a)), Some(want));
    }

    #[test]
    fn both_sides_agree() {
        let point = |password: &[u8]| PasswordPoint::new(b"net", password);
        let right = point(b"right password");
        for old in [false, true] {
            let start = |password: &[u8], own, peer| match old {
                true => Exchange::hunting(password, own, peer, random).unwrap(),
                false => Exchange::direct(&point(password), own, peer, random),
            };
            let (a, b) = (
                start(b"right password", A, B),
                start(b"right password", B, A),
            );
            let (at_a, at_b) = (a.answer(b.commit()).unwrap(), b.answer(a.commit()).unwrap());
            let key = at_a.verify(&at_b.confirm(1)).unwrap();
            assert!(key == at_b.verify(&at_a.confirm(7)).unwrap());
            // Not our own message, and not a changed one.
            assert!(at_a.verify(&at_a.confirm(1)).is_err());
            let mut changed = at_b.confirm(1);
            changed[0] ^= 1;
            assert!(at_a.verify(&changed) == Err(SaeError::WrongPassword));
            assert!(at_a.verify(&changed[..33]) == Err(SaeError::Malformed));

            let wrong = start(b"wrong password", B, A);
            let at_wrong = wrong.answer(a.commit()).unwrap();
            let at_a = a.answer(wrong.commit()).unwrap();
            assert!(at_a.verify(&at_wrong.confirm(1)) == Err(SaeError::WrongPassword));
        }
        assert!(
            right == point(b"right password")
                && right != PasswordPoint::new(b"other", b"right password")
        );
    }

    #[test]
    fn bad_commits_are_refused() {
        let password = PasswordPoint::new(b"net", b"password");
        let ours = Exchange::direct(&password, A, B, random);
        let good = *Exchange::direct(&password, B, A, random).commit();
        assert!(ours.answer(&good).is_ok());
        let refused = |change: &dyn Fn(&mut Commit)| {
            let mut bad = good;
            change(&mut bad);
            matches!(ours.answer(&bad), Err(SaeError::Malformed))
        };
        assert!(refused(&|c| c[..32].fill(0)));
        assert!(refused(&|c| {
            c[..32].fill(0);
            c[31] = 1;
        }));
        assert!(refused(&|c| c[..32].copy_from_slice(&ORDER.to_be_bytes())));
        assert!(refused(&|c| c[..32].fill(0xff)));
        // Not on the curve, the origin, not below the prime.
        assert!(refused(&|c| c[95] ^= 1));
        assert!(refused(&|c| c[32..].fill(0)));
        assert!(refused(&|c| c[32..64].copy_from_slice(&PRIME.to_be_bytes())));
        assert!(refused(&|c| *c = *ours.commit()));
        assert!(refused(&|c| c[32..].copy_from_slice(&ours.commit()[32..])));
        assert!(ours.answer(&good[..95]).is_err());
        assert!(ours.answer(&[]).is_err());
        // A point that cancels the password leaves nothing secret.
        let s = Scalar::from(5u64);
        let cancel = encode(&-(ours.element * s)).unwrap();
        assert!(refused(&|c| {
            c[..32].copy_from_slice(&s.to_repr());
            c[32..].copy_from_slice(&cancel);
        }));
    }
}
