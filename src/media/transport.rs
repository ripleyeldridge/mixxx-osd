use super::{Command, Core, PlaybackState, ffi};
use std::{
    ffi::{CStr, CString},
    os::unix::ffi::OsStrExt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq)]
pub struct MediaTelemetry {
    pub generation: u64,
    pub loaded: bool,
    pub position_seconds: Option<f64>,
    pub duration_seconds: Option<f64>,
    pub speed: f64,
    pub paused: bool,
    pub seeking: bool,
    pub eof: bool,
    pub looping: bool,
    pub seek_serial: u64,
    pub error: Option<String>,
    pub(crate) position_at: Instant,
}

impl Default for MediaTelemetry {
    fn default() -> Self {
        Self {
            generation: 0,
            loaded: false,
            position_seconds: None,
            duration_seconds: None,
            speed: 1.0,
            paused: false,
            seeking: false,
            eof: false,
            looping: true,
            seek_serial: 0,
            error: None,
            position_at: Instant::now(),
        }
    }
}

impl MediaTelemetry {
    pub fn position_at(&self, now: Instant) -> Option<f64> {
        let position = self.position_seconds?;
        if !self.paused && !self.seeking {
            let elapsed = now.saturating_duration_since(self.position_at);
            if elapsed > Duration::from_secs(1) {
                return None;
            }
            Some(position + elapsed.as_secs_f64() * self.speed)
        } else {
            Some(position)
        }
    }

    fn anchor(&mut self, now: Instant) {
        self.position_seconds = self.position_at(now);
        self.position_at = now;
    }
}

fn strings(arguments: &[&str]) -> Vec<CString> {
    arguments
        .iter()
        .map(|argument| CString::new(*argument).expect("internal command has no NUL"))
        .collect()
}

fn set(core: &Core, property: &str, value: &str) -> Result<(), String> {
    core.command(&strings(&["set", property, value]))
        .map_err(|error| format!("{property}: {error}"))
}

fn execute(core: &Core, command: Command, telemetry: &mut MediaTelemetry) -> Result<(), String> {
    match command {
        Command::Load {
            path,
            generation,
            follow,
        } => {
            *telemetry = MediaTelemetry {
                generation,
                paused: follow,
                looping: !follow,
                ..MediaTelemetry::default()
            };
            // Set state before opening the new file, so a followed video cannot
            // start free-running while waiting for its first timing report.
            set(core, "pause", if follow { "yes" } else { "no" })?;
            set(core, "loop-file", if follow { "no" } else { "inf" })?;
            set(core, "speed", "1")?;
            let path =
                CString::new(path.as_os_str().as_bytes()).map_err(|_| "video path contains NUL")?;
            core.command(&[c"loadfile".to_owned(), path, c"replace".to_owned()])
        }
        Command::Stop(generation) => {
            core.command(&strings(&["stop"]))?;
            *telemetry = MediaTelemetry {
                generation,
                ..MediaTelemetry::default()
            };
            Ok(())
        }
        Command::Pause(paused) => set(core, "pause", if paused { "yes" } else { "no" }),
        Command::Adjust(adjustment) => {
            if adjustment.generation != telemetry.generation || !telemetry.loaded {
                return Ok(());
            }
            // All normal API calls are serialized here. In particular, an exact
            // seek is submitted while paused, before the requested resume.
            if adjustment.seek_seconds.is_some() {
                set(core, "pause", "yes")?;
            }
            set(
                core,
                "loop-file",
                if adjustment.looping { "inf" } else { "no" },
            )?;
            telemetry.looping = adjustment.looping;
            set(core, "speed", &format!("{:.6}", adjustment.speed))?;
            if let Some(seconds) = adjustment.seek_seconds {
                core.command(&strings(&[
                    "seek",
                    &format!("{seconds:.6}"),
                    "absolute+exact",
                ]))?;
                telemetry.seek_serial = telemetry.seek_serial.wrapping_add(1);
            }
            set(core, "pause", if adjustment.paused { "yes" } else { "no" })
        }
    }
}

pub(super) fn run(
    core: Arc<Core>,
    commands: Receiver<Command>,
    state: watch::Sender<PlaybackState>,
    observations: watch::Sender<MediaTelemetry>,
    shutdown: Arc<AtomicBool>,
) {
    let mut telemetry = MediaTelemetry::default();
    while !shutdown.load(Ordering::Acquire) {
        // The channel is bounded; process one operation before consuming native
        // events so transport property notifications don't get starved.
        if let Ok(command) = commands.try_recv() {
            let loading = matches!(&command, Command::Load { .. });
            let stopping = matches!(&command, Command::Stop(_));
            match execute(&core, command, &mut telemetry) {
                Ok(()) => {
                    if loading {
                        state.send_replace(PlaybackState::Loading);
                    }
                    if stopping {
                        state.send_replace(PlaybackState::Idle);
                    }
                }
                Err(error) => {
                    telemetry.error = Some(error.clone());
                    state.send_replace(PlaybackState::Failed(error));
                }
            }
        }
        // SAFETY: only this worker consumes events; data is read before the next
        // wait_event. Rendering is handled separately on the original GL thread.
        let event = unsafe { &*(core.api.mpv_wait_event)(core.handle.as_ptr(), 0.01) };
        match event.id {
            1 => break,
            7 if !event.data.is_null() => {
                // SAFETY: END_FILE uses this stable API-major-2 layout.
                let end = unsafe { &*event.data.cast::<ffi::EndFile>() };
                if end.error < 0 {
                    // MPV_ERROR_NOTHING_TO_PLAY is expected for audio-only
                    // containers because this application never enables audio.
                    // The native message mentions audio and obscures the issue.
                    let error = if end.error == -16 {
                        "No playable video was found. The file may be audio-only or its video could not be decoded. Audio playback is intentionally disabled."
                            .to_owned()
                    } else {
                        core.error(end.error)
                    };
                    telemetry.error = Some(error.clone());
                    telemetry.loaded = false;
                    state.send_replace(PlaybackState::Failed(error));
                } else if end.reason == 2 {
                    telemetry.loaded = false;
                    state.send_replace(PlaybackState::Idle);
                }
            }
            8 => {
                telemetry.loaded = true;
                telemetry.error = None;
                state.send_replace(if telemetry.paused {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                });
                eprintln!("Video loaded (audio disabled).");
            }
            22 if !event.data.is_null() => {
                // SAFETY: property data lives until the next wait_event. Its
                // format and name are checked before dereferencing typed data.
                let property = unsafe { &*event.data.cast::<ffi::Property>() };
                if !property.name.is_null() {
                    let name = unsafe { CStr::from_ptr(property.name) };
                    let now = Instant::now();
                    if property.format == 3 && !property.data.is_null() {
                        let flag = unsafe { *property.data.cast::<i32>() } != 0;
                        match name.to_bytes() {
                            b"pause" => {
                                telemetry.anchor(now);
                                let changed = telemetry.paused != flag;
                                telemetry.paused = flag;
                                if telemetry.loaded && telemetry.error.is_none() {
                                    state.send_replace(if flag {
                                        PlaybackState::Paused
                                    } else {
                                        PlaybackState::Playing
                                    });
                                    if changed {
                                        eprintln!(
                                            "Video {}.",
                                            if flag { "paused" } else { "resumed" }
                                        );
                                    }
                                }
                            }
                            b"seeking" => {
                                telemetry.anchor(now);
                                telemetry.seeking = flag;
                            }
                            b"eof-reached" => telemetry.eof = flag,
                            _ => {}
                        }
                    } else if property.format == 5 && !property.data.is_null() {
                        let value = unsafe { *property.data.cast::<f64>() };
                        if value.is_finite() {
                            match name.to_bytes() {
                                b"time-pos" => {
                                    telemetry.position_seconds = Some(value);
                                    telemetry.position_at = now;
                                }
                                b"duration" if value > 0.0 => {
                                    telemetry.duration_seconds = Some(value)
                                }
                                b"speed" if value > 0.0 => {
                                    telemetry.anchor(now);
                                    telemetry.speed = value;
                                }
                                _ => {}
                            }
                        }
                    } else if property.format == 0 {
                        match name.to_bytes() {
                            b"time-pos" => telemetry.position_seconds = None,
                            b"duration" => telemetry.duration_seconds = None,
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        observations.send_if_modified(|previous| {
            if *previous == telemetry {
                return false;
            }
            *previous = telemetry.clone();
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_prediction_stops_when_paused_or_feedback_is_old() {
        let now = Instant::now();
        let mut telemetry = MediaTelemetry {
            position_seconds: Some(2.0),
            position_at: now,
            speed: 1.5,
            ..MediaTelemetry::default()
        };
        assert_eq!(
            telemetry.position_at(now + Duration::from_millis(200)),
            Some(2.3)
        );
        assert_eq!(telemetry.position_at(now + Duration::from_secs(2)), None);
        telemetry.paused = true;
        assert_eq!(
            telemetry.position_at(now + Duration::from_secs(2)),
            Some(2.0)
        );
    }
}
