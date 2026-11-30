//! Select display tags from audible decks without changing video identity.
use crate::position::{DeckPosition, PositionSnapshot};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct CaptionSelector {
    session: Option<u32>,
    current: Option<u8>,
    candidate: Option<(u8, Instant)>,
}

impl CaptionSelector {
    pub fn select<'a>(
        &mut self,
        positions: &'a PositionSnapshot,
        now: Instant,
    ) -> Option<&'a DeckPosition> {
        let session = positions
            .decks
            .iter()
            .flatten()
            .find(|deck| deck.fresh_at(now))
            .map(|deck| deck.session);
        if session != self.session {
            *self = Self {
                session,
                ..Self::default()
            };
        }
        if positions
            .decks
            .iter()
            .flatten()
            .any(|deck| deck.loaded && !deck.fresh_at(now))
        {
            self.current = None;
            self.candidate = None;
            return None;
        }
        let audible: Vec<_> = positions
            .decks
            .iter()
            .flatten()
            .filter(|deck| {
                deck.fresh_at(now)
                    && deck.loaded
                    && deck.playing
                    && deck.position_ms < deck.duration_ms as i64
            })
            .collect();
        if audible.iter().any(|deck| deck.contribution.is_none()) {
            self.current = None;
            self.candidate = None;
            return None;
        }
        let audible: Vec<_> = audible
            .into_iter()
            .filter(|deck| deck.contribution.unwrap_or(0) > 100)
            .collect();
        let Some(winner) = audible
            .iter()
            .copied()
            .max_by_key(|deck| deck.contribution.unwrap_or(0))
        else {
            self.current = None;
            self.candidate = None;
            return None;
        };
        let current = audible
            .iter()
            .copied()
            .find(|deck| Some(deck.deck) == self.current);
        if let Some(current) = current {
            if winner.deck == current.deck
                || winner.contribution.unwrap_or(0)
                    <= current.contribution.unwrap_or(0).saturating_add(500)
            {
                self.candidate = None;
                return Some(current);
            }
            match self.candidate {
                Some((deck, since))
                    if deck == winner.deck
                        && now.saturating_duration_since(since) >= Duration::from_millis(200) => {}
                Some((deck, _)) if deck == winner.deck => return Some(current),
                _ => {
                    self.candidate = Some((winner.deck, now));
                    return Some(current);
                }
            }
        } else if audible.iter().any(|deck| {
            deck.deck != winner.deck
                && winner
                    .contribution
                    .unwrap_or(0)
                    .saturating_sub(deck.contribution.unwrap_or(0))
                    <= 500
        }) {
            self.current = None;
            self.candidate = None;
            return None;
        }
        self.current = Some(winner.deck);
        self.candidate = None;
        Some(winner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        metadata::TrackMetadata,
        position::{PositionStatus, protocol::TrackIdentity},
        receiver::{InputStatus, MetadataOrigin, PositionPublisher},
    };

    fn positions(now: Instant) -> PositionSnapshot {
        PositionSnapshot {
            status: PositionStatus::Receiving,
            decks: std::array::from_fn(|index| {
                if index < 2 {
                    Some(DeckPosition {
                        deck: (index + 1) as u8,
                        loaded: true,
                        playing: true,
                        position_ms: 1000,
                        duration_ms: 60_000,
                        rate_x10000: 10_000,
                        contribution: Some(if index == 0 { 10_000 } else { 0 }),
                        identity: Some(TrackIdentity {
                            path: format!("/deck-{index}.mp4"),
                            track_id: index.to_string(),
                            generation: 1,
                        }),
                        metadata: Some(TrackMetadata {
                            artist: Some("Artist".into()),
                            title: Some(format!("Track {index}")),
                            ..Default::default()
                        }),
                        session: 1,
                        sequence: 1,
                        stale: false,
                        received_at: now,
                    })
                } else {
                    None
                }
            }),
            ..Default::default()
        }
    }

    #[test]
    fn stable_challenger_wins_but_ties_do_not_flicker() {
        let now = Instant::now();
        let mut positions = positions(now);
        let mut selector = CaptionSelector::default();
        positions.decks[0].as_mut().unwrap().contribution = Some(5000);
        positions.decks[1].as_mut().unwrap().contribution = Some(5000);
        assert!(selector.select(&positions, now).is_none());
        positions.decks[0].as_mut().unwrap().contribution = Some(8000);
        positions.decks[1].as_mut().unwrap().contribution = Some(2000);
        assert_eq!(selector.select(&positions, now).unwrap().deck, 1);
        positions.decks[0].as_mut().unwrap().contribution = Some(5000);
        positions.decks[1].as_mut().unwrap().contribution = Some(5000);
        assert_eq!(selector.select(&positions, now).unwrap().deck, 1);
        positions.decks[0].as_mut().unwrap().contribution = Some(1000);
        positions.decks[1].as_mut().unwrap().contribution = Some(9000);
        assert_eq!(selector.select(&positions, now).unwrap().deck, 1);
        assert_eq!(
            selector
                .select(&positions, now + Duration::from_millis(150))
                .unwrap()
                .deck,
            1
        );
        assert_eq!(
            selector
                .select(&positions, now + Duration::from_millis(220))
                .unwrap()
                .deck,
            2
        );
    }

    #[test]
    fn paused_closed_ended_unloaded_and_stale_decks_clear_caption() {
        let now = Instant::now();
        for scenario in 0..6 {
            let mut positions = positions(now);
            let mut selector = CaptionSelector::default();
            assert_eq!(selector.select(&positions, now).unwrap().deck, 1);
            let deck = positions.decks[0].as_mut().unwrap();
            match scenario {
                0 => deck.playing = false,
                1 => deck.contribution = Some(0),
                2 => deck.position_ms = deck.duration_ms as i64,
                3 => deck.loaded = false,
                4 => deck.stale = true,
                _ => deck.contribution = None,
            }
            assert!(
                selector.select(&positions, now).is_none(),
                "scenario {scenario}"
            );
        }
    }

    #[test]
    fn standalone_publisher_updates_tags_without_changing_video_identity_and_clears_on_stop() {
        let now = Instant::now();
        let mut positions = positions(now);
        let (publisher, updates) = PositionPublisher::standalone();
        publisher.publish(positions.clone());
        assert_eq!(updates.borrow().origin, Some(MetadataOrigin::Midi));
        assert_eq!(updates.borrow().metadata_deck, Some(1));
        assert_eq!(
            updates.borrow().metadata.as_ref().unwrap().title.as_deref(),
            Some("Track 0")
        );
        let identity = positions.decks[0].as_ref().unwrap().identity.clone();
        let mut automatic = crate::mixing::AutoDeck::default();
        automatic.refresh(positions.decks[0].as_ref(), now);
        let revision = automatic.active.as_ref().unwrap().revision;
        positions.decks[0]
            .as_mut()
            .unwrap()
            .metadata
            .as_mut()
            .unwrap()
            .title = Some("Edited live".into());
        publisher.publish(positions.clone());
        automatic.refresh(positions.decks[0].as_ref(), now);
        assert_eq!(
            updates.borrow().metadata.as_ref().unwrap().title.as_deref(),
            Some("Edited live")
        );
        assert_eq!(
            updates.borrow().position.decks[0]
                .as_ref()
                .unwrap()
                .identity,
            identity
        );
        assert_eq!(automatic.active.as_ref().unwrap().revision, revision);
        positions.decks[0].as_mut().unwrap().playing = false;
        publisher.publish(positions.clone());
        assert!(updates.borrow().metadata.is_none());
        assert_eq!(updates.borrow().status, InputStatus::Connected);
        positions.status = PositionStatus::Stale;
        for deck in positions.decks.iter_mut().flatten() {
            deck.stale = true;
        }
        publisher.publish(positions);
        assert_eq!(updates.borrow().status, InputStatus::Disconnected);
        assert!(updates.borrow().metadata.is_none());
    }

    #[test]
    fn audio_only_tracks_keep_their_caption_over_the_advert() {
        let now = Instant::now();
        let mut positions = positions(now);
        positions.decks[0]
            .as_mut()
            .unwrap()
            .identity
            .as_mut()
            .unwrap()
            .path = "/music/song.mp3".into();
        let mut video = crate::mixing::AutoDeck::default();
        video.refresh(positions.decks[0].as_ref(), now);
        assert!(video.active.is_none());
        let (publisher, updates) = PositionPublisher::standalone();
        publisher.publish(positions);
        assert_eq!(updates.borrow().metadata_deck, Some(1));
        assert_eq!(
            updates.borrow().metadata.as_ref().unwrap().title.as_deref(),
            Some("Track 0")
        );
    }
}
