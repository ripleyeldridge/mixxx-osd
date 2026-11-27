use mixxosd::options::Options;
use mixxosd::receiver::{Receiver, ReceiverConfig};
use std::{
    env,
    error::Error,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn Error>> {
    let options = Options::parse(env::args_os().skip(1)).map_err(io::Error::other)?;
    if options.help {
        println!(
            "mixxosd — Mixxx metadata and embedded video output\n\
             \nRun without arguments; metadata/state snapshots are JSON on stdout.\n\
             --gui: open the graphical control window\n\
             --video PATH: local looping background video (requires --gui)\n\
             --screen NAME: explicitly start fullscreen on this exact monitor name\n\
             --windowed: start a windowed test output instead (requires --gui)\n\
             MIXXOSD_PORT: listen port (default 18765, loopback only)\n\
             MIXXOSD_PASSWORD: optional source credential from the environment\n\
             Otherwise a private credential file is created in $XDG_CONFIG_HOME/mixxosd\n\
             (or ~/.config/mixxosd). Credentials are never printed.\n\
             Press Ctrl-C to stop."
        );
        return Ok(());
    }
    let password = load_password()?;
    let mut config = ReceiverConfig::new(&password)?;
    if let Some(port) = env::var_os("MIXXOSD_PORT") {
        let port: u16 = port
            .to_str()
            .ok_or("MIXXOSD_PORT must be a valid port")?
            .parse()
            .map_err(|_| "MIXXOSD_PORT must be a valid port")?;
        config.address.set_port(port);
    }
    let mount = config.mount.clone();
    let receiver = Receiver::bind(config).await?;
    eprintln!(
        "Listening on {} — Mixxx: Icecast 2, mount {mount}, login source",
        receiver.local_addr()?
    );
    if options.gui {
        let updates = receiver.subscribe();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(receiver.run(async {
            let _ = stopped.await;
        }));
        let result = mixxosd::gui::run(options, updates);
        let _ = shutdown.send(());
        server.await??;
        result.map_err(io::Error::other)?;
        return Ok(());
    }
    eprintln!("Waiting for Mixxx. Audio is discarded; metadata changes are JSON on stdout.");
    let mut updates = receiver.subscribe();
    let server = receiver.run(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("Could not install Ctrl-C handler: {error}");
        }
    });
    tokio::pin!(server);
    write_snapshot(&updates.borrow_and_update())?;
    loop {
        tokio::select! {
            result = &mut server => {
                result?;
                write_snapshot(&updates.borrow())?;
                break;
            }
            changed = updates.changed() => {
                if changed.is_err() {
                    break;
                }
                write_snapshot(&updates.borrow_and_update())?;
            }
        }
    }
    Ok(())
}

fn write_snapshot(snapshot: &mixxosd::receiver::ReceiverSnapshot) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, snapshot)?;
    writeln!(stdout)?;
    stdout.flush()
}

fn load_password() -> Result<String, Box<dyn Error>> {
    if let Some(password) = env::var_os("MIXXOSD_PASSWORD") {
        eprintln!("Using the credential supplied through MIXXOSD_PASSWORD (value hidden).");
        return password
            .into_string()
            .map_err(|_| "MIXXOSD_PASSWORD must be UTF-8".into());
    }
    let config_home = match env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").ok_or("HOME is unset")?).join(".config"),
    };
    if !config_home.is_absolute() {
        return Err("configuration directory must be an absolute path".into());
    }
    let directory = config_home.join("mixxosd");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let directory_metadata = fs::symlink_metadata(&directory)?;
    if !directory_metadata.is_dir() || directory_metadata.permissions().mode() & 0o077 != 0 {
        return Err("mixxosd configuration directory must be private and not a symlink".into());
    }
    let path = directory.join("source-password");
    let mut random = [0u8; 24];
    getrandom::fill(&mut random).map_err(|_| "could not generate source credential")?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut file) => {
            let password: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            file.write_all(password.as_bytes())?;
            file.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err("credential file must be a regular file readable only by its owner".into());
    }
    let mut password = String::new();
    file.take(1025).read_to_string(&mut password)?;
    if password.len() > 1024 {
        return Err("credential file is too large".into());
    }
    eprintln!(
        "Credential file: {} (copy it into Mixxx's password field; value hidden here).",
        path.display()
    );
    Ok(password)
}
