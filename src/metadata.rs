use serde::Serialize;

/// Display tags are independent of file identity and may change during playback.
/// A combined `song` is deliberately preserved rather than guessed apart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrackMetadata {
    pub artist: Option<String>,
    pub title: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub song: Option<String>,
}

impl TrackMetadata {
    pub(crate) fn set(&mut self, key: &str, value: &str) -> Result<(), &'static str> {
        let field = match key.to_ascii_lowercase().as_str() {
            "artist" => &mut self.artist,
            "title" => &mut self.title,
            "album" => &mut self.album,
            "year" | "date" => &mut self.year,
            "song" => &mut self.song,
            _ => return Ok(()),
        };
        if value.len() > 4096 || value.chars().any(char::is_control) {
            return Err("invalid metadata field");
        }
        let value = value.trim();
        *field = (!value.is_empty()).then(|| value.to_owned());
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}
