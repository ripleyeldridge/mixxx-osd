//! Version 1 (34 bytes) and version 2 (36 bytes, mixer weight) SysEx telemetry.
//! Integers are little-endian base 128; signed fields use zig-zag encoding.
pub const COUNTER_MASK: u32 = (1 << 28) - 1;
pub const MESSAGE_LEN: usize = 34;
const MAX_MESSAGE_LEN: usize = 36;
const HEADER: &[u8] = &[0xf0, 0x7d, b'M', b'X', b'O', b'S', b'D', 1];
const MAX_DURATION_MS: u64 = 86_400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

impl Report {
    pub fn validate(&self) -> Result<(), &'static str> {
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

pub fn decode(bytes: &[u8]) -> Result<Report, &'static str> {
    let length = match bytes.get(7) {
        Some(1) => MESSAGE_LEN,
        Some(2) => MAX_MESSAGE_LEN,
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
    let report = Report {
        deck: bytes[8],
        loaded: bytes[9] & 1 != 0,
        playing: bytes[9] & 2 != 0,
        session: unsigned(&bytes[10..14]) as u32,
        sequence: unsigned(&bytes[14..18]) as u32,
        position_ms: signed(&bytes[18..23]),
        duration_ms: unsigned(&bytes[23..28]),
        rate_x10000: signed(&bytes[28..32]) as i32,
        contribution: (length == MAX_MESSAGE_LEN).then(|| unsigned(&bytes[32..34]) as u16),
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
        }
    }

    #[test]
    fn round_trips_signed_position_and_reverse_nominal_speed() {
        let report = Report {
            position_ms: -550,
            rate_x10000: -10_200,
            ..fixture()
        };
        assert_eq!(decode(&encode(report).unwrap()).unwrap(), report);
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
        assert_eq!(encode(report).unwrap(), bytes);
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
}
