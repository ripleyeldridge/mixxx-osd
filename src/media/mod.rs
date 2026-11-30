//! Embedded video. Normal mpv commands/events live on a worker; rendering stays
//! on the creating GL thread. No mpv process or audio device is opened.
mod ffi;
mod transport;
pub use transport::MediaTelemetry;
use transport::run as worker;

use ffi::{Api, OpenGlFbo, OpenGlInit, RenderParam};
use glutin::display::{Display, GlDisplay};
use std::{
    cell::Cell,
    ffi::{CStr, CString, c_char, c_void},
    marker::PhantomData,
    path::{Path, PathBuf},
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::JoinHandle,
};
use tokio::sync::watch;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "ogv", "mpg", "mpeg",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaybackState {
    Idle,
    Loading,
    Playing,
    Paused,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportAdjustment {
    pub generation: u64,
    pub seek_seconds: Option<f64>,
    pub speed: f64,
    pub paused: bool,
    pub looping: bool,
}

enum Command {
    Load {
        path: PathBuf,
        generation: u64,
        follow: bool,
    },
    Pause(bool),
    Stop(u64),
    Adjust(TransportAdjustment),
}

struct Core {
    handle: NonNull<c_void>,
    api: Arc<Api>,
}

// SAFETY: libmpv documents normal client APIs as thread-safe. Render contexts
// are deliberately separate, not Send/Sync, and never accessed by the worker.
unsafe impl Send for Core {}
unsafe impl Sync for Core {}

impl Core {
    fn new() -> Result<Arc<Self>, String> {
        Self::with_output("libmpv")
    }

    fn with_output(output: &str) -> Result<Arc<Self>, String> {
        let api = Arc::new(Api::load()?);
        // SAFETY: the no-argument ABI function is loaded from libmpv.
        if unsafe { (api.mpv_client_api_version)() } >> 16 != 2 {
            return Err("unsupported libmpv client API; expected major version 2".into());
        }
        // SAFETY: creates an owned handle, checked for allocation failure.
        let handle = NonNull::new(unsafe { (api.mpv_create)() }).ok_or("mpv_create failed")?;
        let core = Arc::new(Self { handle, api });
        for (name, value) in [
            ("config", "no"),
            ("terminal", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("input-terminal", "no"),
            ("audio", "no"),
            ("ao", "null"),
            ("mute", "yes"),
            ("sid", "no"),
            ("sub-auto", "no"),
            ("audio-file-auto", "no"),
            ("access-references", "no"),
            ("demuxer", "lavf"),
            ("demuxer-lavf-o", "protocol_whitelist=file"),
            ("osd-level", "0"),
            ("vo", output),
            ("idle", "yes"),
            ("keep-open", "yes"),
            ("loop-file", "inf"),
            // Start conservatively; GPU decoding requires driver qualification.
            ("hwdec", "no"),
        ] {
            let key = CString::new(name).unwrap();
            let value = CString::new(value).unwrap();
            // SAFETY: handle and NUL-terminated strings are valid for this call.
            let result = unsafe {
                (core.api.mpv_set_option_string)(core.handle.as_ptr(), key.as_ptr(), value.as_ptr())
            };
            core.check(result)
                .map_err(|error| format!("libmpv option {name}: {error}"))?;
        }
        // SAFETY: all options are set before initializing the live handle.
        core.check(unsafe { (core.api.mpv_initialize)(core.handle.as_ptr()) })?;
        for (name, format) in [
            (c"pause", 3),
            (c"seeking", 3),
            (c"eof-reached", 3),
            (c"time-pos", 5),
            (c"duration", 5),
            (c"speed", 5),
        ] {
            // SAFETY: FLAG (3) delivers an int; DOUBLE (5) delivers a double.
            core.check(unsafe {
                (core.api.mpv_observe_property)(core.handle.as_ptr(), 0, name.as_ptr(), format)
            })?;
        }
        Ok(core)
    }

    fn check(&self, code: i32) -> Result<(), String> {
        if code >= 0 {
            Ok(())
        } else {
            Err(self.error(code))
        }
    }

    fn error(&self, code: i32) -> String {
        // SAFETY: mpv_error_string returns a static, NUL-terminated string.
        unsafe { CStr::from_ptr((self.api.mpv_error_string)(code)) }
            .to_string_lossy()
            .into_owned()
    }

    fn command(&self, arguments: &[CString]) -> Result<(), String> {
        let mut pointers: Vec<_> = arguments.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(std::ptr::null());
        // SAFETY: arguments live through this call. Runtime calls happen only on
        // the control worker, never on or awaited by the GL rendering thread.
        self.check(unsafe { (self.api.mpv_command)(self.handle.as_ptr(), pointers.as_ptr()) })
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // SAFETY: the last Arc drops after the renderer and worker have stopped.
        unsafe { (self.api.mpv_terminate_destroy)(self.handle.as_ptr()) };
    }
}

struct RenderContext {
    handle: NonNull<c_void>,
    core: Arc<Core>,
    dirty: Box<AtomicBool>,
    _display: Box<Display>,
    // GL render API is restricted to its creating thread/context.
    _not_send: PhantomData<Rc<()>>,
}

unsafe extern "C" fn get_proc(context: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: context points to the Display retained by RenderContext.
    let display = unsafe { &*context.cast::<Display>() };
    let name = unsafe { CStr::from_ptr(name) };
    display.get_proc_address(name).cast_mut()
}

unsafe extern "C" fn mark_dirty(context: *mut c_void) {
    // SAFETY: allocation remains pinned in the Box until callbacks are removed.
    unsafe { &*context.cast::<AtomicBool>() }.store(true, Ordering::Release);
}

impl RenderContext {
    fn new(core: Arc<Core>, display: &Display) -> Result<Self, String> {
        let mut display = Box::new(display.clone());
        let mut init = OpenGlInit {
            get_proc_address: get_proc,
            context: (&mut *display as *mut Display).cast(),
        };
        let mut params = [
            RenderParam {
                kind: 1,
                data: c"opengl".as_ptr().cast_mut().cast(),
            },
            RenderParam {
                kind: 2,
                data: (&mut init as *mut OpenGlInit).cast(),
            },
            RenderParam::end(),
        ];
        let mut handle = std::ptr::null_mut();
        // SAFETY: the output GL context is current and all creation parameters live
        // through this synchronous call. mpv resolves GL functions during creation.
        core.check(unsafe {
            (core.api.mpv_render_context_create)(
                &mut handle,
                core.handle.as_ptr(),
                params.as_mut_ptr(),
            )
        })?;
        let handle = NonNull::new(handle).ok_or("libmpv returned no render context")?;
        let mut dirty = Box::new(AtomicBool::new(true));
        // SAFETY: callback only sets an atomic; its userdata outlives registration.
        unsafe {
            (core.api.mpv_render_context_set_update_callback)(
                handle.as_ptr(),
                Some(mark_dirty),
                (&mut *dirty as *mut AtomicBool).cast(),
            );
        }
        Ok(Self {
            handle,
            core,
            dirty,
            _display: display,
            _not_send: PhantomData,
        })
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        // SAFETY: owner makes the original GL context current before dropping.
        // Unregister/free synchronizes outstanding callbacks before dirty is dropped.
        unsafe {
            (self.core.api.mpv_render_context_set_update_callback)(
                self.handle.as_ptr(),
                None,
                std::ptr::null_mut(),
            );
            (self.core.api.mpv_render_context_free)(self.handle.as_ptr());
        }
    }
}

pub struct Player {
    renderer: Option<RenderContext>,
    commands: SyncSender<Command>,
    state: watch::Receiver<PlaybackState>,
    telemetry: watch::Receiver<MediaTelemetry>,
    generation: Cell<u64>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Player {
    /// Must be created, rendered, and dropped with the same GL context current.
    ///
    /// # Safety
    /// The caller must own a current OpenGL context from `display`, keep it alive,
    /// and make it current for all render calls and before dropping this player.
    pub unsafe fn new(display: &Display) -> Result<Self, String> {
        let core = Core::new()?;
        let renderer = RenderContext::new(core.clone(), display)?;
        Self::with_renderer(core, Some(renderer))
    }

    fn with_renderer(core: Arc<Core>, renderer: Option<RenderContext>) -> Result<Self, String> {
        let (commands, received) = mpsc::sync_channel(8);
        let (updates, state) = watch::channel(PlaybackState::Idle);
        let (observations, telemetry) = watch::channel(MediaTelemetry::default());
        let shutdown = Arc::new(AtomicBool::new(false));
        let stopped = shutdown.clone();
        let worker = std::thread::Builder::new()
            .name("mixxx-osd-mpv".into())
            .spawn(move || worker(core, received, updates, observations, stopped))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            renderer,
            commands,
            state,
            telemetry,
            generation: Cell::new(0),
            shutdown,
            worker: Some(worker),
        })
    }

    pub fn state(&self) -> PlaybackState {
        self.state.borrow().clone()
    }

    pub fn load(&self, path: &Path) -> Result<(), String> {
        self.load_for_follow(path, false)
    }

    pub fn load_for_follow(&self, path: &Path, follow: bool) -> Result<(), String> {
        let path = validate_video(path)?;
        let generation = self.generation.get().wrapping_add(1);
        self.send(Command::Load {
            path,
            generation,
            follow,
        })?;
        self.generation.set(generation);
        Ok(())
    }

    pub fn telemetry(&self) -> MediaTelemetry {
        self.telemetry.borrow().clone()
    }
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    pub fn adjust(&self, adjustment: TransportAdjustment) -> Result<(), String> {
        if !adjustment.speed.is_finite()
            || !(0.05..=8.0).contains(&adjustment.speed)
            || adjustment
                .seek_seconds
                .is_some_and(|time| !time.is_finite() || !(0.0..=172_800.0).contains(&time))
        {
            return Err("invalid video synchronization adjustment".into());
        }
        self.send(Command::Adjust(adjustment))
    }

    pub fn pause(&self, paused: bool) -> Result<(), String> {
        self.send(Command::Pause(paused))
    }
    pub fn stop(&self) -> Result<(), String> {
        let generation = self.generation.get().wrapping_add(1);
        self.send(Command::Stop(generation))?;
        self.generation.set(generation);
        Ok(())
    }

    fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .try_send(command)
            .map_err(|_| "video command queue is full or stopped".into())
    }

    /// Paint only on a new video frame or after resizing; the FBO retains pixels.
    ///
    /// # Safety
    /// The creating GL context must be current and `fbo` a complete framebuffer
    /// with at least `width` × `height` color storage.
    pub unsafe fn render(
        &self,
        fbo: u32,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<bool, String> {
        let renderer = self.renderer.as_ref().ok_or("video renderer stopped")?;
        let dirty = renderer.dirty.swap(false, Ordering::AcqRel);
        if !dirty && !force {
            return Ok(false);
        }
        let mut target = OpenGlFbo {
            fbo: fbo as i32,
            width: width as i32,
            height: height as i32,
            format: 0,
        };
        // Egui samples texture UVs with a top-left origin; this is not a
        // direct default-framebuffer render and must not invert the image.
        let mut flip: i32 = 0;
        let mut params = [
            RenderParam {
                kind: 3,
                data: (&mut target as *mut OpenGlFbo).cast(),
            },
            RenderParam {
                kind: 4,
                data: (&mut flip as *mut i32).cast(),
            },
            RenderParam::end(),
        ];
        // SAFETY: caller meets the render-context/FBO contract; params are valid.
        renderer.core.check(unsafe {
            (renderer.core.api.mpv_render_context_render)(
                renderer.handle.as_ptr(),
                params.as_mut_ptr(),
            )
        })?;
        Ok(true)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Render context must be freed before the final mpv core reference.
        drop(self.renderer.take());
        self.shutdown.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn validate_video(path: &Path) -> Result<PathBuf, String> {
    let path = path
        .canonicalize()
        .map_err(|_| "video file does not exist or is inaccessible")?;
    if !path.is_file() {
        return Err("select a regular local video file".into());
    }
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !VIDEO_EXTENSIONS.contains(&extension.as_str()) {
        return Err(
            "unsupported video extension; use MP4, MKV, WebM, MOV, AVI, OGV or MPEG".into(),
        );
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_urls_missing_files_and_directories() {
        assert!(validate_video(Path::new("https://example.org/video.mp4")).is_err());
        assert!(validate_video(Path::new("/nonexistent/mixxx-osd.mp4")).is_err());
        assert!(validate_video(&std::env::temp_dir()).is_err());
    }

    #[test]
    #[ignore = "requires installed libmpv.so.2 and ffmpeg; opens no audio or graphical output"]
    fn native_audio_only_mp4_reports_clear_error_in_advert_and_follow_modes() {
        use std::time::{Duration, Instant};
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let directory = Fixture(std::env::temp_dir().join(format!(
            "mixxx-osd-audio-only-{:016x}",
            u64::from_le_bytes(random)
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("audio-only.mp4");
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-n",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=44100",
                    "-t",
                    "1",
                    "-vn",
                    "-c:a",
                    "aac",
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let player = Player::with_renderer(Core::with_output("null").unwrap(), None).unwrap();
        for follow in [false, true] {
            player.load_for_follow(&path, follow).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let media = player.telemetry();
                if media.generation == player.generation() {
                    if let Some(error) = &media.error {
                        assert!(error.starts_with("No playable video was found."));
                        assert!(error.contains("audio-only"));
                        assert!(error.contains("Audio playback is intentionally disabled."));
                        assert!(!media.loaded);
                        assert_eq!(player.state(), PlaybackState::Failed(error.clone()));
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "audio-only load timeout: {media:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    #[ignore = "requires installed libmpv.so.2 and ffmpeg; opens no audio or graphical output"]
    fn native_mpv_follow_transport_seeks_pauses_changes_speed_and_recovers_from_eof() {
        use std::time::{Duration, Instant};
        struct Directory(PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let directory = Directory(std::env::temp_dir().join(format!(
            "mixxx-osd-transport-{:016x}",
            u64::from_le_bytes(random)
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("clip.mp4");
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-n",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=black:s=64x64:r=25",
                    "-t",
                    "6",
                    "-an",
                    "-c:v",
                    "mpeg4",
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let player = Player::with_renderer(Core::with_output("null").unwrap(), None).unwrap();
        fn wait(player: &Player, predicate: impl Fn(&MediaTelemetry) -> bool) -> MediaTelemetry {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let telemetry = player.telemetry();
                assert!(telemetry.error.is_none(), "{:?}", telemetry.error);
                if predicate(&telemetry) {
                    return telemetry;
                }
                assert!(
                    Instant::now() < deadline,
                    "transport timeout: {telemetry:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        player.load_for_follow(&path, true).unwrap();
        wait(&player, |media| {
            media.loaded && media.paused && media.duration_seconds.is_some()
        });
        let generation = player.generation();
        player
            .adjust(TransportAdjustment {
                generation,
                seek_seconds: Some(2.0),
                speed: 1.25,
                paused: true,
                looping: false,
            })
            .unwrap();
        wait(&player, |media| {
            media.paused
                && !media.seeking
                && media
                    .position_seconds
                    .is_some_and(|p| (p - 2.0).abs() < 0.1)
        });
        player
            .adjust(TransportAdjustment {
                generation,
                seek_seconds: None,
                speed: 1.25,
                paused: false,
                looping: false,
            })
            .unwrap();
        wait(&player, |media| {
            !media.paused && (media.speed - 1.25).abs() < 0.001
        });
        std::thread::sleep(Duration::from_millis(250));
        player
            .adjust(TransportAdjustment {
                generation: generation - 1,
                seek_seconds: Some(0.0),
                speed: 1.0,
                paused: true,
                looping: true,
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let media = player.telemetry();
        assert!(!media.paused);
        assert!(media.position_at(Instant::now()).unwrap() > 2.2);
        player
            .adjust(TransportAdjustment {
                generation,
                seek_seconds: Some(5.9),
                speed: 1.0,
                paused: false,
                looping: false,
            })
            .unwrap();
        wait(&player, |media| media.eof);
        player
            .adjust(TransportAdjustment {
                generation,
                seek_seconds: Some(0.5),
                speed: 1.0,
                paused: true,
                looping: false,
            })
            .unwrap();
        wait(&player, |media| {
            media.loaded
                && media.paused
                && !media.seeking
                && media
                    .position_seconds
                    .is_some_and(|p| (p - 0.5).abs() < 0.1)
        });

        // Exercise the actual controller against the real mpv clock, not just
        // isolated transport commands. Only the deck timing source is simulated.
        use crate::{
            position::{DeckPosition, PositionSnapshot},
            synchronization::{FollowConfig, FollowController, FollowStatus},
        };
        let mut follow = FollowController::default();
        let config = FollowConfig {
            enabled: true,
            ..FollowConfig::default()
        };
        let mut sequence = 0;
        let mut drive = |base: f64, playing: bool, rate: i32, run_for: Duration| {
            let start = Instant::now();
            let mut last = PositionSnapshot::default();
            while start.elapsed() < run_for {
                let now = Instant::now();
                sequence += 1;
                let position = base
                    + if playing {
                        start.elapsed().as_secs_f64() * f64::from(rate) / 10_000.0
                    } else {
                        0.0
                    };
                last.decks[0] = Some(DeckPosition {
                    deck: 1,
                    session: 1,
                    sequence,
                    loaded: true,
                    playing,
                    position_ms: (position * 1000.0).round() as i64,
                    duration_ms: 6000,
                    rate_x10000: rate,
                    contribution: Some(10_000),
                    identity: None,
                    metadata: None,
                    stale: false,
                    received_at: now,
                });
                let decision = follow.step(config, &last, &player.telemetry(), generation, now);
                if let Some(action) = decision.adjustment {
                    player.adjust(action).unwrap();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let expected = base
                + if playing {
                    start.elapsed().as_secs_f64() * f64::from(rate) / 10_000.0
                } else {
                    0.0
                };
            let observed = player.telemetry().position_at(Instant::now()).unwrap();
            assert!(
                (expected - observed).abs() < 0.2,
                "closed-loop drift: expected {expected}, observed {observed}"
            );
            last
        };
        drive(1.0, true, 11_000, Duration::from_millis(1200));
        let paused = drive(2.4, false, 10_000, Duration::from_millis(700));
        assert!(player.telemetry().paused);
        assert_eq!(paused.decks[0].as_ref().unwrap().position_ms, 2400);
        drive(0.75, false, 10_000, Duration::from_millis(700)); // Cue while paused.
        let last = drive(1.0, true, 10_000, Duration::from_millis(700));
        std::thread::sleep(crate::position::STALE_AFTER);
        let decision = follow.step(
            config,
            &last,
            &player.telemetry(),
            generation,
            Instant::now(),
        );
        assert_eq!(decision.status, FollowStatus::Stale);
        assert!(!decision.show_video);
        if let Some(action) = decision.adjustment {
            player.adjust(action).unwrap();
        }
        wait(&player, |media| media.paused);
    }
}
