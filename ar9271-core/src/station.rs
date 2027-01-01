//! Joining a WPA2- or WPA3-Personal network and exchanging Ethernet frames with it.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::bip::IntegrityKey;
use crate::ccmp::{self, CcmpError, Key, RxKey, TxKey};
use crate::chip::{Chip, Transport};
use crate::eeprom::{Eeprom, Mac};
use crate::radio::Channel;
use crate::regs::AR_D_GBL_IFS_SLOT;
use crate::reorder::Reorder;
use crate::rx::{Beacon, HighThroughput, Received, Stream};
use crate::sae;
use crate::tx::{self, MAX_IN_FLIGHT, Rates, TxCounters};
use crate::usb::Error;
use crate::wpa::{
    self, Action, Announced, DIRECT, ETHERTYPE_EAPOL, Method, Methods, Supplicant, Unsupported,
};

const TRIES: usize = 6;
const REPLY_TIMEOUT: Duration = Duration::from_millis(300);
/// The exchange of WPA3 is much work for a small processor.
const SAE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long an access point may check whether we are still there from an
/// earlier association, which it must not give up at a stranger's word.
const STILL_THERE: Duration = Duration::from_secs(5);
const QUERY_INTERVAL: Duration = Duration::from_millis(200);
const QUERY_TIMEOUT: Duration = Duration::from_secs(1);
/// Access points resend handshake messages about once a second.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// About 50 beacons.
const BEACON_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to stay away from firmware events while waiting for frames.
const EVENT_INTERVAL: Duration = Duration::from_millis(5);

const SUSPEND_TIMEOUT: Duration = Duration::from_millis(100);

const FC_ASSOC_REQUEST: u8 = 0x00;
const FC_ASSOC_RESPONSE: u8 = 0x10;
const FC_BEACON: u8 = 0x80;
const FC_DISASSOC: u8 = 0xa0;
const FC_BLOCK_ACK_REQUEST: u8 = 0x84;
const FC_AUTH: u8 = 0xb0;
const FC_DEAUTH: u8 = 0xc0;
const FC_DATA: u8 = 0x08;
const TYPE_MASK: u8 = 0x0c;
const NO_DATA: u8 = 0x40;
const FC_NULL: u8 = FC_DATA | NO_DATA;
const QOS: u8 = 0x80;
const TO_DS: u8 = 0x01;
const FROM_DS: u8 = 0x02;
const MORE_FRAGMENTS: u8 = 0x04;
const RETRY: u8 = 0x08;
const ASLEEP: u8 = 0x10;
const PROTECTED: u8 = 0x40;
const MANAGEMENT_HEADER: usize = 24;

const CAPABILITY_ESS: u16 = 0x0001;
const CAPABILITY_PRIVACY: u16 = 0x0010;
const CAPABILITY_SHORT_PREAMBLE: u16 = 0x0020;
const CAPABILITY_SHORT_SLOT: u16 = 0x0400;
const SHORT_SLOT_US: u32 = 9;

const FC_ACTION: u8 = 0xd0;
const BLOCK_ACK: u8 = 3;
const ADDBA_REQUEST: u8 = 0;
const ADDBA_RESPONSE: u8 = 1;
const DELBA: u8 = 2;
const STATUS_DECLINED: u16 = 37;
const STATUS_CHALLENGE_FAILED: u16 = 15;
const STATUS_TRY_LATER: u16 = 30;
const STATUS_TOKEN_REQUIRED: u16 = 76;
const STATUS_DIRECT: u16 = 126;
const ALGORITHM_SAE: u16 = 3;
/// Extension element that holds a token.
const TOKEN_ELEMENT: u8 = 93;

/// Whether the other side is still there, in a protected frame.
const SA_QUERY: u8 = 8;
const SA_QUERY_REQUEST: u8 = 0;
const SA_QUERY_RESPONSE: u8 = 1;
/// "You are not authenticated", "you are not associated".
const REASONS_UNKNOWN: [u16; 2] = [6, 7];
/// Block acknowledgement at once rather than later; the only kind in use.
const IMMEDIATE: u16 = 0x0002;
const DELBA_FROM_SENDER: u16 = 0x0800;
const TIDS: usize = 8;
/// Window of 64 frames for TID 0, without A-MSDUs, like Linux.
const WINDOW: u16 = 64;
/// How often to ask whether we may send bundles, and how long to wait.
const BUNDLE_REQUESTS: u8 = 3;
const BUNDLE_TIMEOUT: Duration = Duration::from_secs(1);
/// Frames without a transmit status before bundles are given up.
const TOO_MANY_UNKNOWN: u64 = 48;

/// All ordinary data, and our own frames, which stay out of the bundles.
const TID_DATA: u8 = 0;
const TID_CONTROL: u8 = 7;

/// WMM information element, version 1, no power saving.
const MULTIMEDIA: [u8; 7] = [0x00, 0x50, 0xf2, 0x02, 0x00, 0x01, 0x00];
/// 802.11n capabilities, as Linux describes this chip: no power saving,
/// short guard interval, one space-time coded stream, bundles of up to
/// 64 KB, MCS 0 to 7.
const fn high_throughput(wide: bool) -> [u8; 26] {
    let mut b = [0; 26];
    // 40 MHz, also with short guard interval, and 802.11b rates there.
    b[0] = if wide { 0x6e } else { 0x2c };
    b[1] = if wide { 0x11 } else { 0x01 };
    b[2] = 0x1b;
    b[3] = 0xff;
    b[15] = 0x01;
    b
}

const REASON_LEAVING: u16 = 3;
const SNAP: [u8; 6] = [0xaa, 0xaa, 0x03, 0, 0, 0];
const ETHERNET_HEADER: usize = 14;

/// 1 to 11 Mbps, then 6 to 54 Mbps, in units of 500 kbps.
const RATES: [u8; 12] = [2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108];
const BASIC: u8 = 0x80;
/// Stands among the rates, but says that stations need 802.11n.
const NEEDS_802_11N: u8 = 0xff;
/// The same for "hash to element".
const NEEDS_DIRECT: u8 = 0xfb;
const MIN_RATES: usize = 4;

#[derive(Debug)]
pub enum StationError {
    Driver(Error),
    Unsupported(Unsupported),
    /// A key for a network without encryption, or the other way round.
    OtherSecurity,
    /// The network requires a rate this driver does not have.
    Rates,
    NoAnswer(&'static str),
    Refused {
        what: &'static str,
        status: u16,
    },
    /// Keys were not agreed on. `answered` tells whether the access point
    /// asked and got answers, which means that it did not accept them.
    Handshake {
        answered: bool,
    },
    Disconnected {
        reason: u16,
    },
    BeaconsLost,
    KeyExhausted,
}

impl From<Error> for StationError {
    fn from(e: Error) -> Self {
        StationError::Driver(e)
    }
}

impl fmt::Display for StationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StationError::Driver(e) => e.fmt(f),
            StationError::Unsupported(u) => write!(f, "unsupported network security: {u:?}"),
            StationError::OtherSecurity => {
                write!(f, "the network has other security than expected")
            }
            StationError::Rates => write!(f, "the network requires unsupported rates"),
            StationError::NoAnswer(what) => write!(f, "no answer to {what}"),
            StationError::Refused { what, status } => write!(f, "{what} refused, status {status}"),
            StationError::Handshake { answered: true } => {
                write!(f, "the access point did not accept the key")
            }
            StationError::Handshake { answered: false } => {
                write!(f, "the access point did not start the key exchange")
            }
            StationError::Disconnected { reason } => {
                write!(f, "disconnected by the access point, reason {reason}")
            }
            StationError::BeaconsLost => write!(f, "the access point is no longer heard"),
            StationError::KeyExhausted => write!(f, "packet numbers used up"),
        }
    }
}

impl std::error::Error for StationError {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub beacons: u64,
    /// Management frames that only pretended to come from the access point.
    pub forged: u64,
    pub signal_dbm: i32,
    /// Data frames delivered.
    pub received: u64,
    /// Frames to us that the access point sent and that never arrived.
    pub lost: u64,
    /// Frames of the access point to us over 40 MHz.
    pub wide: u64,
    /// Frames of any sender that failed their checksum.
    pub damaged: u64,
    pub undecryptable: u64,
    pub replayed: u64,
    pub group_updates: u64,
}

/// What the association request says about us beyond the bare minimum.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Offer {
    /// Marks the network's required rates, and allows short preambles.
    pub basic_rates: bool,
    /// Wi-Fi Multimedia, which 802.11n builds on.
    pub multimedia: bool,
    /// 802.11n, one stream, with frames in bundles. Uses 40 MHz if the radio
    /// is set to them. Some access
    /// points send single frames at 1 or 6 Mbps, whatever the signal.
    pub high_throughput: bool,
}

impl Offer {
    pub const FULL: Offer = Offer {
        basic_rates: true,
        multimedia: true,
        high_throughput: true,
    };
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateCounters {
    pub good: u32,
    /// Good ones that were not the first attempt.
    pub retried: u32,
    pub damaged: u32,
}

/// What happened lately, to explain a silence.
#[derive(Debug, Default)]
struct Activity {
    last_step: Option<Instant>,
    /// Longest time without looking at the adapter.
    longest_absence: Duration,
    last_transfer: Option<Instant>,
    last_packet: Option<Instant>,
    last_sent: Option<Instant>,
    largest_sent: usize,
}

/// Whether our own frames go out in bundles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bundling {
    Never,
    /// Requests sent so far, and when.
    Asking(u8, Option<Instant>),
    /// With the number of frames whose fate was unknown at the start.
    On(u64),
}

/// What may be used to join a network. Nothing at all is for networks
/// without encryption, and then only for those.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Access {
    /// WPA2. Left out, no WPA2 network with the same name is joined.
    pub master_key: Option<Key<32>>,
    /// WPA3, which is preferred.
    pub password: Option<sae::Password>,
}

/// Asking the access point whether it really forgot us.
struct Query {
    id: [u8; 2],
    since: Instant,
    asked: Instant,
    reason: u16,
}

pub struct Station<T> {
    chip: Chip<T>,
    channel: Channel,
    bundling: Bundling,
    /// Sequence number that the firmware gives the next frame of TID 0,
    /// known only until bundling starts.
    next_sequence: u16,
    own: Mac,
    network: Beacon,
    offer: Offer,
    stream: Stream,
    /// None in a network without encryption.
    method: Option<Method>,
    supplicant: Option<Supplicant>,
    /// For management frames to everybody.
    integrity_key: Option<IntegrityKey>,
    query: Option<Query>,
    /// Management frames that somebody waits for.
    replies: Vec<(u8, Vec<u8>)>,
    /// Handshake messages answered.
    answers: usize,
    tx_key: Option<TxKey>,
    rx_key: Option<RxKey>,
    group_keys: [Option<RxKey>; 4],
    /// Block acknowledgement sessions, by TID.
    sessions: [Option<Reorder>; TIDS],
    last_beacon: Instant,
    association: u16,
    activity: Activity,
    inbox: VecDeque<Vec<u8>>,
    counters: Counters,
    /// Data frames from the access point to us, by hardware rate code.
    rates: BTreeMap<u8, RateCounters>,
    /// Frames lost under earlier pairwise keys.
    lost_before: u64,
}

/// Rates both sides have, or `None` if the network requires others.
fn common_rates(network: &[u8]) -> Option<Vec<u8>> {
    let known = |r: &u8| [NEEDS_802_11N, NEEDS_DIRECT].contains(r) || RATES.contains(&(r & !BASIC));
    if network.iter().any(|r| r & BASIC != 0 && !known(r)) {
        return None;
    }
    let common: Vec<u8> = RATES
        .into_iter()
        .filter(|r| network.iter().any(|n| n & !BASIC == *r))
        .collect();
    (common.len() >= MIN_RATES).then_some(common)
}

/// Whether `Station::join` can work with this network.
pub fn check(network: &Beacon) -> Result<Methods, StationError> {
    let methods = match &network.rsn {
        Some(rsn) => wpa::check_rsn(rsn).map_err(StationError::Unsupported)?,
        None if network.is_open() => Methods {
            psk: false,
            sae: false,
        },
        None => return Err(StationError::Unsupported(Unsupported::NoRsn)),
    };
    common_rates(&network.rates).ok_or(StationError::Rates)?;
    Ok(methods)
}

impl Access {
    /// How to join a network, or `None` for not at all.
    fn method(&self, network: &Beacon, offered: Methods) -> Option<Option<Method>> {
        let nothing = self.master_key.is_none() && self.password.is_none();
        if network.is_open() {
            nothing.then_some(None)
        } else if offered.sae && self.password.is_some() {
            Some(Some(Method::Sae))
        } else if offered.psk && self.master_key.is_some() {
            Some(Some(Method::Psk))
        } else {
            None
        }
    }

    /// Whether `Station::join` would try.
    pub fn fits(&self, network: &Beacon) -> bool {
        check(network).is_ok_and(|offered| self.method(network, offered).is_some())
    }
}

fn random() -> [u8; 32] {
    let mut out = [0; 32];
    getrandom::fill(&mut out).expect("the system has no randomness");
    out
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

impl<T: Transport> Station<T> {
    /// Joins `network`. The radio must be on its channel, and this must be
    /// the first station since the firmware was started.
    pub fn join(
        chip: Chip<T>,
        own: Mac,
        network: Beacon,
        access: &Access,
        offer: Offer,
    ) -> Result<Self, (StationError, Chip<T>)> {
        let offered = match check(&network) {
            Ok(offered) => offered,
            Err(e) => return Err((e, chip)),
        };
        // Never with less security than expected: anyone can use the name
        // of a network.
        let Some(method) = access.method(&network, offered) else {
            return Err((StationError::OtherSecurity, chip));
        };
        let bundling = if offer.high_throughput && network.high_throughput.is_some() {
            Bundling::Asking(0, None)
        } else {
            Bundling::Never
        };
        let mut station = Station {
            channel: chip.channel,
            bundling,
            next_sequence: 0,
            method,
            supplicant: None,
            integrity_key: None,
            query: None,
            replies: Vec::new(),
            chip,
            own,
            network,
            offer,
            stream: Stream::default(),
            answers: 0,
            tx_key: None,
            rx_key: None,
            group_keys: [const { None }; 4],
            sessions: [const { None }; TIDS],
            last_beacon: Instant::now(),
            association: 0,
            activity: Activity::default(),
            inbox: VecDeque::new(),
            counters: Counters::default(),
            rates: BTreeMap::new(),
            lost_before: 0,
        };
        match station.associate(access) {
            Ok(()) => Ok(station),
            Err(e) => Err((e, station.chip)),
        }
    }

    fn associate(&mut self, access: &Access) -> Result<(), StationError> {
        let bssid = self.network.bssid;
        log::info!(
            "{:?} network: capabilities {:#06x}, rates {:02x?}, RSN {:02x?} {:02x?}, protection {}",
            self.method,
            self.network.capabilities,
            self.network.rates,
            self.network.rsn,
            self.network.rsn_extension,
            self.network.protection
        );
        self.chip.create_station(self.own)?;
        self.chip.set_bss(bssid, 0)?;

        let master_key = match self.method {
            None => {
                self.authenticate()?;
                None
            }
            Some(Method::Psk) => {
                self.authenticate()?;
                access.master_key.clone()
            }
            Some(Method::Sae) => {
                let password = access.password.as_ref();
                Some(self.prove(password.ok_or(StationError::OtherSecurity)?)?)
            }
        };
        if let (Some(method), Some(key)) = (self.method, master_key) {
            let announced = Announced {
                rsn: self.network.rsn.clone().unwrap_or_default(),
                extension: self.network.rsn_extension.clone(),
            };
            let how = (method, self.is_direct());
            let new = Supplicant::new(how, key, self.own, bssid, announced, random);
            self.supplicant = Some(new);
        }
        log::info!("authenticated");

        let rates = common_rates(&self.network.rates).ok_or(StationError::Rates)?;
        let request = self.association_request(&rates);
        let deadline = Instant::now() + STILL_THERE;
        let reply = loop {
            let reply =
                self.request(FC_ASSOC_REQUEST, FC_ASSOC_RESPONSE, &request, "association")?;
            if le16(&reply, 2) != Some(STATUS_TRY_LATER) || Instant::now() >= deadline {
                break reply;
            }
            log::info!("the access point still has an earlier association");
            let next = Instant::now() + Duration::from_millis(500);
            while Instant::now() < next {
                self.step(next, None)?;
            }
        };
        let (capabilities, id) = match (le16(&reply, 0), le16(&reply, 2), le16(&reply, 4)) {
            (Some(capabilities), Some(0), Some(id)) => (capabilities, id),
            (_, status, _) => {
                return Err(StationError::Refused {
                    what: "association",
                    status: status.unwrap_or(1),
                });
            }
        };
        log::info!("associated, capabilities {capabilities:#06x}");
        self.chip.create_peer(bssid, &self.rates()?)?;
        self.association = id;
        self.network.capabilities = capabilities;
        self.identify()?;

        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        while self.method.is_some() && self.tx_key.is_none() {
            let answered = self.answers > 0;
            match self.step(deadline, None) {
                Ok(_) => {}
                // How most access points turn a wrong password down.
                Err(StationError::Disconnected { reason }) if answered => {
                    log::info!("disconnected during the handshake, reason {reason}");
                    return Err(StationError::Handshake { answered });
                }
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline {
                return Err(StationError::Handshake { answered });
            }
        }
        log::info!("keys installed");
        Ok(())
    }

    /// Open system authentication, which is a formality.
    fn authenticate(&mut self) -> Result<(), StationError> {
        let reply = self.request(FC_AUTH, FC_AUTH, &[0, 0, 1, 0, 0, 0], "authentication")?;
        match (le16(&reply, 0), le16(&reply, 2), le16(&reply, 4)) {
            (Some(0), Some(2), Some(0)) => Ok(()),
            (.., status) => Err(StationError::Refused {
                what: "authentication",
                status: status.unwrap_or(1),
            }),
        }
    }

    /// Whether WPA3 uses "hash to element" here.
    fn is_direct(&self) -> bool {
        let extension = self.network.rsn_extension.as_deref();
        let has = |e: &[u8]| e.first().is_some_and(|b| b & DIRECT != 0);
        self.method == Some(Method::Sae) && extension.is_some_and(has)
    }

    /// Authentication of WPA3: both sides prove that they know the password.
    fn prove(&mut self, password: &sae::Password) -> Result<Key<32>, StationError> {
        const REFUSED: StationError = StationError::NoAnswer("WPA3");
        let direct = self.is_direct();
        let exchange = password.start(direct, self.own, self.network.bssid, random);
        let exchange = exchange.ok_or(REFUSED)?;
        let message = |sequence: u16, status: u16| {
            [ALGORITHM_SAE, sequence, status]
                .map(u16::to_le_bytes)
                .concat()
        };
        let is = |body: &[u8], sequence| {
            le16(body, 0) == Some(ALGORITHM_SAE) && le16(body, 2) == Some(sequence)
        };
        let refused = |status| {
            Err(StationError::Refused {
                what: "WPA3",
                status,
            })
        };
        let group = sae::GROUP.to_le_bytes();
        let kind = if direct { STATUS_DIRECT } else { 0 };
        let mut token: Vec<u8> = Vec::new();
        let mut asked = 0;
        let shared = loop {
            let mut commit = message(1, kind);
            commit.extend(group);
            if direct {
                commit.extend(exchange.commit());
                if !token.is_empty() {
                    commit.extend([255, token.len() as u8 + 1, TOKEN_ELEMENT]);
                    commit.extend(&token);
                }
            } else {
                commit.extend(&token);
                commit.extend(exchange.commit());
            }
            let answer = |body: &[u8]| is(body, 1);
            let reply = self.ask(FC_AUTH, FC_AUTH, |_| commit.clone(), answer, "WPA3 commit")?;
            let status = le16(&reply, 4).unwrap_or(1);
            let rest = &reply[6.min(reply.len())..];
            if status == STATUS_TOKEN_REQUIRED && asked < 3 {
                // It is busy, and wants to see that we get its answers.
                asked += 1;
                token = match rest {
                    [_, _, 255, len, TOKEN_ELEMENT, t @ ..] if direct => {
                        let len = usize::from(*len).saturating_sub(1);
                        t.get(..len).unwrap_or(&[]).to_vec()
                    }
                    [_, _, t @ ..] if !direct => t.to_vec(),
                    _ => return refused(status),
                };
                continue;
            }
            if status != kind {
                return refused(status);
            }
            let theirs = rest.strip_prefix(&group);
            let theirs = theirs.and_then(|r| r.get(..sae::COMMIT_LEN));
            break exchange.answer(theirs.ok_or(REFUSED)?).map_err(|e| {
                log::info!("commit refused: {e:?}");
                REFUSED
            })?;
        };
        // The counter tells repetitions apart.
        let confirm = |attempt| [message(2, 0), shared.confirm(attempt).to_vec()].concat();
        let answer = |body: &[u8]| is(body, 2);
        let reply = self.ask(FC_AUTH, FC_AUTH, confirm, answer, "WPA3 confirm")?;
        match le16(&reply, 4) {
            Some(0) => {}
            Some(STATUS_CHALLENGE_FAILED) => {
                return Err(StationError::Handshake { answered: true });
            }
            status => return refused(status.unwrap_or(1)),
        }
        let key = shared.verify(&reply[6..]);
        key.map_err(|_| StationError::Handshake { answered: true })
    }

    fn rates(&self) -> Result<Rates, StationError> {
        let legacy = common_rates(&self.network.rates).ok_or(StationError::Rates)?;
        let ht = self.network.high_throughput;
        let ht = ht.filter(|_| self.offer.high_throughput);
        let wide = self.channel.is_wide() && self.network.second() == self.channel.second();
        let short_guard = if wide {
            HighThroughput::SHORT_GUARD_40
        } else {
            HighThroughput::SHORT_GUARD_20
        };
        let has = |ht: HighThroughput, mcs: &u8| ht.rates & 1 << mcs != 0;
        Ok(Rates {
            legacy,
            high_throughput: ht
                .map_or(Vec::new(), |ht| (0..8).filter(|mcs| has(ht, mcs)).collect()),
            wide,
            short_guard: ht.is_some_and(|ht| ht.capabilities & short_guard != 0),
        })
    }

    /// Whether frames carry a TID, as 802.11n requires.
    fn has_quality(&self) -> bool {
        self.offer.high_throughput && self.network.high_throughput.is_some()
    }

    /// Tells the MAC about the association.
    fn identify(&mut self) -> Result<(), Error> {
        self.chip.set_bss(self.network.bssid, self.association)?;
        if self.network.capabilities & CAPABILITY_SHORT_SLOT != 0 {
            let clock = self.channel.clock_mhz();
            self.chip
                .write(&[(AR_D_GBL_IFS_SLOT, SHORT_SLOT_US * clock)])?;
        }
        Ok(())
    }

    /// Time since the access point was last heard.
    pub fn silence(&self) -> Duration {
        self.last_beacon.elapsed()
    }

    /// Restarts a radio that went silent, without leaving the network.
    pub fn restart_radio(&mut self, eeprom: &Eeprom) -> Result<(), StationError> {
        self.log_state()?;
        self.resume(eeprom)?;
        log::info!("radio restarted");
        Ok(())
    }

    /// Asks the access point to keep our frames, so that the radio can visit
    /// other channels. `resume` must follow.
    pub fn suspend(&mut self) -> Result<(), StationError> {
        self.send_null(ASLEEP)?;
        // Until it is on the air.
        let deadline = Instant::now() + SUSPEND_TIMEOUT;
        while self.chip.has_pending() && Instant::now() < deadline {
            self.chip.poll_events(deadline)?;
        }
        Ok(())
    }

    /// Goes back to the network's channel, whatever the radio did.
    pub fn resume(&mut self, eeprom: &Eeprom) -> Result<(), StationError> {
        self.chip.tune(eeprom, self.channel)?;
        self.chip.forget_pending();
        if let Bundling::On(unknown) = &mut self.bundling {
            *unknown = self.chip.tx_counters().unknown;
        }
        self.identify()?;
        self.stream = Stream::default();
        self.last_beacon = Instant::now();
        self.send_null(0)
    }

    /// A frame that only tells whether we are asleep.
    fn send_null(&mut self, flags: u8) -> Result<(), StationError> {
        let bssid = self.network.bssid;
        let frame = header([FC_NULL, TO_DS | flags], bssid, self.own, bssid);
        let protect = self.network.protection;
        Ok(self.chip.send_data(&frame, TID_CONTROL, false, protect)?)
    }

    /// Writes everything that may explain a problem to the log.
    pub fn log_state(&mut self) -> Result<(), Error> {
        let ago = |t: Option<Instant>| t.map(|t| t.elapsed());
        let a = std::mem::take(&mut self.activity);
        log::warn!(
            "last beacon {:?} ago, transfer {:?}, packet {:?}, own frame {:?}; \
             longest absence {:?}, largest frame {}",
            self.last_beacon.elapsed(),
            ago(a.last_transfer),
            ago(a.last_packet),
            ago(a.last_sent),
            a.longest_absence,
            a.largest_sent
        );
        log::warn!("{:?} {:?}", self.counters(), self.chip.tx_counters());
        log::warn!("{:?}", self.chip.firmware_counters()?);
        log::warn!(
            "transmit statistics {:x?}",
            self.chip.transmit_statistics()?
        );
        // Twice, as some of them count: how busy the air is, for example.
        for _ in 0..2 {
            let registers = self.chip.dump_receiver()?;
            log::warn!("{registers:x?}");
            sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn association_request(&self, rates: &[u8]) -> Vec<u8> {
        const LISTEN_INTERVAL: u16 = 10;
        let mut capabilities = CAPABILITY_ESS;
        if self.method.is_some() {
            capabilities |= CAPABILITY_PRIVACY;
        }
        let mut wanted = CAPABILITY_SHORT_SLOT;
        if self.offer.basic_rates {
            wanted |= CAPABILITY_SHORT_PREAMBLE;
        }
        capabilities |= self.network.capabilities & wanted;
        let mut out = capabilities.to_le_bytes().to_vec();
        out.extend(LISTEN_INTERVAL.to_le_bytes());
        let mut element = |id: u8, body: &[u8]| {
            out.extend([id, body.len() as u8]);
            out.extend(body);
        };
        element(0, &self.network.ssid);
        let basic = |rate: &u8| {
            let required = self.network.rates.contains(&(rate | BASIC));
            if self.offer.basic_rates && required {
                rate | BASIC
            } else {
                *rate
            }
        };
        let rates: Vec<u8> = rates.iter().map(basic).collect();
        let (first, more) = rates.split_at(rates.len().min(8));
        element(1, first);
        if !more.is_empty() {
            element(50, more);
        }
        if let Some(method) = self.method {
            element(48, method.rsn_body());
        }
        if self.offer.high_throughput {
            element(45, &high_throughput(self.channel.is_wide()));
        }
        if self.is_direct() {
            element(244, &[DIRECT]);
        }
        if self.offer.multimedia {
            element(221, &MULTIMEDIA);
        }
        out
    }

    /// Sends a management frame until its answer arrives; returns its body.
    fn request(
        &mut self,
        kind: u8,
        answer: u8,
        body: &[u8],
        what: &'static str,
    ) -> Result<Vec<u8>, StationError> {
        self.ask(kind, answer, |_| body.to_vec(), |_| true, what)
    }

    /// The same with a new body for each attempt, and a condition for the
    /// answer.
    fn ask(
        &mut self,
        kind: u8,
        answer: u8,
        body: impl Fn(u16) -> Vec<u8>,
        fits: impl Fn(&[u8]) -> bool,
        what: &'static str,
    ) -> Result<Vec<u8>, StationError> {
        let patience = match self.method {
            Some(Method::Sae) => SAE_TIMEOUT,
            _ => REPLY_TIMEOUT,
        };
        // Answers to other questions; one may have come early, however.
        self.replies.retain(|(k, _)| *k == answer);
        for attempt in 1..=TRIES {
            let mut deadline = Instant::now();
            if !self.replies.iter().any(|(_, body)| fits(body)) {
                self.send_management(kind, &body(attempt as u16))?;
                deadline += patience;
            }
            loop {
                if let Some(at) = self.replies.iter().position(|(_, body)| fits(body)) {
                    return Ok(self.replies.remove(at).1);
                }
                if Instant::now() >= deadline {
                    break;
                }
                self.step(deadline, Some(answer))?;
            }
            log::info!(
                "no answer to {what}, attempt {attempt}, {:?}",
                self.chip.tx_counters()
            );
        }
        Err(StationError::NoAnswer(what))
    }

    /// Whether management frames need protection, as they do with WPA3 once
    /// there are keys.
    fn is_protecting(&self) -> bool {
        self.method == Some(Method::Sae) && self.tx_key.is_some()
    }

    fn send_management(&mut self, kind: u8, body: &[u8]) -> Result<(), Error> {
        let bssid = self.network.bssid;
        let mut frame = header([kind, 0], bssid, self.own, bssid);
        let robust = matches!(kind, FC_ACTION | FC_DEAUTH | FC_DISASSOC);
        if robust && self.is_protecting() {
            let key = self.tx_key.as_mut();
            let Some(protected) = key.and_then(|key| key.protect(&frame, body)) else {
                // `transmit` reports that the numbers are used up.
                return Ok(());
            };
            frame = protected;
        } else {
            frame.extend(body);
        }
        self.chip.send_management(&frame)
    }

    /// Next Ethernet frame, or `None` once the deadline has passed.
    pub fn receive(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, StationError> {
        loop {
            if let Some(frame) = self.inbox.pop_front() {
                return Ok(Some(frame));
            }
            self.step(deadline, None)?;
            if self.inbox.is_empty() && Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    /// Handles whatever arrives within a short time. Management frames of the
    /// kind `wanted` go to `replies`.
    fn step(&mut self, deadline: Instant, wanted: Option<u8>) -> Result<(), StationError> {
        let now = Instant::now();
        if let Some(last) = self.activity.last_step.replace(now) {
            let absence = &mut self.activity.longest_absence;
            *absence = (*absence).max(now - last);
        }
        self.chip.poll_events(now)?;
        if let Some(data) = self.chip.receive_data(deadline.min(now + EVENT_INTERVAL))? {
            self.activity.last_transfer = Some(Instant::now());
            for packet in self.stream.push(&data) {
                let Some(rx) = Received::parse(&packet) else {
                    log::warn!("unreadable packet of {} bytes", packet.len());
                    continue;
                };
                self.activity.last_packet = Some(Instant::now());
                self.count(&rx);
                if rx.damaged() {
                    self.counters.damaged += 1;
                    continue;
                }
                self.handle(rx, wanted)?;
            }
        }
        let now = Instant::now();
        for tid in 0..TIDS {
            let frames = self.sessions[tid].as_mut().map(|s| s.expire(now));
            self.release(frames.unwrap_or_default())?;
        }
        if self.last_beacon.elapsed() > BEACON_TIMEOUT {
            return Err(StationError::BeaconsLost);
        }
        self.keep_asking()
    }

    fn count(&mut self, rx: &Received) {
        let f = &rx.frame;
        if f.len() < MANAGEMENT_HEADER
            || f[0] & TYPE_MASK != FC_DATA
            || f[4..10] != self.own.0
            || f[10..16] != self.network.bssid.0
        {
            return;
        }
        let rate = self.rates.entry(rx.rate).or_default();
        if rx.damaged() {
            rate.damaged += 1;
        } else {
            rate.good += 1;
            self.counters.wide += u64::from(rx.wide);
            rate.retried += u32::from(f[1] & RETRY != 0);
        }
    }

    fn handle(&mut self, rx: Received, wanted: Option<u8>) -> Result<(), StationError> {
        const MAX_REPLIES: usize = 8;
        let frame = rx.frame;
        if frame.first() == Some(&FC_BLOCK_ACK_REQUEST) {
            return self.block_ack_request(&frame);
        }
        if frame.len() < MANAGEMENT_HEADER || frame[10..16] != self.network.bssid.0 {
            return Ok(());
        }
        let kind = frame[0];
        if kind & TYPE_MASK == FC_DATA {
            return self.order(frame);
        }
        if kind == FC_BEACON {
            self.last_beacon = Instant::now();
            self.counters.beacons += 1;
            self.counters.signal_dbm = rx.signal_dbm;
            if let Some(beacon) = Beacon::parse(&frame) {
                self.network.protection = beacon.protection;
                self.follow(beacon.high_throughput)?;
            }
            return Ok(());
        }
        let to_us = frame[4..10] == self.own.0;
        match kind {
            FC_ACTION if to_us => match self.genuine(&frame) {
                Some(body) => self.action(&body),
                None => Ok(()),
            },
            FC_DEAUTH | FC_DISASSOC if to_us || frame[4] & 1 != 0 => match self.genuine(&frame) {
                Some(body) => Err(StationError::Disconnected {
                    reason: le16(&body, 0).unwrap_or(0),
                }),
                None => self.doubt(&frame),
            },
            _ if to_us && Some(kind) == wanted && self.replies.len() < MAX_REPLIES => {
                let body = frame[MANAGEMENT_HEADER..].to_vec();
                self.replies.push((kind, body));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Body of a management frame that could disturb the connection, unless
    /// it should be protected and is not. With WPA2 anybody can send one.
    fn genuine(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        if !self.is_protecting() {
            let protected = frame[1] & PROTECTED != 0;
            return (!protected).then(|| frame[MANAGEMENT_HEADER..].to_vec());
        }
        let body = if frame[4] & 1 != 0 {
            let key = self.integrity_key.as_mut();
            key.and_then(|key| key.open(frame)).map(<[u8]>::to_vec)
        } else if frame[1] & PROTECTED != 0 {
            let key = self.rx_key.as_mut();
            key.and_then(|key| key.open(frame, MANAGEMENT_HEADER).ok())
        } else {
            None
        };
        if body.is_none() {
            self.counters.forged += 1;
        }
        body
    }

    /// Somebody says that the access point does not know us. That is so
    /// after it restarted, and then it cannot prove it. So ask it.
    fn doubt(&mut self, frame: &[u8]) -> Result<(), StationError> {
        let reason = le16(frame, MANAGEMENT_HEADER).unwrap_or(0);
        let plain = frame[1] & PROTECTED == 0 && frame[4..10] == self.own.0;
        if !plain || self.query.is_some() || !REASONS_UNKNOWN.contains(&reason) {
            return Ok(());
        }
        log::info!("asking whether the access point still knows us");
        let now = Instant::now();
        let id = random();
        let id = [id[0], id[1]];
        self.query = Some(Query {
            id,
            since: now,
            asked: now,
            reason,
        });
        Ok(self.send_management(FC_ACTION, &[SA_QUERY, SA_QUERY_REQUEST, id[0], id[1]])?)
    }

    fn keep_asking(&mut self) -> Result<(), StationError> {
        let Some(query) = &mut self.query else {
            return Ok(());
        };
        if query.since.elapsed() >= QUERY_TIMEOUT {
            return Err(StationError::Disconnected {
                reason: query.reason,
            });
        }
        if query.asked.elapsed() < QUERY_INTERVAL {
            return Ok(());
        }
        query.asked = Instant::now();
        let [a, b] = query.id;
        Ok(self.send_management(FC_ACTION, &[SA_QUERY, SA_QUERY_REQUEST, a, b])?)
    }

    fn action(&mut self, body: &[u8]) -> Result<(), StationError> {
        match *body {
            // Without protection the answer would mean nothing.
            [SA_QUERY, ..] if !self.is_protecting() => Ok(()),
            [SA_QUERY, SA_QUERY_REQUEST, a, b, ..] => {
                Ok(self.send_management(FC_ACTION, &[SA_QUERY, SA_QUERY_RESPONSE, a, b])?)
            }
            [SA_QUERY, SA_QUERY_RESPONSE, a, b, ..] => {
                self.query.take_if(|q| q.id == [a, b]);
                Ok(())
            }
            _ => self.block_ack_action(body),
        }
    }

    /// The access point may stop using 40 MHz when neighbours need them.
    fn follow(&mut self, now: Option<HighThroughput>) -> Result<(), StationError> {
        let (Some(known), Some(now)) = (&mut self.network.high_throughput, now) else {
            return Ok(());
        };
        if self.channel.is_wide() && known.second != now.second {
            log::info!("the network now has its second half: {:?}", now.second);
            known.second = now.second;
            // The peer exists only after the association.
            if self.association != 0 {
                let rates = self.rates()?;
                self.chip.set_rates(&rates)?;
            }
        }
        Ok(())
    }

    /// Asks the access point whether it takes bundles from us.
    fn ask_to_bundle(&mut self) -> Result<(), StationError> {
        let Bundling::Asking(asked, since) = self.bundling else {
            return Ok(());
        };
        if since.is_some_and(|t| t.elapsed() < BUNDLE_TIMEOUT) {
            return Ok(());
        }
        if asked == BUNDLE_REQUESTS {
            log::info!("no answer about bundles");
            self.bundling = Bundling::Never;
            return Ok(());
        }
        let asked = asked + 1;
        let [p0, p1] = (IMMEDIATE | u16::from(TID_DATA) << 2 | WINDOW << 6).to_le_bytes();
        let [s0, s1] = (self.next_sequence << 4).to_le_bytes();
        let request = [BLOCK_ACK, ADDBA_REQUEST, asked, p0, p1, 0, 0, s0, s1];
        self.send_management(FC_ACTION, &request)?;
        self.bundling = Bundling::Asking(asked, Some(Instant::now()));
        Ok(())
    }

    fn bundle_answer(
        &mut self,
        token: u8,
        status: u16,
        parameters: u16,
    ) -> Result<(), StationError> {
        let expected = matches!(self.bundling, Bundling::Asking(asked, Some(_)) if asked == token);
        if !expected || parameters >> 2 & 0x0f != u16::from(TID_DATA) {
            return Ok(());
        }
        let window = usize::from(parameters >> 6);
        // The firmware does not know about smaller windows.
        let fits = window == 0 || window >= MAX_IN_FLIGHT;
        log::info!("answer about bundles: status {status}, window {window}");
        if status == 0 && fits {
            self.chip.bundle(TID_DATA, true)?;
            self.bundling = Bundling::On(self.chip.tx_counters().unknown);
            Ok(())
        } else if status == 0 {
            self.stop_bundles()
        } else {
            self.bundling = Bundling::Never;
            Ok(())
        }
    }

    /// Goes back to single frames, for as long as we are connected.
    fn stop_bundles(&mut self) -> Result<(), StationError> {
        const REASON_UNSPECIFIED: [u8; 2] = [1, 0];
        if matches!(self.bundling, Bundling::On(_)) {
            self.chip.bundle(TID_DATA, false)?;
        }
        self.bundling = Bundling::Never;
        let [p0, p1] = (DELBA_FROM_SENDER | u16::from(TID_DATA) << 12).to_le_bytes();
        let [r0, r1] = REASON_UNSPECIFIED;
        self.send_management(FC_ACTION, &[BLOCK_ACK, DELBA, p0, p1, r0, r1])?;
        Ok(())
    }

    /// Opens and closes block acknowledgement sessions.
    fn block_ack_action(&mut self, body: &[u8]) -> Result<(), StationError> {
        match *body {
            [BLOCK_ACK, ADDBA_REQUEST, token, p0, p1, t0, t1, s0, s1, ..] => {
                let wanted = u16::from_le_bytes([p0, p1]);
                let start = u16::from_le_bytes([s0, s1]) >> 4;
                let tid = usize::from(wanted >> 2 & 0x0f);
                let accept = self.offer.high_throughput && wanted & IMMEDIATE != 0 && tid < TIDS;
                let (status, parameters) = if accept {
                    self.close(tid)?;
                    let session = Reorder::new(start, wanted >> 6);
                    // Without A-MSDUs inside, like Linux.
                    let parameters = IMMEDIATE | (tid as u16) << 2 | session.window() << 6;
                    log::info!("bundles for TID {tid}, window {}", session.window());
                    self.sessions[tid] = Some(session);
                    (0, parameters)
                } else {
                    (STATUS_DECLINED, wanted)
                };
                let [s0, s1] = status.to_le_bytes();
                let [p0, p1] = parameters.to_le_bytes();
                let reply = [BLOCK_ACK, ADDBA_RESPONSE, token, s0, s1, p0, p1, t0, t1];
                self.send_management(FC_ACTION, &reply)?;
            }
            [BLOCK_ACK, ADDBA_RESPONSE, token, s0, s1, p0, p1, ..] => {
                let status = u16::from_le_bytes([s0, s1]);
                self.bundle_answer(token, status, u16::from_le_bytes([p0, p1]))?;
            }
            [BLOCK_ACK, DELBA, p0, p1, ..] => {
                let parameters = u16::from_le_bytes([p0, p1]);
                let tid = usize::from(parameters >> 12);
                if parameters & DELBA_FROM_SENDER != 0 && tid < TIDS {
                    self.close(tid)?;
                } else if tid == usize::from(TID_DATA) && matches!(self.bundling, Bundling::On(_)) {
                    log::info!("the access point wants no more bundles");
                    self.chip.bundle(TID_DATA, false)?;
                    self.bundling = Bundling::Never;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn close(&mut self, tid: usize) -> Result<(), StationError> {
        let frames = self.sessions[tid].take().map(Reorder::finish);
        self.release(frames.unwrap_or_default())
    }

    /// The access point gives up on frames before the given one.
    fn block_ack_request(&mut self, frame: &[u8]) -> Result<(), StationError> {
        const MULTIPLE_TIDS: u16 = 0x0002;
        if frame.len() < 20 || frame[4..10] != self.own.0 || frame[10..16] != self.network.bssid.0 {
            return Ok(());
        }
        let control = u16::from_le_bytes([frame[16], frame[17]]);
        let start = u16::from_le_bytes([frame[18], frame[19]]) >> 4;
        if control & MULTIPLE_TIDS != 0 {
            return Ok(());
        }
        let session = self.sessions.get_mut(usize::from(control >> 12));
        let frames = session.and_then(Option::as_mut).map(|s| s.move_to(start));
        self.release(frames.unwrap_or_default())
    }

    /// Puts frames of a block acknowledgement session in order first.
    fn order(&mut self, mut frame: Vec<u8>) -> Result<(), StationError> {
        // The chip aligns the body to four bytes.
        let Some(header_len) = ccmp::header_len(&frame) else {
            return Ok(());
        };
        let aligned = header_len.next_multiple_of(4);
        if frame.len() < aligned {
            return Ok(());
        }
        frame.drain(header_len..aligned);

        // Others must not have a say in the order.
        let genuine = match (&self.method, &self.rx_key) {
            (None, _) => true,
            (_, Some(key)) => frame[1] & PROTECTED != 0 && key.is_genuine(&frame, header_len),
            (_, None) => false,
        };
        let single = frame[0] & (QOS | NO_DATA) != QOS
            || frame[1] & (TO_DS | FROM_DS) != FROM_DS
            || frame[4..10] != self.own.0
            || !genuine;
        let session = match frame.get(MANAGEMENT_HEADER) {
            Some(control) if !single => self.sessions.get_mut(usize::from(control & 0x0f)),
            _ => None,
        };
        match session {
            Some(Some(session)) => {
                let sequence = u16::from_le_bytes([frame[22], frame[23]]) >> 4;
                let frames = session.push(sequence, frame, Instant::now());
                self.release(frames)
            }
            _ => self.release(vec![frame]),
        }
    }

    fn release(&mut self, frames: Vec<Vec<u8>>) -> Result<(), StationError> {
        for frame in frames {
            self.data(&frame)?;
        }
        Ok(())
    }

    fn data(&mut self, frame: &[u8]) -> Result<(), StationError> {
        let group = frame[4] & 1 != 0;
        if frame[1] & (TO_DS | FROM_DS) != FROM_DS
            || frame[0] & NO_DATA != 0
            || !(group || frame[4..10] == self.own.0)
            // Our own broadcasts come back from the access point.
            || frame[16..22] == self.own.0
        {
            return Ok(());
        }
        let Some(header_len) = ccmp::header_len(frame) else {
            return Ok(());
        };
        // Never negotiated, and known ways to smuggle frames in.
        let fragment = frame[1] & MORE_FRAGMENTS != 0 || frame[22] & 0x0f != 0;
        let aggregate = frame[0] & QOS != 0 && frame[header_len - 2] & 0x80 != 0;
        if fragment || (aggregate && !self.offer.high_throughput) {
            log::debug!("ignoring a fragment or aggregate");
            return Ok(());
        }

        let protected = frame[1] & PROTECTED != 0;
        // Everything in the clear, or, with keys, only the handshake.
        let open = self.method.is_none();
        let body = if protected {
            let Some(id) = ccmp::key_id(frame, header_len) else {
                return Ok(());
            };
            let key = if group {
                self.group_keys[usize::from(id)].as_mut()
            } else {
                self.rx_key.as_mut().filter(|_| id == 0)
            };
            let Some(key) = key else {
                self.counters.undecryptable += 1;
                return Ok(());
            };
            match key.open(frame, header_len) {
                Ok(body) => body,
                Err(CcmpError::Replay) => {
                    self.counters.replayed += 1;
                    return Ok(());
                }
                Err(e) => {
                    self.counters.undecryptable += 1;
                    log::debug!("{e:?}, group={group}, key {id}");
                    return Ok(());
                }
            }
        } else {
            frame[header_len..].to_vec()
        };

        if aggregate {
            // Only 802.11n data, never the handshake or anything in the clear.
            if (protected || open) && !group {
                self.aggregate(&body);
            }
            return Ok(());
        }
        let Some((ethertype, payload)) = body
            .strip_prefix(&SNAP)
            .and_then(|rest| rest.split_at_checked(2))
        else {
            return Ok(());
        };
        if ethertype == ETHERTYPE_EAPOL.to_be_bytes() {
            return if group || open {
                Ok(())
            } else {
                self.eapol(payload, protected)
            };
        }
        if !protected && !open {
            return Ok(());
        }
        self.counters.received += 1;
        self.inbox
            .push_back([&frame[4..10], &frame[16..22], ethertype, payload].concat());
        Ok(())
    }

    /// Several Ethernet frames in one. The flag that says so is not
    /// authenticated, so an ordinary frame could be passed off as this; it
    /// would start with a SNAP header (CVE-2020-24588).
    fn aggregate(&mut self, mut body: &[u8]) {
        if body.starts_with(&SNAP) {
            log::warn!("dropped a forged aggregate");
            return;
        }
        while let Some((header, rest)) = body.split_at_checked(ETHERNET_HEADER) {
            let len = usize::from(u16::from_be_bytes([header[12], header[13]]));
            let Some((part, _)) = rest.split_at_checked(len) else {
                return;
            };
            if header[..6] == self.own.0
                && header[6..12] != self.own.0
                && let Some(rest) = part.strip_prefix(&SNAP)
                && rest.len() >= 2
                && rest[..2] != ETHERTYPE_EAPOL.to_be_bytes()
            {
                self.counters.received += 1;
                self.inbox.push_back([&header[..12], rest].concat());
            }
            let used = (ETHERNET_HEADER + len).next_multiple_of(4);
            body = body.get(used..).unwrap_or(&[]);
        }
    }

    fn eapol(&mut self, message: &[u8], protected: bool) -> Result<(), StationError> {
        let Some(supplicant) = &mut self.supplicant else {
            return Ok(());
        };
        let Action {
            reply,
            pairwise,
            group,
            integrity,
        } = match supplicant.handle(message) {
            Ok(action) => action,
            Err(e) => {
                log::info!("handshake message ignored: {e:?}");
                return Ok(());
            }
        };
        log::info!(
            "handshake message answered, pairwise key: {}, group key: {}",
            pairwise.is_some(),
            group.is_some()
        );
        // The access point may not have its keys yet, so answer in kind.
        let mut frame = self.network.bssid.0.to_vec();
        frame.extend(self.own.0);
        frame.extend(ETHERTYPE_EAPOL.to_be_bytes());
        frame.extend(reply);
        self.transmit(&frame, protected, TID_CONTROL)?;
        self.answers += 1;

        if let Some(key) = pairwise {
            self.tx_key = Some(TxKey::new(key.clone(), 0));
            self.lost_before += self.rx_key.as_ref().map_or(0, RxKey::lost);
            self.rx_key = Some(RxKey::new(key, 0));
        }
        if let Some(group) = group {
            let slot = &mut self.group_keys[usize::from(group.id)];
            // The same key again must not make old frames acceptable.
            if !slot.as_ref().is_some_and(|k| k.same_key(&group.key)) {
                *slot = Some(RxKey::new(group.key, group.sequence));
                self.counters.group_updates += 1;
            }
        }
        if let Some(key) = integrity
            && !self
                .integrity_key
                .as_ref()
                .is_some_and(|k| k.same_key(key.key()))
        {
            self.integrity_key = Some(key);
        }
        Ok(())
    }

    /// Whether `send` would not have to wait. Nothing is received while it
    /// does, so callers with much to send should ask first.
    pub fn has_room(&mut self) -> Result<bool, StationError> {
        let room = self.chip.has_room()?;
        if let Bundling::On(before) = self.bundling
            && self.chip.tx_counters().unknown - before >= TOO_MANY_UNKNOWN
        {
            log::warn!("bundles get stuck, back to single frames");
            self.stop_bundles()?;
        }
        Ok(room)
    }

    /// Sends an Ethernet frame, encrypted unless the network is open.
    pub fn send(&mut self, ethernet: &[u8]) -> Result<(), StationError> {
        self.ask_to_bundle()?;
        self.transmit(ethernet, self.method.is_some(), TID_DATA)
    }

    fn transmit(&mut self, ethernet: &[u8], protect: bool, tid: u8) -> Result<(), StationError> {
        assert!(ethernet.len() >= ETHERNET_HEADER, "short Ethernet frame");
        let to = Mac(ethernet[..6].try_into().unwrap());
        let mut header = header([FC_DATA, TO_DS], self.network.bssid, self.own, to);
        if self.has_quality() {
            header[0] |= QOS;
            header.extend([tid, 0]);
        }
        // The chip wants the body aligned to four bytes.
        let alignment = header.len().next_multiple_of(4) - header.len();
        let mut body = [&SNAP, &ethernet[12..]].concat();
        let overhead = if protect { ccmp::OVERHEAD } else { 0 };
        if tx::fills_packet(header.len() + alignment + body.len() + overhead) {
            // Padding after the end of the packet inside, which has its own
            // length, as in short Ethernet frames.
            body.extend([0; 4]);
        }
        let header_len = header.len();
        let mut frame = if protect {
            self.tx_key
                .as_mut()
                .and_then(|key| key.protect(&header, &body))
                .ok_or(StationError::KeyExhausted)?
        } else {
            [header, body].concat()
        };
        frame.splice(header_len..header_len, vec![0; alignment]);
        self.activity.last_sent = Some(Instant::now());
        self.activity.largest_sent = self.activity.largest_sent.max(frame.len());
        let bundled = tid == TID_DATA && matches!(self.bundling, Bundling::On(_));
        self.chip
            .send_data(&frame, tid, bundled, self.network.protection)?;
        if tid == TID_DATA {
            self.next_sequence = (self.next_sequence + 1) % 4096;
        }
        Ok(())
    }

    /// Unpredictable number for the caller's own protocols.
    pub fn seed(&self) -> u64 {
        u64::from_le_bytes(random()[..8].try_into().unwrap())
    }

    pub fn counters(&self) -> Counters {
        Counters {
            lost: self.lost_before + self.rx_key.as_ref().map_or(0, RxKey::lost),
            ..self.counters
        }
    }

    /// Counters since the last call, by hardware rate code.
    pub fn take_rates(&mut self) -> BTreeMap<u8, RateCounters> {
        std::mem::take(&mut self.rates)
    }

    pub fn chip(&mut self) -> &mut Chip<T> {
        &mut self.chip
    }

    pub fn tx_counters(&self) -> TxCounters {
        self.chip.tx_counters()
    }

    /// Says goodbye, if possible, and gives the chip back.
    pub fn leave(mut self) -> Chip<T> {
        let sent = self.send_management(FC_DEAUTH, &REASON_LEAVING.to_le_bytes());
        if let Err(e) = sent.and_then(|()| {
            let deadline = Instant::now() + Duration::from_millis(100);
            self.chip.poll_events(deadline).map(drop)
        }) {
            log::info!("could not say goodbye: {e}");
        }
        self.chip
    }
}

/// 802.11 header. The hardware fills in the duration, the firmware the
/// sequence number.
fn header(control: [u8; 2], to: Mac, from: Mac, third: Mac) -> Vec<u8> {
    let mut h = control.to_vec();
    h.extend([0, 0]);
    h.extend(to.0);
    h.extend(from.0);
    h.extend(third.0);
    h.extend([0, 0]);
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::htc::{self, Message};
    use crate::radio::Second;
    use crate::wpa::tests::{Authenticator, INTEGRITY};
    use crate::wpa::{RSN_BODY, RSN_BODY_SAE};

    const AP: Mac = Mac([2, 0, 0, 0, 0, 2]);
    const STA: Mac = Mac([2, 0, 0, 0, 0, 1]);
    const HOST: [u8; 6] = [2, 0, 0, 0, 0, 3];
    const MASTER: [u8; 32] = [3; 32];

    /// An access point behind the firmware's interface.
    struct FakeAp {
        events: VecDeque<(u8, Vec<u8>)>,
        air: VecDeque<Vec<u8>>,
        wmi: Vec<(u16, Vec<u8>)>,
        auth: Authenticator,
        /// Management requests to lose.
        lose: usize,
        refuse: bool,
        lose_fourth: bool,
        keys: Option<(TxKey, RxKey)>,
        temporal: [u8; 16],
        group: TxKey,
        got: Vec<Vec<u8>>,
        last_beacon: Instant,
        beacons: bool,
        full_offer: bool,
        actions: Vec<Vec<u8>>,
        /// Data headers of the firmware: kind and TID.
        kinds: Vec<(u8, u8)>,
        /// Keep the statuses to itself.
        silent: bool,
        wide: bool,
        open: bool,
        /// WPA3 with this password.
        password: Option<sae::Password>,
        /// Asks for tokens this often.
        tokens: usize,
        /// Turns this many associations down for now.
        later: usize,
        commits: usize,
        exchange: Option<sae::Shared>,
        strangers: usize,
        /// Numbers the frames to one station from here on.
        sequence: Option<u16>,
        /// Damaged copies go out before every frame.
        noise: Option<Dice>,
    }

    impl FakeAp {
        fn new(master: [u8; 32]) -> Self {
            FakeAp {
                events: VecDeque::new(),
                air: VecDeque::new(),
                wmi: Vec::new(),
                auth: Authenticator::new(Method::Psk, master, AP, STA),
                lose: 0,
                refuse: false,
                lose_fourth: false,
                keys: None,
                temporal: [0; 16],
                group: TxKey::new([9; 16].into(), 1),
                got: Vec::new(),
                last_beacon: Instant::now(),
                beacons: true,
                full_offer: false,
                actions: Vec::new(),
                kinds: Vec::new(),
                silent: false,
                wide: false,
                open: false,
                password: None,
                tokens: 0,
                later: 0,
                commits: 0,
                exchange: None,
                strangers: 0,
                sequence: None,
                noise: None,
            }
        }

        fn transmit(&mut self, frame: &[u8]) {
            if let Some(mut dice) = self.noise.take() {
                for _ in 0..dice.below(4) {
                    let bad = dice.damage(frame);
                    self.transmit(&bad);
                }
                self.noise = Some(dice);
            }
            let mut frame = frame.to_vec();
            if frame[0] & 0x8c == 0x88 {
                frame.splice(26..26, [0, 0]);
            }
            let mut payload = vec![0u8; 40];
            payload[8..10].copy_from_slice(&((frame.len() + 4) as u16).to_be_bytes());
            payload[10] = 0x08;
            payload[12] = 40;
            payload.extend(frame);
            payload.extend([0; 4]);
            let message = htc::frame(3, &payload);
            let mut out = (message.len() as u16).to_le_bytes().to_vec();
            out.extend([0x00, 0x4e]);
            out.extend(message);
            self.air.push_back(out);
        }

        fn management(&mut self, kind: u8, body: &[u8]) {
            let frame = [header([kind, 0], STA, AP, AP), body.to_vec()].concat();
            self.transmit(&frame);
        }

        fn eapol(&mut self, message: &[u8]) {
            let header = header([FC_DATA, FROM_DS], STA, AP, AP);
            let body = [&SNAP, &ETHERTYPE_EAPOL.to_be_bytes()[..], message].concat();
            let frame = match &mut self.keys {
                Some((tx, _)) => tx.protect(&header, &body).unwrap(),
                None => [header, body].concat(),
            };
            self.transmit(&frame);
        }

        fn third(&mut self) {
            let rsn = match self.password {
                Some(_) => RSN_BODY_SAE,
                None => RSN_BODY,
            };
            let third = self.auth.third(&rsn, 1, [9; 16]);
            self.eapol(&third);
        }

        /// A QoS frame from a wired host, as real networks send them.
        fn deliver(&mut self, group: bool, payload: &[u8]) {
            let to = if group { Mac([0xff; 6]) } else { STA };
            let mut header = header([FC_DATA, FROM_DS], to, AP, Mac(HOST));
            if !group {
                header[0] |= QOS;
                if let Some(n) = &mut self.sequence {
                    header[22..].copy_from_slice(&(*n << 4).to_le_bytes());
                    *n = (*n + 1) % 4096;
                }
                header.extend([0, 0]);
            }
            let body = [&SNAP, &[0x08, 0x00][..], payload].concat();
            let key = if group {
                &mut self.group
            } else {
                &mut self.keys.as_mut().unwrap().0
            };
            let frame = key.protect(&header, &body).unwrap();
            self.transmit(&frame);
        }

        fn heard(&mut self, frame: &[u8]) {
            assert_eq!(frame[4..10], AP.0);
            assert_eq!(frame[10..16], STA.0);
            let body = &frame[24..];
            match frame[0] {
                FC_AUTH | FC_ASSOC_REQUEST if self.lose > 0 => self.lose -= 1,
                FC_AUTH if self.password.is_some() => self.prove(body),
                FC_AUTH => {
                    assert_eq!(body, [0, 0, 1, 0, 0, 0]);
                    self.management(FC_AUTH, &[0, 0, 2, 0, 0, 0]);
                }
                FC_ASSOC_REQUEST => {
                    let mut want = vec![0x11, 0x04, 10, 0, 0, 4];
                    want.extend(b"test");
                    want.extend([1, 8, 2, 4, 11, 22, 12, 18, 24, 36]);
                    want.extend([50, 4, 48, 72, 96, 108]);
                    if self.later > 0 {
                        self.later -= 1;
                        self.management(FC_ASSOC_RESPONSE, &[0x11, 0x04, 30, 0]);
                        return;
                    }
                    if self.open {
                        want[0] = 0x01;
                    } else {
                        want.extend([48, 20]);
                        let sae = self.password.is_some();
                        want.extend(if sae { RSN_BODY_SAE } else { RSN_BODY });
                    }
                    if self.auth.direct && !self.full_offer {
                        want.extend([244, 1, DIRECT]);
                    }
                    if self.full_offer {
                        want[12..16].copy_from_slice(&[0x82, 0x84, 0x8b, 0x96]);
                        want.extend([45, 26]);
                        want.extend(high_throughput(self.wide));
                        if self.auth.direct {
                            want.extend([244, 1, DIRECT]);
                        }
                        want.extend([221, 7]);
                        want.extend(MULTIMEDIA);
                    }
                    assert_eq!(body, want);
                    let status = if self.refuse { 17 } else { 0 };
                    self.management(FC_ASSOC_RESPONSE, &[0x11, 0x04, status, 0, 5, 0xc0]);
                    if !self.refuse && !self.open {
                        let first = self.auth.first();
                        self.eapol(&first);
                    }
                }
                FC_DATA => self.heard_data(frame, 24),
                0x88 => {
                    assert_eq!(frame[26..28], [0, 0]);
                    let mut frame = frame.to_vec();
                    frame.drain(26..28);
                    let (_, tid) = self.kinds.last().unwrap();
                    assert_eq!(frame[24..26], [*tid, 0]);
                    self.heard_data(&frame, 26);
                }
                FC_NULL => {}
                FC_DEAUTH | FC_ACTION => {
                    let protected = frame[1] & PROTECTED != 0;
                    let sae = self.password.is_some() && self.keys.is_some();
                    assert_eq!(protected, sae);
                    let body = match &mut self.keys {
                        Some((_, key)) if protected => key.open(frame, 24).unwrap(),
                        _ => body.to_vec(),
                    };
                    if frame[0] == FC_ACTION {
                        self.actions.push(body);
                    }
                }
                other => panic!("frame type {other:#x}"),
            }
        }

        /// The other side of the exchange of WPA3.
        fn prove(&mut self, body: &[u8]) {
            let password = self.password.clone().unwrap();
            let direct = self.auth.direct;
            let status = if direct { 126 } else { 0 };
            assert_eq!(body[..2], [3, 0]);
            if body[2] == 2 {
                assert_eq!(body[4..6], [0, 0]);
                let shared = self.exchange.as_ref().unwrap();
                let Ok(master) = shared.verify(&body[6..]) else {
                    self.management(FC_AUTH, &[3, 0, 2, 0, 15, 0]);
                    return;
                };
                let confirm = shared.confirm(1);
                self.auth = Authenticator::new(Method::Sae, *master, AP, STA);
                self.auth.direct = direct;
                let reply = [&[3, 0, 2, 0, 0, 0], &confirm[..]].concat();
                self.management(FC_AUTH, &reply);
                return;
            }
            assert_eq!(body[2..8], [1, 0, status, 0, 19, 0]);
            self.commits += 1;
            const TOKEN: &[u8] = b"token";
            const ELEMENT: &[u8] = b"\xff\x06\x5dtoken";
            if self.commits <= self.tokens {
                let token = if direct { ELEMENT } else { TOKEN };
                self.management(FC_AUTH, &[&[3, 0, 1, 0, 76, 0, 19, 0], token].concat());
                return;
            }
            let theirs = match (self.tokens > 0, direct) {
                (false, _) => &body[8..],
                (true, true) => body[8..].strip_suffix(ELEMENT).unwrap(),
                (true, false) => body[8..].strip_prefix(TOKEN).unwrap(),
            };
            let exchange = password.start(direct, AP, STA, random).unwrap();
            self.exchange = Some(exchange.answer(theirs).unwrap());
            let head = [3, 0, 1, 0, status, 0, 19, 0];
            let reply = [&head, &exchange.commit()[..]].concat();
            self.management(FC_AUTH, &reply);
        }

        fn heard_data(&mut self, frame: &[u8], header: usize) {
            let protected = frame[1] & PROTECTED != 0;
            let body = if protected {
                self.keys.as_mut().unwrap().1.open(frame, header).unwrap()
            } else {
                frame[header..].to_vec()
            };
            if body[6..8] != ETHERTYPE_EAPOL.to_be_bytes() {
                assert_eq!(protected, !self.open);
                self.got.push([&frame[16..22], &body[6..]].concat());
                return;
            }
            let message = &body[8..];
            // Message 2 carries the RSN element, message 4 nothing.
            if message.len() > 99 && (self.keys.is_some() || !self.auth.expects(message)) {
                // The answer to somebody else.
                self.strangers += 1;
            } else if message.len() > 99 {
                self.temporal = self.auth.second(message);
                self.third();
            } else if self.lose_fourth {
                self.lose_fourth = false;
                self.third();
            } else {
                let pairwise = message[6] & 8 != 0;
                assert!(pairwise || self.keys.is_some());
                self.auth.confirm(message, pairwise);
                if self.keys.is_none() {
                    self.keys = Some((
                        TxKey::new(self.temporal.into(), 0),
                        RxKey::new(self.temporal.into(), 0),
                    ));
                }
            }
        }
    }

    impl Transport for FakeAp {
        fn send(&mut self, frame: &[u8]) -> Result<(), Error> {
            assert!(!frame.len().is_multiple_of(64));
            let Ok(Message::Frame(f)) = htc::parse(frame) else {
                panic!()
            };
            let id = u16::from_be_bytes([f.payload[0], f.payload[1]]);
            self.wmi.push((id, f.payload[4..].to_vec()));
            self.events.push_back((1, f.payload[..4].to_vec()));
            Ok(())
        }

        fn receive(&mut self, _: Instant) -> Result<Option<(u8, Vec<u8>)>, Error> {
            Ok(self.events.pop_front())
        }

        fn send_data(&mut self, packet: &[u8]) -> Result<(), Error> {
            assert!(!packet.len().is_multiple_of(512));
            assert_eq!(packet[2..4], [0x7e, 0x69]);
            assert_eq!(
                usize::from(u16::from_le_bytes([packet[0], packet[1]])),
                packet.len() - 4
            );
            let Ok(Message::Frame(f)) = htc::parse(&packet[4..]) else {
                panic!()
            };
            let (header, cookie) = match f.endpoint {
                5 => (8, f.payload[6]),
                6 => {
                    assert_eq!(f.payload[1..3], [1, 0]);
                    self.kinds.push((f.payload[0], f.payload[3]));
                    (12, f.payload[10])
                }
                other => panic!("endpoint {other}"),
            };
            if !self.silent {
                let status = vec![0x10, 0x07, 0, 0, 1, cookie, 0x50, 1];
                self.events.push_back((1, status));
            }
            self.heard(&f.payload[header..]);
            Ok(())
        }

        fn receive_data(&mut self, _: Instant) -> Result<Option<Vec<u8>>, Error> {
            if self.beacons && self.last_beacon.elapsed() > Duration::from_millis(100) {
                self.last_beacon = Instant::now();
                self.management(FC_BEACON, &[0; 12]);
            }
            if self.air.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(self.air.pop_front())
        }
    }

    fn network() -> Beacon {
        Beacon {
            bssid: AP,
            ssid: b"test".to_vec(),
            channel: Some(6),
            security: crate::rx::Security::Wpa2,
            rsn: Some(RSN_BODY.to_vec()),
            rsn_extension: None,
            rates: vec![0x82, 0x84, 0x8b, 0x96, 12, 18, 24, 36, 48, 72, 96, 108],
            capabilities: 0x0411,
            protection: false,
            high_throughput: None,
        }
    }

    fn psk() -> Access {
        Access {
            master_key: Some(MASTER.into()),
            password: None,
        }
    }

    fn join(ap: FakeAp) -> Result<Station<FakeAp>, StationError> {
        join_with(ap, Offer::default())
    }

    fn join_with(ap: FakeAp, offer: Offer) -> Result<Station<FakeAp>, StationError> {
        Station::join(Chip::for_tests(ap), STA, network(), &psk(), offer).map_err(|(e, _)| e)
    }

    #[test]
    fn full_offer_and_aggregates() {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        let offer = Offer {
            basic_rates: true,
            multimedia: true,
            high_throughput: true,
        };
        let mut station = join_with(ap, offer).unwrap();
        let ap = &mut station.chip.transport;

        let part = |to: [u8; 6], data: &[u8]| {
            let mut p = [&to[..], &HOST].concat();
            p.extend(((SNAP.len() + 2 + data.len()) as u16).to_be_bytes());
            p.extend(SNAP);
            p.extend([0x08, 0x00]);
            p.extend(data);
            p.resize(p.len().next_multiple_of(4), 0);
            p
        };
        let mut header = header([FC_DATA | QOS, FROM_DS], STA, AP, AP);
        header.extend([0x80, 0]);
        let body = [
            part(STA.0, b"one"),
            part([4; 6], b"no"),
            part(STA.0, b"three"),
        ]
        .concat();
        let frame = ap.keys.as_mut().unwrap().0.protect(&header, &body).unwrap();
        ap.transmit(&frame);
        // An ordinary frame passed off as an aggregate.
        let body = [&SNAP[..], &[0x08, 0x00], &[0; 40]].concat();
        let frame = ap.keys.as_mut().unwrap().0.protect(&header, &body).unwrap();
        ap.transmit(&frame);

        for data in [&b"one"[..], b"three"] {
            let got = station.receive(soon()).unwrap().unwrap();
            assert_eq!(got, [&STA.0, &HOST[..], &[0x08, 0x00], data].concat());
        }
        assert_eq!(station.receive(soon()).unwrap(), None);
    }

    #[test]
    fn bundles_are_put_in_order() {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        let mut station = join_with(ap, Offer::FULL).unwrap();
        let ap = &mut station.chip.transport;
        // Window of 64 for TID 0 from sequence number 4095, as recorded.
        ap.management(FC_ACTION, &[3, 0, 1, 3, 0x10, 0, 0, 0xf0, 0xff]);
        // TIDs from 8 on do not exist here.
        ap.management(FC_ACTION, &[3, 0, 2, 0x23, 0x10, 0, 0, 0, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        let ap = &mut station.chip.transport;
        assert_eq!(
            ap.actions,
            [
                [3, 1, 1, 0, 0, 2, 0x10, 0, 0],
                [3, 1, 2, 37, 0, 0x23, 0x10, 0, 0]
            ]
        );

        let mut frames: Vec<Vec<u8>> = (0u16..8)
            .map(|n| {
                let mut header = header([FC_DATA | QOS, FROM_DS], STA, AP, Mac(HOST));
                header[22..].copy_from_slice(&(((4095 + n) % 4096) << 4).to_le_bytes());
                header.extend([0, 0]);
                let body = [&SNAP[..], &[0x08, 0x00, n as u8]].concat();
                ap.keys.as_mut().unwrap().0.protect(&header, &body).unwrap()
            })
            .collect();
        // Number 3 comes last, 5 never, and 1 twice.
        for n in [1, 2, 0, 1, 4, 6, 7, 3] {
            ap.transmit(&frames[n]);
        }
        let mut got = Vec::new();
        while let Some(frame) = station.receive(soon()).unwrap() {
            got.push(frame[14]);
        }
        assert_eq!(got, [0, 1, 2, 3, 4, 6, 7]);
        assert_eq!(station.counters().replayed, 1);

        // Too late, and a request that closes the session.
        let ap = &mut station.chip.transport;
        ap.transmit(&frames.remove(5));
        ap.management(FC_ACTION, &[3, 2, 0, 0x08, 1, 0]);
        ap.deliver(false, b"after");
        let frame = station.receive(soon()).unwrap().unwrap();
        assert_eq!(frame[14..], *b"after");
        assert!(station.sessions[0].is_none());

        // The access point can also say that it gave up.
        let ap = &mut station.chip.transport;
        ap.management(FC_ACTION, &[3, 0, 3, 3, 0x10, 0, 0, 0, 0]);
        let mut header = header([FC_DATA | QOS, FROM_DS], STA, AP, Mac(HOST));
        header[22..].copy_from_slice(&(2u16 << 4).to_le_bytes());
        header.extend([0, 0]);
        let body = [&SNAP[..], &[0x08, 0x00, 9]].concat();
        let frame = ap.keys.as_mut().unwrap().0.protect(&header, &body).unwrap();
        ap.transmit(&frame);
        let mut request = vec![FC_BLOCK_ACK_REQUEST, 0, 0, 0];
        request.extend(STA.0);
        request.extend(AP.0);
        request.extend([4, 0]);
        request.extend((2u16 << 4).to_le_bytes());
        ap.transmit(&request);
        let soon = Instant::now() + Duration::from_millis(60);
        assert_eq!(station.receive(soon).unwrap().unwrap()[14], 9);
    }

    fn wide_network() -> Beacon {
        Beacon {
            high_throughput: Some(HighThroughput {
                capabilities: 0x19ef,
                rates: 0xff,
                second: Some(Second::Above),
            }),
            ..network()
        }
    }

    fn join_wide(ap: impl FnOnce(&mut FakeAp)) -> Station<FakeAp> {
        let mut fake = FakeAp::new(MASTER);
        fake.full_offer = true;
        fake.wide = true;
        ap(&mut fake);
        let mut chip = Chip::for_tests(fake);
        chip.channel = Channel::new(6).unwrap().widen(Second::Above).unwrap();
        let joined = Station::join(chip, STA, wide_network(), &psk(), Offer::FULL);
        joined.map_err(|(e, _)| e).unwrap()
    }

    fn ping() -> Vec<u8> {
        [&HOST[..], &STA.0, &[0x08, 0x00], b"ping"].concat()
    }

    fn commands(station: &Station<FakeAp>, id: u16) -> Vec<Vec<u8>> {
        let all = station.chip.transport.wmi.iter();
        all.filter(|w| w.0 == id).map(|w| w.1.clone()).collect()
    }

    /// Everything here is as in a recording of Linux.
    #[test]
    fn sends_bundles() {
        let mut station = join_wide(|_| ());
        let rates = commands(&station, 0x17).pop().unwrap();
        assert_eq!(rates[..9], [1, 1, 0, 0, 0, 0, 0, 0x0e, 12]);
        assert_eq!(rates[39..48], [8, 0, 1, 2, 3, 4, 5, 6, 7]);
        // The handshake stays out of the data's numbering.
        assert_eq!(station.chip.transport.kinds, [(2, 7), (2, 7)]);

        station.send(&ping()).unwrap();
        station.send(&ping()).unwrap();
        let ap = &mut station.chip.transport;
        assert_eq!(ap.actions, [[3, 0, 1, 2, 0x10, 0, 0, 0, 0]]);
        // Someone else's answer, then ours.
        ap.management(FC_ACTION, &[3, 1, 9, 0, 0, 2, 0x10, 0, 0]);
        ap.management(FC_ACTION, &[3, 1, 1, 0, 0, 2, 0x10, 0, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        assert_eq!(commands(&station, 0x19), [[1, 0, 1, 0]]);
        station.send(&ping()).unwrap();
        let ap = &mut station.chip.transport;
        assert_eq!(ap.kinds[2..], [(2, 0), (2, 0), (1, 0)]);
        assert_eq!((ap.got.len(), ap.actions.len()), (3, 1));

        // The access point ends it.
        ap.management(FC_ACTION, &[3, 2, 0, 0, 1, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        assert_eq!(commands(&station, 0x19).last().unwrap(), &[1, 0, 0, 0]);
        station.send(&ping()).unwrap();
        assert_eq!(station.chip.transport.kinds.last(), Some(&(2, 0)));
        assert_eq!(station.chip.transport.actions.len(), 1);
    }

    #[test]
    fn lives_without_bundles() {
        // Refused.
        let mut station = join_wide(|_| ());
        station.send(&ping()).unwrap();
        let ap = &mut station.chip.transport;
        ap.management(FC_ACTION, &[3, 1, 1, 37, 0, 2, 0x10, 0, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        assert_eq!(station.bundling, Bundling::Never);

        // Never answered: asked again, with the current number.
        let mut station = join_wide(|_| ());
        for _ in 0..5 {
            station.send(&ping()).unwrap();
            if let Bundling::Asking(_, Some(since)) = &mut station.bundling {
                *since -= BUNDLE_TIMEOUT;
            }
        }
        assert_eq!(station.bundling, Bundling::Never);
        let ap = &station.chip.transport;
        let starts: Vec<_> = ap.actions.iter().map(|a| (a[2], a[7])).collect();
        assert_eq!(starts, [(1, 0), (2, 0x10), (3, 0x20)]);
        assert_eq!(ap.got.len(), 5);

        // A window that the firmware would not respect.
        let mut station = join_wide(|_| ());
        station.send(&ping()).unwrap();
        let ap = &mut station.chip.transport;
        ap.management(FC_ACTION, &[3, 1, 1, 0, 0, 2, 0x02, 0, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        let ap = &station.chip.transport;
        assert_eq!(ap.actions[1], [3, 2, 0, 0x08, 1, 0]);
        assert!(commands(&station, 0x19).is_empty());
    }

    #[test]
    fn stuck_bundles_are_given_up() {
        let mut station = join_wide(|_| ());
        station.send(&ping()).unwrap();
        let ap = &mut station.chip.transport;
        ap.management(FC_ACTION, &[3, 1, 1, 0, 0, 2, 0x10, 0, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        station.chip.transport.silent = true;
        for _ in 0..2 {
            while station.has_room().unwrap() {
                station.send(&ping()).unwrap();
            }
            std::thread::sleep(Duration::from_millis(1100));
        }
        assert!(station.has_room().unwrap());
        assert_eq!(station.bundling, Bundling::Never);
        assert_eq!(commands(&station, 0x19).last().unwrap(), &[1, 0, 0, 0]);
    }

    #[test]
    fn follows_the_width() {
        let mut station = join_wide(|_| ());
        let beacon = |operation: u8| {
            let mut body = vec![0; 12];
            body.extend([45, 26, 0xef, 0x19, 0x17, 0xff]);
            body.extend([0; 22]);
            body.extend([61, 22, 6, operation]);
            body.extend([0; 20]);
            body
        };
        for (operation, flags) in [(0, 0x0c), (0x05, 0x0e)] {
            let ap = &mut station.chip.transport;
            ap.management(FC_BEACON, &beacon(operation));
            assert_eq!(station.receive(soon()).unwrap(), None);
            assert_eq!(commands(&station, 0x17).last().unwrap()[7], flags);
        }
        // Beacons that say nothing new change nothing.
        assert_eq!(commands(&station, 0x17).len(), 3);
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(200)
    }

    #[test]
    fn joins_and_exchanges_data() {
        let mut station = join(FakeAp::new(MASTER)).unwrap();
        let ids: Vec<u16> = station.chip.transport.wmi.iter().map(|w| w.0).collect();
        // Interface, own node, limits, BSSID, peer, rates, association, slot.
        assert_eq!(ids, [0x13, 0x10, 0x18, 0x15, 0x10, 0x17, 0x15, 0x15]);
        let sizes: Vec<_> = station
            .chip
            .transport
            .wmi
            .iter()
            .map(|w| w.1.len())
            .collect();
        assert_eq!(sizes[..6], [12, 22, 8, 16, 22, 70]);

        let sent = [&HOST[..], &STA.0, &[0x08, 0x00], b"ping"].concat();
        station.send(&sent).unwrap();
        let ap = &mut station.chip.transport;
        assert_eq!(ap.got, [[&HOST[..], &[0x08, 0x00], b"ping"].concat()]);
        ap.deliver(false, b"pong");
        ap.deliver(true, b"to all");
        let frame = station.receive(soon()).unwrap().unwrap();
        assert_eq!(frame, [&STA.0, &HOST[..], &[0x08, 0x00], b"pong"].concat());
        let frame = station.receive(soon()).unwrap().unwrap();
        assert_eq!(frame, [&[0xff; 6], &HOST[..], &[8, 0], b"to all"].concat());

        // A new group key, exchanged under the pairwise key.
        let update = station.chip.transport.auth.group(2, [8; 16]);
        station.chip.transport.eapol(&update);
        assert_eq!(station.receive(soon()).unwrap(), None);
        station.chip.transport.group = TxKey::new([8; 16].into(), 2);
        station.chip.transport.deliver(true, b"again");
        assert!(station.receive(soon()).unwrap().is_some());
        let c = station.counters();
        assert_eq!((c.received, c.undecryptable, c.group_updates), (3, 0, 2));
        let tx = station.tx_counters();
        assert_eq!((tx.acked, tx.failed), (tx.sent, 0));
    }

    #[test]
    fn sends_every_length() {
        for mut station in [join(FakeAp::new(MASTER)).unwrap(), join_wide(|_| ())] {
            for len in 0..=1500 {
                let sent = [&HOST[..], &STA.0, &[8, 0], &vec![7; len]].concat();
                station.send(&sent).unwrap();
                let got = station.chip.transport.got.pop().unwrap();
                let (data, padding) = got[8..].split_at(len);
                assert_eq!(data, vec![7; len]);
                assert!(padding.is_empty() || padding == [0; 4]);
            }
        }
    }

    #[test]
    fn survives_losses() {
        let mut ap = FakeAp::new(MASTER);
        ap.lose = 2;
        ap.lose_fourth = true;
        let mut station = join(ap).unwrap();
        station.receive(soon()).unwrap();
        station.chip.transport.deliver(false, b"x");
        assert!(station.receive(soon()).unwrap().is_some());
    }

    #[test]
    fn clear_and_replayed_frames_are_dropped() {
        let mut station = join(FakeAp::new(MASTER)).unwrap();
        let ap = &mut station.chip.transport;
        let mut clear = header([FC_DATA, FROM_DS], STA, AP, Mac(HOST));
        clear.extend(SNAP);
        clear.extend([0x08, 0x00, 1, 2, 3]);
        ap.transmit(&clear);
        ap.deliver(false, b"x");
        let again = ap.air.back().unwrap().clone();
        ap.air.push_back(again);
        assert!(station.receive(soon()).unwrap().is_some());
        assert_eq!(station.receive(soon()).unwrap(), None);
        assert_eq!(station.counters().replayed, 1);
    }

    /// Whatever anyone sends in the access point's name, nothing gets
    /// through without the key, and nothing breaks.
    #[test]
    fn random_frames_are_harmless() {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        let mut station = join_with(ap, Offer::FULL).unwrap();
        let mut state = 0x9271u64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..300 {
            for _ in 0..200 {
                let kind = [FC_ACTION, FC_DATA | QOS, FC_DATA, FC_BLOCK_ACK_REQUEST];
                let kind = kind[random() as usize % 4];
                let flags = FROM_DS | [0, PROTECTED, RETRY, MORE_FRAGMENTS][random() as usize % 4];
                let mut frame = header([kind, flags], STA, AP, Mac(HOST));
                frame[22..].copy_from_slice(&(random() as u16 & 0xfff0).to_le_bytes());
                if kind == FC_ACTION {
                    frame.extend([BLOCK_ACK, random() as u8 % 3]);
                }
                let len = random() as usize % 60;
                frame.extend((0..len).map(|_| random() as u8));
                if kind == FC_BLOCK_ACK_REQUEST {
                    frame.truncate(16 + random() as usize % 9);
                }
                if kind & 0x8c == 0x88 && frame.len() < 26 {
                    continue;
                }
                station.chip.transport.transmit(&frame);
            }
            while !station.chip.transport.air.is_empty() {
                station.step(Instant::now(), None).unwrap();
            }
        }
        assert_eq!(station.receive(soon()).unwrap(), None);
        assert!(station.sessions.iter().any(Option::is_some));
        assert_eq!(station.counters().received, 0);
    }

    #[test]
    fn failures_are_told_apart() {
        let mut ap = FakeAp::new(MASTER);
        ap.refuse = true;
        assert!(matches!(
            join(ap),
            Err(StationError::Refused { status: 17, .. })
        ));

        let mut ap = FakeAp::new(MASTER);
        ap.lose = usize::MAX;
        assert!(matches!(
            join(ap),
            Err(StationError::NoAnswer("authentication"))
        ));

        let mut station = join(FakeAp::new(MASTER)).unwrap();
        station.chip.transport.management(FC_DEAUTH, &[2, 0]);
        assert!(matches!(
            station.receive(soon()),
            Err(StationError::Disconnected { reason: 2 })
        ));

        let mut station = join(FakeAp::new(MASTER)).unwrap();
        station.chip.transport.beacons = false;
        station.last_beacon -= BEACON_TIMEOUT;
        assert!(matches!(
            station.receive(soon()),
            Err(StationError::BeaconsLost)
        ));
    }

    fn open_network() -> Beacon {
        Beacon {
            security: crate::rx::Security::Open,
            rsn: None,
            capabilities: 0x0401,
            ..wide_network()
        }
    }

    #[test]
    fn open_networks() {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        ap.open = true;
        let chip = Chip::for_tests(ap);
        let joined = Station::join(chip, STA, open_network(), &Access::default(), Offer::FULL);
        let mut station = joined.map_err(|(e, _)| e).unwrap();
        for len in 0..=1500 {
            let sent = [&HOST[..], &STA.0, &[8, 0], &vec![7; len]].concat();
            station.send(&sent).unwrap();
            let got = station.chip.transport.got.pop().unwrap();
            assert_eq!(got[8..][..len], vec![7; len]);
        }

        let ap = &mut station.chip.transport;
        let mut plain = |flags: u8, ethertype: [u8; 2], payload: &[u8]| {
            let mut frame = header([FC_DATA, FROM_DS | flags], STA, AP, Mac(HOST));
            frame.extend(SNAP);
            frame.extend(ethertype);
            frame.extend(payload);
            ap.transmit(&frame);
        };
        // Nothing here is encrypted, and there is no handshake.
        plain(PROTECTED, [8, 0], b"no key for this");
        plain(0, ETHERTYPE_EAPOL.to_be_bytes(), &[0; 99]);
        plain(0, [8, 0], b"hello");
        let frame = station.receive(soon()).unwrap().unwrap();
        assert_eq!(frame, [&STA.0, &HOST[..], &[8, 0], b"hello"].concat());
        assert_eq!(station.receive(soon()).unwrap(), None);
    }

    fn sae_network(direct: bool) -> Beacon {
        Beacon {
            security: crate::rx::Security::Wpa3,
            rsn: Some(RSN_BODY_SAE.to_vec()),
            rsn_extension: direct.then(|| vec![DIRECT]),
            ..wide_network()
        }
    }

    fn sae_only(password: &[u8]) -> Access {
        Access {
            master_key: None,
            password: Some(sae::Password::new(b"test", password)),
        }
    }

    fn join_sae(
        direct: bool,
        password: &[u8],
        change: impl Fn(&mut FakeAp),
    ) -> Result<Station<FakeAp>, StationError> {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        ap.auth.direct = direct;
        ap.password = sae_only(b"password").password;
        change(&mut ap);
        let chip = Chip::for_tests(ap);
        let network = sae_network(direct);
        Station::join(chip, STA, network, &sae_only(password), Offer::FULL).map_err(|(e, _)| e)
    }

    #[test]
    fn wpa3() {
        for direct in [false, true] {
            let mut station = join_sae(direct, b"password", |ap| {
                ap.tokens = 2;
                ap.lose = 1;
                ap.later = 1;
            })
            .unwrap();
            station.chip.transport.deliver(false, b"hello");
            station.chip.transport.deliver(true, b"everybody");
            assert!(
                station
                    .receive(soon())
                    .unwrap()
                    .unwrap()
                    .ends_with(b"hello")
            );
            assert!(
                station
                    .receive(soon())
                    .unwrap()
                    .unwrap()
                    .ends_with(b"everybody")
            );
            let sent = [&HOST[..], &STA.0, &[8, 0], b"out"].concat();
            station.send(&sent).unwrap();
            // The request for bundles is protected, which `heard` checks.
            let ap = station.leave().transport;
            assert_eq!(ap.got.len(), 1);
            assert_eq!(ap.actions[0][..2], [BLOCK_ACK, ADDBA_REQUEST]);

            let wrong = join_sae(direct, b"passw0rd", |_| {}).err();
            assert!(matches!(
                wrong,
                Some(StationError::Handshake { answered: true })
            ));
        }
    }

    #[test]
    fn forged_goodbyes_are_ignored() {
        let mut station = join_sae(true, b"password", |_| {}).unwrap();
        let to_all = [header([FC_DEAUTH, 0], Mac([0xff; 6]), AP, AP), vec![2, 0]].concat();
        let ap = &mut station.chip.transport;
        ap.management(FC_DEAUTH, &[2, 0]);
        ap.management(FC_DISASSOC, &[8, 0]);
        ap.transmit(&to_all);
        let old = crate::bip::protect(&INTEGRITY, 4, 7, &to_all);
        ap.transmit(&old);
        let wrong = crate::bip::protect(&[5; 16], 4, 8, &to_all);
        ap.transmit(&wrong);
        ap.management(FC_ACTION, &[BLOCK_ACK, ADDBA_REQUEST, 1, 2, 16, 0, 0, 0, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        assert_eq!(station.counters().forged, 6);
        assert!(station.chip.transport.actions.is_empty());

        // "I do not know you": we ask, and the access point does.
        station.chip.transport.management(FC_DEAUTH, &[6, 0]);
        assert_eq!(station.receive(soon()).unwrap(), None);
        let asked = station.chip.transport.actions[0].clone();
        assert_eq!(asked[..2], [SA_QUERY, SA_QUERY_REQUEST]);
        let protected = |ap: &mut FakeAp, kind: u8, body: &[u8]| {
            let header = header([kind, 0], STA, AP, AP);
            let key = &mut ap.keys.as_mut().unwrap().0;
            let frame = key.protect(&header, body).unwrap();
            ap.transmit(&frame);
        };
        let ap = &mut station.chip.transport;
        protected(
            ap,
            FC_ACTION,
            &[SA_QUERY, SA_QUERY_RESPONSE, asked[2], asked[3]],
        );
        // It asks as well.
        protected(ap, FC_ACTION, &[SA_QUERY, SA_QUERY_REQUEST, 1, 2]);
        station
            .receive(Instant::now() + QUERY_TIMEOUT * 3 / 2)
            .unwrap();
        assert!(station.query.is_none());
        let last = station.chip.transport.actions.last().unwrap();
        assert_eq!(last[..], [SA_QUERY, SA_QUERY_RESPONSE, 1, 2]);

        // Now it does not answer.
        station.chip.transport.management(FC_DEAUTH, &[7, 0]);
        let gone = station.receive(Instant::now() + QUERY_TIMEOUT * 2);
        assert!(matches!(
            gone,
            Err(StationError::Disconnected { reason: 7 })
        ));

        // Genuine ones count.
        let mut station = join_sae(true, b"password", |_| {}).unwrap();
        let real = crate::bip::protect(&INTEGRITY, 4, 8, &to_all);
        station.chip.transport.transmit(&real);
        let gone = station.receive(soon());
        assert!(matches!(
            gone,
            Err(StationError::Disconnected { reason: 2 })
        ));
        let mut station = join_sae(false, b"password", |_| {}).unwrap();
        protected(&mut station.chip.transport, FC_DISASSOC, &[8, 0]);
        let gone = station.receive(soon());
        assert!(matches!(
            gone,
            Err(StationError::Disconnected { reason: 8 })
        ));
    }

    /// Somebody uses the name of a known network without its encryption.
    #[test]
    fn a_key_is_never_dropped() {
        let refused = |network: Beacon, access: &Access| {
            let chip = Chip::for_tests(FakeAp::new(MASTER));
            let Err((e, chip)) = Station::join(chip, STA, network, access, Offer::FULL) else {
                panic!("joined");
            };
            // Not even a word was said.
            assert!(chip.transport.wmi.is_empty());
            matches!(e, StationError::OtherSecurity)
        };
        assert!(refused(open_network(), &psk()));
        assert!(refused(network(), &Access::default()));
        // WPA3 is known, WPA2 is there; and the other way round.
        assert!(refused(network(), &sae_only(b"password")));
        assert!(refused(sae_network(false), &psk()));
    }

    #[test]
    fn network_checks() {
        assert!(check(&open_network()).is_ok());
        let mut n = open_network();
        n.rates = vec![0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108, NEEDS_802_11N];
        assert!(check(&n).is_ok());
        n.rates.push(0xfe); // 802.11ac
        assert!(matches!(check(&n), Err(StationError::Rates)));
        // WEP, or the first WPA.
        let mut n = open_network();
        n.security = crate::rx::Security::Wep;
        assert!(check(&n).is_err());
        assert!(check(&network()).is_ok());
        let mut n = network();
        n.rsn = None;
        assert!(check(&n).is_err());
        let mut n = network();
        // Requires 802.11n.
        n.rates.push(NEEDS_802_11N);
        assert!(check(&n).is_ok());
    }

    /// Repeatable pseudo-random numbers.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as usize % limit
        }

        /// Changes, cuts or extends a frame.
        fn damage(&mut self, frame: &[u8]) -> Vec<u8> {
            let mut out = frame.to_vec();
            for _ in 0..=self.below(3) {
                match self.below(8) {
                    0 => out.truncate(self.below(out.len() + 1).max(26)),
                    1 => {
                        let more = self.below(40);
                        out.extend((0..more).map(|_| self.below(256) as u8));
                    }
                    2 => {
                        let at = self.below(out.len());
                        out[at] = self.below(256) as u8;
                    }
                    // Mostly where it hurts: the header and what follows it.
                    3..6 => {
                        let at = self.below(out.len().min(48));
                        out[at] ^= 1 << self.below(8);
                    }
                    _ => {
                        let at = self.below(out.len());
                        out[at] ^= 1 << self.below(8);
                    }
                }
            }
            out
        }
    }

    /// What the access point has on the air, as a listener records it.
    fn recorded(ap: &mut FakeAp, sending: impl FnOnce(&mut FakeAp)) -> Vec<u8> {
        sending(ap);
        ap.air.pop_back().unwrap()
    }

    fn everything(station: &mut Station<FakeAp>) -> Vec<Vec<u8>> {
        let mut got = Vec::new();
        while let Some(frame) = station.receive(soon()).unwrap() {
            got.push(frame);
        }
        got
    }

    /// Repeated handshake messages must not make packet numbers start again
    /// (CVE-2017-13077 to 13082). The fake access point panics if one comes
    /// twice.
    #[test]
    fn krack() {
        for sae in [false, true] {
            let mut station = match sae {
                true => join_sae(true, b"password", |_| {}).unwrap(),
                false => join(FakeAp::new(MASTER)).unwrap(),
            };
            let out = [&HOST[..], &STA.0, &[8, 0], b"out"].concat();
            station.send(&out).unwrap();
            let ap = &mut station.chip.transport;
            let data = recorded(ap, |ap| ap.deliver(false, b"data"));
            let to_all = recorded(ap, |ap| ap.deliver(true, b"to all"));
            // The access point repeats message 3, as if 4 was lost.
            let third = recorded(ap, FakeAp::third);
            for frame in [&data, &to_all, &third] {
                ap.air.push_back(frame.clone());
            }
            assert_eq!(everything(&mut station).len(), 2);
            station.send(&out).unwrap();
            // The attacker repeats everything.
            for _ in 0..3 {
                let ap = &mut station.chip.transport;
                for frame in [&third, &data, &to_all] {
                    ap.air.push_back(frame.clone());
                }
                assert!(everything(&mut station).is_empty());
                station.send(&out).unwrap();
            }
            // A new key for everybody, and then the message again.
            let ap = &mut station.chip.transport;
            let update = ap.auth.group(2, [8; 16]);
            let update = recorded(ap, |ap| ap.eapol(&update));
            ap.group = TxKey::new([8; 16].into(), 2);
            let to_all = recorded(ap, |ap| ap.deliver(true, b"new key"));
            for frame in [&update, &to_all, &update, &to_all] {
                ap.air.push_back(frame.clone());
            }
            assert_eq!(everything(&mut station).len(), 1);
            station.send(&out).unwrap();
            assert_eq!(station.chip.transport.got.len(), 6);
        }
    }

    /// Anybody can send message 1. It must not disturb what is there.
    #[test]
    fn forged_first_messages() {
        let mut station = join(FakeAp::new(MASTER)).unwrap();
        for n in 0..20 {
            let mut stranger = Authenticator::new(Method::Psk, [n; 32], AP, STA);
            let mut first = stranger.first();
            // The highest possible counter, and a number used once.
            first[9..17].fill(0xff);
            first[17..49].fill(n);
            let clear = [&SNAP, &ETHERTYPE_EAPOL.to_be_bytes()[..], &first].concat();
            let frame = [header([FC_DATA, FROM_DS], STA, AP, AP), clear].concat();
            let ap = &mut station.chip.transport;
            ap.transmit(&frame);
            let update = ap.auth.group(2, [n; 16]);
            ap.eapol(&update);
            ap.group = TxKey::new([n; 16].into(), 2);
            ap.deliver(true, b"to all");
            ap.deliver(false, b"data");
            assert_eq!(everything(&mut station).len(), 2);
            let out = [&HOST[..], &STA.0, &[8, 0], b"out"].concat();
            station.send(&out).unwrap();
        }
        assert_eq!(station.chip.transport.strangers, 20);
    }

    /// With WPA2 anybody can talk about the order of frames.
    #[test]
    fn forged_order() {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        let mut station = join_with(ap, Offer::FULL).unwrap();
        station.chip.transport.sequence = Some(100);
        let open = |ap: &mut FakeAp, start: u16| {
            let [a, b] = (start << 4).to_le_bytes();
            ap.management(FC_ACTION, &[3, 0, 1, 3, 0x10, 0, 0, a, b]);
        };
        open(&mut station.chip.transport, 100);
        for n in 0..40u16 {
            let ap = &mut station.chip.transport;
            let to = (100 + n * 97) % 4096;
            match n % 4 {
                0 => open(ap, to),
                1 | 2 => {
                    let mut h = header([FC_DATA | QOS, FROM_DS], STA, AP, Mac(HOST));
                    h[1] |= if n % 4 == 1 { PROTECTED } else { 0 };
                    h[22..].copy_from_slice(&(to << 4).to_le_bytes());
                    h.extend([0, 0]);
                    h.extend([0x20; 40]);
                    ap.transmit(&h);
                }
                _ => {
                    let mut request = vec![FC_BLOCK_ACK_REQUEST, 0, 0, 0];
                    request.extend(STA.0);
                    request.extend(AP.0);
                    request.extend([4, 0]);
                    request.extend((to << 4).to_le_bytes());
                    ap.transmit(&request);
                }
            }
            ap.deliver(false, &[n as u8]);
            let got = everything(&mut station);
            assert_eq!(got.len(), 1, "after {n}");
            assert_eq!(got[0][14..], [n as u8]);
        }
    }

    /// Ways to smuggle frames in (CVE-2020-24586 to 24588 and 26139 to
    /// 26147).
    #[test]
    fn frag_attacks() {
        let mut ap = FakeAp::new(MASTER);
        ap.full_offer = true;
        let mut station = join_with(ap, Offer::FULL).unwrap();
        let evil = [&SNAP[..], &[0x08, 0x00], b"evil"].concat();
        let all = Mac([0xff; 6]);
        let mut frames = Vec::new();
        for to in [STA, all] {
            for kind in [FC_DATA, FC_DATA | QOS] {
                for flags in [0, MORE_FRAGMENTS, RETRY] {
                    for fragment in [0u8, 1, 2] {
                        for aggregate in [0u8, 0x80] {
                            let mut h = header([kind, FROM_DS | flags], to, AP, Mac(HOST));
                            h[22] |= fragment;
                            if kind & QOS != 0 {
                                h.extend([aggregate, 0]);
                            }
                            // In the clear; as an aggregate that begins like
                            // a handshake message; and as its own part.
                            frames.push([&h[..], &evil].concat());
                            let mut mixed = h.clone();
                            mixed.extend(SNAP);
                            mixed.extend(ETHERTYPE_EAPOL.to_be_bytes());
                            mixed.extend([0, 0, 0, 0, 0, evil.len() as u8]);
                            mixed.extend(&evil);
                            frames.push(mixed);
                            let mut part = h.clone();
                            part.extend(STA.0);
                            part.extend(HOST);
                            part.extend([0, evil.len() as u8]);
                            part.extend(&evil);
                            frames.push(part);
                        }
                    }
                }
            }
        }
        let ap = &mut station.chip.transport;
        for frame in &frames {
            ap.transmit(frame);
            // The same, claiming to be encrypted.
            let mut claimed = frame.clone();
            claimed[1] |= PROTECTED;
            ap.transmit(&claimed);
        }
        // Genuine fragments were never agreed on either.
        for (n, flags) in [(0u8, MORE_FRAGMENTS), (1, 0)] {
            let mut h = header([FC_DATA, FROM_DS | flags], STA, AP, Mac(HOST));
            h[22] |= n;
            let key = &mut ap.keys.as_mut().unwrap().0;
            let frame = key.protect(&h, &evil).unwrap();
            ap.transmit(&frame);
        }
        // The key that everybody has, for a frame to us alone.
        let h = header([FC_DATA, FROM_DS], STA, AP, Mac(HOST));
        let frame = ap.group.protect(&h, &evil).unwrap();
        ap.transmit(&frame);
        // The switch that turns a frame into an aggregate.
        ap.deliver(false, b"\x45\x00 looks like a part");
        let mut flipped = ap.air.pop_back().unwrap();
        let qos = 4 + 8 + 40 + 24;
        flipped[qos] ^= 0x80;
        ap.air.push_back(flipped);
        assert!(everything(&mut station).is_empty());
        assert_eq!(station.counters().received, 0);
        // And it still works.
        station.chip.transport.deliver(false, b"fine");
        assert_eq!(everything(&mut station).len(), 1);
    }

    /// Damaged copies of genuine frames. Nothing may come out that was not
    /// sent, or come out twice.
    #[test]
    fn damaged_frames() {
        for sae in [false, true] {
            let mut station = match sae {
                true => join_sae(false, b"password", |_| {}).unwrap(),
                false => {
                    let mut ap = FakeAp::new(MASTER);
                    ap.full_offer = true;
                    join_with(ap, Offer::FULL).unwrap()
                }
            };
            station.chip.transport.sequence = Some(0);
            let mut dice = Dice(0x9271);
            let mut seen = std::collections::HashSet::new();
            let mut ends = 0;
            for round in 0u32..1500 {
                let ap = &mut station.chip.transport;
                ap.actions.clear();
                let text = format!("genuine {round}");
                let group = dice.below(3) == 0;
                // The layers below have tests of their own.
                const OUTSIDE: usize = 4 + 8 + 40;
                let genuine = recorded(ap, |ap| match round % 50 {
                    0 => {
                        let key = [round as u8; 16];
                        let message = ap.auth.group(2, key);
                        ap.eapol(&message);
                    }
                    1 => ap.management(FC_ACTION, &[3, 0, 1, 3, 0x10, 0, 0, 0, 0]),
                    _ => ap.deliver(group, text.as_bytes()),
                });
                let inside = genuine[OUTSIDE..genuine.len() - 4].to_vec();
                let wrap = |inside: &[u8]| {
                    let mut out = genuine[..OUTSIDE].to_vec();
                    out.extend(inside);
                    out.extend([0; 4]);
                    let len = out.len() as u16;
                    out[..2].copy_from_slice(&(len - 4).to_le_bytes());
                    out[6..8].copy_from_slice(&(len - 12).to_be_bytes());
                    out[20..22].copy_from_slice(&(len - 52).to_be_bytes());
                    out
                };
                for _ in 0..40 {
                    let bad = wrap(&dice.damage(&inside));
                    station.chip.transport.air.push_back(bad);
                }
                station.chip.transport.air.push_back(genuine);
                while !station.chip.transport.air.is_empty() {
                    match station.step(Instant::now(), None) {
                        Ok(()) => {}
                        // With WPA2 a forged goodbye works, as everywhere.
                        Err(StationError::Disconnected { .. }) => ends += 1,
                        Err(e) => panic!("{e}"),
                    }
                }
                while let Some(frame) = station.inbox.pop_front() {
                    assert!(frame[14..].starts_with(b"genuine "), "{frame:02x?}");
                    assert!(seen.insert(frame[14..].to_vec()), "twice: {frame:02x?}");
                }
            }
            println!("{} of 1440, {ends} goodbyes", seen.len());
            // The sequence number is not covered by the code, so somebody who
            // stands in between and is faster can still cause gaps.
            assert!(seen.len() > 900);
        }
    }

    /// The same while joining. It may fail, but in order, and what comes out
    /// of it must be a real connection.
    #[test]
    fn damaged_handshakes() {
        let mut joined = 0;
        for n in 0..60 {
            let station = match n % 3 {
                0 => {
                    let mut ap = FakeAp::new(MASTER);
                    ap.full_offer = true;
                    ap.noise = Some(Dice(n * 7919 + 1));
                    join_with(ap, Offer::FULL)
                }
                kind => join_sae(kind == 1, b"password", |ap| {
                    ap.noise = Some(Dice(n * 7919 + 1))
                }),
            };
            let Ok(mut station) = station else { continue };
            joined += 1;
            let ap = &mut station.chip.transport;
            ap.noise = None;
            ap.sequence = Some(0);
            ap.deliver(false, b"genuine");
            let got = everything(&mut station);
            assert!(got.iter().all(|f| f.ends_with(b"genuine")));
        }
        println!("{joined} of 60 joined");
        assert!(joined > 20);
    }
}
