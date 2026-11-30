use std::{ffi::OsString, path::PathBuf};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Options {
    pub help: bool,
    pub gui: bool,
    pub video: Option<PathBuf>,
    pub screen: Option<String>,
    pub windowed: bool,
    pub sync_midi: bool,
    pub icecast: bool,
    pub follow_deck: Option<u8>,
    pub follow_auto: bool,
    pub video_offset_ms: Option<i64>,
    pub deck_mix: bool,
}

impl Options {
    /// Preserve the original no-argument headless receiver. GUI/MIDI operation
    /// enables the compatibility listener only when explicitly requested.
    pub fn uses_icecast(&self) -> bool {
        self.icecast || (!self.gui && !self.sync_midi)
    }

    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--help" | "-h") => options.help = true,
                Some("--gui") => options.gui = true,
                Some("--sync-midi") => options.sync_midi = true,
                Some("--icecast") => options.icecast = true,
                Some("--deck-mix" | "--auto-video") => options.deck_mix = true,
                Some("--deck-video") => {
                    return Err("--deck-video was replaced by --auto-video; use patched Mixxx and the updated mapping to detect each deck's file automatically".into());
                }
                Some("--follow-auto") => options.follow_auto = true,
                Some("--follow-deck") => {
                    let deck = args
                        .next()
                        .and_then(|value| value.to_str().and_then(|value| value.parse::<u8>().ok()))
                        .filter(|deck| (1..=4).contains(deck))
                        .ok_or("--follow-deck needs a deck number from 1 to 4")?;
                    options.follow_deck = Some(deck);
                }
                Some("--video-offset-ms") => {
                    let offset = args
                        .next()
                        .and_then(|value| {
                            value.to_str().and_then(|value| value.parse::<i64>().ok())
                        })
                        .filter(|offset| offset.unsigned_abs() <= 600_000)
                        .ok_or("--video-offset-ms needs an integer between -600000 and 600000")?;
                    options.video_offset_ms = Some(offset);
                }
                Some("--video") => {
                    options.video = Some(PathBuf::from(args.next().ok_or("--video needs a path")?));
                }
                Some("--screen") => {
                    options.screen = Some(
                        args.next()
                            .ok_or("--screen needs an exact monitor name")?
                            .into_string()
                            .map_err(|_| "monitor name must be UTF-8")?,
                    );
                }
                Some("--windowed") => options.windowed = true,
                _ => return Err("unsupported arguments; use --help".into()),
            }
        }
        if !options.help {
            if !options.gui
                && (options.video.is_some()
                    || options.screen.is_some()
                    || options.windowed
                    || options.follow_deck.is_some()
                    || options.follow_auto
                    || options.video_offset_ms.is_some()
                    || options.deck_mix)
            {
                return Err("video output and follow options require --gui".into());
            }
            if options.windowed && options.screen.is_some() {
                return Err("--screen and --windowed cannot be combined".into());
            }
            if options.follow_deck.is_some() && options.follow_auto {
                return Err("choose --follow-deck or --follow-auto, not both".into());
            }
            if options.deck_mix
                && (options.follow_deck.is_some()
                    || options.follow_auto
                    || options.video_offset_ms.is_some())
            {
                return Err("deck mixing and single-video follow options cannot be combined; use the per-deck GUI offsets".into());
            }
            if options.deck_mix {
                options.sync_midi = true;
            }
            if options.follow_deck.is_some() || options.follow_auto {
                options.sync_midi = true;
            }
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        Options::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn following_is_explicit_and_implies_timing_input() {
        let options = parse(&["--gui", "--follow-deck", "2", "--video-offset-ms", "-200"]).unwrap();
        assert_eq!(options.follow_deck, Some(2));
        assert_eq!(options.video_offset_ms, Some(-200));
        assert!(options.sync_midi);
        assert!(parse(&["--gui", "--follow-auto"]).unwrap().sync_midi);
        for args in [
            vec!["--follow-deck", "1"],
            vec!["--gui", "--follow-deck", "0"],
            vec!["--gui", "--follow-deck", "5"],
            vec!["--gui", "--follow-deck", "1", "--follow-auto"],
            vec!["--gui", "--video-offset-ms", "600001"],
        ] {
            assert!(parse(&args).is_err());
        }
    }

    #[test]
    fn receiver_remains_the_default() {
        assert_eq!(parse(&[]).unwrap(), Options::default());
        assert!(parse(&[]).unwrap().uses_icecast());
        assert!(!parse(&["--gui", "--auto-video"]).unwrap().uses_icecast());
        assert!(!parse(&["--sync-midi"]).unwrap().uses_icecast());
        assert!(
            parse(&["--gui", "--auto-video", "--icecast"])
                .unwrap()
                .uses_icecast()
        );
    }

    #[test]
    fn position_bridge_is_opt_in_for_both_headless_and_gui() {
        assert!(parse(&["--sync-midi"]).unwrap().sync_midi);
        assert!(!parse(&["--sync-midi"]).unwrap().gui);
        assert!(parse(&["--gui", "--sync-midi"]).unwrap().gui);
    }

    #[test]
    fn explicit_graphical_output_options() {
        let options =
            parse(&["--gui", "--video", "/tmp/clip.mp4", "--screen", "HDMI-A-1"]).unwrap();
        assert_eq!(options.video, Some("/tmp/clip.mp4".into()));
        assert_eq!(options.screen.as_deref(), Some("HDMI-A-1"));
        assert!(parse(&["--gui", "--windowed"]).unwrap().windowed);
    }

    #[test]
    fn rejects_incomplete_or_conflicting_options() {
        for args in [
            vec!["--video"],
            vec!["--gui", "--screen"],
            vec!["--windowed"],
            vec!["--gui", "--windowed", "--screen", "HDMI-A-1"],
        ] {
            assert!(parse(&args).is_err());
        }
    }
    #[test]
    fn automatic_video_enables_mixing_and_midi_without_manual_assignments() {
        let options = parse(&["--gui", "--auto-video"]).unwrap();
        assert!(options.deck_mix && options.sync_midi);
        assert!(parse(&["--gui", "--deck-video", "2", "/video.mp4"]).is_err());
        assert!(parse(&["--deck-mix"]).is_err());
        assert!(parse(&["--gui", "--deck-video", "0", "/video.mp4"]).is_err());
        assert!(parse(&["--gui", "--deck-video", "1"]).is_err());
        assert!(parse(&["--gui", "--deck-mix", "--follow-auto"]).is_err());
    }
}
