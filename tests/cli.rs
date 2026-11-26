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

impl Fixture {
    fn new() -> Self {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let suffix = u64::from_le_bytes(random);
        let directory = std::env::temp_dir().join(format!("mixxosd-test-{suffix:016x}"));
        fs::create_dir(&directory).unwrap();
        Self {
            directory,
            child: None,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mixxosd"));
        command
            .env_remove("MIXXOSD_PASSWORD")
            .env("MIXXOSD_PORT", "0")
            .env("XDG_CONFIG_HOME", &self.directory);
        command
    }

    fn launch(&mut self) {
        let child = self
            .command()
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
    let path = fixture.directory.join("mixxosd/source-password");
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
            .contains("MIXXOSD_PORT")
    );
    assert!(!fixture.directory.join("mixxosd").exists());
}

#[test]
fn rejects_publicly_readable_credential_and_symlink() {
    let mut fixture = Fixture::new();
    fixture.launch();
    fixture.stop();
    let path = fixture.directory.join("mixxosd/source-password");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!fixture.command().output().unwrap().status.success());
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/dev/null", &path).unwrap();
    assert!(!fixture.command().output().unwrap().status.success());
}
