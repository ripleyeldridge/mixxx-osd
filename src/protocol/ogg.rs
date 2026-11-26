use crate::metadata::TrackMetadata;
use std::io;

use super::http::invalid;

const MAX_PACKET: usize = 256 * 1024;
const MAX_PAGE: usize = 27 + 255 + 255 * 255;

/// Incremental, bounded reader for one logical Vorbis stream at a time.
/// Audio packets are discarded; no decoder is involved.
#[derive(Default)]
pub(crate) struct OggReader {
    buffer: Vec<u8>,
    packet: Vec<u8>,
    serial: Option<u32>,
    sequence: Option<u32>,
}

impl OggReader {
    pub fn push(&mut self, bytes: &[u8]) -> io::Result<Vec<TrackMetadata>> {
        if self.buffer.len() + bytes.len() > MAX_PAGE + 8192 {
            return Err(invalid("Ogg buffer limit exceeded"));
        }
        self.buffer.extend_from_slice(bytes);
        let mut updates = Vec::new();
        loop {
            let Some(start) = self.buffer.windows(4).position(|s| s == b"OggS") else {
                let discard = self.buffer.len().saturating_sub(3);
                self.buffer.drain(..discard);
                break;
            };
            self.buffer.drain(..start);
            if self.buffer.len() < 27 {
                break;
            }
            if self.buffer[4] != 0 {
                return Err(invalid("unsupported Ogg version"));
            }
            let segments = self.buffer[26] as usize;
            let body = 27 + segments;
            if self.buffer.len() < body {
                break;
            }
            let length = body
                + self.buffer[27..body]
                    .iter()
                    .map(|&n| n as usize)
                    .sum::<usize>();
            if self.buffer.len() < length {
                break;
            }
            let flags = self.buffer[5];
            let serial = u32::from_le_bytes(self.buffer[14..18].try_into().unwrap());
            let sequence = u32::from_le_bytes(self.buffer[18..22].try_into().unwrap());
            if self.serial != Some(serial) {
                if flags & 2 == 0 {
                    return Err(invalid("unsupported multiplexed Ogg stream"));
                }
                self.serial = Some(serial);
                self.sequence = None;
                self.packet.clear();
            }
            if self.sequence.is_some_and(|n| sequence != n.wrapping_add(1)) {
                return Err(invalid("discontinuous Ogg stream"));
            }
            self.sequence = Some(sequence);
            if flags & 1 == 0 {
                self.packet.clear();
            } else if self.packet.is_empty() {
                return Err(invalid("unexpected Ogg continuation"));
            }
            let mut offset = body;
            for &size in &self.buffer[27..body] {
                let size = size as usize;
                if self.packet.len() + size > MAX_PACKET {
                    return Err(invalid("Ogg packet limit exceeded"));
                }
                self.packet
                    .extend_from_slice(&self.buffer[offset..offset + size]);
                offset += size;
                if size < 255 {
                    if let Some(metadata) = comments(&self.packet)? {
                        updates.push(metadata);
                    }
                    self.packet.clear();
                }
            }
            self.buffer.drain(..length);
        }
        Ok(updates)
    }
}

fn number(bytes: &mut &[u8]) -> io::Result<usize> {
    let value = bytes
        .get(..4)
        .ok_or_else(|| invalid("truncated Vorbis comments"))?;
    let result = u32::from_le_bytes(value.try_into().unwrap()) as usize;
    *bytes = &bytes[4..];
    Ok(result)
}

fn take<'a>(bytes: &mut &'a [u8], count: usize) -> io::Result<&'a [u8]> {
    let result = bytes
        .get(..count)
        .ok_or_else(|| invalid("truncated Vorbis comments"))?;
    *bytes = &bytes[count..];
    Ok(result)
}

fn comments(packet: &[u8]) -> io::Result<Option<TrackMetadata>> {
    let Some(mut bytes) = packet.strip_prefix(b"\x03vorbis") else {
        return Ok(None);
    };
    let vendor_length = number(&mut bytes)?;
    take(&mut bytes, vendor_length)?;
    let count = number(&mut bytes)?;
    if count > 128 {
        return Err(invalid("too many Vorbis comments"));
    }
    let mut metadata = TrackMetadata::default();
    for _ in 0..count {
        let length = number(&mut bytes)?;
        let value = std::str::from_utf8(take(&mut bytes, length)?)
            .map_err(|_| invalid("invalid comment UTF-8"))?;
        if let Some((key, value)) = value.split_once('=') {
            metadata.set(key, value).map_err(invalid)?;
        }
    }
    if bytes.first().is_none_or(|byte| byte & 1 == 0) {
        return Err(invalid("missing Vorbis framing bit"));
    }
    Ok((!metadata.is_empty()).then_some(metadata))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment_packet() -> Vec<u8> {
        let mut packet = b"\x03vorbis".to_vec();
        packet.extend(0u32.to_le_bytes());
        packet.extend(2u32.to_le_bytes());
        for comment in ["ARTIST=Björk", "TITLE=Jóga"] {
            packet.extend((comment.len() as u32).to_le_bytes());
            packet.extend(comment.as_bytes());
        }
        packet.push(1);
        packet
    }

    fn page(packet: &[u8], flags: u8, sequence: u32, laces: &[u8]) -> Vec<u8> {
        let mut page = vec![0; 27];
        page[..4].copy_from_slice(b"OggS");
        page[5] = flags;
        page[14..18].copy_from_slice(&1u32.to_le_bytes());
        page[18..22].copy_from_slice(&sequence.to_le_bytes());
        page[26] = laces.len() as u8;
        page.extend(laces);
        page.extend(packet);
        page
    }

    #[test]
    fn fragmented_page_produces_utf8_metadata() {
        let packet = comment_packet();
        let bytes = page(&packet, 2, 0, &[packet.len() as u8]);
        let mut reader = OggReader::default();
        let mut updates = Vec::new();
        for byte in bytes {
            updates.extend(reader.push(&[byte]).unwrap());
        }
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].artist.as_deref(), Some("Björk"));
    }

    #[test]
    fn continued_comment_packet() {
        let mut packet = b"\x03vorbis".to_vec();
        packet.extend(300u32.to_le_bytes());
        packet.extend([b'x'; 300]);
        packet.extend(1u32.to_le_bytes());
        packet.extend(7u32.to_le_bytes());
        packet.extend(b"TITLE=A");
        packet.push(1);
        let mut reader = OggReader::default();
        assert!(
            reader
                .push(&page(&packet[..255], 2, 0, &[255]))
                .unwrap()
                .is_empty()
        );
        let updates = reader
            .push(&page(&packet[255..], 1, 1, &[(packet.len() - 255) as u8]))
            .unwrap();
        assert_eq!(updates[0].title.as_deref(), Some("A"));
    }

    #[test]
    fn rejects_truncated_and_oversized_comments() {
        assert!(comments(b"\x03vorbis").is_err());
        let mut packet = b"\x03vorbis".to_vec();
        packet.extend(0u32.to_le_bytes());
        packet.extend(129u32.to_le_bytes());
        assert!(comments(&packet).is_err());
    }

    #[test]
    fn discards_non_ogg_audio_without_growing() {
        let mut reader = OggReader::default();
        for _ in 0..100 {
            assert!(reader.push(&[0; 8192]).unwrap().is_empty());
            assert!(reader.buffer.len() <= 3);
        }
    }
}
