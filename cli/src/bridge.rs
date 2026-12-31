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

/// Ethernet header and 1500 bytes.
pub const MAX_FRAME: usize = 1514;
pub const MIN_FRAME: usize = 14;
/// Frames from macOS that wait for the radio.
const QUEUE: usize = 64;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Writes one frame. An empty one is a signal: the helper is ready, or the
/// network is up.
pub fn write_frame(out: &mut impl Write, frame: &[u8]) -> io::Result<()> {
    let len = u16::try_from(frame.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut record = Vec::with_capacity(2 + frame.len());
    record.extend(len.to_be_bytes());
    record.extend(frame);
    out.write_all(&record)
}

/// Reads one frame, or `None` at the end of the stream.
pub fn read_frame(from: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0; 2];
    match from.read_exact(&mut len) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let len = usize::from(u16::from_be_bytes(len));
    if len != 0 && !(MIN_FRAME..=MAX_FRAME).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut frame = vec![0; len];
    from.read_exact(&mut frame)?;
    Ok(Some(frame))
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
    frames: Receiver<Vec<u8>>,
}

impl Bridge {
    /// Starts `program` as the helper. Returns `None` if the helper gave up,
    /// which it has explained by then.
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
        if read_frame(&mut stream)?.is_none() {
            return Ok(None);
        }
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

        let mut reader = stream.try_clone()?;
        let (sender, frames) = sync_channel(QUEUE);
        thread::spawn(move || {
            while let Ok(Some(frame)) = read_frame(&mut reader) {
                if frame.is_empty() {
                    continue;
                }
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        Ok(Some(Bridge {
            helper: None,
            stream: Some(stream),
            frames,
        }))
    }

    /// Tells macOS to ask for an address.
    pub fn network_up(&mut self) -> io::Result<()> {
        self.write(&[])
    }

    /// Next frame from macOS, if one is waiting.
    pub fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self.frames.try_recv() {
            Ok(frame) => Ok(Some(frame)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        if (MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
            self.write(frame)?;
        }
        Ok(())
    }

    fn write(&mut self, frame: &[u8]) -> io::Result<()> {
        let stream = self.stream.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        write_frame(stream, frame)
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
    fn frames_survive_the_stream() {
        let mut stream = Vec::new();
        for len in [0, MIN_FRAME, 60, MAX_FRAME] {
            write_frame(&mut stream, &vec![len as u8; len]).unwrap();
        }
        let mut from = &stream[..];
        for len in [0, MIN_FRAME, 60, MAX_FRAME] {
            assert_eq!(read_frame(&mut from).unwrap(), Some(vec![len as u8; len]));
        }
        assert_eq!(read_frame(&mut from).unwrap(), None);
    }

    #[test]
    fn bad_lengths_are_refused() {
        for len in [1, MIN_FRAME - 1, MAX_FRAME + 1, 0xffff] {
            let mut stream = (len as u16).to_be_bytes().to_vec();
            stream.resize(2 + len, 0);
            assert!(read_frame(&mut &stream[..]).is_err());
        }
        // Cut off in the middle of a frame.
        assert!(read_frame(&mut &[0, 20, 1, 2, 3][..]).is_err());
    }
}
