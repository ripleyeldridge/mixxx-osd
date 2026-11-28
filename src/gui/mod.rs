//! Two-window Linux output. The audience window never contains operator controls.
mod file_picker;
mod window;

use crate::{
    media::{PlaybackState, Player},
    options::Options,
    preferences::PreferencesStore,
    receiver::{InputStatus, ReceiverSnapshot},
};
use egui::{Color32, FontId, Pos2, Rect, Vec2};
use file_picker::{VideoPicker, apply_selection};
use glow::HasContext;
use glutin::display::GetGlDisplay;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use window::GlWindow;
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key, NamedKey},
    monitor::MonitorHandle,
    window::{Fullscreen, Window, WindowId},
};

#[derive(Debug)]
enum UserEvent {
    Quit,
}

/// Run on the main thread, inside an active multi-thread Tokio runtime.
pub fn run(options: Options, updates: watch::Receiver<ReceiverSnapshot>) -> Result<(), String> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|error| error.to_string())?;
    let proxy = event_loop.create_proxy();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = proxy.send_event(UserEvent::Quit);
        }
    });
    let preferences = PreferencesStore::open().map_err(|error| error.to_string())?;
    let mut app = App::new(options, updates, preferences);
    let result = event_loop
        .run_app(&mut app)
        .map_err(|error| error.to_string());
    signal.abort();
    app.preferences.remember(&app.branding, &app.path);
    app.file_picker.take();
    // Free output and its mpv renderer before the control/display resources.
    app.output.take();
    app.control.take();
    result?;
    app.fatal.map_or(Ok(()), Err)
}

struct App {
    preferences: PreferencesStore,
    file_picker: Option<VideoPicker>,
    output: Option<Output>,
    control: Option<GlWindow>,
    updates: watch::Receiver<ReceiverSnapshot>,
    options: Options,
    monitors: Vec<MonitorHandle>,
    selected: Option<MonitorHandle>,
    windowed: bool,
    path: String,
    branding: String,
    blackout: bool,
    branding_only: bool,
    error: Option<String>,
    fatal: Option<String>,
    next_frame: Instant,
    next_topology: Instant,
}

impl App {
    fn new(
        options: Options,
        updates: watch::Receiver<ReceiverSnapshot>,
        mut preferences: PreferencesStore,
    ) -> Self {
        let path = options
            .video
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| preferences.current().video_path.clone());
        let branding = preferences.current().club_night.clone();
        let error = preferences.take_warning();
        preferences.remember(&branding, &path);
        Self {
            preferences,
            file_picker: None,
            output: None,
            control: None,
            windowed: options.windowed,
            path,
            options,
            updates,
            monitors: Vec::new(),
            selected: None,
            branding,
            blackout: false,
            branding_only: false,
            error,
            fatal: None,
            next_frame: Instant::now(),
            next_topology: Instant::now(),
        }
    }

    fn poll_file_picker(&mut self) {
        let result = self.file_picker.as_mut().and_then(VideoPicker::try_result);
        if let Some(result) = result {
            self.file_picker.take();
            match result.and_then(|selected| apply_selection(&mut self.path, selected)) {
                Ok(true) => {
                    self.error = None;
                    self.preferences.remember(&self.branding, &self.path);
                }
                Ok(false) => {}
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn start_output(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        if self.output.is_some() {
            return Ok(());
        }
        let monitor = if self.windowed {
            None
        } else {
            let monitor = self
                .selected
                .clone()
                .ok_or("Select an output display first.")?;
            if !event_loop
                .available_monitors()
                .any(|available| available == monitor)
            {
                return Err("The selected display is no longer connected.".into());
            }
            Some(monitor)
        };
        let control = self
            .control
            .as_ref()
            .ok_or("Control window is not ready.")?;
        let attributes = Window::default_attributes()
            .with_title("mixxx-osd — Output")
            .with_inner_size(LogicalSize::new(960.0, 540.0))
            .with_decorations(self.windowed)
            .with_active(false)
            .with_visible(false)
            .with_fullscreen(
                monitor
                    .clone()
                    .map(|monitor| Fullscreen::Borderless(Some(monitor))),
            );
        let graphics = GlWindow::new(event_loop, attributes, Some(control))?;
        graphics.window.set_cursor_visible(false);
        // SAFETY: graphics owns a live current GL context. Output::drop restores
        // this exact context before dropping Player.
        let player = unsafe { Player::new(&graphics.config.display()) }?;
        let output = Output {
            player: Some(player),
            frame: None,
            graphics,
            monitor,
            started: Instant::now(),
            force_frame: true,
            has_frame: false,
            logged_frame: false,
        };
        if !self.path.is_empty() {
            // A bad path must not leave a hidden, partially constructed output.
            output
                .player
                .as_ref()
                .unwrap()
                .load(Path::new(&self.path))?;
        }
        output.graphics.window.request_redraw();
        self.output = Some(output);
        self.error = None;
        eprintln!("Audience output started.");
        Ok(())
    }

    fn stop_output(&mut self) {
        if self.output.take().is_some() {
            eprintln!("Audience output stopped.");
        }
    }

    fn draw_control(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let previous_blackout = self.blackout;
        let snapshot = self.updates.borrow().clone();
        let playback = self
            .output
            .as_ref()
            .and_then(|o| o.player.as_ref())
            .map(Player::state);
        let mut start = false;
        let mut stop_output = false;
        let mut load = false;
        let mut browse = false;
        let mut pause = false;
        let mut stop_video = false;
        let mut quit = false;
        let control = self.control.as_mut().ok_or("Control window unavailable")?;
        if control.window.inner_size().width == 0 || control.window.inner_size().height == 0 {
            return Ok(());
        }
        control.make_current()?;
        control.egui.run(&control.window, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("mixxx-osd");
                ui.label("Local Mixxx visuals · all video audio is disabled");
                ui.separator();
                ui.label(format!("Mixxx: {:?}", snapshot.status));
                if let Some(metadata) = &snapshot.metadata {
                    ui.label(track_line(metadata));
                } else {
                    ui.weak("Waiting for track metadata");
                }
                ui.separator();
                ui.label("Club-night name");
                ui.text_edit_singleline(&mut self.branding);
                ui.label("Local video file");
                ui.horizontal(|ui| {
                    let width =
                        (ui.available_width() - 96.0 - ui.spacing().item_spacing.x).max(40.0);
                    ui.add_sized(
                        [width, ui.spacing().interact_size.y],
                        egui::TextEdit::singleline(&mut self.path)
                            .hint_text("Choose a background video"),
                    );
                    browse = ui
                        .add_enabled(
                            self.file_picker.is_none(),
                            egui::Button::new(if self.file_picker.is_some() {
                                "Choosing…"
                            } else {
                                "Browse…"
                            })
                            .min_size(Vec2::new(96.0, 0.0)),
                        )
                        .clicked();
                });
                ui.horizontal(|ui| {
                    load = ui
                        .add_enabled(
                            self.output.is_some() && !self.path.is_empty(),
                            egui::Button::new("Load / restart"),
                        )
                        .clicked();
                    let paused = playback == Some(PlaybackState::Paused);
                    pause = ui
                        .add_enabled(
                            matches!(
                                playback,
                                Some(PlaybackState::Playing | PlaybackState::Paused)
                            ),
                            egui::Button::new(if paused { "Resume" } else { "Pause" }),
                        )
                        .clicked();
                    stop_video = ui
                        .add_enabled(self.output.is_some(), egui::Button::new("Stop video"))
                        .clicked();
                });
                if let Some(playback) = &playback {
                    ui.label(format!("Video: {playback:?}"));
                }
                ui.separator();
                ui.add_enabled_ui(self.output.is_none(), |ui| {
                    ui.checkbox(&mut self.windowed, "Windowed test output (no fullscreen)");
                    ui.add_enabled_ui(!self.windowed, |ui| {
                        egui::ComboBox::from_id_salt("output-monitor")
                            .selected_text(
                                self.selected
                                    .as_ref()
                                    .map(monitor_label)
                                    .unwrap_or_else(|| "Select projector / display".into()),
                            )
                            .show_ui(ui, |ui| {
                                for monitor in &self.monitors {
                                    ui.selectable_value(
                                        &mut self.selected,
                                        Some(monitor.clone()),
                                        monitor_label(monitor),
                                    );
                                }
                            });
                    });
                });
                ui.horizontal(|ui| {
                    start = ui
                        .add_enabled(
                            self.output.is_none() && (self.windowed || self.selected.is_some()),
                            egui::Button::new("Start output"),
                        )
                        .clicked();
                    stop_output = ui
                        .add_enabled(self.output.is_some(), egui::Button::new("Stop output"))
                        .clicked();
                    ui.checkbox(&mut self.blackout, "Blackout");
                    ui.checkbox(&mut self.branding_only, "Branding only");
                });
                ui.weak("Escape in the output window stops projection. Close controls to quit.");
                if let Some(error) = &self.error {
                    ui.colored_label(Color32::LIGHT_RED, error);
                }
                ui.separator();
                ui.weak(
                    "Prototype: no saved profiles, preview or automatic video synchronisation.",
                );
                quit = ui.button("Quit").clicked();
            });
        });
        control.clear();
        control.egui.paint(&control.window);
        control.window.set_visible(true);
        control.present()?;
        if self.blackout != previous_blackout {
            eprintln!("Blackout {}.", if self.blackout { "on" } else { "off" });
        }
        if browse {
            self.file_picker = Some(VideoPicker::open(&control.window, &self.path));
        }

        if stop_output {
            self.stop_output();
        }
        if start {
            if let Err(error) = self.start_output(event_loop) {
                self.error = Some(error);
            }
        }
        if let Some(output) = self.output.as_mut() {
            let player = output.player.as_ref().unwrap();
            let result = if load {
                let result = player.load(Path::new(&self.path));
                if result.is_ok() {
                    output.has_frame = false;
                }
                result
            } else if pause {
                player.pause(playback != Some(PlaybackState::Paused))
            } else if stop_video {
                output.has_frame = false;
                player.stop()
            } else {
                Ok(())
            };
            if let Err(error) = result {
                self.error = Some(error);
            }
        }
        if quit {
            event_loop.exit();
        }
        self.preferences.remember(&self.branding, &self.path);
        Ok(())
    }

    fn refresh_monitors(&mut self, event_loop: &ActiveEventLoop) {
        self.monitors = event_loop.available_monitors().collect();
        if self
            .selected
            .as_ref()
            .is_some_and(|selected| !self.monitors.contains(selected))
        {
            self.selected = None;
        }
        let failure = self.output.as_ref().and_then(|output| {
            let expected = output.monitor.as_ref()?;
            if !self.monitors.contains(expected) {
                Some("Output display disconnected; projection stopped.")
            } else if output.started.elapsed() > Duration::from_secs(3)
                && output.graphics.window.current_monitor().as_ref() != Some(expected)
            {
                Some("Could not confirm the selected display; projection stopped.")
            } else {
                None
            }
        });
        if let Some(error) = failure {
            self.stop_output();
            self.error = Some(error.into());
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.control.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title("mixxx-osd — Controls")
            .with_inner_size(LogicalSize::new(720.0, 550.0))
            .with_visible(false);
        match GlWindow::new(event_loop, attributes, None) {
            Ok(control) => self.control = Some(control),
            Err(error) => {
                self.fatal = Some(error);
                event_loop.exit();
                return;
            }
        }
        self.refresh_monitors(event_loop);
        if let Some(name) = &self.options.screen {
            let matches: Vec<_> = self
                .monitors
                .iter()
                .filter(|monitor| monitor.name().as_ref() == Some(name))
                .cloned()
                .collect();
            if matches.len() == 1 {
                self.selected = matches.into_iter().next();
            } else {
                self.error = Some(
                    "Requested monitor is missing or ambiguous; choose it in Controls.".into(),
                );
            }
        }
        if self.options.windowed || (self.options.screen.is_some() && self.selected.is_some()) {
            if let Err(error) = self.start_output(event_loop) {
                self.error = Some(error);
            }
        }
        if let Some(control) = &self.control {
            control.window.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let control_event = self.control.as_ref().is_some_and(|c| c.window.id() == id);
        if control_event {
            if matches!(event, WindowEvent::CloseRequested) {
                event_loop.exit();
                return;
            }
            if matches!(event, WindowEvent::RedrawRequested) {
                if let Err(error) = self.draw_control(event_loop) {
                    self.fatal = Some(error);
                    event_loop.exit();
                }
                return;
            }
            if let Some(control) = self.control.as_mut() {
                if let WindowEvent::Resized(size) = event {
                    control.resize(size);
                }
                let response = control.egui.on_window_event(&control.window, &event);
                if response.repaint {
                    control.window.request_redraw();
                }
            }
        } else if self
            .output
            .as_ref()
            .is_some_and(|output| output.graphics.window.id() == id)
        {
            if matches!(event, WindowEvent::CloseRequested)
                || matches!(&event, WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed && event.logical_key == Key::Named(NamedKey::Escape))
            {
                self.stop_output();
                return;
            }
            if let Some(output) = self.output.as_mut() {
                match event {
                    WindowEvent::RedrawRequested => {
                        let snapshot = self.updates.borrow().clone();
                        if let Err(error) = output.draw(
                            &snapshot,
                            &self.branding,
                            self.blackout,
                            self.branding_only,
                        ) {
                            self.error = Some(error);
                            self.stop_output();
                        }
                    }
                    WindowEvent::Resized(size) => {
                        output.graphics.resize(size);
                        output.force_frame = true;
                    }
                    _ => {}
                }
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: UserEvent) {
        event_loop.exit();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_file_picker();
        if let Some(error) = self.preferences.take_error() {
            self.error = Some(error);
        }
        let now = Instant::now();
        if now >= self.next_topology {
            self.refresh_monitors(event_loop);
            self.next_topology = now + Duration::from_secs(1);
        }
        if now >= self.next_frame {
            if let Some(control) = &self.control {
                control.window.request_redraw();
            }
            if let Some(output) = &self.output {
                output.graphics.window.request_redraw();
            }
            self.next_frame = now + Duration::from_millis(33);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_frame));
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.preferences.remember(&self.branding, &self.path);
        self.file_picker.take();
        self.stop_output();
        self.control.take();
    }
}

struct Output {
    player: Option<Player>,
    frame: Option<VideoFrame>,
    graphics: GlWindow,
    monitor: Option<MonitorHandle>,
    started: Instant,
    force_frame: bool,
    has_frame: bool,
    logged_frame: bool,
}

impl Output {
    fn draw(
        &mut self,
        snapshot: &ReceiverSnapshot,
        branding: &str,
        blackout: bool,
        branding_only: bool,
    ) -> Result<(), String> {
        let size = self.graphics.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        self.graphics.make_current()?;
        let size = video_size(size.width, size.height);
        if self.frame.as_ref().is_none_or(|frame| frame.size != size) {
            if let Some(frame) = self.frame.take() {
                frame.destroy(&mut self.graphics);
            }
            self.frame = Some(VideoFrame::new(&mut self.graphics, size)?);
            self.force_frame = true;
        }
        let frame = self.frame.as_ref().unwrap();
        let player = self.player.as_ref().unwrap();
        let state = player.state();
        if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
            // SAFETY: the player's creating GL context is current and the FBO
            // has matching allocated color storage owned by VideoFrame.
            if unsafe {
                player.render(
                    frame.framebuffer.0.get(),
                    size[0],
                    size[1],
                    self.force_frame,
                )
            }? {
                self.has_frame = true;
                if !self.logged_frame {
                    eprintln!("Video frame rendered through libmpv/OpenGL.");
                    self.logged_frame = true;
                }
            }
        }
        self.force_frame = false;
        let show_video = self.has_frame
            && !branding_only
            && matches!(state, PlaybackState::Playing | PlaybackState::Paused);
        let texture = frame.id;
        self.graphics.egui.run(&self.graphics.window, |ctx| {
            let rect = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::background());
            painter.rect_filled(rect, 0.0, Color32::BLACK);
            if !blackout {
                if show_video {
                    painter.image(
                        texture,
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
                draw_overlay(&painter, rect, snapshot, branding);
            }
        });
        self.graphics.clear();
        self.graphics.egui.paint(&self.graphics.window);
        self.graphics.window.set_cursor_visible(false);
        self.graphics.window.set_visible(true);
        self.graphics.present()?;
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.graphics.make_current().is_ok() {
            drop(self.player.take());
            if let Some(frame) = self.frame.take() {
                frame.destroy(&mut self.graphics);
            }
        } else {
            // A lost driver context cannot safely execute mpv's GL destructor.
            // Leak these native resources until process exit rather than invoke UB.
            if let Some(player) = self.player.take() {
                let _ = player.stop();
                std::mem::forget(player);
            }
            eprintln!("Output GL context was lost; native resources retained until exit.");
        }
    }
}

struct VideoFrame {
    framebuffer: glow::NativeFramebuffer,
    id: egui::TextureId,
    size: [u32; 2],
}

impl VideoFrame {
    fn new(graphics: &mut GlWindow, size: [u32; 2]) -> Result<Self, String> {
        let gl = &graphics.gl;
        // SAFETY: graphics has a current context; texture/FBO are owned here.
        unsafe {
            let texture = gl.create_texture()?;
            let framebuffer = match gl.create_framebuffer() {
                Ok(framebuffer) => framebuffer,
                Err(error) => {
                    gl.delete_texture(texture);
                    return Err(error);
                }
            };
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                size[0] as i32,
                size[1] as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                gl.delete_framebuffer(framebuffer);
                gl.delete_texture(texture);
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                return Err("Could not allocate video framebuffer".into());
            }
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            let id = graphics.egui.painter.register_native_texture(texture);
            Ok(Self {
                framebuffer,
                id,
                size,
            })
        }
    }

    fn destroy(self, graphics: &mut GlWindow) {
        // Painter owns the registered texture, not the framebuffer.
        graphics.egui.painter.free_texture(self.id);
        // SAFETY: the creating GL context is current.
        unsafe {
            graphics.gl.delete_framebuffer(self.framebuffer);
        }
    }
}

fn monitor_label(monitor: &MonitorHandle) -> String {
    let size = monitor.size();
    format!(
        "{} · {} × {}",
        monitor.name().unwrap_or_else(|| "Unnamed display".into()),
        size.width,
        size.height
    )
}

fn video_size(width: u32, height: u32) -> [u32; 2] {
    let scale = (1920.0 / width.max(1) as f64)
        .min(1080.0 / height.max(1) as f64)
        .min(1.0);
    [
        (width as f64 * scale).round().max(1.0) as u32,
        (height as f64 * scale).round().max(1.0) as u32,
    ]
}

fn track_line(metadata: &crate::metadata::TrackMetadata) -> String {
    match (&metadata.artist, &metadata.title) {
        (Some(artist), Some(title)) => format!("{artist} — {title}"),
        (_, Some(title)) => title.clone(),
        (Some(artist), _) => artist.clone(),
        _ => metadata.song.clone().unwrap_or_default(),
    }
}

fn draw_overlay(painter: &egui::Painter, rect: Rect, snapshot: &ReceiverSnapshot, branding: &str) {
    let scale = (rect.width() / 1280.0).clamp(0.5, 2.0);
    let margin = 40.0 * scale;
    let track = if snapshot.status == InputStatus::Connected {
        snapshot
            .metadata
            .as_ref()
            .map(track_line)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let text = match (branding.trim().is_empty(), track.is_empty()) {
        (false, false) => format!("{}\n{track}", branding.trim()),
        (false, true) => branding.trim().to_owned(),
        (true, false) => track,
        (true, true) => return,
    };
    let galley = painter.layout(
        text,
        FontId::proportional(28.0 * scale),
        Color32::WHITE,
        (rect.width() - 2.0 * margin).max(1.0),
    );
    let available_height = (rect.height() * 0.35).max(1.0);
    let height = galley.size().y.min(available_height);
    let position = Pos2::new(rect.left() + margin, rect.bottom() - margin - height);
    let panel = Rect::from_min_size(
        position - Vec2::splat(12.0 * scale),
        Vec2::new(
            (galley.size().x + 24.0 * scale).min(rect.width()),
            height + 24.0 * scale,
        ),
    );
    painter.rect_filled(panel, 4.0, Color32::from_black_alpha(190));
    painter
        .with_clip_rect(Rect::from_min_size(
            position,
            Vec2::new(rect.width() - margin, height),
        ))
        .galley(position, galley, Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_allocation_is_bounded_and_preserves_aspect() {
        assert_eq!(video_size(3840, 2160), [1920, 1080]);
        assert_eq!(video_size(640, 360), [640, 360]);
        assert_eq!(video_size(1080, 1920), [608, 1080]);
        assert_eq!(video_size(0, 0), [1, 1]);
    }

    #[test]
    fn restores_fields_without_starting_output_and_explicit_video_overrides_saved_path() {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!(
            "mixxx-osd-gui-settings-{:016x}",
            u64::from_le_bytes(random)
        ));
        let path = directory.join("settings.json");
        {
            let mut store = PreferencesStore::at(path.clone()).unwrap();
            store.remember("Retrowave", "/videos/remembered.mp4");
        }
        let (_, updates) = watch::channel(ReceiverSnapshot::default());
        {
            let app = App::new(
                Options::default(),
                updates.clone(),
                PreferencesStore::at(path.clone()).unwrap(),
            );
            assert_eq!(app.branding, "Retrowave");
            assert_eq!(app.path, "/videos/remembered.mp4");
            assert!(app.output.is_none());
            assert!(app.selected.is_none());
        }
        {
            let options = Options {
                gui: true,
                video: Some("/videos/override.mp4".into()),
                ..Options::default()
            };
            let app = App::new(
                options,
                updates,
                PreferencesStore::at(path.clone()).unwrap(),
            );
            assert_eq!(app.branding, "Retrowave");
            assert_eq!(app.path, "/videos/override.mp4");
            assert!(app.output.is_none());
        }
        let store = PreferencesStore::at(path).unwrap();
        assert_eq!(store.current().video_path, "/videos/override.mp4");
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
