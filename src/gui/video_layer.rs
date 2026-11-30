use super::window::GlWindow;
use crate::{
    media::{PlaybackState, Player},
    mixing::ActiveAssignment,
    position::PositionSnapshot,
    synchronization::{FollowConfig, FollowController, FollowDecision, FollowMode, FollowStatus},
};
use glow::HasContext;
use glutin::display::GetGlDisplay;
use std::{path::Path, time::Instant};

pub(super) struct DeckLayer {
    pub revision: u64,
    pub path: String,
    pub decision: FollowDecision,
    pub error: Option<String>,
    player: Option<Player>,
    frame: Option<VideoFrame>,
    controller: FollowController,
    has_frame: bool,
    logged_frame: bool,
}

impl DeckLayer {
    /// Caller must make the output GL context current.
    pub fn new(graphics: &GlWindow, assignment: &ActiveAssignment) -> Result<Self, String> {
        // SAFETY: caller owns the current output context; destroy is performed
        // before that context/surface is released.
        let player = unsafe { Player::new(&graphics.config.display()) }?;
        player.load_for_follow(Path::new(&assignment.path), true)?;
        Ok(Self {
            revision: assignment.revision,
            path: assignment.path.clone(),
            player: Some(player),
            frame: None,
            controller: FollowController::default(),
            has_frame: false,
            logged_frame: false,
            error: None,
            decision: FollowDecision {
                show_video: false,
                ..FollowDecision::default()
            },
        })
    }

    pub fn reload(&mut self, assignment: &ActiveAssignment) -> Result<(), String> {
        self.revision = assignment.revision;
        self.path = assignment.path.clone();
        self.controller = FollowController::default();
        self.has_frame = false;
        self.error = None;
        self.decision = FollowDecision {
            show_video: false,
            ..FollowDecision::default()
        };
        self.player
            .as_ref()
            .unwrap()
            .load_for_follow(Path::new(&assignment.path), true)?;
        Ok(())
    }

    pub fn follow(&mut self, deck: u8, offset_ms: i64, positions: &PositionSnapshot, now: Instant) {
        if self.error.is_some() {
            return;
        }
        let player = self.player.as_ref().unwrap();
        let decision = self.controller.step(
            FollowConfig {
                enabled: true,
                mode: FollowMode::Deck(deck),
                offset_ms,
            },
            positions,
            &player.telemetry(),
            player.generation(),
            now,
        );
        if let Some(adjustment) = decision.adjustment {
            if let Err(error) = player.adjust(adjustment) {
                self.controller.resync();
                self.error = Some(error);
                self.decision = FollowDecision {
                    status: FollowStatus::VideoError,
                    show_video: false,
                    ..decision
                };
                return;
            }
        }
        let media = player.telemetry();
        self.error = if media.generation == player.generation() {
            media.error
        } else {
            None
        };
        self.decision = decision;
    }

    pub fn render(
        &mut self,
        graphics: &mut GlWindow,
        size: [u32; 2],
        force: bool,
    ) -> Result<(), String> {
        if self.error.is_some() {
            return Ok(());
        }
        let player = self.player.as_ref().unwrap();
        let telemetry = player.telemetry();
        if !telemetry.loaded
            || telemetry.generation != player.generation()
            || !matches!(
                player.state(),
                PlaybackState::Playing | PlaybackState::Paused
            )
        {
            return Ok(());
        }
        let resized = self.frame.as_ref().is_none_or(|frame| frame.size != size);
        if resized {
            if let Some(frame) = self.frame.take() {
                frame.destroy(graphics);
            }
            self.frame = Some(VideoFrame::new(graphics, size)?);
            self.has_frame = false;
        }
        let frame = self.frame.as_ref().unwrap();
        // SAFETY: output GL context is current and this complete FBO has matching storage.
        if unsafe {
            player.render(
                frame.framebuffer.0.get(),
                size[0],
                size[1],
                force || resized,
            )
        }? {
            self.has_frame = true;
            if !self.logged_frame {
                eprintln!("Deck video frame rendered through libmpv/OpenGL.");
                self.logged_frame = true;
            }
        }
        Ok(())
    }

    pub fn ready(&self) -> bool {
        let player = self.player.as_ref().unwrap();
        let telemetry = player.telemetry();
        self.has_frame
            && self.error.is_none()
            && self.decision.show_video
            && !telemetry.eof
            && telemetry.loaded
            && telemetry.generation == player.generation()
            && matches!(
                player.state(),
                PlaybackState::Playing | PlaybackState::Paused
            )
    }

    pub fn texture(&self) -> Option<egui::TextureId> {
        self.frame.as_ref().map(|frame| frame.id)
    }

    /// Normal stops/unloads/EOF can fade a final frame; decoder failures and
    /// replaced generations must never leave an old frame visible.
    pub fn texture_available(&self) -> bool {
        let player = self.player.as_ref().unwrap();
        let media = player.telemetry();
        self.has_frame
            && self.error.is_none()
            && media.error.is_none()
            && media.loaded
            && media.generation == player.generation()
    }

    pub fn fail(&mut self, error: String) {
        self.error = Some(error);
        self.decision.show_video = false;
        let _ = self.player.as_ref().unwrap().pause(true);
    }

    /// Caller must make the output GL context current.
    pub fn destroy(mut self, graphics: &mut GlWindow) {
        drop(self.player.take());
        if let Some(frame) = self.frame.take() {
            frame.destroy(graphics);
        }
    }

    pub fn abandon(mut self) {
        if let Some(player) = self.player.take() {
            let _ = player.stop();
            std::mem::forget(player);
        }
    }
}

pub(super) struct VideoFrame {
    pub framebuffer: glow::NativeFramebuffer,
    pub id: egui::TextureId,
    pub size: [u32; 2],
}

/// Explicitly enabled by the isolated native graphics test, never in release.
#[cfg(debug_assertions)]
pub(super) struct FrameProbe {
    last: Option<Instant>,
    last_title: Option<String>,
    captures: usize,
}

#[cfg(debug_assertions)]
impl FrameProbe {
    pub fn from_environment() -> Option<Self> {
        std::env::var_os("MIXXX_OSD_TEST_FRAME_PROBE").map(|_| Self {
            last: None,
            last_title: None,
            captures: 0,
        })
    }

    pub fn sample(
        &mut self,
        graphics: &GlWindow,
        weights: crate::mixing::BlendWeights,
        now: Instant,
        snapshot: &crate::receiver::ReceiverSnapshot,
    ) {
        if self.last.is_some_and(|at| {
            now.saturating_duration_since(at) < std::time::Duration::from_millis(200)
        }) {
            return;
        }
        self.last = Some(now);
        let size = graphics.window.inner_size();
        let mut pixel = [0u8; 4];
        // SAFETY: the output context and its default backbuffer are current;
        // four bytes suffice for one RGBA/UNSIGNED_BYTE pixel.
        unsafe {
            graphics.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            graphics.gl.read_pixels(
                (size.width / 2) as i32,
                (size.height / 2) as i32,
                1,
                1,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixel)),
            );
        }
        eprintln!(
            "Frame probe: rgb={:?} advert={:.3} decks={:?}",
            &pixel[..3],
            weights.advert,
            weights.decks
        );
        let title = snapshot
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.title.as_deref())
            .unwrap_or("");
        let mut overlay = vec![0u8; size.width as usize * (size.height / 3) as usize * 4];
        // SAFETY: the current output backbuffer is read into exactly sized
        // RGBA storage; the lower third contains the actual painted OSD.
        unsafe {
            graphics.gl.read_pixels(
                0,
                0,
                size.width as i32,
                (size.height / 3) as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut overlay)),
            );
        }
        let white = overlay
            .chunks_exact(4)
            .filter(|pixel| pixel[..3].iter().all(|value| *value > 220))
            .count();
        let artist = snapshot
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.artist.as_deref())
            .unwrap_or("");
        eprintln!(
            "Overlay probe: title={title:?} artist={artist:?} white_pixels={white} metadata_deck={:?}",
            snapshot.metadata_deck
        );
        if self.last_title.as_deref() != Some(title) {
            self.last_title = Some(title.to_owned());
            if let Some(directory) = std::env::var_os("MIXXX_OSD_TEST_CAPTURE_DIR") {
                let mut rgba = vec![0u8; size.width as usize * size.height as usize * 4];
                // SAFETY: complete output framebuffer and exactly sized storage.
                unsafe {
                    graphics.gl.read_pixels(
                        0,
                        0,
                        size.width as i32,
                        size.height as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut rgba)),
                    );
                }
                let mut ppm = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
                for row in rgba.chunks_exact(size.width as usize * 4).rev() {
                    for pixel in row.chunks_exact(4) {
                        ppm.extend_from_slice(&pixel[..3]);
                    }
                }
                let path = std::path::PathBuf::from(directory)
                    .join(format!("actual-osd-{:02}.ppm", self.captures));
                if let Err(error) = std::fs::write(path, ppm) {
                    eprintln!("Test frame capture failed: {error}");
                }
                self.captures += 1;
            }
        }
    }
}

impl VideoFrame {
    pub fn new(graphics: &mut GlWindow, size: [u32; 2]) -> Result<Self, String> {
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
            gl.disable(glow::SCISSOR_TEST);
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

    pub fn destroy(self, graphics: &mut GlWindow) {
        // Painter owns the registered texture, not the framebuffer.
        graphics.egui.painter.free_texture(self.id);
        // SAFETY: the creating GL context is current.
        unsafe {
            graphics.gl.delete_framebuffer(self.framebuffer);
        }
    }
}
