//! Just enough DHCP to see that frames pass both ways.

use std::net::Ipv4Addr;

use ar9271_core::eeprom::Mac;

const ETHERNET: usize = 14;
const IP: usize = 20;
const UDP: usize = 8;
const BOOTP: usize = 236;
const COOKIE: [u8; 4] = [99, 130, 83, 99];
const OPTIONS: usize = ETHERNET + IP + UDP + BOOTP + 4;

fn checksum(header: &[u8]) -> u16 {
    let mut sum: u32 = header
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u32::from(u16::from_be_bytes(*b)))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// A DISCOVER as an Ethernet frame. The server answers to everyone if
/// `broadcast` is set, and usually only to us otherwise.
pub fn discover(mac: Mac, transaction: u32, broadcast: bool) -> Vec<u8> {
    let mut bootp = vec![1, 1, 6, 0];
    bootp.extend(transaction.to_be_bytes());
    bootp.extend([0, 0, if broadcast { 0x80 } else { 0 }, 0]);
    bootp.extend([0; 16]);
    bootp.extend(mac.0);
    bootp.resize(BOOTP, 0);
    bootp.extend(COOKIE);
    bootp.extend([53, 1, 1, 55, 3, 1, 3, 6, 255]);
    // Old servers drop shorter messages.
    bootp.resize(300, 0);

    let mut udp = Vec::new();
    udp.extend(68u16.to_be_bytes());
    udp.extend(67u16.to_be_bytes());
    udp.extend(((UDP + bootp.len()) as u16).to_be_bytes());
    // No checksum.
    udp.extend([0, 0]);
    udp.extend(bootp);

    let mut ip = vec![0x45, 0];
    ip.extend(((IP + udp.len()) as u16).to_be_bytes());
    ip.extend([0, 0, 0, 0, 64, 17, 0, 0]);
    ip.extend([0, 0, 0, 0, 255, 255, 255, 255]);
    let sum = checksum(&ip);
    ip[10..12].copy_from_slice(&sum.to_be_bytes());

    [&[0xff; 6], &mac.0[..], &[0x08, 0x00], &ip, &udp].concat()
}

/// Address offered in reply to our DISCOVER.
pub fn offer(frame: &[u8], transaction: u32) -> Option<Ipv4Addr> {
    let bootp = ETHERNET + IP + UDP;
    if frame.len() < OPTIONS
        || frame[12..15] != [0x08, 0x00, 0x45]
        || frame[ETHERNET + 9] != 17
        || frame[ETHERNET + IP..][..4] != [0, 67, 0, 68]
        || frame[bootp] != 2
        || frame[bootp + 4..bootp + 8] != transaction.to_be_bytes()
        || frame[OPTIONS - 4..OPTIONS] != COOKIE
    {
        return None;
    }
    let mut options = &frame[OPTIONS..];
    loop {
        match options {
            [0, rest @ ..] => options = rest,
            [53, 1, 2, ..] => {
                let ip: [u8; 4] = frame[bootp + 16..bootp + 20].try_into().unwrap();
                return Some(ip.into());
            }
            [255, ..] | [] | [_] => return None,
            [_, len, rest @ ..] => options = rest.get(usize::from(*len)..)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_and_offer() {
        let mac = Mac([2, 0, 0, 0, 0, 1]);
        let mut frame = discover(mac, 7, true);
        assert_eq!(frame.len(), 342);
        assert_eq!(checksum(&frame[14..34]), 0);
        assert_eq!(offer(&frame, 7), None);

        // Turned into the server's answer.
        frame[34..38].copy_from_slice(&[0, 67, 0, 68]);
        frame[42] = 2;
        frame[58..62].copy_from_slice(&[10, 0, 0, 5]);
        frame[OPTIONS + 2] = 2;
        assert_eq!(offer(&frame, 7), Some(Ipv4Addr::new(10, 0, 0, 5)));
        assert_eq!(offer(&frame, 8), None);
        for len in 0..frame.len() {
            let _ = offer(&frame[..len], 7);
        }
    }
}
