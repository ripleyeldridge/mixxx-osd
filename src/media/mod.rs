//! Embedded video. Normal mpv commands/events live on a worker; rendering stays
//! on the creating GL thread. No mpv process or audio device is opened.
mod ffi;

use ffi::{Api, OpenGlFbo, OpenGlInit, RenderParam};
use glutin::display::{Display, GlDisplay};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    marker::PhantomData,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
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

enum Command {
    Load(PathBuf),
    Pause(bool),
    Stop,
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
            ("vo", "libmpv"),
            ("idle", "yes"),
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
        // SAFETY: MPV_FORMAT_FLAG (3) delivers an int for the pause property.
        core.check(unsafe {
            (core.api.mpv_observe_property)(core.handle.as_ptr(), 0, c"pause".as_ptr(), 3)
        })?;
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
        // SAFETY: the argument list is NULL-terminated; mpv copies async arguments.
        self.check(unsafe {
            (self.api.mpv_command_async)(self.handle.as_ptr(), 1, pointers.as_ptr())
        })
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
        let (commands, received) = mpsc::sync_channel(8);
        let (updates, state) = watch::channel(PlaybackState::Idle);
        let shutdown = Arc::new(AtomicBool::new(false));
        let stopped = shutdown.clone();
        let worker = std::thread::Builder::new()
            .name("mixxx-osd-mpv".into())
            .spawn(move || worker(core, received, updates, stopped))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            renderer: Some(renderer),
            commands,
            state,
            shutdown,
            worker: Some(worker),
        })
    }

    pub fn state(&self) -> PlaybackState {
        self.state.borrow().clone()
    }

    pub fn load(&self, path: &Path) -> Result<(), String> {
        self.send(Command::Load(validate_video(path)?))
    }

    pub fn pause(&self, paused: bool) -> Result<(), String> {
        self.send(Command::Pause(paused))
    }
    pub fn stop(&self) -> Result<(), String> {
        self.send(Command::Stop)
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

fn worker(
    core: Arc<Core>,
    commands: Receiver<Command>,
    state: watch::Sender<PlaybackState>,
    shutdown: Arc<AtomicBool>,
) {
    let mut paused = false;
    let mut loaded = false;
    while !shutdown.load(Ordering::Acquire) {
        while let Ok(command) = commands.try_recv() {
            let (arguments, next_state) = match command {
                Command::Load(path) => {
                    loaded = false;
                    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
                        state.send_replace(PlaybackState::Failed("video path contains NUL".into()));
                        continue;
                    };
                    (
                        vec![c"loadfile".to_owned(), path, c"replace".to_owned()],
                        PlaybackState::Loading,
                    )
                }
                Command::Pause(paused) => (
                    vec![
                        c"set".to_owned(),
                        c"pause".to_owned(),
                        if paused { c"yes" } else { c"no" }.to_owned(),
                    ],
                    state.borrow().clone(),
                ),
                Command::Stop => {
                    loaded = false;
                    (vec![c"stop".to_owned()], PlaybackState::Idle)
                }
            };
            match core.command(&arguments) {
                Ok(()) => {
                    state.send_replace(next_state);
                }
                Err(error) => {
                    state.send_replace(PlaybackState::Failed(error));
                }
            }
        }
        // SAFETY: this worker exclusively consumes events for its live handle.
        let event = unsafe { &*(core.api.mpv_wait_event)(core.handle.as_ptr(), 0.01) };
        match event.id {
            1 => break, // MPV_EVENT_SHUTDOWN
            5 if event.error < 0 => {
                state.send_replace(PlaybackState::Failed(core.error(event.error)));
            }
            7 if !event.data.is_null() => {
                loaded = false;
                // SAFETY: END_FILE data has this layout and lives until wait_event.
                let end = unsafe { &*event.data.cast::<ffi::EndFile>() };
                if end.error < 0 {
                    state.send_replace(PlaybackState::Failed(core.error(end.error)));
                } else if end.reason == 2 {
                    state.send_replace(PlaybackState::Idle);
                }
            }
            8 => {
                // MPV_EVENT_FILE_LOADED
                loaded = true;
                state.send_replace(if paused {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                });
                eprintln!("Video loaded (audio disabled).");
            }
            22 if !event.data.is_null() => {
                // SAFETY: PROPERTY_CHANGE data and the flag it points to are
                // valid until the next wait_event on this handle.
                let property = unsafe { &*event.data.cast::<ffi::Property>() };
                if property.format == 3 && !property.data.is_null() {
                    paused = unsafe { *property.data.cast::<i32>() } != 0;
                    if loaded {
                        state.send_replace(if paused {
                            PlaybackState::Paused
                        } else {
                            PlaybackState::Playing
                        });
                        eprintln!("Video {}.", if paused { "paused" } else { "resumed" });
                    }
                }
            }
            _ => {}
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
}
