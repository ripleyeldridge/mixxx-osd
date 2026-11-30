use crate::media::{VIDEO_EXTENSIONS, validate_video};
use std::path::{Path, PathBuf};
use tokio::{sync::oneshot, task::JoinHandle};
use winit::window::Window;

/// The OS dialog runs outside the event loop so video keeps rendering.
pub(super) struct FilePicker {
    result: oneshot::Receiver<Option<PathBuf>>,
    task: JoinHandle<()>,
}

impl FilePicker {
    pub fn open(parent: &Window, current_path: &str) -> Self {
        Self::open_named(parent, current_path, "Choose background video")
    }

    pub fn open_named(parent: &Window, current_path: &str, title: &str) -> Self {
        let extensions: Vec<_> = VIDEO_EXTENSIONS
            .iter()
            .flat_map(|extension| [extension.to_string(), extension.to_uppercase()])
            .collect();
        Self::open_filtered(parent, current_path, title, "Video files", &extensions)
    }

    pub fn open_font(parent: &Window, current_path: &str) -> Self {
        let extensions = ["ttf", "otf", "TTF", "OTF"].map(str::to_owned);
        Self::open_filtered(
            parent,
            current_path,
            "Choose OSD font",
            "Font files",
            &extensions,
        )
    }

    fn open_filtered(
        parent: &Window,
        current_path: &str,
        title: &str,
        filter: &str,
        extensions: &[String],
    ) -> Self {
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(title)
            .set_parent(parent)
            .add_filter(filter, extensions)
            .add_filter("All files", &["*"]);
        if !current_path.is_empty() {
            let path = Path::new(current_path);
            let directory = if path.is_dir() {
                Some(path)
            } else {
                path.parent()
            };
            if let Some(directory) = directory.filter(|directory| directory.is_dir()) {
                dialog = dialog.set_directory(directory);
            }
        }
        let (sender, result) = oneshot::channel();
        let task = tokio::spawn(async move {
            let selected = dialog.pick_file().await.map(|file| file.path().to_owned());
            let _ = sender.send(selected);
        });
        Self { result, task }
    }

    pub fn try_result(&mut self) -> Option<Result<Option<PathBuf>, String>> {
        match self.result.try_recv() {
            Ok(selected) => Some(Ok(selected)),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(
                "The file chooser could not complete. Please try Browse again.".into(),
            )),
        }
    }
}

impl Drop for FilePicker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Cancel and invalid selections leave the previous path untouched.
pub(super) fn apply_selection(
    field: &mut String,
    selected: Option<PathBuf>,
) -> Result<bool, String> {
    let Some(selected) = selected else {
        return Ok(false);
    };
    let selected = validate_video(&selected)?;
    let path = selected
        .to_str()
        .ok_or("The selected video path is not valid UTF-8.")?;
    *field = path.to_owned();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let mut random = [0; 8];
            getrandom::fill(&mut random).unwrap();
            let directory = std::env::temp_dir().join(format!(
                "mixxx-osd-picker-{:016x}",
                u64::from_le_bytes(random)
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn cancel_preserves_current_video_path() {
        let mut field = "/previous/video.mp4".to_owned();
        assert!(!apply_selection(&mut field, None).unwrap());
        assert_eq!(field, "/previous/video.mp4");
    }

    #[test]
    fn selection_fills_path_with_spaces_and_supported_uppercase_extension() {
        let fixture = Fixture::new();
        let path = fixture.0.join("Club night.MP4");
        fs::write(&path, []).unwrap();
        let mut field = String::new();
        assert!(apply_selection(&mut field, Some(path.clone())).unwrap());
        assert_eq!(Path::new(&field), path.canonicalize().unwrap());
    }

    #[test]
    fn invalid_selection_preserves_current_video_path() {
        let fixture = Fixture::new();
        let mut field = "/previous/video.mp4".to_owned();
        let text = fixture.0.join("notes.txt");
        fs::write(&text, []).unwrap();
        for path in [text, fixture.0.join("missing.mp4"), fixture.0.clone()] {
            assert!(apply_selection(&mut field, Some(path)).is_err());
            assert_eq!(field, "/previous/video.mp4");
        }
    }
}
