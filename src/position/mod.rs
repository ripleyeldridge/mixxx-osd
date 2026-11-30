//! Read-only per-deck file, timing and display metadata telemetry.
mod midi;
pub mod protocol;

pub use midi::MidiPositionInput;
use protocol::Report;
use serde::Serialize;
use std::time::{Duration, Instant};

pub const STALE_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionStatus {
    #[default]
    Disabled,
    Waiting,
    Receiving,
    Stale,
    Unavailable,
}

impl DeckPosition {
    pub fn age_at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.received_at)
    }

    pub fn fresh_at(&self, now: Instant) -> bool {
        !self.stale && self.age_at(now) < STALE_AFTER
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeckPosition {
    pub deck: u8,
    pub loaded: bool,
    pub playing: bool,
    pub position_ms: i64,
    pub duration_ms: u64,
    /// Nominal speed only: slider range/orientation and reverse, not scratch speed.
    pub rate_x10000: i32,
    pub contribution: Option<u16>,
    pub identity: Option<protocol::TrackIdentity>,
    pub metadata: Option<crate::metadata::TrackMetadata>,
    pub session: u32,
    pub sequence: u32,
    pub stale: bool,
    #[serde(skip)]
    pub(crate) received_at: Instant,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PositionSnapshot {
    pub status: PositionStatus,
    pub error: Option<String>,
    pub source: Option<&'static str>,
    /// Deck order is fixed. Tags and file identity remain separate fields.
    pub decks: [Option<DeckPosition>; 4],
}

impl PositionSnapshot {
    fn waiting() -> Self {
        Self {
            status: PositionStatus::Waiting,
            source: Some("mixxx_midi"),
            ..Self::default()
        }
    }

    pub(crate) fn unavailable(error: String) -> Self {
        Self {
            status: PositionStatus::Unavailable,
            error: Some(error),
            source: Some("mixxx_midi"),
            ..Self::default()
        }
    }
}

struct Tracker {
    snapshot: PositionSnapshot,
    session: Option<u32>,
    retired: [Option<u32>; 4],
    next_retired: usize,
}

impl Tracker {
    fn new() -> Self {
        Self {
            snapshot: PositionSnapshot::waiting(),
            session: None,
            retired: [None; 4],
            next_retired: 0,
        }
    }

    fn apply(&mut self, report: Report, now: Instant) -> bool {
        if report.validate().is_err() {
            return false;
        }
        if self.session != Some(report.session) {
            if self.retired.contains(&Some(report.session)) {
                return false;
            }
            if let Some(session) = self.session {
                self.retired[self.next_retired] = Some(session);
                self.next_retired = (self.next_retired + 1) % self.retired.len();
            }
            self.session = Some(report.session);
            self.snapshot.decks = Default::default();
        }
        let slot = &mut self.snapshot.decks[usize::from(report.deck - 1)];
        if let Some(previous) = slot {
            let delta = report.sequence.wrapping_sub(previous.sequence) & protocol::COUNTER_MASK;
            if delta == 0 || delta >= (1 << 27) {
                return false;
            }
        }
        *slot = Some(DeckPosition {
            deck: report.deck,
            loaded: report.loaded,
            playing: report.playing,
            position_ms: report.position_ms,
            duration_ms: report.duration_ms,
            rate_x10000: report.rate_x10000,
            contribution: report.contribution,
            identity: report.identity,
            metadata: report.metadata,
            session: report.session,
            sequence: report.sequence,
            stale: false,
            received_at: now,
        });
        self.refresh(now);
        true
    }

    fn refresh(&mut self, now: Instant) {
        for deck in self.snapshot.decks.iter_mut().flatten() {
            deck.stale = now.saturating_duration_since(deck.received_at) >= STALE_AFTER;
        }
        self.snapshot.status = if self.snapshot.decks.iter().flatten().any(|deck| !deck.stale) {
            PositionStatus::Receiving
        } else if self.snapshot.decks.iter().any(Option::is_some) {
            PositionStatus::Stale
        } else {
            PositionStatus::Waiting
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(sequence: u32, position_ms: i64) -> Report {
        Report {
            deck: 1,
            session: 7,
            sequence,
            loaded: true,
            playing: true,
            position_ms,
            duration_ms: 120_000,
            rate_x10000: 10_000,
            contribution: None,
            identity: None,
            metadata: None,
        }
    }

    #[test]
    fn follows_position_cue_jumps_pause_and_unload_without_extrapolating() {
        let now = Instant::now();
        let mut tracker = Tracker::new();
        assert!(tracker.apply(report(1, 60_000), now));
        assert!(tracker.apply(report(2, 10_000), now + Duration::from_millis(50)));
        let mut paused = report(3, 10_000);
        paused.playing = false;
        assert!(tracker.apply(paused, now + Duration::from_millis(100)));
        tracker.refresh(now + Duration::from_millis(500));
        let deck = tracker.snapshot.decks[0].as_ref().unwrap();
        assert_eq!(deck.position_ms, 10_000);
        assert!(!deck.playing);
        assert!(tracker.apply(
            Report {
                loaded: false,
                playing: false,
                position_ms: 0,
                duration_ms: 0,
                ..report(4, 0)
            },
            now + Duration::from_millis(550)
        ));
        assert!(!tracker.snapshot.decks[0].as_ref().unwrap().loaded);
    }

    #[test]
    fn rejects_duplicates_and_out_of_order_but_accepts_counter_wrap() {
        let now = Instant::now();
        let mut tracker = Tracker::new();
        assert!(tracker.apply(report(protocol::COUNTER_MASK, 10), now));
        assert!(!tracker.apply(report(protocol::COUNTER_MASK - 1, 20), now));
        assert!(tracker.apply(report(0, 30), now));
        assert!(!tracker.apply(report(0, 40), now));
        assert_eq!(tracker.snapshot.decks[0].as_ref().unwrap().position_ms, 30);
    }

    #[test]
    fn marks_each_deck_stale_and_accepts_new_mapping_session() {
        let now = Instant::now();
        let mut tracker = Tracker::new();
        tracker.apply(report(1, -500), now);
        tracker.refresh(now + STALE_AFTER);
        assert_eq!(tracker.snapshot.status, PositionStatus::Stale);
        assert!(tracker.snapshot.decks[0].as_ref().unwrap().stale);
        assert!(tracker.apply(
            Report {
                session: 8,
                ..report(0, 0)
            },
            now + STALE_AFTER
        ));
        assert!(!tracker.apply(report(2, 100), now + STALE_AFTER));
        assert_eq!(tracker.snapshot.status, PositionStatus::Receiving);
    }

    #[test]
    fn metadata_follows_accepted_sequence_and_session_without_retaining_old_tags() {
        let now = Instant::now();
        let packet: Vec<u8> =
            serde_json::from_str(include_str!("../../tests/fixtures/position-v4.json")).unwrap();
        let first = protocol::decode(&packet).unwrap();
        let mut tracker = Tracker::new();
        assert!(tracker.apply(first.clone(), now));
        let mut next = first.clone();
        next.session += 1;
        next.metadata.as_mut().unwrap().title = Some("New session".into());
        assert!(tracker.apply(next.clone(), now));
        let mut retired = first;
        retired.sequence += 10;
        assert!(!tracker.apply(retired, now));
        let mut outdated = next.clone();
        outdated.sequence -= 1;
        outdated.metadata.as_mut().unwrap().title = Some("Obsolete".into());
        assert!(!tracker.apply(outdated, now));
        assert_eq!(
            tracker.snapshot.decks[0]
                .as_ref()
                .unwrap()
                .metadata
                .as_ref()
                .unwrap()
                .title
                .as_deref(),
            Some("New session")
        );
        next.sequence += 1;
        next.metadata.as_mut().unwrap().title = Some("Edited live".into());
        assert!(tracker.apply(next, now));
        assert_eq!(
            tracker.snapshot.decks[0]
                .as_ref()
                .unwrap()
                .metadata
                .as_ref()
                .unwrap()
                .title
                .as_deref(),
            Some("Edited live")
        );
    }
}
