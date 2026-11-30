//! v1/v2 timing, v3 file identity and v4 independent display metadata telemetry.
//! Integers are little-endian base 128; signed fields use zig-zag encoding.
pub const COUNTER_MASK: u32 = (1 << 28) - 1;
pub const MESSAGE_LEN: usize = 34;
const V2_MESSAGE_LEN: usize = 36;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_METADATA_BYTES: usize = 1024;
const MAX_MESSAGE_LEN: usize = 43 + 20 + MAX_PATH_BYTES * 2 + 8 + MAX_METADATA_BYTES * 8;
const HEADER: &[u8] = &[0xf0, 0x7d, b'M', b'X', b'O', b'S', b'D', 1];
const MAX_DURATION_MS: u64 = 86_400_000;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TrackIdentity {
    pub path: String,
    pub track_id: String,
    pub generation: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub deck: u8,
    pub session: u32,
    pub sequence: u32,
    pub loaded: bool,
    pub playing: bool,
    pub position_ms: i64,
    pub duration_ms: u64,
    pub rate_x10000: i32,
    /// Version 2 fader/crossfader estimate, not measured audio power.
    pub contribution: Option<u16>,
    pub identity: Option<TrackIdentity>,
    pub metadata: Option<crate::metadata::TrackMetadata>,
}

impl Report {
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(metadata) = &self.metadata {
            if self.identity.is_none()
                || (!self.loaded && !metadata.is_empty())
                || metadata.song.is_some()
                || [
                    &metadata.artist,
                    &metadata.title,
                    &metadata.album,
                    &metadata.year,
                ]
                .into_iter()
                .flatten()
                .any(|text| text.len() > MAX_METADATA_BYTES || text.chars().any(char::is_control))
            {
                return Err("invalid deck display metadata");
            }
        }
        if let Some(identity) = &self.identity {
            if identity.generation > COUNTER_MASK
                || identity.path.len() > MAX_PATH_BYTES
                || identity.path.contains('\0')
                || (self.loaded && !identity.path.starts_with('/'))
                || (!self.loaded && (!identity.path.is_empty() || !identity.track_id.is_empty()))
                || identity.track_id.len() > 20
                || !identity.track_id.bytes().all(|byte| byte.is_ascii_digit())
                || self.contribution.is_none()
            {
                return Err("invalid deck file identity");
            }
        }
        if !(1..=4).contains(&self.deck)
            || self.session > COUNTER_MASK
            || self.sequence > COUNTER_MASK
            || self.duration_ms > MAX_DURATION_MS
            || self.position_ms < -(self.duration_ms as i64)
            || self.position_ms > (self.duration_ms * 2) as i64
            || self.rate_x10000.unsigned_abs() > 80_000
            || self.contribution.is_some_and(|value| value > 10_000)
            || (self.loaded && self.duration_ms == 0)
            || (!self.loaded && (self.playing || self.position_ms != 0 || self.duration_ms != 0))
        {
            return Err("invalid deck timing report");
        }
        Ok(())
    }
}

fn unsigned(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rev()
        .fold(0, |value, byte| (value << 7) | u64::from(*byte))
}
fn signed(bytes: &[u8]) -> i64 {
    let value = unsigned(bytes);
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

fn packed_string(
    bytes: &[u8],
    cursor: &mut usize,
    end: usize,
    maximum: usize,
) -> Result<String, &'static str> {
    if *cursor + 2 > end {
        return Err("truncated string length");
    }
    let length = unsigned(&bytes[*cursor..*cursor + 2]) as usize;
    *cursor += 2;
    if length > maximum || *cursor + length * 2 > end {
        return Err("invalid string length");
    }
    let decoded = bytes[*cursor..*cursor + length * 2]
        .chunks_exact(2)
        .map(|pair| {
            if pair[1] > 1 {
                return Err("invalid UTF-8 byte packing");
            }
            Ok(pair[0] | (pair[1] << 7))
        })
        .collect::<Result<Vec<_>, _>>()?;
    *cursor += length * 2;
    String::from_utf8(decoded).map_err(|_| "invalid UTF-8 string")
}

pub fn decode(bytes: &[u8]) -> Result<Report, &'static str> {
    let length = match bytes.get(7) {
        Some(1) => MESSAGE_LEN,
        Some(2) => V2_MESSAGE_LEN,
        Some(3) if (43..=MAX_MESSAGE_LEN).contains(&bytes.len()) => bytes.len(),
        Some(4) if (51..=MAX_MESSAGE_LEN).contains(&bytes.len()) => bytes.len(),
        _ => return Err("unsupported timing protocol version"),
    };
    if bytes.len() != length
        || bytes[..7] != HEADER[..7]
        || bytes[length - 1] != 0xf7
        || bytes[1..length - 1].iter().any(|byte| *byte > 127)
        || bytes[9] > 3
        || bytes[1..length - 2]
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
            & 127
            != bytes[length - 2]
    {
        return Err("invalid timing SysEx frame");
    }
    let mut metadata = None;
    let identity = if bytes[7] >= 3 {
        let generation = unsigned(&bytes[34..38]) as u32;
        let id_len = usize::from(bytes[38]);
        let mut cursor = 39 + id_len;
        if id_len > 20 || cursor + 2 > length - 2 {
            return Err("invalid identity length");
        }
        let path = packed_string(bytes, &mut cursor, length - 2, MAX_PATH_BYTES)?;
        if bytes[7] == 4 {
            let mut tags = crate::metadata::TrackMetadata::default();
            for field in ["artist", "title", "album", "year"] {
                let text = packed_string(bytes, &mut cursor, length - 2, MAX_METADATA_BYTES)?;
                tags.set(field, &text)?;
            }
            metadata = Some(tags);
        }
        if cursor != length - 2 {
            return Err("unexpected packet suffix");
        }
        Some(TrackIdentity {
            generation,
            track_id: String::from_utf8(bytes[39..39 + id_len].to_vec())
                .map_err(|_| "invalid track ID")?,
            path,
        })
    } else {
        None
    };
    let report = Report {
        deck: bytes[8],
        loaded: bytes[9] & 1 != 0,
        playing: bytes[9] & 2 != 0,
        session: unsigned(&bytes[10..14]) as u32,
        sequence: unsigned(&bytes[14..18]) as u32,
        position_ms: signed(&bytes[18..23]),
        duration_ms: unsigned(&bytes[23..28]),
        rate_x10000: signed(&bytes[28..32]) as i32,
        contribution: (bytes[7] >= 2).then(|| unsigned(&bytes[32..34]) as u16),
        identity,
        metadata,
    };
    report.validate()?;
    Ok(report)
}

/// Also used by the opt-in native ALSA test sender.
pub fn encode(report: Report) -> Result<Vec<u8>, &'static str> {
    report.validate()?;
    let mut bytes = HEADER.to_vec();
    if report.contribution.is_some() {
        bytes[7] = 2;
    }
    if report.identity.is_some() {
        bytes[7] = 3;
    }
    if report.metadata.is_some() {
        bytes[7] = 4;
    }
    bytes.push(report.deck);
    bytes.push(u8::from(report.loaded) | (u8::from(report.playing) << 1));
    fn push(bytes: &mut Vec<u8>, mut value: u64, count: usize) {
        for _ in 0..count {
            bytes.push((value & 127) as u8);
            value >>= 7;
        }
    }
    fn zigzag(value: i64) -> u64 {
        ((value << 1) ^ (value >> 63)) as u64
    }
    push(&mut bytes, report.session.into(), 4);
    push(&mut bytes, report.sequence.into(), 4);
    push(&mut bytes, zigzag(report.position_ms), 5);
    push(&mut bytes, report.duration_ms, 5);
    push(&mut bytes, zigzag(report.rate_x10000.into()), 4);
    if let Some(contribution) = report.contribution {
        push(&mut bytes, contribution.into(), 2);
    }
    if let Some(identity) = report.identity {
        push(&mut bytes, identity.generation.into(), 4);
        bytes.push(identity.track_id.len() as u8);
        bytes.extend(identity.track_id.as_bytes());
        push(&mut bytes, identity.path.len() as u64, 2);
        for byte in identity.path.bytes() {
            bytes.extend([byte & 127, byte >> 7]);
        }
    }
    if let Some(metadata) = report.metadata {
        for field in [
            &metadata.artist,
            &metadata.title,
            &metadata.album,
            &metadata.year,
        ] {
            let text = field.as_deref().unwrap_or("");
            push(&mut bytes, text.len() as u64, 2);
            for byte in text.bytes() {
                bytes.extend([byte & 127, byte >> 7]);
            }
        }
    }
    let checksum = bytes[1..]
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
        & 127;
    bytes.extend([checksum, 0xf7]);
    Ok(bytes)
}

#[derive(Default)]
pub(crate) struct Assembler {
    bytes: Vec<u8>,
}
impl Assembler {
    pub fn push(&mut self, data: &[u8], mut accept: impl FnMut(Report)) {
        for &byte in data {
            match byte {
                0xf8..=0xff => continue, // Interleaved MIDI real-time bytes.
                0xf0 => {
                    self.bytes.clear();
                    self.bytes.push(byte);
                }
                0xf7 => {
                    if !self.bytes.is_empty() && self.bytes.len() < MAX_MESSAGE_LEN {
                        self.bytes.push(byte);
                        if let Ok(report) = decode(&self.bytes) {
                            accept(report);
                        }
                    }
                    self.bytes.clear();
                }
                0x80..=0xf6 => self.bytes.clear(),
                _ if !self.bytes.is_empty() => {
                    if self.bytes.len() < MAX_MESSAGE_LEN - 1 {
                        self.bytes.push(byte);
                    } else {
                        self.bytes.clear();
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Report {
        Report {
            deck: 1,
            session: 123,
            sequence: 1,
            loaded: true,
            playing: true,
            position_ms: 60_000,
            duration_ms: 120_000,
            rate_x10000: 10_000,
            contribution: None,
            identity: None,
            metadata: None,
        }
    }

    #[test]
    fn round_trips_signed_position_and_reverse_nominal_speed() {
        let report = Report {
            position_ms: -550,
            rate_x10000: -10_200,
            ..fixture()
        };
        assert_eq!(decode(&encode(report.clone()).unwrap()).unwrap(), report);
    }

    #[test]
    fn rejects_corrupt_truncated_invalid_deck_and_impossible_reports() {
        let mut bytes = encode(fixture()).unwrap();
        bytes[18] ^= 1;
        assert!(decode(&bytes).is_err());
        assert!(decode(&bytes[..20]).is_err());
        assert!(
            encode(Report {
                deck: 0,
                ..fixture()
            })
            .is_err()
        );
        assert!(
            encode(Report {
                loaded: false,
                ..fixture()
            })
            .is_err()
        );
        assert!(
            encode(Report {
                duration_ms: u64::MAX,
                ..fixture()
            })
            .is_err()
        );
    }

    #[test]
    fn handles_fragmentation_and_rejects_unbounded_noise() {
        let bytes = encode(fixture()).unwrap();
        let mut assembler = Assembler::default();
        let mut reports = Vec::new();
        assembler.push(&[0xf0], |r| reports.push(r));
        assembler.push(&[1; 4096], |r| reports.push(r));
        for byte in &bytes {
            assembler.push(&[*byte], |r| reports.push(r));
        }
        assert_eq!(reports, vec![fixture()]);
        assert!(assembler.bytes.is_empty());
    }

    #[test]
    fn matches_the_javascript_mapping_golden_packet() {
        let bytes: Vec<u8> =
            serde_json::from_str(include_str!("../../tests/fixtures/position-v1.json")).unwrap();
        assert_eq!(encode(fixture()).unwrap(), bytes);
        assert_eq!(decode(&bytes).unwrap(), fixture());
    }

    #[test]
    fn supports_v2_mixer_weight_without_breaking_v1() {
        let report = Report {
            contribution: Some(10_000),
            ..fixture()
        };
        let bytes: Vec<u8> =
            serde_json::from_str(include_str!("../../tests/fixtures/position-v2.json")).unwrap();
        assert_eq!(encode(report.clone()).unwrap(), bytes);
        assert_eq!(decode(&bytes).unwrap(), report);
        assert!(
            encode(Report {
                contribution: Some(10_001),
                ..fixture()
            })
            .is_err()
        );
        assert!(decode(&encode(report).unwrap()[..MESSAGE_LEN]).is_err());
    }

    fn identified() -> Report {
        Report {
            contribution: Some(10_000),
            identity: Some(TrackIdentity {
                path: "/Music Videos/日本語 🎵.mp4".into(),
                track_id: "1234".into(),
                generation: 7,
            }),
            ..fixture()
        }
    }

    #[test]
    fn v3_unicode_identity_matches_mapping_and_survives_fragmentation() {
        let report = identified();
        let golden: Vec<u8> =
            serde_json::from_str(include_str!("../../tests/fixtures/position-v3.json")).unwrap();
        assert_eq!(encode(report.clone()).unwrap(), golden);
        assert_eq!(decode(&golden).unwrap(), report);
        let mut assembler = Assembler::default();
        let mut received = Vec::new();
        for fragment in golden.chunks(3) {
            assembler.push(fragment, |report| received.push(report));
            assembler.push(&[0xf8], |report| received.push(report));
        }
        assert_eq!(received, vec![report]);
    }

    #[test]
    fn v3_bounds_paths_and_rejects_nonlocal_or_malformed_identity() {
        let mut report = identified();
        report.identity.as_mut().unwrap().path = format!("/{}", "x".repeat(MAX_PATH_BYTES - 1));
        let bytes = encode(report.clone()).unwrap();
        assert!(bytes.len() <= MAX_MESSAGE_LEN);
        assert_eq!(decode(&bytes).unwrap(), report);
        report.identity.as_mut().unwrap().path.push('x');
        assert!(encode(report).is_err());
        for path in [
            "relative.mp4",
            "https://example.org/video.mp4",
            "/nul\0.mp4",
        ] {
            let mut report = identified();
            report.identity.as_mut().unwrap().path = path.into();
            assert!(encode(report).is_err());
        }
        let golden = encode(identified()).unwrap();
        for (index, value) in [(38, 127), (43, 127), (46, 3)] {
            let mut corrupt = golden.clone();
            corrupt[index] = value;
            let checksum = corrupt.len() - 2;
            corrupt[checksum] = corrupt[1..checksum]
                .iter()
                .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
                & 127;
            assert!(decode(&corrupt).is_err());
        }
        for length in 0..golden.len() {
            assert!(decode(&golden[..length]).is_err());
        }
    }
    fn with_metadata() -> Report {
        Report {
            metadata: Some(crate::metadata::TrackMetadata {
                artist: Some("Björk 日本語".into()),
                title: Some("Canción 'live' 🎵".into()),
                album: Some("Álbum / 世界".into()),
                year: Some("2026-11-30".into()),
                song: None,
            }),
            ..identified()
        }
    }

    #[test]
    fn v4_metadata_matches_javascript_and_does_not_change_identity() {
        let report = with_metadata();
        let golden: Vec<u8> =
            serde_json::from_str(include_str!("../../tests/fixtures/position-v4.json")).unwrap();
        assert_eq!(encode(report.clone()).unwrap(), golden);
        assert_eq!(decode(&golden).unwrap(), report);
        let mut edited = report.clone();
        edited.metadata.as_mut().unwrap().title = Some("Edited live".into());
        let decoded = decode(&encode(edited.clone()).unwrap()).unwrap();
        assert_eq!(decoded.identity, report.identity);
        assert_eq!(decoded.metadata, edited.metadata);
        let mut assembler = Assembler::default();
        let mut messages = Vec::new();
        for fragment in golden.chunks(7) {
            assembler.push(fragment, |report| messages.push(report));
        }
        assert_eq!(messages, vec![report]);
    }

    #[test]
    fn v4_rejects_oversized_control_or_truncated_metadata() {
        let mut report = with_metadata();
        report.metadata.as_mut().unwrap().title = Some("x".repeat(MAX_METADATA_BYTES + 1));
        assert!(encode(report).is_err());
        let mut report = with_metadata();
        report.metadata.as_mut().unwrap().title = Some("bad\ncaption".into());
        assert!(encode(report).is_err());
        let golden = encode(with_metadata()).unwrap();
        for length in 0..golden.len() {
            assert!(decode(&golden[..length]).is_err());
        }
        let mut maximum = with_metadata();
        maximum.identity.as_mut().unwrap().path = format!("/{}", "x".repeat(MAX_PATH_BYTES - 1));
        maximum.identity.as_mut().unwrap().track_id = "9".repeat(20);
        let tags = maximum.metadata.as_mut().unwrap();
        for field in [
            &mut tags.artist,
            &mut tags.title,
            &mut tags.album,
            &mut tags.year,
        ] {
            *field = Some("🎵".repeat(MAX_METADATA_BYTES / 4));
        }
        let encoded = encode(maximum.clone()).unwrap();
        assert_eq!(encoded.len(), MAX_MESSAGE_LEN);
        assert_eq!(decode(&encoded).unwrap(), maximum);
    }
}
