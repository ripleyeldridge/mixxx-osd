//! Small GUI preferences, separate from authentication and playback state.
use crate::{appearance::OsdAppearance, mixing::DeckVideoSettings};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::Duration,
};

const MAX_FILE_BYTES: u64 = 64 * 1024;
const SAVE_DELAY: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub version: u32,
    pub club_night: String,
    pub video_path: String,
    pub deck_videos: [DeckVideoSettings; 4],
    pub osd: OsdAppearance,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: 1,
            club_night: "Club night".into(),
            video_path: String::new(),
            deck_videos: Default::default(),
            osd: OsdAppearance::default(),
        }
    }
}

pub fn config_home() -> io::Result<PathBuf> {
    let path = match env::var_os("XDG_CONFIG_HOME").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(
            env::var_os("HOME")
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is unset"))?,
        )
        .join(".config"),
    };
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configuration directory must be absolute",
        ));
    }
    Ok(path)
}

#[derive(Default)]
struct Pending {
    preferences: Option<Preferences>,
    error: Option<String>,
}

/// A size-one notification channel coalesces rapid edits into the latest values.
/// Only this worker writes the file, so an older write cannot win a shutdown race.
pub struct PreferencesStore {
    current: Preferences,
    warning: Option<String>,
    pending: Arc<Mutex<Pending>>,
    wake: Option<mpsc::SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl PreferencesStore {
    pub fn open() -> io::Result<Self> {
        Self::at(config_home()?.join("mixxx-osd/settings.json"))
    }

    pub(crate) fn at(path: PathBuf) -> io::Result<Self> {
        let (current, warning) = match load(&path) {
            Ok(preferences) => (preferences, None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Preferences::default(), None),
            Err(error) => (
                Preferences::default(),
                Some(format!("Could not restore saved settings: {error}")),
            ),
        };
        let pending = Arc::new(Mutex::new(Pending::default()));
        let worker_pending = pending.clone();
        let (wake, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("mixxx-osd-save".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    let disconnected = loop {
                        match receiver.recv_timeout(SAVE_DELAY) {
                            Ok(()) => continue,
                            Err(mpsc::RecvTimeoutError::Timeout) => break false,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break true,
                        }
                    };
                    let preferences = worker_pending
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .preferences
                        .take();
                    if let Some(preferences) = preferences {
                        if let Err(error) = save(&path, &preferences) {
                            worker_pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .error = Some(format!("Could not save settings: {error}"));
                        }
                    }
                    if disconnected {
                        break;
                    }
                }
            })?;
        Ok(Self {
            current,
            warning,
            pending,
            wake: Some(wake),
            worker: Some(worker),
        })
    }

    pub fn current(&self) -> &Preferences {
        &self.current
    }
    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    pub fn remember(&mut self, club_night: &str, video_path: &str) {
        if self.current.club_night == club_night && self.current.video_path == video_path {
            return;
        }
        self.current.club_night = club_night.to_owned();
        self.current.video_path = video_path.to_owned();
        self.schedule();
    }

    pub fn remember_decks(&mut self, decks: &[DeckVideoSettings; 4]) {
        if &self.current.deck_videos == decks {
            return;
        }
        self.current.deck_videos = decks.clone();
        self.schedule();
    }

    pub fn remember_osd(&mut self, appearance: &OsdAppearance) {
        let mut appearance = appearance.clone();
        appearance.normalize();
        if self.current.osd == appearance {
            return;
        }
        self.current.osd = appearance;
        self.schedule();
    }

    fn schedule(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .preferences = Some(self.current.clone());
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }

    pub fn take_error(&self) -> Option<String> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .error
            .take()
    }
}

impl Drop for PreferencesStore {
    fn drop(&mut self) {
        // Disconnect wakes the worker immediately and flushes its latest values.
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(error) = self.take_error() {
            eprintln!("{error}");
        }
    }
}

fn load(path: &Path) -> io::Result<Preferences> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "settings file is not a small regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "settings file is too large",
        ));
    }
    let preferences: Preferences = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid settings JSON"))?;
    if preferences.version != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported settings version",
        ));
    }
    Ok(preferences)
}

fn save(path: &Path, preferences: &Preferences) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(preferences)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "settings are too large",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid settings path"))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let metadata = fs::symlink_metadata(parent)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "settings directory must be private and not a symlink",
        ));
    }
    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|_| io::Error::other("could not generate settings temporary name"))?;
    let temporary = parent.join(format!(".settings-{:016x}.tmp", u64::from_le_bytes(random)));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut random = [0; 8];
            getrandom::fill(&mut random).unwrap();
            let path = env::temp_dir().join(format!(
                "mixxx-osd-settings-{:016x}",
                u64::from_le_bytes(random)
            ));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn file(&self) -> PathBuf {
            self.0.join("settings.json")
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn first_run_does_not_create_settings_until_edited() {
        let fixture = Fixture::new();
        let store = PreferencesStore::at(fixture.file()).unwrap();
        assert_eq!(store.current(), &Preferences::default());
        drop(store);
        assert!(!fixture.file().exists());
    }

    #[test]
    fn shutdown_flushes_latest_values_and_restores_them() {
        let fixture = Fixture::new();
        {
            let mut store = PreferencesStore::at(fixture.file()).unwrap();
            store.remember("Earlier", "/old.mp4");
            store.remember("Saturday — déjà vu", "/videos/club night.mp4");
        }
        let store = PreferencesStore::at(fixture.file()).unwrap();
        assert_eq!(store.current().club_night, "Saturday — déjà vu");
        assert_eq!(store.current().video_path, "/videos/club night.mp4");
        assert_eq!(
            fs::metadata(fixture.file()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn invalid_settings_warn_without_silently_overwriting_them() {
        let fixture = Fixture::new();
        fs::write(fixture.file(), b"not JSON").unwrap();
        let mut store = PreferencesStore::at(fixture.file()).unwrap();
        assert!(store.take_warning().is_some());
        assert_eq!(store.current(), &Preferences::default());
        drop(store);
        assert_eq!(fs::read(fixture.file()).unwrap(), b"not JSON");
    }

    #[test]
    fn rejects_unknown_versions_and_oversized_files() {
        let fixture = Fixture::new();
        fs::write(fixture.file(), br#"{"version":99}"#).unwrap();
        assert!(load(&fixture.file()).is_err());
        fs::write(fixture.file(), vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(load(&fixture.file()).is_err());
    }

    #[test]
    fn does_not_follow_settings_symlinks() {
        let fixture = Fixture::new();
        std::os::unix::fs::symlink("/dev/null", fixture.file()).unwrap();
        assert!(load(&fixture.file()).is_err());
    }
    #[test]
    fn legacy_settings_default_to_unassigned_decks_and_drafts_round_trip() {
        let fixture = Fixture::new();
        fs::write(
            fixture.file(),
            br#"{"version":1,"club_night":"Legacy","video_path":"/ad.mp4"}"#,
        )
        .unwrap();
        let mut store = PreferencesStore::at(fixture.file()).unwrap();
        assert_eq!(
            store.current().deck_videos,
            <[DeckVideoSettings; 4]>::default()
        );
        let mut decks: [DeckVideoSettings; 4] = Default::default();
        decks[1] = DeckVideoSettings {
            video_path: "/deck two.mp4".into(),
            offset_ms: -120,
        };
        store.remember_decks(&decks);
        store.remember("New night", "/new-ad.mp4");
        drop(store);
        let store = PreferencesStore::at(fixture.file()).unwrap();
        assert_eq!(store.current().deck_videos, decks);
        assert_eq!(store.current().club_night, "New night");
    }

    #[test]
    fn appearance_defaults_and_round_trips_without_losing_other_preferences() {
        let fixture = Fixture::new();
        fs::write(
            fixture.file(),
            br#"{"version":1,"club_night":"Legacy","video_path":"/advert.mp4"}"#,
        )
        .unwrap();
        let mut store = PreferencesStore::at(fixture.file()).unwrap();
        assert_eq!(store.current().osd, OsdAppearance::default());
        let style = OsdAppearance {
            font: crate::appearance::OsdFont::Custom,
            font_path: "/fonts/Club night.otf".into(),
            font_size: 80,
            font_color: [10, 220, 80],
            background_color: [30, 40, 90],
            background_opacity: 35,
        };
        store.remember_osd(&style);
        store.remember("New show", "/new-advert.mp4");
        drop(store);
        let store = PreferencesStore::at(fixture.file()).unwrap();
        assert_eq!(store.current().osd, style);
        assert_eq!(store.current().club_night, "New show");
        assert_eq!(store.current().video_path, "/new-advert.mp4");
        drop(store);
        let mut store = PreferencesStore::at(fixture.file()).unwrap();
        store.remember_osd(&OsdAppearance::default());
        drop(store);
        assert_eq!(
            PreferencesStore::at(fixture.file()).unwrap().current().osd,
            OsdAppearance::default()
        );
    }
}
