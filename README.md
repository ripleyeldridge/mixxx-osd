# mixxx-osd

A Rust companion for Mixxx projector visuals. It includes a local Icecast metadata
receiver and basic two-window video output using **embedded libmpv**. OBS, an
external Icecast server and the mpv executable are not required.

## Run

Install a Rust toolchain supporting edition 2024 (Rust 1.85 or newer), then run
`cargo run --locked` from this directory. Use `cargo run --locked -- --help` for
environment options. Stop with Ctrl-C.

### Graphical mode

Run `cargo run --locked -- --gui` for the control window. Click **Browse…** beside
the video path to choose a local video, select the projector in the display
dropdown, and click **Start output**.
Fullscreen output is never started on an arbitrary/default display.

The file chooser uses the Linux desktop's XDG portal and filters supported video
extensions. It opens asynchronously, so an existing output keeps playing while
you browse. Cancel leaves the current path unchanged. Selecting a video only
fills the field: click **Load / restart** to change an already playing video.
Manual path entry is still available.

The last entered club-night name and video path are saved automatically to
`$XDG_CONFIG_HOME/mixxx-osd/settings.json` (normally
`~/.config/mixxx-osd/settings.json`). Writes are debounced and atomic on a
background worker; pending changes are flushed on normal exit. These fields
are restored next time, but projection is not started automatically.
An explicit `--video` argument overrides the remembered path. A missing video
can remain remembered until its drive is reconnected or another file is selected.

For a small, safe test window, run
`cargo run --locked -- --gui --windowed --video /path/to/background.mp4`.

To explicitly start fullscreen on a named display, run
`cargo run --locked -- --gui --screen HDMI-A-1 --video /path/to/background.mp4`.

Use the exact name shown in the dropdown. Missing or ambiguous names leave only
the control window open. Configure the desktop to extend displays, not mirror.
The audience output has no controls, hides its cursor, and displays the club-night
name plus live artist/title (or the unparsed song string) over the video.
Disconnected metadata is hidden immediately; club branding continues.

Controls support load/restart, pause/resume, stop video, stop output, branding-only
and blackout. Closing the audience window or pressing Escape **while it is
focused** stops projection but leaves the controls/receiver running. Close the
control window or press Ctrl-C to quit. Videos loop with audio and subtitles
disabled; Mixxx remains responsible for sound.

Linux with working OpenGL/EGL and the runtime `libmpv.so.2` library is required for
video (typically the Ubuntu `libmpv2` package). Headers or `libmpv-dev` are not
required: the stable C API is loaded dynamically. Missing libmpv reports an error
in Controls when starting output; headless receiver operation is unaffected.
Native Wayland uses EGL with independent window contexts; X11 prefers GLX and
shares one context across both window surfaces. Native Wayland is the recommended
path for this prototype. On the tested Mesa/XWayland stack, external X11 image
capture combined with context switching can stall the graphics driver; do not
use that path during a show. This remains a known qualification issue.

Only regular local video files with common video extensions are accepted.
Playlists, automatic sidecar/subtitle discovery, user mpv configuration/scripts,
URL handling and referenced network protocols are disabled. Software decoding is
used initially; video render targets are capped at 1920×1080 and presentation is
scheduled at approximately 30 fps. This is a prototype, not a GPU-driver sandbox:
native library failures can still terminate the application.

Display topology is checked periodically. Missing/mismatched fullscreen targets
stop output rather than deliberately redirecting it to another monitor.
Compositors may briefly relocate a window before removal is observed; physical
HDMI hotplug and projector testing are still required. There is no automatic
restart after hotplug, screen-identity persistence, preview, saved
show profiles, idle inhibition or music-video synchronisation yet.

### Receiver-only mode

Running without `--gui` preserves the original JSON-lines receiver, without
creating windows or loading libmpv.

The receiver listens on `127.0.0.1:18765` by default. It generates an
owner-readable credential file at `$XDG_CONFIG_HOME/mixxx-osd/source-password`
(normally `~/.config/mixxx-osd/source-password`). Open that file privately to copy
the password into Mixxx; the application never prints its contents.

Alternatively, supply `MIXXX_OSD_PASSWORD` through your environment/secret manager.
Do not put real credentials in command-line arguments or checked-in files.
`MIXXX_OSD_PORT` changes the listen port; update the Mixxx connection to match.

### Upgrading from mixxosd

The application and executable are now named `mixxx-osd`, and the project
directory is `/home/estrangelace/Projects/mixxx-osd`.
**Change the mount in Mixxx's broadcasting connection to `/mixxx-osd`.**
The port remains `18765`. If an existing password file is found under
`~/.config/mixxosd/source-password` (or the equivalent XDG config directory),
it is reused unless a new-name credential already exists. No password reset is
needed. Legacy `MIXXOSD_PORT` and `MIXXOSD_PASSWORD` variables remain accepted;
the new `MIXXX_OSD_*` variables take precedence when both are present.

## Mixxx setup

In Preferences → Live Broadcasting, add a connection:

- Type: Icecast 2
- Host: `127.0.0.1`
- Port: `18765`
- Login: `source`
- Mount: `/mixxx-osd`
- Password: the generated credential or the credential supplied through the environment
- Format: Ogg Vorbis; a low bitrate such as 32 kbps mono is sufficient
- Enable UTF-8 metadata and **Dynamically update Ogg Vorbis metadata**.
- Disable custom static artist/title metadata and enable automatic reconnect.
- Leave public-stream listing disabled.

Start mixxx-osd, enable Live Broadcasting in Mixxx, then play and change tracks.
Check that the terminal shows metadata changes, not just `"status":"connected"`.
Audio is continuously drained and discarded, never decoded, played, recorded or
relayed. No separate Icecast installation or internet connection is needed.
Mixxx configuration is not modified automatically.

## Library and protocol

`Receiver::bind(ReceiverConfig::new(password)?)` creates the listener.
`subscribe()` returns a Tokio watch receiver containing the latest
`ReceiverSnapshot`; `run(shutdown_future)` serves until shutdown and cancels all
active connections. Snapshot fields contain connection status, a session number,
optional metadata, and its origin. Slow consumers coalesce updates instead of
building an unbounded backlog. The receiver-only CLI emits these snapshots as
JSON lines on stdout; graphical mode consumes the same snapshots internally.
Setup messages go to stderr.

Supported subset:

- HTTP Basic authentication for both source and metadata/status requests.
- SOURCE (`HTTP/1.0`, `HTTP/1.1`, or `ICE/1.0`) and HTTP PUT source connections.
- `Expect: 100-continue`, raw/length-delimited bodies and chunked transfer encoding
  without trailers; one active source per configured mount.
- GET `/admin/metadata?mount=/mixxx-osd&mode=updinfo&artist=...&title=...`.
- Authenticated GET `/status-json.xsl` for a minimal Icecast-shaped status.
- Incremental Ogg Vorbis comments, including TCP fragmentation and continued
  packets. Admin updates take priority over codec headers for the source session.
- Optional album/year/date fields when actually supplied. Combined `song` values
  are preserved, not guessed apart at a potentially ambiguous delimiter.

Updates replace rather than merge track fields. Empty metadata updates are
ignored. Disconnect retains the last track with disconnected status; reconnect
starts a new session with no track. A connection is not proof of audible playback:
pause, silence, deck selection and transport position are not inferred.

This is not a complete Icecast server: no listeners, relaying, TLS, remote binding,
query-password authentication, stream administration, Opus tags or multiplexed
Ogg streams. Ogg pages are structurally parsed but CRCs are not verified. Request,
packet, field, connection and timeout limits bound resource use. Incomplete or
invalid source traffic closes that connection; metadata/admin requests return
HTTP errors without logging credentials.

The native libshout metadata path and basic native Wayland/X11 playback have been
smoke-tested. Actual Mixxx track transitions, physical HDMI recovery and a full
club-length rehearsal still need validation before live use.

## Development

- `cargo fmt --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked`

Cargo.lock is included for reproducible application dependency resolution.

`python3 tests/graphics_smoke.py` is an opt-in graphical test. It builds a disposable
clip using ffmpeg, opens windowed controls/output, waits for decoded frames, checks
that playback stays alive through several loops, and verifies clean shutdown.
Add `--x11` to force the X11 path and request a resize with xdotool.
The experimental `--capture` option saves screenshots under `target/gui-smoke/`
using ImageMagick, but can reproduce the Mesa/XWayland stall noted above.
Add `--interactive` to also test
pause/resume and closing/restarting output through injected input. That requires
a compositor that permits X11 window activation; some Wayland/XWayland sessions
refuse it. Interactive checks then fail rather than claiming they passed.
It briefly focuses and interacts with the application's own windows; do not run
it during a performance. Automated input checks are not qualified on the current
Wayland/XWayland session. Physical input and HDMI hotplug remain manual tests.
