//! Manual deck-slot assignments and pure advert/deck composition mathematics.
use crate::{
    media::validate_video,
    position::{DeckPosition, PositionSnapshot},
};
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Instant};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeckVideoSettings {
    pub video_path: String,
    pub offset_ms: i64,
}

#[derive(Clone, Debug)]
pub struct ActiveAssignment {
    pub path: String,
    pub revision: u64,
    binding: Option<(u32, u64)>,
}

#[derive(Clone, Debug, Default)]
pub struct ManualDeck {
    pub settings: DeckVideoSettings,
    pub active: Option<ActiveAssignment>,
    pub notice: Option<&'static str>,
    revision: u64,
}

impl ManualDeck {
    pub fn new(settings: DeckVideoSettings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    pub fn assign(&mut self) -> Result<(), String> {
        let path = validate_video(Path::new(&self.settings.video_path))?;
        let path = path
            .to_str()
            .ok_or("video path is not valid UTF-8")?
            .to_owned();
        self.settings.video_path = path.clone();
        self.revision = self.revision.wrapping_add(1).max(1);
        self.active = Some(ActiveAssignment {
            path,
            revision: self.revision,
            binding: None,
        });
        self.notice = Some("Assigned; waiting for a fresh loaded-deck report");
        Ok(())
    }

    pub fn clear(&mut self) {
        self.active = None;
        self.settings = DeckVideoSettings::default();
        self.notice = None;
    }

    pub fn refresh(&mut self, report: Option<&DeckPosition>, now: Instant) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let Some(report) = report.filter(|report| report.fresh_at(now)) else {
            return;
        };
        match active.binding {
            None if report.loaded => {
                active.binding = Some((report.session, report.duration_ms));
                self.notice = None;
            }
            Some(_) if !report.loaded => {
                self.active = None;
                self.notice = Some("Deck unloaded; assign again for the next track");
            }
            Some((session, duration))
                if session != report.session || duration.abs_diff(report.duration_ms) > 100 =>
            {
                self.active = None;
                self.notice =
                    Some("Deck session/duration changed; verify the track and assign again");
            }
            _ => {}
        }
    }

    pub fn bound(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.binding.is_some())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlendWeights {
    pub advert: f32,
    pub decks: [f32; 4],
}
impl Default for BlendWeights {
    fn default() -> Self {
        Self {
            advert: 1.0,
            decks: [0.0; 4],
        }
    }
}
impl BlendWeights {
    fn normalized(mut self) -> Self {
        if !self.advert.is_finite() || self.decks.iter().any(|weight| !weight.is_finite()) {
            return Self::default();
        }
        self.advert = self.advert.max(0.0);
        for weight in &mut self.decks {
            *weight = weight.max(0.0);
        }
        let total = self.advert + self.decks.iter().sum::<f32>();
        if total <= f32::EPSILON {
            return Self::default();
        }
        self.advert /= total;
        for weight in &mut self.decks {
            *weight /= total;
        }
        self
    }

    pub fn available(mut self, ready: [bool; 4]) -> Self {
        for (index, ready) in ready.into_iter().enumerate() {
            if !ready {
                self.advert += self.decks[index];
                self.decks[index] = 0.0;
            }
        }
        self.normalized()
    }

    /// Advert is drawn opaque first. Each subsequent source-over alpha must
    /// account for accumulated weight, not simply use its final mix weight.
    pub fn overlay_alphas(self) -> [f32; 4] {
        let weights = self.normalized();
        let mut accumulated = weights.advert;
        std::array::from_fn(|index| {
            accumulated += weights.decks[index];
            if accumulated > f32::EPSILON {
                weights.decks[index] / accumulated
            } else {
                0.0
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlendStatus {
    #[default]
    Advert,
    Mixing,
    NeedsMixerWeights,
    StaleTiming,
}

pub fn targets(
    positions: &PositionSnapshot,
    ready: [bool; 4],
    now: Instant,
) -> (BlendWeights, BlendStatus) {
    if positions
        .decks
        .iter()
        .flatten()
        .any(|deck| deck.loaded && !deck.fresh_at(now))
    {
        return (BlendWeights::default(), BlendStatus::StaleTiming);
    }
    let playing: Vec<_> = positions
        .decks
        .iter()
        .flatten()
        .filter(|deck| deck.loaded && deck.playing && deck.fresh_at(now))
        .collect();
    if playing.iter().any(|deck| deck.contribution.is_none()) {
        return (BlendWeights::default(), BlendStatus::NeedsMixerWeights);
    }
    let total: u32 = playing
        .iter()
        .map(|deck| u32::from(deck.contribution.unwrap_or(0)))
        .sum();
    if total == 0 {
        return (BlendWeights::default(), BlendStatus::Advert);
    }
    let mut weights = BlendWeights {
        advert: 0.0,
        decks: [0.0; 4],
    };
    for deck in playing {
        let index = usize::from(deck.deck - 1);
        let weight = f32::from(deck.contribution.unwrap_or(0)) / total as f32;
        if ready[index] {
            weights.decks[index] += weight;
        } else {
            weights.advert += weight;
        }
    }
    let status = if weights.decks.iter().any(|weight| *weight > 0.0) {
        BlendStatus::Mixing
    } else {
        BlendStatus::Advert
    };
    (weights.normalized(), status)
}

#[derive(Default)]
pub struct BlendController {
    current: BlendWeights,
    at: Option<Instant>,
}
impl BlendController {
    pub fn step(&mut self, target: BlendWeights, ready: [bool; 4], now: Instant) -> BlendWeights {
        let elapsed = self
            .at
            .map_or(0.0, |at| now.saturating_duration_since(at).as_secs_f32());
        self.at = Some(now);
        self.current = self.current.available(ready);
        let target = target.available(ready);
        let amount = 1.0 - (-elapsed / 0.08).exp();
        self.current.advert += (target.advert - self.current.advert) * amount;
        for (weight, target) in self.current.decks.iter_mut().zip(target.decks) {
            *weight += (target - *weight) * amount;
        }
        self.current = self.current.available(ready);
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn deck(now: Instant, id: u8, weight: Option<u16>) -> DeckPosition {
        DeckPosition {
            deck: id,
            session: 1,
            loaded: true,
            playing: true,
            position_ms: 0,
            duration_ms: 120_000,
            rate_x10000: 10_000,
            contribution: weight,
            sequence: 1,
            stale: false,
            received_at: now,
        }
    }
    fn positions(now: Instant) -> PositionSnapshot {
        let mut positions = PositionSnapshot::default();
        positions.decks[0] = Some(deck(now, 1, Some(5000)));
        positions.decks[1] = Some(deck(now, 2, Some(5000)));
        positions
    }
    #[test]
    fn audio_only_share_goes_to_advert_and_ready_videos_blend_directly() {
        let now = Instant::now();
        let positions = positions(now);
        let (weights, _) = targets(&positions, [false, true, false, false], now);
        assert_eq!(
            weights,
            BlendWeights {
                advert: 0.5,
                decks: [0.0, 0.5, 0.0, 0.0]
            }
        );
        let (weights, _) = targets(&positions, [true, true, false, false], now);
        assert_eq!(
            weights,
            BlendWeights {
                advert: 0.0,
                decks: [0.5, 0.5, 0.0, 0.0]
            }
        );
    }
    #[test]
    fn missing_weights_and_stale_loaded_decks_use_advert() {
        let now = Instant::now();
        let mut positions = positions(now);
        positions.decks[1].as_mut().unwrap().contribution = None;
        assert_eq!(
            targets(&positions, [true; 4], now).1,
            BlendStatus::NeedsMixerWeights
        );
        positions.decks[1].as_mut().unwrap().contribution = Some(5000);
        assert_eq!(
            targets(&positions, [true; 4], now + crate::position::STALE_AFTER).1,
            BlendStatus::StaleTiming
        );
    }
    #[test]
    fn closed_fader_or_paused_deck_does_not_show_its_video() {
        let now = Instant::now();
        let mut positions = positions(now);
        positions.decks[1].as_mut().unwrap().contribution = Some(0);
        assert_eq!(
            targets(&positions, [false, true, false, false], now).0,
            BlendWeights::default()
        );
        positions.decks[1].as_mut().unwrap().contribution = Some(5000);
        positions.decks[1].as_mut().unwrap().playing = false;
        assert_eq!(
            targets(&positions, [false, true, false, false], now).0,
            BlendWeights::default()
        );
    }
    #[test]
    fn source_over_conversion_preserves_weights_without_darkening() {
        let weights = BlendWeights {
            advert: 0.2,
            decks: [0.1, 0.3, 0.15, 0.25],
        };
        let mut actual = [1.0_f32, 0.0, 0.0, 0.0, 0.0];
        for (index, alpha) in weights.overlay_alphas().into_iter().enumerate() {
            for value in &mut actual {
                *value *= 1.0 - alpha;
            }
            actual[index + 1] += alpha;
        }
        for (actual, expected) in actual.into_iter().zip([0.2, 0.1, 0.3, 0.15, 0.25]) {
            assert!((actual - expected).abs() < 0.0001);
        }
    }
    #[test]
    fn smoothing_keeps_unit_total_and_unavailable_layers_cannot_leave_black_holes() {
        let now = Instant::now();
        let mut blend = BlendController::default();
        let target = BlendWeights {
            advert: 0.0,
            decks: [0.0, 1.0, 0.0, 0.0],
        };
        blend.step(target, [true; 4], now);
        let weights = blend.step(
            target,
            [true; 4],
            now + std::time::Duration::from_millis(80),
        );
        assert!(weights.decks[1] > 0.6 && weights.decks[1] < 0.7);
        assert!((weights.advert + weights.decks.iter().sum::<f32>() - 1.0).abs() < 0.0001);
        assert_eq!(
            blend.step(
                target,
                [false; 4],
                now + std::time::Duration::from_millis(100)
            ),
            BlendWeights::default()
        );
    }
    #[test]
    fn bound_assignments_disarm_on_unload_or_session_change_not_cues() {
        let now = Instant::now();
        let mut manual = ManualDeck {
            active: Some(ActiveAssignment {
                path: "/video.mp4".into(),
                revision: 1,
                binding: None,
            }),
            ..ManualDeck::default()
        };
        let mut report = deck(now, 1, Some(0));
        manual.refresh(Some(&report), now);
        assert!(manual.bound());
        report.position_ms = 50_000;
        manual.refresh(Some(&report), now);
        assert!(manual.active.is_some());
        report.loaded = false;
        manual.refresh(Some(&report), now);
        assert!(manual.active.is_none());
        manual.active = Some(ActiveAssignment {
            path: "/other.mp4".into(),
            revision: 2,
            binding: Some((1, 120_000)),
        });
        report.loaded = true;
        report.session = 2;
        manual.refresh(Some(&report), now);
        assert!(manual.active.is_none());
    }

    #[test]
    fn draft_edits_do_not_replace_active_path_and_only_fresh_reports_bind() {
        let now = Instant::now();
        let mut manual = ManualDeck {
            active: Some(ActiveAssignment {
                path: "/active.mp4".into(),
                revision: 1,
                binding: None,
            }),
            ..ManualDeck::default()
        };
        manual.settings.video_path = "/draft.mp4".into();
        let mut report = deck(now, 1, Some(0));
        report.stale = true;
        manual.refresh(Some(&report), now);
        assert!(!manual.bound());
        report.stale = false;
        manual.refresh(Some(&report), now);
        assert!(manual.bound());
        assert_eq!(manual.active.as_ref().unwrap().path, "/active.mp4");
        manual.refresh(None, now);
        assert!(manual.bound());
        manual.clear();
        assert!(manual.active.is_none());
        assert_eq!(manual.settings, DeckVideoSettings::default());
    }

    #[test]
    fn duration_changes_disarm_but_small_rounding_changes_do_not() {
        let now = Instant::now();
        let mut manual = ManualDeck {
            active: Some(ActiveAssignment {
                path: "/active.mp4".into(),
                revision: 1,
                binding: Some((1, 120_000)),
            }),
            ..ManualDeck::default()
        };
        let mut report = deck(now, 1, Some(0));
        report.duration_ms += 100;
        manual.refresh(Some(&report), now);
        assert!(manual.bound());
        report.duration_ms += 1;
        manual.refresh(Some(&report), now);
        assert!(manual.active.is_none());
        assert!(manual.notice.is_some());
    }
}
