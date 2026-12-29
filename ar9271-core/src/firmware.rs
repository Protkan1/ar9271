// Protocol constants and message layouts derived from OpenBSD
// sys/dev/usb/if_athn_usb.{c,h}, under this licence:
//
// Copyright (c) 2011 Damien Bergamini <damien.bergamini@free.fr>
// Copyright (c) 2018 Stefan Sperling <stsp@openbsd.org>
//
// Permission to use, copy, modify, and distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.

//! Firmware image and the boot ROM's download protocol.

/// linux-firmware `ath9k_htc/htc_9271-1.4.0.fw`; licence in `firmware/`.
pub const IMAGE: &[u8] = include_bytes!("../firmware/htc_9271-1.4.0.fw");

pub const REQ_DOWNLOAD: u8 = 0x30;
pub const REQ_DOWNLOAD_COMPLETE: u8 = 0x31;

const LOAD_ADDR: u32 = 0x50_1000;
const TEXT_ADDR: u32 = 0x90_3000;
const CHUNK: usize = 4096;

/// The boot ROM takes addresses in `wValue`, in units of 256 bytes.
const fn w_value(addr: u32) -> u16 {
    (addr >> 8) as u16
}

/// `wValue` of the "download complete" request: the firmware entry point.
pub const ENTRY_VALUE: u16 = w_value(TEXT_ADDR);

/// Splits an image into (`wValue`, data) download requests.
pub fn chunks(image: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    image
        .chunks(CHUNK)
        .enumerate()
        .map(|(i, data)| (w_value(LOAD_ADDR + (i * CHUNK) as u32), data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cover_image_in_order() {
        let parts: Vec<_> = chunks(IMAGE).collect();
        assert_eq!(parts[0].0, 0x5010);
        assert_eq!(parts[1].0, 0x5020);
        assert!(parts.iter().all(|(_, d)| d.len() <= 4096));
        let joined: Vec<u8> = parts.iter().flat_map(|(_, d)| d.iter().copied()).collect();
        assert_eq!(joined, IMAGE);
    }

    #[test]
    fn entry_point() {
        assert_eq!(ENTRY_VALUE, 0x9030);
    }
}
