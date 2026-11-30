//! Pure video-follow decisions. Mixxx remains the audio/timing master.
use crate::{
    media::{MediaTelemetry, TransportAdjustment},
    position::{DeckPosition, PositionSnapshot},
};
use std::time::{Duration, Instant};

const COMMAND_INTERVAL: Duration = Duration::from_millis(100);
const SEEK_INTERVAL: Duration = Duration::from_millis(250);
const AUTO_SETTLE: Duration = Duration::from_millis(200);
const HARD_DRIFT: f64 = 0.35;
const DEADBAND: f64 = 0.04;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowMode {
    Deck(u8),
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FollowConfig {
    pub enabled: bool,
    pub mode: FollowMode,
    /// Positive advances video relative to the deck source timeline.
    pub offset_ms: i64,
}

impl Default for FollowConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: FollowMode::Deck(1),
            offset_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FollowStatus {
    #[default]
    Disabled,
    WaitingVideo,
    WaitingDeck,
    SelectingDeck,
    AmbiguousDeck,
    Stale,
    Unloaded,
    BeforeVideo,
    AfterVideo,
    UnsupportedRate,
    Seeking,
    Paused,
    Following,
    VideoError,
}

#[derive(Clone, Debug)]
pub struct FollowDecision {
    pub status: FollowStatus,
    pub active_deck: Option<u8>,
    pub target_seconds: Option<f64>,
    /// Positive means the video is behind the target.
    pub drift_seconds: Option<f64>,
    pub show_video: bool,
    pub adjustment: Option<TransportAdjustment>,
}
impl Default for FollowDecision {
    fn default() -> Self {
        Self {
            status: FollowStatus::Disabled,
            active_deck: None,
            target_seconds: None,
            drift_seconds: None,
            show_video: true,
            adjustment: None,
        }
    }
}

#[derive(Default)]
struct Selector {
    current: Option<u8>,
    candidate: Option<(u8, Instant)>,
}
impl Selector {
    fn select(&mut self, positions: &PositionSnapshot, now: Instant) -> Result<u8, FollowStatus> {
        let fresh = |deck: &&DeckPosition| deck.fresh_at(now) && deck.loaded;
        let playing: Vec<_> = positions
            .decks
            .iter()
            .flatten()
            .filter(fresh)
            .filter(|deck| deck.playing)
            .collect();
        let current = self
            .current
            .and_then(|id| positions.decks[usize::from(id - 1)].as_ref())
            .filter(|deck| deck.fresh_at(now) && deck.loaded);
        if playing.is_empty() {
            self.candidate = None;
            return current
                .filter(|deck| !deck.playing && deck.contribution.is_none_or(|score| score > 100))
                .map(|deck| deck.deck)
                .ok_or(
                    if positions
                        .decks
                        .iter()
                        .flatten()
                        .any(|deck| !deck.fresh_at(now))
                    {
                        FollowStatus::Stale
                    } else {
                        FollowStatus::WaitingDeck
                    },
                );
        }
        if playing.iter().any(|deck| deck.contribution.is_none()) {
            self.candidate = None;
            if playing.len() != 1 {
                return Err(FollowStatus::AmbiguousDeck);
            }
            self.current = Some(playing[0].deck);
            return Ok(playing[0].deck);
        }
        let winner = playing
            .iter()
            .copied()
            .filter(|deck| deck.contribution.unwrap_or(0) > 100)
            .max_by_key(|deck| deck.contribution.unwrap_or(0));
        let Some(winner) = winner else {
            self.candidate = None;
            return Err(FollowStatus::WaitingDeck);
        };
        let valid_current =
            current.filter(|deck| deck.playing && deck.contribution.unwrap_or(0) > 100);
        if valid_current.is_none()
            && playing.iter().any(|deck| {
                deck.deck != winner.deck
                    && winner
                        .contribution
                        .unwrap_or(0)
                        .saturating_sub(deck.contribution.unwrap_or(0))
                        <= 500
            })
        {
            self.candidate = None;
            return Err(FollowStatus::AmbiguousDeck);
        }
        if let Some(current) =
            current.filter(|deck| deck.playing && deck.contribution.unwrap_or(0) > 100)
        {
            if winner.deck == current.deck
                || winner.contribution.unwrap_or(0)
                    <= current.contribution.unwrap_or(0).saturating_add(500)
            {
                self.candidate = None;
                return Ok(current.deck);
            }
        }
        if self.current.is_none() {
            self.current = Some(winner.deck);
            return Ok(winner.deck);
        }
        match self.candidate {
            Some((id, since))
                if id == winner.deck && now.saturating_duration_since(since) >= AUTO_SETTLE =>
            {
                self.current = Some(winner.deck);
                self.candidate = None;
                Ok(winner.deck)
            }
            Some((id, _)) if id == winner.deck => current
                .filter(|deck| deck.playing && deck.contribution.unwrap_or(0) > 100)
                .map(|deck| deck.deck)
                .ok_or(FollowStatus::SelectingDeck),
            _ => {
                self.candidate = Some((winner.deck, now));
                current
                    .filter(|deck| deck.playing && deck.contribution.unwrap_or(0) > 100)
                    .map(|deck| deck.deck)
                    .ok_or(FollowStatus::SelectingDeck)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Anchor {
    deck: u8,
    session: u32,
    video: u64,
    offset: i64,
}

pub struct FollowController {
    config: FollowConfig,
    selector: Selector,
    anchor: Option<Anchor>,
    anchor_required: bool,
    previous: Option<DeckPosition>,
    last_command: Option<Instant>,
    last_seek: Option<Instant>,
    pending_seek: Option<(Instant, u64)>,
    restore_free: bool,
}
impl Default for FollowController {
    fn default() -> Self {
        Self {
            config: FollowConfig::default(),
            selector: Selector::default(),
            anchor: None,
            anchor_required: true,
            previous: None,
            last_command: None,
            last_seek: None,
            pending_seek: None,
            restore_free: false,
        }
    }
}

impl FollowController {
    pub fn resync(&mut self) {
        self.anchor_required = true;
    }

    fn can_command(&self, now: Instant) -> bool {
        self.last_command
            .is_none_or(|at| now.saturating_duration_since(at) >= COMMAND_INTERVAL)
    }

    fn hold(
        &mut self,
        status: FollowStatus,
        deck: Option<u8>,
        media: &MediaTelemetry,
        now: Instant,
    ) -> FollowDecision {
        self.anchor_required = true;
        self.previous = None;
        self.pending_seek = None;
        let adjustment =
            if media.loaded && (!media.paused || media.looping) && self.can_command(now) {
                self.last_command = Some(now);
                Some(TransportAdjustment {
                    generation: media.generation,
                    seek_seconds: None,
                    speed: 1.0,
                    paused: true,
                    looping: false,
                })
            } else {
                None
            };
        FollowDecision {
            status,
            active_deck: deck,
            show_video: false,
            adjustment,
            ..FollowDecision::default()
        }
    }

    pub fn step(
        &mut self,
        config: FollowConfig,
        positions: &PositionSnapshot,
        media: &MediaTelemetry,
        wanted_generation: u64,
        now: Instant,
    ) -> FollowDecision {
        let was_enabled = self.config.enabled;
        if self.config != config {
            self.anchor_required = true;
            self.pending_seek = None;
            if self.config.mode != config.mode {
                self.selector = Selector::default();
            }
        }
        self.config = config;
        if !config.enabled {
            self.restore_free |= was_enabled;
            self.anchor = None;
            self.previous = None;
            self.pending_seek = None;
            let mut decision = FollowDecision::default();
            if self.restore_free && media.loaded {
                if media.looping && !media.paused && (media.speed - 1.0).abs() < 0.002 {
                    self.restore_free = false;
                } else if self.can_command(now) {
                    decision.adjustment = Some(TransportAdjustment {
                        generation: media.generation,
                        seek_seconds: media.eof.then_some(0.0),
                        speed: 1.0,
                        paused: false,
                        looping: true,
                    });
                    self.last_command = Some(now);
                }
            }
            return decision;
        }
        if media.error.is_some() {
            return self.hold(FollowStatus::VideoError, None, media, now);
        }
        if !media.loaded || media.generation != wanted_generation {
            return self.hold(FollowStatus::WaitingVideo, None, media, now);
        }
        let id = match config.mode {
            FollowMode::Deck(id) if (1..=4).contains(&id) => id,
            FollowMode::Deck(_) => return self.hold(FollowStatus::WaitingDeck, None, media, now),
            FollowMode::Auto => match self.selector.select(positions, now) {
                Ok(id) => id,
                Err(status) => return self.hold(status, None, media, now),
            },
        };
        let Some(deck) = positions.decks[usize::from(id - 1)].as_ref() else {
            return self.hold(FollowStatus::WaitingDeck, Some(id), media, now);
        };
        if !deck.fresh_at(now) {
            return self.hold(FollowStatus::Stale, Some(id), media, now);
        }
        if !deck.loaded {
            return self.hold(FollowStatus::Unloaded, Some(id), media, now);
        }
        let base_rate = f64::from(deck.rate_x10000) / 10_000.0;
        if (deck.playing && !(0.05..=8.0).contains(&base_rate))
            || config.offset_ms.unsigned_abs() > 600_000
        {
            return self.hold(FollowStatus::UnsupportedRate, Some(id), media, now);
        }
        let target = deck.position_ms as f64 / 1000.0
            + config.offset_ms as f64 / 1000.0
            + if deck.playing {
                deck.age_at(now).as_secs_f64() * base_rate
            } else {
                0.0
            };
        if target < 0.0 {
            return self.hold(FollowStatus::BeforeVideo, Some(id), media, now);
        }
        let Some(duration) = media.duration_seconds else {
            return self.hold(FollowStatus::WaitingVideo, Some(id), media, now);
        };
        if target >= duration {
            return self.hold(FollowStatus::AfterVideo, Some(id), media, now);
        }
        let key = Anchor {
            deck: id,
            session: deck.session,
            video: media.generation,
            offset: config.offset_ms,
        };
        if self.anchor != Some(key) {
            self.anchor_required = true;
            self.pending_seek = None;
        }
        self.anchor = Some(key);
        if let Some(previous) = &self.previous {
            if previous.deck == id
                && previous.session == deck.session
                && previous.playing != deck.playing
            {
                self.anchor_required = true;
            }
            if previous.deck == id
                && previous.session == deck.session
                && previous.sequence != deck.sequence
            {
                let elapsed = deck
                    .received_at
                    .saturating_duration_since(previous.received_at)
                    .as_secs_f64();
                let expected = previous.position_ms as f64 / 1000.0
                    + if previous.playing {
                        elapsed * f64::from(previous.rate_x10000) / 10_000.0
                    } else {
                        0.0
                    };
                let jump = deck.position_ms as f64 / 1000.0 - expected;
                if jump.abs() > 0.25
                    || (previous.rate_x10000 > 0 && deck.position_ms < previous.position_ms - 50)
                {
                    self.anchor_required = true;
                }
            }
        }
        self.previous = Some(deck.clone());
        let video = media.position_at(now);
        let drift = video.map(|video| target - video);
        let mut decision = FollowDecision {
            status: if deck.playing {
                FollowStatus::Following
            } else {
                FollowStatus::Paused
            },
            active_deck: Some(id),
            target_seconds: Some(target),
            drift_seconds: drift,
            show_video: true,
            adjustment: None,
        };
        if let Some((sent, serial)) = self.pending_seek {
            if media.seek_serial != serial && !media.seeking && video.is_some() {
                self.pending_seek = None;
            } else if media.seeking
                || now.saturating_duration_since(sent) < Duration::from_millis(500)
            {
                decision.status = FollowStatus::Seeking;
                decision.show_video = false;
                // A deck pause must still win while a seek is completing.
                if !deck.playing && !media.paused && self.can_command(now) {
                    decision.adjustment = Some(TransportAdjustment {
                        generation: media.generation,
                        seek_seconds: None,
                        speed: base_rate.abs().clamp(0.05, 8.0),
                        paused: true,
                        looping: false,
                    });
                    self.last_command = Some(now);
                }
                return decision;
            } else {
                self.pending_seek = None;
                self.anchor_required = true;
            }
        }
        if media.seeking {
            decision.status = FollowStatus::Seeking;
            decision.show_video = false;
            return decision;
        }
        let hard = self.anchor_required
            || drift.is_none_or(|drift| drift.abs() > HARD_DRIFT)
            || (!deck.playing && drift.is_some_and(|drift| drift.abs() > DEADBAND));
        let can_seek = self
            .last_seek
            .is_none_or(|at| now.saturating_duration_since(at) >= SEEK_INTERVAL);
        let seek = (hard && can_seek).then_some(target);
        let correction = if hard || !deck.playing {
            0.0
        } else {
            drift
                .filter(|drift| drift.abs() > DEADBAND)
                .unwrap_or(0.0)
                .mul_add(0.25, 0.0)
                .clamp(-0.03, 0.03)
        };
        let speed = (base_rate.abs() * (1.0 + correction)).clamp(0.05, 8.0);
        let paused = !deck.playing;
        if hard {
            decision.status = FollowStatus::Seeking;
            decision.show_video = false;
        }
        if self.can_command(now)
            && (seek.is_some()
                || media.paused != paused
                || media.looping
                || (media.speed - speed).abs() >= 0.002)
        {
            decision.adjustment = Some(TransportAdjustment {
                generation: media.generation,
                seek_seconds: seek,
                speed,
                paused,
                looping: false,
            });
            self.last_command = Some(now);
            if seek.is_some() {
                self.anchor_required = false;
                self.last_seek = Some(now);
                self.pending_seek = Some((now, media.seek_serial));
                decision.status = FollowStatus::Seeking;
                decision.show_video = false;
            }
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_handover_timer_resets_after_silence() {
        let now = Instant::now();
        let mut selector = Selector::default();
        let mut source = positions(deck(now, 1, 0));
        source.decks[1] = Some(DeckPosition {
            contribution: Some(0),
            identity: None,
            metadata: None,
            ..deck(now, 2, 0)
        });
        assert_eq!(selector.select(&source, now), Ok(1));
        source.decks[0].as_mut().unwrap().contribution = Some(2000);
        source.decks[1].as_mut().unwrap().contribution = Some(9000);
        assert_eq!(selector.select(&source, now), Ok(1));
        for deck in source.decks.iter_mut().flatten() {
            deck.contribution = Some(0);
        }
        assert_eq!(
            selector.select(&source, now + Duration::from_millis(100)),
            Err(FollowStatus::WaitingDeck)
        );
        source.decks[1].as_mut().unwrap().contribution = Some(9000);
        assert_eq!(
            selector.select(&source, now + Duration::from_millis(300)),
            Err(FollowStatus::SelectingDeck)
        );
        assert_eq!(
            selector.select(&source, now + Duration::from_millis(500)),
            Ok(2)
        );
    }

    fn config() -> FollowConfig {
        FollowConfig {
            enabled: true,
            ..FollowConfig::default()
        }
    }
    fn deck(now: Instant, id: u8, position_ms: i64) -> DeckPosition {
        DeckPosition {
            deck: id,
            loaded: true,
            playing: true,
            position_ms,
            duration_ms: 120_000,
            rate_x10000: 10_000,
            contribution: Some(10_000),
            identity: None,
            metadata: None,
            session: 1,
            sequence: 1,
            stale: false,
            received_at: now,
        }
    }
    fn positions(deck: DeckPosition) -> PositionSnapshot {
        let index = usize::from(deck.deck - 1);
        let mut snapshot = PositionSnapshot::default();
        snapshot.decks[index] = Some(deck);
        snapshot
    }
    fn media(now: Instant, seconds: f64) -> MediaTelemetry {
        MediaTelemetry {
            generation: 1,
            loaded: true,
            position_seconds: Some(seconds),
            duration_seconds: Some(120.0),
            looping: false,
            position_at: now,
            ..MediaTelemetry::default()
        }
    }
    fn apply(decision: &FollowDecision, media: &mut MediaTelemetry, now: Instant) {
        if let Some(action) = decision.adjustment {
            media.position_seconds = action.seek_seconds.or_else(|| media.position_at(now));
            if action.seek_seconds.is_some() {
                media.seek_serial += 1;
            }
            media.position_at = now;
            media.speed = action.speed;
            media.paused = action.paused;
            media.looping = action.looping;
        }
    }
    fn anchored(now: Instant) -> (FollowController, MediaTelemetry) {
        let mut follow = FollowController::default();
        let mut video = media(now, 0.0);
        let decision = follow.step(config(), &positions(deck(now, 1, 10_000)), &video, 1, now);
        assert_eq!(decision.adjustment.unwrap().seek_seconds, Some(10.0));
        apply(&decision, &mut video, now);
        (follow, video)
    }

    #[test]
    fn anchors_with_offset_and_predicts_only_fresh_playing_reports() {
        let now = Instant::now();
        let mut follow = FollowController::default();
        let mut source = deck(now, 1, 10_000);
        source.rate_x10000 = 10_200;
        let decision = follow.step(
            FollowConfig {
                offset_ms: 200,
                ..config()
            },
            &positions(source),
            &media(now, 0.0),
            1,
            now + Duration::from_millis(100),
        );
        let action = decision.adjustment.unwrap();
        assert!((action.seek_seconds.unwrap() - 10.302).abs() < 0.0001);
        assert_eq!(action.speed, 1.02);
        assert!(!action.paused);
        assert!(!action.looping);
        assert!(!decision.show_video);
    }

    #[test]
    fn pauses_and_seeks_when_a_paused_deck_is_cued() {
        let now = Instant::now();
        let (mut follow, mut video) = anchored(now);
        let at = now + Duration::from_millis(150);
        let mut source = deck(at, 1, 10_150);
        source.playing = false;
        source.sequence = 2;
        let decision = follow.step(config(), &positions(source), &video, 1, at);
        assert!(decision.adjustment.unwrap().paused);
        apply(&decision, &mut video, at);
        let at = now + Duration::from_millis(400);
        let mut source = deck(at, 1, 2000);
        source.playing = false;
        source.sequence = 3;
        let action = follow
            .step(config(), &positions(source), &video, 1, at)
            .adjustment
            .unwrap();
        assert_eq!(action.seek_seconds, Some(2.0));
        assert!(action.paused);
    }

    #[test]
    fn small_drift_is_rate_corrected_within_three_percent() {
        let now = Instant::now();
        let (mut follow, mut video) = anchored(now);
        let at = now + Duration::from_millis(200);
        video.position_seconds = Some(10.0);
        video.position_at = at;
        let decision = follow.step(config(), &positions(deck(at, 1, 10_200)), &video, 1, at);
        let action = decision.adjustment.unwrap();
        assert!(action.seek_seconds.is_none());
        assert_eq!(action.speed, 1.03);
        assert!(decision.show_video);
    }

    #[test]
    fn a_backward_loop_jump_reanchors_without_seeking_each_frame() {
        let now = Instant::now();
        let (mut follow, video) = anchored(now);
        let at = now + Duration::from_millis(300);
        let mut source = deck(at, 1, 9500);
        source.sequence = 2;
        let decision = follow.step(config(), &positions(source.clone()), &video, 1, at);
        assert_eq!(decision.adjustment.unwrap().seek_seconds, Some(9.5));
        let waiting = follow.step(
            config(),
            &positions(source),
            &video,
            1,
            at + Duration::from_millis(10),
        );
        assert!(waiting.adjustment.is_none());
        assert!(!waiting.show_video);
    }

    #[test]
    fn stale_unloaded_reverse_and_out_of_range_inputs_hold_safely() {
        let now = Instant::now();
        for (source, at, expected) in [
            (
                deck(now, 1, 10_000),
                now + Duration::from_secs(1),
                FollowStatus::Stale,
            ),
            (
                DeckPosition {
                    loaded: false,
                    playing: false,
                    ..deck(now, 1, 0)
                },
                now,
                FollowStatus::Unloaded,
            ),
            (
                DeckPosition {
                    rate_x10000: -10_000,
                    ..deck(now, 1, 0)
                },
                now,
                FollowStatus::UnsupportedRate,
            ),
            (deck(now, 1, -500), now, FollowStatus::BeforeVideo),
            (deck(now, 1, 121_000), now, FollowStatus::AfterVideo),
        ] {
            let mut follow = FollowController::default();
            let decision = follow.step(config(), &positions(source), &media(at, 10.0), 1, at);
            assert_eq!(decision.status, expected);
            assert!(!decision.show_video);
            assert!(decision.adjustment.unwrap().paused);
        }
    }

    #[test]
    fn stale_recovery_generation_and_session_changes_force_reanchoring() {
        let now = Instant::now();
        let (mut follow, mut video) = anchored(now);
        let at = now + Duration::from_secs(2);
        let decision = follow.step(config(), &positions(deck(now, 1, 10_000)), &video, 1, at);
        assert_eq!(decision.status, FollowStatus::Stale);
        apply(&decision, &mut video, at);
        let at = at + Duration::from_millis(150);
        let source = DeckPosition {
            session: 2,
            ..deck(at, 1, 25_000)
        };
        assert_eq!(
            follow
                .step(config(), &positions(source.clone()), &video, 2, at)
                .status,
            FollowStatus::WaitingVideo
        );
        video.generation = 2;
        let decision = follow.step(
            config(),
            &positions(source),
            &video,
            2,
            at + Duration::from_millis(150),
        );
        let action = decision.adjustment.unwrap();
        assert_eq!(action.generation, 2);
        assert!(action.seek_seconds.unwrap() >= 25.0);
    }

    #[test]
    fn disabling_follow_during_loading_restores_free_play_after_load() {
        let now = Instant::now();
        let mut follow = FollowController::default();
        let mut video = media(now, 0.0);
        video.loaded = false;
        let source = positions(deck(now, 1, 0));
        follow.step(config(), &source, &video, 1, now);
        assert!(
            follow
                .step(FollowConfig::default(), &source, &video, 1, now)
                .adjustment
                .is_none()
        );
        video.loaded = true;
        video.paused = true;
        video.looping = false;
        let at = now + Duration::from_millis(200);
        let decision = follow.step(FollowConfig::default(), &source, &video, 1, at);
        let action = decision.adjustment.unwrap();
        assert!(action.looping);
        assert!(!action.paused);
        assert_eq!(action.speed, 1.0);
        apply(&decision, &mut video, at);
        follow.step(FollowConfig::default(), &source, &video, 1, at);
        video.paused = true; // A later manual pause must not be undone.
        assert!(
            follow
                .step(FollowConfig::default(), &source, &video, 1, at)
                .adjustment
                .is_none()
        );
    }

    #[test]
    fn auto_excludes_inaudible_decks_and_uses_hysteresis() {
        let now = Instant::now();
        let mut selector = Selector::default();
        let mut source = positions(deck(now, 1, 0));
        source.decks[1] = Some(DeckPosition {
            contribution: Some(0),
            identity: None,
            metadata: None,
            ..deck(now, 2, 0)
        });
        assert_eq!(selector.select(&source, now), Ok(1));
        source.decks[0].as_mut().unwrap().contribution = Some(4800);
        source.decks[1].as_mut().unwrap().contribution = Some(5000);
        assert_eq!(selector.select(&source, now), Ok(1));
        source.decks[1].as_mut().unwrap().contribution = Some(9000);
        assert_eq!(selector.select(&source, now), Ok(1));
        assert_eq!(selector.select(&source, now + AUTO_SETTLE), Ok(2));
    }

    #[test]
    fn auto_refuses_ambiguous_legacy_reports_and_initial_mixer_ties() {
        let now = Instant::now();
        let mut selector = Selector::default();
        let mut source = positions(DeckPosition {
            contribution: None,
            identity: None,
            metadata: None,
            ..deck(now, 1, 0)
        });
        assert_eq!(selector.select(&source, now), Ok(1));
        source.decks[1] = Some(DeckPosition {
            contribution: None,
            identity: None,
            metadata: None,
            ..deck(now, 2, 0)
        });
        assert_eq!(
            selector.select(&source, now),
            Err(FollowStatus::AmbiguousDeck)
        );
        for deck in source.decks.iter_mut().flatten() {
            deck.contribution = Some(10_000);
        }
        assert_eq!(
            Selector::default().select(&source, now),
            Err(FollowStatus::AmbiguousDeck)
        );
    }
}
