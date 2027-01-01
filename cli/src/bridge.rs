//! Stage 5: hands the network to macOS as an Ethernet interface.
//!
//! Only root may create interfaces, so a small helper does that and nothing
//! else. It runs as a separate process and exchanges Ethernet frames with
//! the driver, which stays an ordinary user's program: whatever arrives over
//! the air is parsed without privileges. The helper cleans up as soon as the
//! driver is gone, however it ended.

use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::thread;
use std::time::Duration;

use zeroize::Zeroize;

/// Ethernet header and 1500 bytes.
pub const MAX_FRAME: usize = 1514;
pub const MIN_FRAME: usize = 14;
/// Frames from macOS that wait for the radio.
const QUEUE: usize = 64;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// What a record on one of the streams between our processes is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// An Ethernet frame, either way.
    Frame,
    /// The interface exists. To the driver.
    Ready,
    /// The network is up, macOS may ask for an address. From the driver.
    Up,
    /// A network and what opens it.
    Network,
    /// The adapter's address, and which of the wanted networks is there.
    Hello,
    /// Name of the network that was joined.
    Joined,
    /// Why something did not work, as text.
    Problem,
    /// Look for networks.
    Scan,
    /// One of them, see `Nearby`; an empty one ends the list.
    Nearby,
    /// The rest is between the commands and the service.
    Status,
    Disconnect,
    /// Name of a known network.
    Join,
    Forget,
    /// It worked; may have a text.
    Done,
    /// To the driver: a network to look for, without what opens it; an empty
    /// one ends the list.
    Wanted,
}

const KINDS: [Kind; 15] = [
    Kind::Frame,
    Kind::Ready,
    Kind::Up,
    Kind::Network,
    Kind::Hello,
    Kind::Joined,
    Kind::Problem,
    Kind::Scan,
    Kind::Nearby,
    Kind::Status,
    Kind::Disconnect,
    Kind::Join,
    Kind::Forget,
    Kind::Done,
    Kind::Wanted,
];

pub type Record = (Kind, Vec<u8>);

pub fn write_record(out: &mut impl Write, kind: Kind, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut record = Vec::with_capacity(3 + data.len());
    record.push(kind as u8);
    record.extend((data.len() as u16).to_be_bytes());
    record.extend(data);
    let result = out.write_all(&record);
    if kind == Kind::Network {
        record.zeroize();
    }
    result
}

/// Reads one record, or `None` at the end of the stream.
pub fn read_record(from: &mut impl Read) -> io::Result<Option<Record>> {
    let mut header = [0; 3];
    match from.read_exact(&mut header) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let len = usize::from(u16::from_be_bytes([header[1], header[2]]));
    let kind = KINDS.get(usize::from(header[0])).copied();
    let Some(kind) = kind.filter(|k| len <= MAX_FRAME && (*k != Kind::Frame || len >= MIN_FRAME))
    else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let mut data = vec![0; len];
    from.read_exact(&mut data)?;
    Ok(Some((kind, data)))
}

/// Runs `program` as root, connected to the returned stream. `sudo` asks for
/// the password.
pub fn as_root(program: &Path, args: &[&str]) -> io::Result<(Child, UnixStream)> {
    let (ours, theirs) = UnixStream::pair()?;
    let child = Command::new("/usr/bin/sudo")
        .args(["-p", "Mac'in açılış parolası (yazarken görünmez): ", "--"])
        .arg(program)
        .args(args)
        // The command is gone after this statement, and with it our copy of
        // the other end, which would hide its closing.
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .spawn()?;
    Ok((child, ours))
}

/// The driver's end of the bridge. Dropping it removes the interface.
pub struct Bridge {
    helper: Option<Child>,
    stream: Option<UnixStream>,
    records: Receiver<Record>,
}

impl Bridge {
    /// Starts `program` as the helper. Returns `None` if the helper gave up,
    /// which it has explained by then.
    ///
    /// Only for the tests, which include this file.
    #[allow(dead_code)]
    pub fn start(program: &Path, mac: [u8; 6]) -> io::Result<Option<Bridge>> {
        let mac = mac.map(|b| format!("{b:02x}")).join(":");
        let (mut helper, stream) = as_root(program, &["bridge", &mac])?;
        match Self::over(stream)? {
            Some(mut bridge) => {
                bridge.helper = Some(helper);
                Ok(Some(bridge))
            }
            None => {
                helper.wait()?;
                Ok(None)
            }
        }
    }

    /// Waits for the helper at the other end to be ready.
    pub fn over(mut stream: UnixStream) -> io::Result<Option<Bridge>> {
        if read_record(&mut stream)?.is_none_or(|r| r.0 != Kind::Ready) {
            return Ok(None);
        }
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

        let mut reader = stream.try_clone()?;
        let (sender, records) = sync_channel(QUEUE);
        thread::spawn(move || {
            while let Ok(Some(record)) = read_record(&mut reader) {
                if sender.send(record).is_err() {
                    break;
                }
            }
        });
        Ok(Some(Bridge {
            helper: None,
            stream: Some(stream),
            records,
        }))
    }

    /// Next record from the helper, if one is waiting.
    pub fn next(&mut self) -> io::Result<Option<Record>> {
        match self.records.try_recv() {
            Ok(record) => Ok(Some(record)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        if (MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
            self.tell(Kind::Frame, frame)?;
        }
        Ok(())
    }

    pub fn tell(&mut self, kind: Kind, data: &[u8]) -> io::Result<()> {
        let stream = self.stream.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        write_record(stream, kind, data)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            // The reading thread has a copy, so closing ours is not enough.
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(helper) = &mut self.helper {
            let _ = helper.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_survive_the_stream() {
        for (i, kind) in KINDS.into_iter().enumerate() {
            assert_eq!(kind as usize, i);
            let mut stream = Vec::new();
            for len in [MIN_FRAME, 60, MAX_FRAME] {
                write_record(&mut stream, kind, &vec![len as u8; len]).unwrap();
            }
            let mut from = &stream[..];
            for len in [MIN_FRAME, 60, MAX_FRAME] {
                let record = read_record(&mut from).unwrap();
                assert_eq!(record, Some((kind, vec![len as u8; len])));
            }
            assert_eq!(read_record(&mut from).unwrap(), None);
        }
    }

    #[test]
    fn bad_records_are_refused() {
        let record = |kind: u8, len: usize| {
            let mut stream = vec![kind];
            stream.extend((len as u16).to_be_bytes());
            stream.resize(3 + len, 0);
            stream
        };
        for len in [0, 1, MIN_FRAME - 1, MAX_FRAME + 1, 0xffff] {
            assert!(read_record(&mut &record(0, len)[..]).is_err());
        }
        assert!(read_record(&mut &record(1, 0)[..]).is_ok());
        assert!(read_record(&mut &record(1, MAX_FRAME + 1)[..]).is_err());
        assert!(read_record(&mut &record(KINDS.len() as u8, 0)[..]).is_err());
        // Cut off in the middle.
        assert!(read_record(&mut &[0, 0, 20, 1, 2, 3][..]).is_err());
    }
}
