use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Fixture {
    directory: PathBuf,
    child: Option<Child>,
}

#[test]
fn midi_startup_ignores_broadcast_credentials_and_port_configuration() {
    let mut fixture = Fixture::new();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut command = fixture.command();
    command
        .arg("--sync-midi")
        .env(
            "MIXXX_OSD_PORT",
            listener.local_addr().unwrap().port().to_string(),
        )
        .env("MIXXX_OSD_PASSWORD", "");
    fixture.launch_command(command);
    fixture.stop();
    assert!(!fixture.directory.join("mixxx-osd/source-password").exists());
    let mut command = fixture.command();
    command
        .arg("--sync-midi")
        .env("MIXXX_OSD_PORT", "not-a-port");
    fixture.launch_command(command);
    fixture.stop();
    assert!(!fixture.directory.join("mixxx-osd").exists());
}

impl Fixture {
    fn new() -> Self {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let suffix = u64::from_le_bytes(random);
        let directory = std::env::temp_dir().join(format!("mixxx-osd-test-{suffix:016x}"));
        fs::create_dir(&directory).unwrap();
        Self {
            directory,
            child: None,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mixxx-osd"));
        command
            .env_remove("MIXXX_OSD_PASSWORD")
            .env_remove("MIXXOSD_PASSWORD")
            .env_remove("MIXXOSD_PORT")
            .env("MIXXX_OSD_PORT", "0")
            .env("XDG_CONFIG_HOME", &self.directory);
        command
    }

    fn launch(&mut self) {
        self.launch_command(self.command());
    }

    fn launch_command(&mut self, mut command: Command) {
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let child = self.child.as_mut().unwrap();
        // The child only emits its initial snapshot once bind and credential setup succeed.
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).unwrap();
            line
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() {
            assert!(Instant::now() < deadline, "CLI startup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        let value: serde_json::Value = serde_json::from_str(&reader.join().unwrap()).unwrap();
        assert_eq!(value["status"], "waiting");
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
        fs::remove_dir_all(&self.directory).unwrap();
    }
}

#[test]
fn generates_private_credential_and_reuses_it_without_disclosing_it() {
    let mut fixture = Fixture::new();
    fixture.launch();
    let path = fixture.directory.join("mixxx-osd/source-password");
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(metadata.len(), 48);
    fixture.stop();
    fixture.launch();
    assert_eq!(
        fs::metadata(path).unwrap().modified().unwrap(),
        metadata.modified().unwrap()
    );
}

#[test]
fn help_does_not_create_configuration() {
    let fixture = Fixture::new();
    let output = fixture.command().arg("--help").output().unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("MIXXX_OSD_PORT")
    );
    assert!(!fixture.directory.join("mixxx-osd").exists());
}

#[test]
fn rejects_publicly_readable_credential_and_symlink() {
    let mut fixture = Fixture::new();
    fixture.launch();
    fixture.stop();
    let path = fixture.directory.join("mixxx-osd/source-password");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!fixture.command().output().unwrap().status.success());
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/dev/null", &path).unwrap();
    assert!(!fixture.command().output().unwrap().status.success());
}

#[test]
fn reuses_legacy_credential_directory_without_creating_a_new_password() {
    let mut fixture = Fixture::new();
    fixture.launch();
    fixture.stop();
    let legacy = fixture.directory.join("mixxosd");
    fs::rename(fixture.directory.join("mixxx-osd"), &legacy).unwrap();
    let before = fs::metadata(legacy.join("source-password"))
        .unwrap()
        .modified()
        .unwrap();
    fixture.launch();
    fixture.stop();
    assert!(!fixture.directory.join("mixxx-osd").exists());
    assert_eq!(
        fs::metadata(legacy.join("source-password"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
}

#[test]
fn accepts_legacy_environment_credential() {
    let mut fixture = Fixture::new();
    let mut command = fixture.command();
    command.env("MIXXOSD_PASSWORD", "fixture-only");
    fixture.launch_command(command);
    fixture.stop();
    assert!(!fixture.directory.join("mixxx-osd").exists());
}

#[test]
fn primary_environment_names_take_precedence_over_legacy_names() {
    let mut fixture = Fixture::new();
    let mut command = fixture.command();
    command.env("MIXXOSD_PORT", "invalid-port");
    fixture.launch_command(command);
    fixture.stop();
    let mut command = fixture.command();
    command
        .env_remove("MIXXX_OSD_PORT")
        .env("MIXXOSD_PORT", "invalid-port");
    assert!(!command.output().unwrap().status.success());
}
