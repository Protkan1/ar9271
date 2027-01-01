//! Networks and what opens them.

use std::ops::RangeInclusive;

use ar9271_core::ccmp::Key;
use ar9271_core::rx::Beacon;
use ar9271_core::sae::Password;
use ar9271_core::station::{self, Access};
use ar9271_core::wpa;
use zeroize::Zeroizing;

use crate::connect::{accept_open, ask_password};

pub const MAX_SSID: usize = 32;
const KEY_LEN: usize = 32;
pub const PASSWORD_LEN: RangeInclusive<usize> = 8..=63;
const OPEN: u8 = 0;
const WITH_KEY: u8 = 1;
const WITH_PASSWORD: u8 = 2;
/// WPA2, with the password that the key comes from.
const WITH_OLD_PASSWORD: u8 = 3;

/// What opens a network. The later ones are safer, and never give way to an
/// earlier one of the same name.
#[derive(Clone, PartialEq, Eq)]
pub enum Lock {
    Open,
    /// The key that the password and the name make. The password itself is
    /// only there to be shown to the user, who may want it for another
    /// device. Versions before 0.8 did not keep it.
    Wpa2(Key<KEY_LEN>, Option<Zeroizing<Vec<u8>>>),
    /// WPA3 needs the password itself. WPA2 is not used with it, even if the
    /// network has both, since that would let somebody guess the password.
    Wpa3(Zeroizing<Vec<u8>>),
}

impl Lock {
    pub fn new(wpa3: bool, password: &str, ssid: &[u8]) -> Self {
        match wpa3 {
            true => Lock::Wpa3(Zeroizing::new(password.as_bytes().to_vec())),
            false => Lock::Wpa2(
                wpa::master_key(password.as_bytes(), ssid),
                Some(Zeroizing::new(password.as_bytes().to_vec())),
            ),
        }
    }

    pub fn password(&self) -> Option<&[u8]> {
        match self {
            Lock::Open | Lock::Wpa2(_, None) => None,
            Lock::Wpa2(_, Some(password)) | Lock::Wpa3(password) => Some(password),
        }
    }

    /// Whether both open the same network; one may not know the password.
    pub fn same_key(&self, other: &Lock) -> bool {
        match (self, other) {
            (Lock::Wpa2(a, _), Lock::Wpa2(b, _)) => a == b,
            _ => self == other,
        }
    }

    pub fn strength(&self) -> u8 {
        match self {
            Lock::Open => 0,
            Lock::Wpa2(..) => 1,
            Lock::Wpa3(_) => 2,
        }
    }

    pub fn is_weaker_than(&self, other: &Lock) -> bool {
        self.strength() < other.strength()
    }

    pub fn name(&self) -> &'static str {
        match self {
            Lock::Open => "ŞİFRESİZ",
            Lock::Wpa2(..) => "WPA2",
            Lock::Wpa3(_) => "WPA3",
        }
    }

    pub fn fits(&self, kind: Kinds) -> bool {
        match self {
            Lock::Open => kind.open,
            Lock::Wpa2(..) => kind.wpa2,
            Lock::Wpa3(_) => kind.wpa3,
        }
    }
}

/// How a network can be joined.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Kinds {
    /// Without encryption.
    pub open: bool,
    pub wpa2: bool,
    pub wpa3: bool,
}

impl From<&Beacon> for Kinds {
    fn from(beacon: &Beacon) -> Self {
        let usable = station::check(beacon).ok();
        Kinds {
            open: beacon.is_open(),
            wpa2: usable.is_some_and(|m| m.psk),
            wpa3: usable.is_some_and(|m| m.sae),
        }
    }
}

/// A network and what opens it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret {
    pub lock: Lock,
    pub ssid: Vec<u8>,
}

/// What the driver has to know about a network to find it. It gets the key
/// of one network only, once that is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    strength: u8,
    ssid: Vec<u8>,
}

impl Wanted {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let (&strength, ssid) = data.split_first()?;
        (strength <= 2 && (1..=MAX_SSID).contains(&ssid.len())).then(|| Wanted {
            strength,
            ssid: ssid.to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        [&[self.strength], &self.ssid[..]].concat()
    }

    /// A heard network with this name that also has the same kind of
    /// security. Anyone can use the name.
    pub fn matches(&self, beacon: &Beacon) -> bool {
        let kinds = Kinds::from(beacon);
        beacon.ssid == self.ssid
            && match self.strength {
                0 => kinds.open,
                1 => kinds.wpa2,
                _ => kinds.wpa3,
            }
    }
}

impl Secret {
    pub fn wanted(&self) -> Wanted {
        Wanted {
            strength: self.lock.strength(),
            ssid: self.ssid.clone(),
        }
    }

    pub fn parse(data: &[u8]) -> Option<Self> {
        let (lock, ssid) = match data.split_first()? {
            (&OPEN, ssid) => (Lock::Open, ssid),
            (&WITH_KEY, rest) => {
                let (key, ssid) = rest.split_first_chunk::<KEY_LEN>()?;
                (Lock::Wpa2((*key).into(), None), ssid)
            }
            (kind @ (&WITH_PASSWORD | &WITH_OLD_PASSWORD), rest) => {
                let (len, rest) = rest.split_first()?;
                let (password, ssid) = rest.split_at_checked(usize::from(*len))?;
                if !PASSWORD_LEN.contains(&password.len()) {
                    return None;
                }
                let text = std::str::from_utf8(password).ok()?;
                (Lock::new(*kind == WITH_PASSWORD, text, ssid), ssid)
            }
            _ => return None,
        };
        (1..=MAX_SSID).contains(&ssid.len()).then(|| Secret {
            lock,
            ssid: ssid.to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        match &self.lock {
            Lock::Open => [&[OPEN], &self.ssid[..]].concat().into(),
            Lock::Wpa2(key, None) => [&[WITH_KEY], &key[..], &self.ssid].concat().into(),
            Lock::Wpa2(_, Some(password)) => {
                let head = [WITH_OLD_PASSWORD, password.len() as u8];
                [&head, &password[..], &self.ssid].concat().into()
            }
            Lock::Wpa3(password) => {
                let head = [WITH_PASSWORD, password.len() as u8];
                [&head, &password[..], &self.ssid].concat().into()
            }
        }
    }

    /// Without what the driver does not need.
    pub fn for_driver(&self) -> Secret {
        let lock = match &self.lock {
            Lock::Wpa2(key, _) => Lock::Wpa2(key.clone(), None),
            lock => lock.clone(),
        };
        let ssid = self.ssid.clone();
        Secret { lock, ssid }
    }

    pub fn access(&self) -> Access {
        let mut access = Access::default();
        match &self.lock {
            Lock::Open => {}
            Lock::Wpa2(key, _) => access.master_key = Some(key.clone()),
            Lock::Wpa3(password) => access.password = Some(Password::new(&self.ssid, password)),
        }
        access
    }
}

/// Asks for the password, or for consent if there is none.
pub fn ask_lock(kinds: Kinds, ssid: &[u8]) -> Option<Lock> {
    if kinds.open {
        return accept_open().then_some(Lock::Open);
    }
    Some(Lock::new(kinds.wpa3, &ask_password()?, ssid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets() {
        for (kind, sizes) in [
            (OPEN, 2..=33),
            (WITH_KEY, 34..=65),
            // Its second byte is the length of the password.
            (WITH_PASSWORD, 12..=43),
            (WITH_OLD_PASSWORD, 12..=43),
        ] {
            for len in 1..80 {
                let mut data = vec![9; len];
                data[0] = kind;
                let secret = Secret::parse(&data);
                assert_eq!(secret.is_some(), sizes.contains(&len));
                assert!(secret.is_none_or(|s| *s.to_bytes() == data));
            }
        }
        assert!(Secret::parse(&[]).is_none());
        assert!(Secret::parse(&[4; 40]).is_none());
        // Too short a password.
        assert!(Secret::parse(&[2; 40]).is_none());
        assert!(Secret::parse(&[3; 40]).is_none());

        let lock = |wpa3| Lock::new(wpa3, "password", b"IEEE");
        for lock in [Lock::Open, lock(false), lock(true)] {
            let ssid = b"name".to_vec();
            let wanted = Secret { lock, ssid }.wanted();
            assert_eq!(wanted.to_bytes().len(), 5);
            assert_eq!(Wanted::parse(&wanted.to_bytes()), Some(wanted));
        }
        for bad in [&[][..], &[1], &[3, 1], &[0; 34]] {
            assert_eq!(Wanted::parse(bad), None);
        }
        let old = Secret {
            lock: lock(false),
            ssid: b"IEEE".to_vec(),
        };
        let driver = old.for_driver();
        assert!(old.lock.password() == Some(b"password") && driver.lock.password().is_none());
        assert!(old != driver && old.lock.same_key(&driver.lock));
        assert!(!old.lock.same_key(&Lock::new(false, "passw0rd", b"IEEE")));
        assert!(driver.to_bytes()[0] == WITH_KEY && driver.to_bytes().len() == 37);
        assert!(lock(false).is_weaker_than(&lock(true)));
        assert!(Lock::Open.is_weaker_than(&lock(false)));
        assert!(!lock(true).is_weaker_than(&lock(true)));
    }
}
