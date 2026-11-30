use mixxx_osd::options::Options;
use mixxx_osd::receiver::{PositionPublisher, Receiver, ReceiverConfig};
use std::{
    env,
    error::Error,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
};

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn Error>> {
    let options = Options::parse(env::args_os().skip(1)).map_err(io::Error::other)?;
    if options.help {
        println!(
            "mixxx-osd — Mixxx metadata and embedded video output\n\
             \nRun without arguments; metadata/state snapshots are JSON on stdout.\n\
             --gui: open the graphical control window\n\
             --icecast: opt into the legacy broadcast receiver/captions\n\
             --video PATH: local looping background video (requires --gui)\n\
             --screen NAME: explicitly start fullscreen on this exact monitor name\n\
             --windowed: start a windowed test output instead (requires --gui)\n\
             --sync-midi: enable read-only MIDI files, timing and track metadata\n\
             --follow-deck N: follow deck 1..4 (requires --gui; enables MIDI)\n\
             --follow-auto: follow estimated active deck (requires --gui; enables MIDI)\n\
             --video-offset-ms N: positive advances video; range +/-600000 (requires --gui)\n\
             --auto-video: detect and mix videos from patched Mixxx (requires --gui; enables MIDI)\n\
             --deck-mix: alias for --auto-video\n\
             MIXXX_OSD_PORT: Icecast compatibility port (default 18765, loopback only)\n\
             MIXXX_OSD_PASSWORD: optional source credential from the environment\n\
             Legacy MIXXOSD_PORT and MIXXOSD_PASSWORD are also accepted.\n\
             Icecast mode creates a private credential in $XDG_CONFIG_HOME/mixxx-osd\n\
             (or ~/.config/mixxx-osd). Credentials are never printed.\n\
             Press Ctrl-C to stop."
        );
        return Ok(());
    }
    let (receiver, publisher, mut updates) = if options.uses_icecast() {
        let password = load_password()?;
        let mut config = ReceiverConfig::new(&password)?;
        if let Some(port) = env::var_os("MIXXX_OSD_PORT").or_else(|| env::var_os("MIXXOSD_PORT")) {
            config.address.set_port(
                port.to_str()
                    .ok_or("MIXXX_OSD_PORT must be a valid port")?
                    .parse()
                    .map_err(|_| "MIXXX_OSD_PORT must be a valid port")?,
            );
        }
        let mount = config.mount.clone();
        let receiver = Receiver::bind(config).await?;
        eprintln!(
            "Listening on {} — Mixxx: Icecast 2, mount {mount}, login source",
            receiver.local_addr()?
        );
        let publisher = receiver.position_publisher();
        let updates = receiver.subscribe();
        (Some(receiver), publisher, updates)
    } else {
        let (publisher, updates) = PositionPublisher::standalone();
        eprintln!("Icecast disabled; track metadata, file identity and timing use the MIDI feed.");
        (None, publisher, updates)
    };
    // Keep the optional virtual port alive throughout GUI or headless operation.
    let _position_input = if options.sync_midi {
        match mixxx_osd::position::MidiPositionInput::start(publisher.clone()) {
            Ok(input) => {
                eprintln!(
                    "Position bridge: mixxx-osd Sync at ALSA {}:{}. Enable the bundled Mixxx mapping.",
                    input.address().0,
                    input.address().1
                );
                Some(input)
            }
            Err(error) => {
                eprintln!(
                    "Position bridge unavailable: {error}. Advert playback remains available."
                );
                None
            }
        }
    } else {
        None
    };
    if options.gui {
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            if let Some(receiver) = receiver {
                receiver
                    .run(async {
                        let _ = stopped.await;
                    })
                    .await
            } else {
                let _ = stopped.await;
                Ok(())
            }
        });
        let result = mixxx_osd::gui::run(options, updates);
        let _ = shutdown.send(());
        server.await??;
        result.map_err(io::Error::other)?;
        return Ok(());
    }
    eprintln!("Waiting for Mixxx; state and metadata changes are JSON on stdout.");
    let server = async move {
        if let Some(receiver) = receiver {
            receiver
                .run(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await
        } else {
            tokio::signal::ctrl_c().await
        }
    };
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

fn write_snapshot(snapshot: &mixxx_osd::receiver::ReceiverSnapshot) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, snapshot)?;
    writeln!(stdout)?;
    stdout.flush()
}

fn load_password() -> Result<String, Box<dyn Error>> {
    if let Some(password) =
        env::var_os("MIXXX_OSD_PASSWORD").or_else(|| env::var_os("MIXXOSD_PASSWORD"))
    {
        eprintln!("Using the credential supplied through the environment (value hidden).");
        return password
            .into_string()
            .map_err(|_| "MIXXX_OSD_PASSWORD must be UTF-8".into());
    }
    let config_home = mixxx_osd::preferences::config_home()?;
    let preferred = config_home.join("mixxx-osd");
    let legacy = config_home.join("mixxosd");
    // Reuse an existing credential without reading or rewriting it during migration.
    let directory = if !preferred.join("source-password").try_exists()?
        && legacy.join("source-password").try_exists()?
    {
        legacy
    } else {
        preferred
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let directory_metadata = fs::symlink_metadata(&directory)?;
    if !directory_metadata.is_dir() || directory_metadata.permissions().mode() & 0o077 != 0 {
        return Err("mixxx-osd configuration directory must be private and not a symlink".into());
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
