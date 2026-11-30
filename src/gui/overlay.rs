use crate::{
    appearance::{OsdAppearance, OsdFont},
    receiver::{InputStatus, ReceiverSnapshot},
};
use egui::{Color32, FontFamily, FontId, Pos2, Rect, Vec2};
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::oneshot;

const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;
const CUSTOM_FAMILY: &str = "mixxx-osd-custom";

struct LoadedFont {
    path: String,
    data: Arc<egui::FontData>,
}

fn load_font(path: &Path) -> Result<LoadedFont, String> {
    let path = path
        .canonicalize()
        .map_err(|_| "Font file is missing or inaccessible.")?;
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    if !extension.eq_ignore_ascii_case("ttf") && !extension.eq_ignore_ascii_case("otf") {
        return Err("Choose a local TTF or OTF font file.".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| "Could not open the font file.")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Could not inspect the font file.")?;
    if !metadata.is_file() || metadata.len() > MAX_FONT_BYTES {
        return Err("Font must be a regular file no larger than 32 MiB.".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FONT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read the font file.")?;
    if bytes.len() as u64 > MAX_FONT_BYTES {
        return Err("Font exceeds the 32 MiB size limit.".into());
    }
    ab_glyph::FontArc::try_from_vec(bytes.clone())
        .map_err(|_| "This file is not a supported, readable TTF/OTF font.")?;
    Ok(LoadedFont {
        path: path
            .to_str()
            .ok_or("Font path is not valid UTF-8.")?
            .to_owned(),
        data: egui::FontData::from_owned(bytes).into(),
    })
}

type FontResult = Result<LoadedFont, String>;

#[derive(Default)]
pub(super) struct FontState {
    loaded: Option<LoadedFont>,
    pending: Option<(oneshot::Receiver<FontResult>, bool)>,
    pub error: Option<String>,
}

impl FontState {
    pub fn request(&mut self, path: PathBuf, select_on_success: bool) {
        let (sender, receiver) = oneshot::channel();
        self.pending = Some((receiver, select_on_success));
        self.error = None;
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || load_font(&path))
                .await
                .unwrap_or_else(|_| Err("The font loader could not complete.".into()));
            let _ = sender.send(result);
        });
    }

    pub fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn poll(&mut self, appearance: &mut OsdAppearance) -> bool {
        let Some((receiver, _)) = self.pending.as_mut() else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err("The font loader stopped.".into()),
        };
        let (_, select) = self.pending.take().unwrap();
        match result {
            Ok(font) => {
                appearance.font_path = font.path.clone();
                if select {
                    appearance.font = OsdFont::Custom;
                }
                self.loaded = Some(font);
                self.error = None;
                eprintln!("OSD custom font loaded.");
                true
            }
            Err(error) => {
                eprintln!("OSD font fallback: {error}");
                self.error = Some(format!("{error} Using the previous or bundled font."));
                false
            }
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn family(&self, font: OsdFont) -> FontFamily {
        match font {
            OsdFont::Monospace => FontFamily::Monospace,
            OsdFont::Custom if self.loaded.is_some() => FontFamily::Name(CUSTOM_FAMILY.into()),
            _ => FontFamily::Proportional,
        }
    }

    pub fn apply(&self, context: &egui::Context) {
        let mut definitions = egui::FontDefinitions::default();
        if let Some(font) = &self.loaded {
            definitions
                .font_data
                .insert(CUSTOM_FAMILY.into(), font.data.clone());
            let mut fallback = definitions.families[&FontFamily::Proportional].clone();
            fallback.insert(0, CUSTOM_FAMILY.into());
            definitions
                .families
                .insert(FontFamily::Name(CUSTOM_FAMILY.into()), fallback);
        }
        context.set_fonts(definitions);
    }
}

#[derive(Default)]
pub(super) struct Actions {
    pub browse: bool,
    pub reset: bool,
}

pub(super) fn controls(
    ui: &mut egui::Ui,
    style: &mut OsdAppearance,
    fonts: &FontState,
    picker_open: bool,
) -> Actions {
    let mut actions = Actions::default();
    ui.collapsing("OSD appearance", |ui| {
        ui.add_enabled_ui(!fonts.loading(), |ui| {
            ui.horizontal(|ui| {
                ui.label("Font");
                egui::ComboBox::from_id_salt("osd-font").selected_text(match style.font {
                    OsdFont::Sans => "Sans serif",
                    OsdFont::Monospace => "Monospace",
                    OsdFont::Custom => "Custom TTF / OTF",
                }).show_ui(ui, |ui| {
                    ui.selectable_value(&mut style.font, OsdFont::Sans, "Sans serif");
                    ui.selectable_value(&mut style.font, OsdFont::Monospace, "Monospace");
                    ui.selectable_value(&mut style.font, OsdFont::Custom, "Custom TTF / OTF");
                });
                actions.browse = ui.add_enabled(!picker_open, egui::Button::new("Browse font…")).clicked();
            });
        });
        if !style.font_path.is_empty() { ui.small(&style.font_path); }
        if fonts.loading() { ui.weak("Loading font in background…"); }
        if style.font == OsdFont::Custom && fonts.loaded.is_none() && !fonts.loading() && fonts.error.is_none() {
            ui.weak("Choose a TTF/OTF file; bundled sans serif is used until then.");
        }
        if let Some(error) = &fonts.error { ui.colored_label(Color32::YELLOW, error); }
        ui.add(egui::Slider::new(&mut style.font_size, 12..=160).text("Font size (720p reference)"))
            .on_hover_text("Scales with output height: 28 gives 42 at 1080p and 84 at 4K. Display DPI scaling is also respected.");
        ui.horizontal(|ui| {
            ui.label("Font color");
            ui.color_edit_button_srgb(&mut style.font_color);
            ui.label("Background color");
            ui.color_edit_button_srgb(&mut style.background_color);
        });
        ui.add(egui::Slider::new(&mut style.background_opacity, 0..=100).text("Background opacity (%)"));
        ui.weak("Background settings affect the text panel, not the video. Changes apply live and are saved automatically.");
        ui.weak("Long titles wrap and are shortened to fit the available space.");
        actions.reset = ui.button("Reset OSD appearance").clicked();
    });
    actions
}

pub(super) fn draw(
    painter: &egui::Painter,
    rect: Rect,
    snapshot: &ReceiverSnapshot,
    branding: &str,
    style: &OsdAppearance,
    family: FontFamily,
) {
    let track = if snapshot.status == InputStatus::Connected {
        snapshot
            .metadata
            .as_ref()
            .map(super::track_line)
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
    let scale = (rect.width() / 1280.0).min(rect.height() / 720.0).max(0.01);
    let margin = (40.0 * scale).min(rect.width().min(rect.height()) * 0.1);
    let padding = 12.0 * scale;
    let safe = rect.shrink(margin);
    let text_area = safe.shrink(padding);
    let max_height = (text_area.height() * 0.8).max(1.0);
    let size = style
        .text_size(rect.height())
        .min(max_height / 1.4)
        .max(1.0);
    let color = Color32::from_rgb(
        style.font_color[0],
        style.font_color[1],
        style.font_color[2],
    );
    let mut job = egui::text::LayoutJob::simple(
        text,
        FontId::new(size, family),
        color,
        text_area.width().max(1.0),
    );
    job.wrap.max_rows = ((max_height / (size * 1.4)).floor() as usize).max(1);
    let galley = painter.layout_job(job);
    let height = galley.size().y.min(max_height);
    let position = Pos2::new(text_area.left(), text_area.bottom() - height);
    let panel = Rect::from_min_size(
        position - Vec2::splat(padding),
        Vec2::new(
            (galley.size().x + 2.0 * padding).min(safe.width()),
            height + 2.0 * padding,
        ),
    );
    let background = Color32::from_rgba_unmultiplied(
        style.background_color[0],
        style.background_color[1],
        style.background_color[2],
        style.background_alpha(),
    );
    painter.rect_filled(panel, 4.0 * scale, background);
    painter
        .with_clip_rect(text_area)
        .galley(position, galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_or_missing_fonts_fall_back_without_panicking() {
        assert!(load_font(Path::new("/nonexistent/font.ttf")).is_err());
        assert_eq!(
            FontState::default().family(OsdFont::Custom),
            FontFamily::Proportional
        );
        assert_eq!(
            FontState::default().family(OsdFont::Monospace),
            FontFamily::Monospace
        );
    }

    #[test]
    fn accepts_bundled_font_bytes_and_rejects_corrupt_files() {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!(
            "mixxx-osd-font-{:016x}",
            u64::from_le_bytes(random)
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("Test.TTF");
        let definitions = egui::FontDefinitions::default();
        let font = definitions.font_data.values().next().unwrap();
        std::fs::write(&path, font.font.as_ref()).unwrap();
        assert!(load_font(&path).is_ok());
        std::fs::write(&path, b"not a font").unwrap();
        assert!(load_font(&path).is_err());
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_FONT_BYTES + 1).unwrap();
        assert!(load_font(&path).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn frame(
        context: &egui::Context,
        style: &OsdAppearance,
        rect: Rect,
        text: &str,
    ) -> egui::FullOutput {
        context.run(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |context| {
                let painter = context.layer_painter(egui::LayerId::background());
                draw(
                    &painter,
                    rect,
                    &ReceiverSnapshot::default(),
                    text,
                    style,
                    FontState::default().family(style.font),
                );
            },
        )
    }

    #[test]
    fn live_style_updates_change_text_and_panel_without_recreating_context() {
        let context = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut style = OsdAppearance::default();
        let before = frame(&context, &style, rect, "Club night\nArtist — Track");
        style.font = OsdFont::Monospace;
        style.font_size = 64;
        style.font_color = [0, 255, 0];
        style.background_color = [255, 0, 0];
        style.background_opacity = 50;
        let after = frame(&context, &style, rect, "Club night\nArtist — Track");
        let text = |output: &egui::FullOutput| {
            output
                .shapes
                .iter()
                .find_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text.galley.job.sections[0].format.clone())
                    } else {
                        None
                    }
                })
                .unwrap()
        };
        assert_eq!(text(&before).font_id.size, 28.0);
        assert_eq!(text(&after).font_id.size, 64.0);
        assert_eq!(text(&after).font_id.family, FontFamily::Monospace);
        assert_eq!(text(&after).color, Color32::GREEN);
        assert!(
            after
                .shapes
                .iter()
                .any(|shape| matches!(&shape.shape, egui::Shape::Rect(rect)
            if rect.fill == Color32::from_rgba_unmultiplied(255, 0, 0, 128)))
        );
        style.background_opacity = 0;
        let transparent = frame(&context, &style, rect, "No panel");
        assert!(
            !transparent
                .shapes
                .iter()
                .any(|shape| matches!(&shape.shape, egui::Shape::Rect(rect)
            if rect.fill.a() > 0))
        );
    }

    #[test]
    fn long_titles_and_large_sizes_stay_inside_output_area() {
        let context = egui::Context::default();
        for size in [
            Vec2::new(320.0, 240.0),
            Vec2::new(1920.0, 1080.0),
            Vec2::new(3840.0, 2160.0),
        ] {
            let rect = Rect::from_min_size(Pos2::ZERO, size);
            let style = OsdAppearance {
                font_size: 160,
                ..Default::default()
            };
            let output = frame(
                &context,
                &style,
                rect,
                &format!(
                    "Club night\n{}",
                    "Very long artist / title 日本語 ".repeat(100)
                ),
            );
            for shape in &output.shapes {
                if let egui::Shape::Rect(panel) = &shape.shape {
                    assert!(
                        rect.contains_rect(panel.rect),
                        "{:?} outside {:?}",
                        panel.rect,
                        rect
                    );
                }
                if let egui::Shape::Text(text) = &shape.shape {
                    assert!(text.galley.rows.len() <= 8);
                    assert!(rect.contains_rect(shape.clip_rect));
                }
            }
        }
    }

    #[tokio::test]
    async fn font_loading_updates_both_contexts_and_reset_discards_pending_results() {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!(
            "mixxx-osd-live-font-{:016x}",
            u64::from_le_bytes(random)
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("Custom.ttf");
        let definitions = egui::FontDefinitions::default();
        std::fs::write(
            &path,
            definitions.font_data.values().next().unwrap().font.as_ref(),
        )
        .unwrap();
        let mut fonts = FontState::default();
        let mut style = OsdAppearance::default();
        fonts.request(path.clone(), true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while fonts.loading() {
            fonts.poll(&mut style);
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(style.font, OsdFont::Custom);
        assert_eq!(style.font_path, path.to_str().unwrap());
        for context in [egui::Context::default(), egui::Context::default()] {
            fonts.apply(&context);
            let _ = context.run(egui::RawInput::default(), |context| {
                let painter = context.layer_painter(egui::LayerId::background());
                let galley = painter.layout_no_wrap(
                    "Custom font".into(),
                    FontId::new(28.0, fonts.family(style.font)),
                    Color32::WHITE,
                );
                assert!(galley.size().x > 0.0);
            });
        }
        let previous = style.clone();
        fonts.request(directory.join("missing.ttf"), true);
        while fonts.loading() {
            fonts.poll(&mut style);
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(fonts.error.is_some());
        assert_eq!(style, previous);
        assert!(fonts.loaded.is_some());
        fonts.request(path, true);
        fonts.reset();
        style = OsdAppearance::default();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!fonts.poll(&mut style));
        assert_eq!(style, OsdAppearance::default());
        assert!(fonts.loaded.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
