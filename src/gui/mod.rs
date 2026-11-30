//! Two-window Linux output. The audience window never contains operator controls.
mod file_picker;
mod overlay;
mod video_layer;
mod window;
use video_layer::{DeckLayer, VideoFrame};

use crate::{
    appearance::OsdAppearance,
    media::{PlaybackState, Player},
    mixing::{self, AutoDeck, BlendController, BlendStatus, BlendWeights},
    options::Options,
    preferences::PreferencesStore,
    receiver::ReceiverSnapshot,
    synchronization::{FollowConfig, FollowController, FollowDecision, FollowMode, FollowStatus},
};
use egui::{Color32, Pos2, Rect, Vec2};
use file_picker::{FilePicker, apply_selection};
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

fn draw_position_status(ui: &mut egui::Ui, position: &crate::position::PositionSnapshot) {
    use crate::position::PositionStatus;
    if position.status == PositionStatus::Disabled {
        ui.weak("Position tracking: off (start with --auto-video or --sync-midi)");
        return;
    }
    ui.separator();
    ui.label(format!("Mixxx position · MIDI · {:?}", position.status));
    if let Some(error) = &position.error {
        ui.colored_label(Color32::LIGHT_RED, error);
    }
    if position.status == PositionStatus::Waiting {
        ui.weak("Enable the mixxx-osd Position Sync controller mapping in Mixxx.");
    }
    for deck in position.decks.iter().flatten() {
        if !deck.loaded {
            ui.weak(format!(
                "Deck {}: no track{}",
                deck.deck,
                if deck.stale { " · STALE" } else { "" }
            ));
            continue;
        }
        let label = format!(
            "Deck {}: {} / {} · {} · nominal {:.3}×{}",
            deck.deck,
            source_time(deck.position_ms),
            source_time(deck.duration_ms as i64),
            if deck.playing { "playing" } else { "paused" },
            f64::from(deck.rate_x10000) / 10_000.0,
            if deck.stale {
                " · STALE (last report)"
            } else {
                ""
            }
        );
        if deck.stale {
            ui.colored_label(Color32::YELLOW, label);
        } else {
            ui.label(label);
        }
    }
    ui.weak("Files, timing and track tags use the read-only controller feed. Icecast is an optional compatibility mode.");
}

fn source_time(milliseconds: i64) -> String {
    let sign = if milliseconds < 0 { "-" } else { "" };
    let ms = milliseconds.unsigned_abs();
    format!(
        "{sign}{:02}:{:02}.{:03}",
        ms / 60_000,
        ms / 1000 % 60,
        ms % 1000
    )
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
    app.remember_preferences();
    app.file_picker.take();
    // Free output and its mpv renderer before the control/display resources.
    app.output.take();
    app.control.take();
    result?;
    app.fatal.map_or(Ok(()), Err)
}

#[derive(Clone, Copy)]
enum PickerTarget {
    Video,
    Font,
}

struct App {
    appearance: OsdAppearance,
    fonts: overlay::FontState,
    picker_target: PickerTarget,
    deck_mix: bool,
    decks: [AutoDeck; 4],
    follow: FollowConfig,
    preferences: PreferencesStore,
    file_picker: Option<FilePicker>,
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
        let mut appearance = preferences.current().osd.clone();
        appearance.normalize();
        let mut fonts = overlay::FontState::default();
        if !appearance.font_path.is_empty() {
            fonts.request(appearance.font_path.clone().into(), false);
        }
        let error = preferences.take_warning();
        let decks = std::array::from_fn(|index| {
            let mut settings = preferences.current().deck_videos[index].clone();
            settings.offset_ms = settings.offset_ms.clamp(-600_000, 600_000);
            AutoDeck::new(settings)
        });
        preferences.remember(&branding, &path);
        let follow = FollowConfig {
            enabled: options.follow_deck.is_some() || options.follow_auto,
            mode: if options.follow_auto {
                FollowMode::Auto
            } else {
                FollowMode::Deck(options.follow_deck.unwrap_or(1))
            },
            offset_ms: options.video_offset_ms.unwrap_or(0),
        };
        Self {
            appearance,
            fonts,
            picker_target: PickerTarget::Video,
            deck_mix: options.deck_mix
                || (options.sync_midi && options.follow_deck.is_none() && !options.follow_auto),
            decks,
            follow,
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

    fn remember_preferences(&mut self) {
        self.preferences.remember(&self.branding, &self.path);
        self.preferences.remember_osd(&self.appearance);
        self.preferences
            .remember_decks(&std::array::from_fn(|index| {
                self.decks[index].settings.clone()
            }));
    }

    fn apply_fonts(&self) {
        if let Some(control) = &self.control {
            self.fonts.apply(&control.egui.egui_ctx);
        }
        if let Some(output) = &self.output {
            self.fonts.apply(&output.graphics.egui.egui_ctx);
        }
    }

    fn poll_file_picker(&mut self) {
        let result = self.file_picker.as_mut().and_then(FilePicker::try_result);
        if let Some(result) = result {
            self.file_picker.take();
            if matches!(self.picker_target, PickerTarget::Font) {
                match result {
                    Ok(Some(path)) => self.fonts.request(path, true),
                    Ok(None) => {}
                    Err(error) => self.error = Some(error),
                }
                return;
            }
            match result.and_then(|selected| apply_selection(&mut self.path, selected)) {
                Ok(true) => {
                    self.error = None;
                    self.remember_preferences();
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
        self.fonts.apply(&graphics.egui.egui_ctx);
        graphics.window.set_cursor_visible(false);
        // SAFETY: graphics owns a live current GL context. Output::drop restores
        // this exact context before dropping Player.
        let player = unsafe { Player::new(&graphics.config.display()) }?;
        let output = Output {
            layers: std::array::from_fn(|_| None),
            layer_errors: std::array::from_fn(|_| None),
            blend: BlendController::default(),
            weights: BlendWeights::default(),
            blend_status: BlendStatus::default(),
            follow_controller: FollowController::default(),
            follow_decision: FollowDecision {
                show_video: !self.follow.enabled,
                ..FollowDecision::default()
            },
            player: Some(player),
            frame: None,
            graphics,
            monitor,
            started: Instant::now(),
            force_frame: true,
            has_frame: false,
            logged_frame: false,
            advert_restore: None,
            #[cfg(debug_assertions)]
            frame_probe: video_layer::FrameProbe::from_environment(),
        };
        if !self.path.is_empty() {
            // A bad path must not leave a hidden, partially constructed output.
            output
                .player
                .as_ref()
                .unwrap()
                .load_for_follow(Path::new(&self.path), self.follow.enabled && !self.deck_mix)
                .or_else(|error| {
                    if self.deck_mix {
                        self.error = Some(error);
                        Ok(())
                    } else {
                        Err(error)
                    }
                })?;
        }
        output.graphics.window.request_redraw();
        self.output = Some(output);
        eprintln!("Audience output started.");
        Ok(())
    }

    fn stop_output(&mut self) {
        if self.output.take().is_some() {
            eprintln!("Audience output stopped.");
        }
    }

    fn drive_follow(&mut self, now: Instant) {
        let positions = self.updates.borrow().position.clone();
        for (deck, report) in self.decks.iter_mut().zip(&positions.decks) {
            deck.refresh(report.as_ref(), now);
        }
        if let Some(output) = self.output.as_mut() {
            let player = output.player.as_ref().unwrap();
            if self.deck_mix {
                let media = player.telemetry();
                if media.loaded
                    && media.generation == player.generation()
                    && media.error.is_none()
                    && (media.paused
                        || !media.looping
                        || media.eof
                        || (media.speed - 1.0).abs() >= 0.002)
                    && output.advert_restore.is_none_or(|at| {
                        now.saturating_duration_since(at) >= Duration::from_millis(250)
                    })
                {
                    if let Err(error) = player.adjust(crate::media::TransportAdjustment {
                        generation: player.generation(),
                        seek_seconds: media.eof.then_some(0.0),
                        speed: 1.0,
                        paused: false,
                        looping: true,
                    }) {
                        self.error = Some(error);
                    }
                    output.advert_restore = Some(now);
                }
                output.follow_controller = FollowController::default();
                output.follow_decision = FollowDecision::default();
                return;
            }
            let decision = output.follow_controller.step(
                FollowConfig {
                    enabled: self.follow.enabled && !self.deck_mix,
                    ..self.follow
                },
                &positions,
                &player.telemetry(),
                player.generation(),
                now,
            );
            if let Some(adjustment) = decision.adjustment {
                if let Err(error) = player.adjust(adjustment) {
                    output.follow_controller.resync();
                    self.error = Some(error);
                    output.follow_decision = FollowDecision {
                        status: FollowStatus::VideoError,
                        show_video: false,
                        ..decision
                    };
                    return;
                }
            }
            if (
                output.follow_decision.status,
                output.follow_decision.active_deck,
            ) != (decision.status, decision.active_deck)
            {
                eprintln!(
                    "Video follow {:?} (deck {:?}).",
                    decision.status, decision.active_deck
                );
            }
            output.follow_decision = decision;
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
        let mut appearance_actions = overlay::Actions::default();
        let mut pause = false;
        let mut stop_video = false;
        let mut quit = false;
        let mut resync = false;
        let follow_decision = self
            .output
            .as_ref()
            .map(|output| output.follow_decision.clone());
        let video_time = self
            .output
            .as_ref()
            .and_then(|output| output.player.as_ref())
            .and_then(|player| player.telemetry().position_at(Instant::now()));
        let control = self.control.as_mut().ok_or("Control window unavailable")?;
        if control.window.inner_size().width == 0 || control.window.inner_size().height == 0 {
            return Ok(());
        }
        control.make_current()?;
        control.egui.run(&control.window, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.heading("mixxx-osd");
                ui.label("Local Mixxx visuals · all video audio is disabled");
                ui.separator();
                ui.label(format!("Mixxx: {:?}", snapshot.status));
                if self.options.uses_icecast() {
                    ui.weak("Track info: Icecast compatibility mode");
                } else if self.options.sync_midi {
                    ui.weak(format!("Track info: controller MIDI · deck {}",
                        snapshot.metadata_deck.map_or_else(|| "—".into(), |deck| deck.to_string())));
                } else {
                    ui.weak("Track feed off: launch with --auto-video or --sync-midi.");
                }
                if let Some(metadata) = &snapshot.metadata {
                    ui.label(track_line(metadata));
                } else if !self.options.uses_icecast() && snapshot.position.decks.iter().flatten()
                    .any(|deck| deck.loaded && deck.fresh_at(Instant::now()) && deck.metadata.is_none())
                {
                    ui.colored_label(Color32::YELLOW, "MIDI tags require the updated patched Mixxx and controller mapping.");
                } else if !self.options.uses_icecast() && snapshot.status == crate::receiver::InputStatus::Connected {
                    ui.weak("No unambiguous audible playing deck; showing club branding.");
                } else {
                    ui.weak("Waiting for track metadata");
                }
                ui.separator();
                ui.label("Club-night name");
                ui.text_edit_singleline(&mut self.branding);
                appearance_actions = overlay::controls(ui, &mut self.appearance, &self.fonts, self.file_picker.is_some());
                ui.label("Background / default advert video");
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
                            ) && !self.follow.enabled && !self.deck_mix,
                            egui::Button::new(if paused { "Resume" } else { "Pause" }),
                        )
                        .clicked();
                    stop_video = ui
                        .add_enabled(self.output.is_some() && !self.deck_mix, egui::Button::new("Stop video"))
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
                draw_position_status(ui, &snapshot.position);
                ui.separator();
                ui.add_enabled_ui(self.options.sync_midi, |ui| {
                    if ui.checkbox(&mut self.deck_mix, "Automatically play Mixxx videos").changed() {
                        self.follow.enabled = false;
                    }
                    for (index, deck) in self.decks.iter_mut().enumerate() {
                        ui.push_id(index, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(format!("Mixxx deck {}", index + 1));
                                ui.add(egui::DragValue::new(&mut deck.settings.offset_ms)
                                    .range(-600_000..=600_000).speed(10).suffix(" ms offset"));
                            });
                            if let Some(report) = &snapshot.position.decks[index] {
                                if let Some(identity) = &report.identity {
                                    if !identity.path.is_empty() { ui.label(&identity.path); }
                                }
                            }
                            if let Some(notice) = deck.notice { ui.weak(notice); }
                            if let Some(output) = &self.output {
                                if let Some(layer) = &output.layers[index] {
                                    ui.label(format!("Video: {:?}", layer.decision.status));
                                    if let Some(error) = &layer.error { ui.colored_label(Color32::LIGHT_RED, error); }
                                }
                                if let Some((_, error)) = &output.layer_errors[index] {
                                    ui.colored_label(Color32::LIGHT_RED, error);
                                }
                            }
                        });
                    }
                });
                if self.deck_mix {
                    if let Some(output) = &self.output {
                        ui.label(format!("Blend: {:?} · advert {:.0}% · decks {:?}",
                            output.blend_status, output.weights.advert * 100.0,
                            output.weights.decks.map(|weight| (weight * 100.0).round() as u32)));
                    }
                }
                ui.weak("Detected files come from patched Mixxx. Titles do not identify tracks. Audio-only and finished decks return to the advert.");
                ui.add_enabled_ui(self.options.sync_midi && !self.deck_mix, |ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.follow.enabled, "Follow Mixxx");
                        egui::ComboBox::from_id_salt("follow-deck")
                            .selected_text(match self.follow.mode {
                                FollowMode::Deck(id) => format!("Deck {id}"),
                                FollowMode::Auto => "Auto (mixer estimate)".into(),
                            }).show_ui(ui, |ui| {
                                for id in 1..=4 {
                                    ui.selectable_value(&mut self.follow.mode, FollowMode::Deck(id), format!("Deck {id}"));
                                }
                                ui.selectable_value(&mut self.follow.mode, FollowMode::Auto, "Auto (mixer estimate)");
                            });
                    });
                    ui.horizontal(|ui| {
                        ui.label("Video offset:");
                        ui.add(egui::DragValue::new(&mut self.follow.offset_ms).range(-600_000..=600_000).speed(10).suffix(" ms"));
                        resync = ui.add_enabled(self.follow.enabled && self.output.is_some(), egui::Button::new("Resync")).clicked();
                    });
                });
                if let Some(decision) = &follow_decision {
                    ui.label(format!("Follow: {:?} · active deck: {}",
                        decision.status, decision.active_deck.map_or_else(|| "—".into(), |id| id.to_string())));
                    if let Some(video) = video_time {
                        ui.label(format!("Video: {:.3}s · target: {} · drift: {}",
                            video,
                            decision.target_seconds.map_or_else(|| "—".into(), |target| format!("{target:.3}s")),
                            decision.drift_seconds.map_or_else(|| "—".into(), |drift| format!("{:+.0} ms", drift * 1000.0))));
                    }
                }
                ui.weak("Positive offset advances video. Legacy single-video following is independent of automatic file loading.");
                if let Some(error) = &self.error {
                    ui.colored_label(Color32::LIGHT_RED, error);
                }
                ui.separator();
                ui.weak(
                    "Reverse/scratch sync and preview are not supported. Keep the advert loaded for fallback.",
                );
                quit = ui.button("Quit").clicked();
                });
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
            self.picker_target = PickerTarget::Video;
            self.file_picker = Some(FilePicker::open(&control.window, &self.path));
        } else if appearance_actions.browse {
            self.picker_target = PickerTarget::Font;
            self.file_picker = Some(FilePicker::open_font(
                &control.window,
                &self.appearance.font_path,
            ));
        }
        if appearance_actions.reset {
            if matches!(self.picker_target, PickerTarget::Font) {
                self.file_picker.take();
            }
            self.appearance = OsdAppearance::default();
            self.fonts.reset();
            self.apply_fonts();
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
            if resync {
                output.follow_controller.resync();
            }
            let player = output.player.as_ref().unwrap();
            let result = if load {
                let result = player
                    .load_for_follow(Path::new(&self.path), self.follow.enabled && !self.deck_mix);
                if result.is_ok() {
                    output.has_frame = false;
                    output.follow_controller.resync();
                }
                result
            } else if pause {
                player.pause(playback != Some(PlaybackState::Paused))
            } else if stop_video {
                self.follow.enabled = false;
                output.has_frame = false;
                player.stop()
            } else {
                Ok(())
            };
            if let Err(error) = result {
                self.error = Some(error);
            }
        }
        self.drive_follow(Instant::now());
        if quit {
            event_loop.exit();
        }
        self.remember_preferences();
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
            Ok(control) => {
                self.fonts.apply(&control.egui.egui_ctx);
                self.control = Some(control);
            }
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
                        if let Err(error) = output.draw(OutputScene {
                            snapshot: &snapshot,
                            branding: &self.branding,
                            blackout: self.blackout,
                            branding_only: self.branding_only,
                            deck_mix: self.deck_mix,
                            decks: &self.decks,
                            appearance: &self.appearance,
                            font_family: self.fonts.family(self.appearance.font),
                        }) {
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
        if self.fonts.poll(&mut self.appearance) {
            self.apply_fonts();
            self.remember_preferences();
        }
        self.drive_follow(Instant::now());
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
        self.remember_preferences();
        self.file_picker.take();
        self.stop_output();
        self.control.take();
    }
}

struct Output {
    layers: [Option<DeckLayer>; 4],
    layer_errors: [Option<(u64, String)>; 4],
    blend: BlendController,
    weights: BlendWeights,
    blend_status: BlendStatus,
    follow_controller: FollowController,
    follow_decision: FollowDecision,
    player: Option<Player>,
    frame: Option<VideoFrame>,
    graphics: GlWindow,
    monitor: Option<MonitorHandle>,
    started: Instant,
    force_frame: bool,
    has_frame: bool,
    logged_frame: bool,
    advert_restore: Option<Instant>,
    #[cfg(debug_assertions)]
    frame_probe: Option<video_layer::FrameProbe>,
}

struct OutputScene<'a> {
    snapshot: &'a ReceiverSnapshot,
    branding: &'a str,
    blackout: bool,
    branding_only: bool,
    deck_mix: bool,
    decks: &'a [AutoDeck; 4],
    appearance: &'a OsdAppearance,
    font_family: egui::FontFamily,
}

impl Output {
    fn draw(&mut self, scene: OutputScene<'_>) -> Result<(), String> {
        let OutputScene {
            snapshot,
            branding,
            blackout,
            branding_only,
            deck_mix,
            decks,
            appearance,
            font_family,
        } = scene;
        let size = self.graphics.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        self.graphics.make_current()?;
        let size = video_size(size.width, size.height);
        let now = Instant::now();
        for (index, deck) in decks.iter().enumerate() {
            let assignment = deck.active.as_ref().filter(|_| deck_mix);
            if assignment.is_none() {
                let retiring = deck_mix
                    && self.weights.decks[index] > 0.001
                    && self.layers[index]
                        .as_ref()
                        .is_some_and(DeckLayer::texture_available)
                    && snapshot.position.decks[index]
                        .as_ref()
                        .is_some_and(|report| report.fresh_at(now) && report.identity.is_some());
                if retiring {
                    if let Some(layer) = &mut self.layers[index] {
                        layer.follow(
                            (index + 1) as u8,
                            deck.settings.offset_ms,
                            &snapshot.position,
                            now,
                        );
                    }
                    continue;
                }
                if let Some(layer) = self.layers[index].take() {
                    layer.destroy(&mut self.graphics);
                }
                self.layer_errors[index] = None;
                continue;
            }
            let assignment = assignment.unwrap();
            if let Some(layer) = &mut self.layers[index] {
                if layer.revision != assignment.revision {
                    if let Err(error) = layer.reload(assignment) {
                        layer.fail(error);
                    }
                }
            } else if self.layer_errors[index]
                .as_ref()
                .is_none_or(|(revision, _)| *revision != assignment.revision)
            {
                match DeckLayer::new(&self.graphics, assignment) {
                    Ok(layer) => {
                        self.layers[index] = Some(layer);
                        self.layer_errors[index] = None;
                    }
                    Err(error) => self.layer_errors[index] = Some((assignment.revision, error)),
                }
            }
            if let Some(layer) = &mut self.layers[index] {
                layer.follow(
                    (index + 1) as u8,
                    deck.settings.offset_ms,
                    &snapshot.position,
                    now,
                );
                if let Err(error) = layer.render(&mut self.graphics, size, self.force_frame) {
                    layer.fail(error);
                }
            }
        }
        let ready = std::array::from_fn(|index| {
            decks[index].bound() && self.layers[index].as_ref().is_some_and(DeckLayer::ready)
        });
        let drawable = std::array::from_fn(|index| {
            self.layers[index]
                .as_ref()
                .is_some_and(DeckLayer::texture_available)
                && snapshot.position.decks[index]
                    .as_ref()
                    .is_some_and(|report| {
                        report.fresh_at(now)
                            && report.identity.is_some()
                            && (!report.playing
                                || !report.loaded
                                || self.layers[index].as_ref().is_some_and(|layer| {
                                    matches!(
                                        layer.decision.status,
                                        FollowStatus::AfterVideo
                                            | FollowStatus::Paused
                                            | FollowStatus::Unloaded
                                    ) || layer.ready()
                                }))
                    })
        });
        if deck_mix {
            let (target, status) = mixing::targets(&snapshot.position, ready, now);
            if status != self.blend_status {
                eprintln!("Deck blend {status:?}.");
            }
            self.blend_status = status;
            let ready = if matches!(
                status,
                BlendStatus::StaleTiming | BlendStatus::NeedsMixerWeights
            ) {
                [false; 4]
            } else {
                drawable
            };
            self.weights = self.blend.step(target, ready, now);
        } else {
            self.blend = BlendController::default();
            self.weights = BlendWeights::default();
        }
        let deck_textures: [_; 4] =
            std::array::from_fn(|index| self.layers[index].as_ref().and_then(DeckLayer::texture));
        let alphas = self.weights.overlay_alphas();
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
        let telemetry = player.telemetry();
        let ready = telemetry.loaded && telemetry.generation == player.generation();
        if ready && matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
            // SAFETY: the player's creating GL context is current and the FBO
            // has matching allocated color storage owned by VideoFrame.
            let rendered = unsafe {
                player.render(
                    frame.framebuffer.0.get(),
                    size[0],
                    size[1],
                    self.force_frame,
                )
            };
            let rendered = match rendered {
                Ok(rendered) => rendered,
                Err(error) if deck_mix => {
                    eprintln!("Advert render failed: {error}");
                    self.has_frame = false;
                    false
                }
                Err(error) => return Err(error),
            };
            if rendered {
                self.has_frame = true;
                if !self.logged_frame {
                    eprintln!("Video frame rendered through libmpv/OpenGL.");
                    self.logged_frame = true;
                }
            }
        }
        self.force_frame = false;
        let show_video = self.has_frame
            && ready
            && (deck_mix || self.follow_decision.show_video)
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
                if deck_mix && !branding_only {
                    for (texture, alpha) in deck_textures.into_iter().zip(alphas) {
                        if let Some(texture) = texture.filter(|_| alpha > 0.0) {
                            painter.image(
                                texture,
                                rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::from_white_alpha((alpha * 255.0).round() as u8),
                            );
                        }
                    }
                }
                overlay::draw(
                    &painter,
                    rect,
                    snapshot,
                    branding,
                    appearance,
                    font_family.clone(),
                );
            }
        });
        self.graphics.clear();
        self.graphics.egui.paint(&self.graphics.window);
        #[cfg(debug_assertions)]
        if let Some(probe) = &mut self.frame_probe {
            probe.sample(&self.graphics, self.weights, now, snapshot);
        }
        self.graphics.window.set_cursor_visible(false);
        self.graphics.window.set_visible(true);
        self.graphics.present()?;
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.graphics.make_current().is_ok() {
            for layer in &mut self.layers {
                if let Some(layer) = layer.take() {
                    layer.destroy(&mut self.graphics);
                }
            }
            drop(self.player.take());
            if let Some(frame) = self.frame.take() {
                frame.destroy(&mut self.graphics);
            }
        } else {
            // A lost driver context cannot safely execute mpv's GL destructor.
            // Leak these native resources until process exit rather than invoke UB.
            for layer in &mut self.layers {
                if let Some(layer) = layer.take() {
                    layer.abandon();
                }
            }
            if let Some(player) = self.player.take() {
                let _ = player.stop();
                std::mem::forget(player);
            }
            eprintln!("Output GL context was lost; native resources retained until exit.");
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
    fn formats_reported_source_position_including_pre_roll() {
        assert_eq!(source_time(42_500), "00:42.500");
        assert_eq!(source_time(120_000), "02:00.000");
        assert_eq!(source_time(-550), "-00:00.550");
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
            let mut decks: [mixing::DeckVideoSettings; 4] = Default::default();
            decks[1] = mixing::DeckVideoSettings {
                video_path: "/videos/deck-two.mp4".into(),
                offset_ms: 9_000_000,
            };
            store.remember_decks(&decks);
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
            assert!(!app.follow.enabled);
            assert!(!app.deck_mix);
            assert!(app.decks.iter().all(|deck| deck.active.is_none()));
            assert!(app.decks[1].settings.video_path.is_empty());
            assert_eq!(app.decks[1].settings.offset_ms, 600_000);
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
