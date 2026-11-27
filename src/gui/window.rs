use egui_glow::EguiGlow;
use glow::HasContext;
use glutin::{
    config::{Config, ConfigTemplateBuilder},
    context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext},
    display::GetGlDisplay,
    prelude::*,
    surface::{Surface, SwapInterval, WindowSurface},
};
use glutin_winit::{ApiPreference, DisplayBuilder, GlWindow as _};
use std::{ffi::CString, num::NonZeroU32, rc::Rc, sync::Arc};
use winit::{
    dpi::PhysicalSize,
    event_loop::ActiveEventLoop,
    platform::x11::ActiveEventLoopExtX11,
    raw_window_handle::HasWindowHandle,
    window::{Window, WindowAttributes},
};

/// GLX windows share a context; Wayland EGL windows own independent contexts.
/// All GL work runs on the event-loop thread.
pub(super) struct GlWindow {
    pub egui: EguiGlow,
    pub gl: Arc<glow::Context>,
    pub config: Config,
    context: Rc<PossiblyCurrentContext>,
    surface: Surface<WindowSurface>,
    // Native handles must outlive the GL context and surface.
    pub window: Window,
}

impl GlWindow {
    pub fn new(
        event_loop: &ActiveEventLoop,
        attributes: WindowAttributes,
        existing: Option<&Self>,
    ) -> Result<Self, String> {
        let (window, config) = if let Some(existing) = existing {
            (
                glutin_winit::finalize_window(event_loop, attributes, &existing.config)
                    .map_err(|error| error.to_string())?,
                existing.config.clone(),
            )
        } else {
            // Mesa's EGL/X11 path can block in DRI3 buffer acquisition when
            // switching these two window contexts after a resize. Use native
            // GLX first on X11, and EGL on Wayland.
            let preference = if event_loop.is_x11() {
                ApiPreference::FallbackEgl
            } else {
                ApiPreference::PreferEgl
            };
            let (window, config) = DisplayBuilder::new()
                .with_preference(preference)
                .with_window_attributes(Some(attributes))
                .build(
                    event_loop,
                    ConfigTemplateBuilder::new().with_alpha_size(8),
                    |mut configs| configs.next().expect("no compatible OpenGL configuration"),
                )
                .map_err(|error| error.to_string())?;
            (window.ok_or("window creation returned no window")?, config)
        };
        let display = config.display();
        let handle = Some(
            window
                .window_handle()
                .map_err(|error| error.to_string())?
                .as_raw(),
        );
        let surface_attributes = window
            .build_surface_attributes(Default::default())
            .map_err(|error| error.to_string())?;
        // SAFETY: surface attributes reference the still-owned window.
        let surface = unsafe { display.create_window_surface(&config, &surface_attributes) }
            .map_err(|error| error.to_string())?;
        let shared = existing.filter(|_| event_loop.is_x11());
        let context = if let Some(existing) = shared {
            existing.context.clone()
        } else {
            let attributes = ContextAttributesBuilder::new().build(handle);
            let fallback = ContextAttributesBuilder::new()
                .with_context_api(ContextApi::Gles(None))
                .build(handle);
            // SAFETY: config and native window belong to the live display.
            let context = unsafe {
                display
                    .create_context(&config, &attributes)
                    .or_else(|_| display.create_context(&config, &fallback))
            }
            .map_err(|error| error.to_string())?;
            Rc::new(
                context
                    .make_current(&surface)
                    .map_err(|error| error.to_string())?,
            )
        };
        context
            .make_current(&surface)
            .map_err(|error| error.to_string())?;
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);
        // SAFETY: context is current, and GL procedures are resolved from its display.
        let gl = shared
            .map(|existing| existing.gl.clone())
            .unwrap_or_else(|| {
                Arc::new(unsafe {
                    glow::Context::from_loader_function(|name| {
                        display.get_proc_address(&CString::new(name).expect("GL name has no NUL"))
                    })
                })
            });
        let egui = EguiGlow::new(
            event_loop,
            gl.clone(),
            None,
            Some(window.scale_factor() as f32),
            true,
        );
        Ok(Self {
            egui,
            gl,
            config,
            context,
            surface,
            window,
        })
    }

    pub fn make_current(&self) -> Result<(), String> {
        self.context
            .make_current(&self.surface)
            .map_err(|error| error.to_string())
    }

    pub fn resize(&self, size: PhysicalSize<u32>) {
        if let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        {
            self.surface.resize(&self.context, width, height);
        }
    }

    pub fn clear(&self) {
        // SAFETY: callers make this window's context current first.
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }
    }

    pub fn present(&self) -> Result<(), String> {
        self.window.pre_present_notify();
        self.surface
            .swap_buffers(&self.context)
            .map_err(|error| error.to_string())
    }
}

impl Drop for GlWindow {
    fn drop(&mut self) {
        if self.make_current().is_ok() {
            self.egui.destroy();
        }
    }
}
