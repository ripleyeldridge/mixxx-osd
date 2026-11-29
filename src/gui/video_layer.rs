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
        self.error = player.telemetry().error;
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
