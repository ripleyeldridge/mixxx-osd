//! Saved overlay styling, independent of playback and renderer state.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsdFont {
    Monospace,
    Custom,
    #[default]
    #[serde(other)]
    Sans,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OsdAppearance {
    pub font: OsdFont,
    pub font_path: String,
    /// Logical text size at a reference output height of 720 points.
    pub font_size: u16,
    pub font_color: [u8; 3],
    pub background_color: [u8; 3],
    pub background_opacity: u8,
}

impl Default for OsdAppearance {
    fn default() -> Self {
        Self {
            font: OsdFont::Sans,
            font_path: String::new(),
            font_size: 28,
            font_color: [255; 3],
            background_color: [0; 3],
            background_opacity: 75,
        }
    }
}

impl OsdAppearance {
    pub fn normalize(&mut self) {
        self.font_size = self.font_size.clamp(12, 160);
        self.background_opacity = self.background_opacity.min(100);
    }

    pub fn text_size(&self, output_height: f32) -> f32 {
        let height = if output_height.is_finite() {
            output_height.max(1.0)
        } else {
            720.0
        };
        f32::from(self.font_size.clamp(12, 160)) * height / 720.0
    }

    pub fn background_alpha(&self) -> u8 {
        (f32::from(self.background_opacity.min(100)) * 255.0 / 100.0).round() as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_preserve_white_text_on_translucent_black() {
        let style = OsdAppearance::default();
        assert_eq!(style.font, OsdFont::Sans);
        assert_eq!(style.font_color, [255; 3]);
        assert_eq!(style.background_color, [0; 3]);
        assert_eq!(style.background_alpha(), 191);
        assert_eq!(style.text_size(720.0), 28.0);
    }

    #[test]
    fn size_scales_to_4k_without_the_old_two_times_cap() {
        let style = OsdAppearance::default();
        assert_eq!(style.text_size(540.0), 21.0);
        assert_eq!(style.text_size(1080.0), 42.0);
        assert_eq!(style.text_size(2160.0), 84.0);
        assert!(style.text_size(f32::NAN).is_finite());
    }

    #[test]
    fn restores_partial_settings_and_bounds_extreme_values() {
        let mut style: OsdAppearance = serde_json::from_str(
            r#"{"font":"unknown-future-font","font_size":65535,"background_opacity":255}"#,
        )
        .unwrap();
        style.normalize();
        assert_eq!(style.font, OsdFont::Sans);
        assert_eq!(style.font_size, 160);
        assert_eq!(style.background_alpha(), 255);
        style.font_size = 0;
        style.background_opacity = 0;
        style.normalize();
        assert_eq!(style.font_size, 12);
        assert_eq!(style.background_alpha(), 0);
    }
}
