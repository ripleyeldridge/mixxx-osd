# mixxx-osd

A Rust companion for Mixxx projector visuals. It includes a local Icecast metadata
receiver and synchronized two-window video output using **embedded libmpv**. OBS, an
external Icecast server and the mpv executable are not required.

## Run

Start the built or installed executable **before starting the patched Mixxx from https://github.com/ripleyeldridge/mixxx**:

`mixxx-osd --gui --auto-video`

This opens the control window and enables the MIDI bridge for automatic file
detection, deck synchronization and video crossfades. The built-in receiver also
starts for the broadcast artist/title overlay. Use `mixxx-osd --help` for options.
Close the control window or press Ctrl-C to stop.

The examples assume `mixxx-osd` is on your `PATH`. If running directly from this
source checkout, use `./target/release/mixxx-osd` instead, for example
`./target/release/mixxx-osd --gui --auto-video`. Rust and Cargo are only needed to
build from source; see **Development**, not the normal launch workflow.

**Do not omit `--auto-video` for automatic videos.** `--gui` alone runs a
background/advert player without a MIDI file-identity feed. Start mixxx-osd first
so its **mixxx-osd Sync** virtual controller exists when Mixxx starts.

### Graphical mode

With `mixxx-osd --gui --auto-video` running, click **Browse…** beside the
background/default-advert path, choose a local advert video, select the projector
in the display dropdown, and click **Start output**. Load song videos in Mixxx;
there are no manual per-deck video assignments in mixxx-osd.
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
`mixxx-osd --gui --auto-video --windowed --video /path/to/advert.mp4`.

To explicitly start fullscreen on a named display, run
`mixxx-osd --gui --auto-video --screen HDMI-A-1 --video /path/to/advert.mp4`.

Use the exact name shown in the dropdown. Missing or ambiguous names leave only
the control window open. Configure the desktop to extend displays, not mirror.
The audience output has no controls, hides its cursor, and displays the club-night
name plus live artist/title (or the unparsed song string) over the video.
Disconnected metadata is hidden immediately; club branding continues.

Controls support load/restart, pause/resume, stop video, stop output, branding-only
and blackout. Closing the audience window or pressing Escape **while it is
focused** stops projection but leaves the controls/receiver running. Close the
control window or press Ctrl-C to quit. Videos loop in free-play mode; following
disables independent looping. Audio and subtitles are always disabled, and Mixxx
remains responsible for sound.

Linux with working OpenGL/EGL and the runtime `libmpv.so.2` library is required for
video (typically the Ubuntu `libmpv2` package). Headers or `libmpv-dev` are not
required: the stable C API is loaded dynamically. Missing libmpv reports an error
in Controls when starting output; headless receiver operation is unaffected.
Native Wayland uses EGL with independent window contexts; X11 prefers GLX and
shares one context across both window surfaces. Native Wayland is the recommended
path for video output. On the tested Mesa/XWayland stack, external X11 image
capture combined with context switching can stall the graphics driver; do not
use that path during a show. This remains a known qualification issue.

Only regular local video files with common video extensions are accepted.
Playlists, automatic sidecar/subtitle discovery, user mpv configuration/scripts,
URL handling and referenced network protocols are disabled. Software decoding is
used initially; video render targets are capped at 1920×1080 and presentation is
scheduled at approximately 30 fps. Playback runs in-process rather than in a
GPU-driver sandbox; native library failures can still terminate the application.

Display topology is checked periodically. Missing/mismatched fullscreen targets
stop output rather than deliberately redirecting it to another monitor.
Compositors may briefly relocate a window before removal is observed; physical
HDMI hotplug and projector testing are still required. There is no automatic
restart after hotplug, screen-identity persistence, preview, saved
show profiles, idle inhibition or frame-accurate
scratch/reverse synchronisation yet.

### OSD appearance

Open **OSD appearance** below the club-night name in the control window. Changes
apply to the audience output immediately, without restarting the video,
projection or Mixxx synchronization:

- **Font:** bundled sans serif, bundled monospace, or **Custom TTF / OTF**.
  Use **Browse font…** to choose a local font file.
- **Font size (720p reference):** 12–160, scaled proportionally to output height.
  For example, size 48 becomes 72 at 1080p and 144 at 4K; normal desktop DPI
  scaling is respected. There is no longer a 2× resolution-scaling ceiling.
- **Font color** and **Background color:** independent color pickers.
- **Background opacity:** 0–100%; zero removes the panel while keeping the text.
- **Reset OSD appearance:** restores the default font, size, white text and
  75%-opaque black panel without changing your club-night name or video settings.

The background controls affect only the panel behind the OSD, not the video.
Text keeps safe margins, wraps long titles and shortens overflow to fit.
Appearance settings are saved automatically in the existing
`~/.config/mixxx-osd/settings.json` (or the XDG config location), including the
custom font path. Existing settings files receive the default appearance.

Custom fonts load in the background and must be valid TTF/OTF files no larger
than 32 MiB. Keep the selected file available for future launches: only its path,
not a copy of the font, is saved. A missing or invalid file falls back to a
bundled/previous font with a control-window warning; video keeps playing.

### Receiver-only mode

Run `mixxx-osd` without switches for the JSON-lines metadata receiver, without
creating windows or loading libmpv. Add `--sync-midi` for headless timing/file
reports: `mixxx-osd --sync-midi`.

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

### Two feeds, two readiness checks

- **Files, position and crossfades:** launch with `--gui --auto-video` and enable
  the **mixxx-osd Sync** controller mapping in the patched Mixxx. Detected paths
  and advancing deck positions confirm this feed is working.
- **Displayed artist/title:** enable the local broadcasting connection above,
  enable dynamic Ogg metadata and UTF-8, and disable custom/static metadata.

“Mixxx connected” confirms only the broadcast connection. It does not prove the
MIDI file feed is enabled or that track metadata has arrived. If the title is
missing, check broadcasting metadata; if detected paths/positions are missing,
check the startup switches and controller mapping. A desktop launcher should use
`mixxx-osd --gui --auto-video`, not just `mixxx-osd --gui`.

## Mixxx file identity and position tracking

This feed reports deck positions. Stock Mixxx supports legacy following;
**automatic file loading requires the patched build described below**.
Ordinary Icecast artist/title updates do not include the deck playhead. The
application adds a read-only timing-metadata feed through a virtual ALSA MIDI port
created inside this application. A small controller mapping runs inside Mixxx.
Stock Mixxx supports numeric timing; automatic file detection additionally needs
the patched Mixxx build. No external bridge program is needed.

### One-time setup (native Linux Mixxx 2.5+)

1. With Mixxx closed, copy **both** `mixxx/mixxx-osd-sync.midi.xml` and
   `mixxx/mixxx-osd-sync.js` into the `controllers` subdirectory of your Mixxx
   settings directory. For a native Linux installation this is usually
   `~/.mixxx/controllers/`. Flatpak and custom settings directories differ.
   Do not replace your DJ hardware's existing mapping.
2. Start this application first:
   `mixxx-osd --gui --auto-video`.
3. Start the patched Mixxx and open Preferences → Controllers. Enable the new
   **mixxx-osd Sync** virtual device (it may include the client and port name
   twice). Select **mixxx-osd Position Sync (read-only)** as its mapping.
4. Keep your normal controller and audio setup unchanged. Play a track on deck 1.
   The laptop controls should show a MIDI position section with the reported
   source position, duration, play/pause state and nominal speed for each deck.
5. Continue using the existing local Icecast connection for artist/title.
   Position telemetry works independently of whether broadcasting is enabled.

Start the app before Mixxx so the virtual controller is present during device
discovery. If it is missing after restarting the app, reopen controller settings
or restart Mixxx during rehearsal. There is no automatic MIDI device/mapping
installation or guaranteed hotplug reconnection yet.

The `--sync-midi` flag works in receiver-only mode too. JSON snapshots gain a
`position` object with `status`, `source`, optional `error`, and four deck slots.
Each populated slot includes `deck`, `loaded`, `playing`, `position_ms`,
`duration_ms`, `rate_x10000`, `session`, `sequence`, optional `contribution`, and
`stale`. Patched v3 reports also include `identity` with `path`, `track_id` and
`generation`. Without the flag, status is
`disabled`; no ALSA sequencer port or MIDI reader thread is created.
If MIDI setup fails, status is `unavailable`; video and Icecast metadata still run.

### What is reported

- The mapping reads `playposition × duration` approximately every 50 ms, with
  signed source positions preserved for pre-roll. The millisecond representation
  is not a promise of millisecond or sample-accurate timing.
- Pausing, seeking, cue jumps, loop wraps and track unloads are reflected in
  subsequent reports. The readout is the latest real report, not an elapsed-time
  guess. The optional video follower makes bounded, short-term predictions only
  while reports are fresh.
- Missing updates are marked **STALE** after one second, including while paused.
  The last reported number remains visible and explicitly stale.
- `rate_x10000 / 10000` is the nominal slider speed, including slider orientation
  and reverse. It is not the actual instantaneous scratching or pitch-bend speed.
- Deck slots are explicit: the title reported by Icecast is **not automatically
  associated with a deck**, and mixer contributions are estimates, not measured audio power.
- Duration is bounded to 24 hours per track and up to four decks are reported.

The mapping never writes Mixxx controls and the application never sends MIDI
commands to Mixxx. The port advertises duplex capabilities for controller
discovery only. Messages use bounded v1/v2 timing or v3 identity SysEx packets with
a checksum, session nonce and sequence number. Invalid, duplicate and out-of-order
packets are ignored. The feed is local and read-only, not an authenticated MIDI
security boundary; other local sequencer clients could send timing reports.
When following is armed, accepted reports can control this application's video,
though never Mixxx itself. Use only trusted local MIDI clients during a show.

### Rehearsal checks

Verify deck 1 advances, freezes when paused, jumps immediately after a hotcue,
wraps on a loop, and clears on unload. Test another deck independently; cueing it
must not be mistaken for selection of the audience's current track. Disable the
mapping and verify STALE appears after about one second. Re-enable it and check
fresh data resumes. Disable **Automatically play Mixxx videos** and leave
**Follow Mixxx** off during telemetry-only checks; the background video must
remain independent.

Controller timers depend on Mixxx's GUI scheduling, so measure behaviour with
your actual Mixxx version and normal DJ load before relying on the telemetry.

## Automatic Mixxx videos and advert crossfades

Automatic video loading requires a build of the
[Mixxx file-identity fork](https://github.com/ripleyeldridge/mixxx/tree/osd/file-identity),
plus the updated `mixxx/mixxx-osd-sync.js` mapping. In this checkout, the patched
Mixxx executable is `../mixxx/build-osd/mixxx`; use that rather than the unpatched
system Mixxx. Stock Mixxx still
supports timing and legacy single-video following, but cannot identify files;
the control window explains this instead of guessing from artist/title.

### Workflow

1. Start `mixxx-osd --gui --auto-video`.
2. Choose the club-night advert in **Background / default advert video** and start
   a windowed output first. **Load / restart** replaces the live advert.
3. Run the patched Mixxx and enable the updated read-only controller mapping.
4. Load a local video into a Mixxx deck. mixxx-osd detects that exact file,
   preloads it silently, and follows that deck's playhead even while inaudible.
5. Move Mixxx's faders/crossfader: visuals blend advert → video → video → advert.
   Finished, paused and empty decks return to the advert. Audio-only, missing,
   unready, unsupported or failed videos also give their share to the advert.

**There are no manual deck file slots to assign.** Deck rows show detected paths,
video status/errors and timing offsets only (±600 seconds; positive advances
video). Title/artist edits do not identify or replace a video. The full path,
library ID and per-deck load generation identify it instead, including
same-duration replacements and unload/reload of the same file. An external file
replacement under the same path requires reloading that deck in Mixxx.

The advert loops independently at 1×. Its pause/stop controls are disabled while
automatic mode is enabled so fallback cannot accidentally be stopped.
Normal endings fade a retained final frame back to the advert (approximately
80 ms time constant); stale/failed sources are hidden immediately. **Blackout**,
**Branding only** and **Stop output** remain global overrides. A missing or failed
advert necessarily gives black/branding fallback; choose a valid advert first.

`--deck-mix` remains an alias for `--auto-video`. Graphical `--sync-midi` also
starts in automatic-video mode unless a legacy `--follow-*` mode was requested.
Projection still requires an explicit screen/window choice. Old saved manual
paths are ignored; offsets are preserved. `--deck-video` now reports migration
guidance rather than arming obsolete assignments. Legacy single-video following
can still be enabled after disabling **Automatically play Mixxx videos**.

### Patched Mixxx API and side-by-side build

The patch is in the provided `../mixxx` source checkout, branch
`osd/file-identity`. It adds the read-only scripting method
`engine.getTrackFileInfo("[Channel1]")`, returning `{path, trackId, generation}`.
The path and library ID are strings; the generation is a session-local 28-bit
counter. A single locked `PlayerInfo` snapshot supplies all fields. Metadata
edits/redundant registrations preserve it; actual track changes and unload/reload
advance it. Only configured deck groups are exposed. This adds no network
service and does not write Mixxx files or alter its audio engine.

Build separately; **do not install over the system Mixxx**. Install the upstream
build dependencies first (review `../mixxx/tools/debian_buildenv.sh` before using
its `setup` command). These include GTest/GMock for tests and Chromaprint
headers/library for the application. From this repository use:

- `cmake -S ../mixxx -B ../mixxx/build-osd -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=ON`
- `cmake --build ../mixxx/build-osd --parallel 4`
- `ctest --test-dir ../mixxx/build-osd -R '^ControllerScriptEngineLegacyTrackFileInfoTest\.' --output-on-failure`
  uses the upstream test working directory and offscreen Qt configuration.

Rehearse with a **separate settings directory and a disposable/copy library**,
not the live `~/.mixxx` directory. The built executable can use Mixxx's
`--settingsPath` option and `--resourcePath` pointing at the source `res`
directory. Copy both updated mapping files into that separate directory's
`controllers` folder while Mixxx is closed. The mappings installed earlier in
`~/.mixxx/controllers` are not updated automatically. Do not launch two Mixxx
instances sharing the same library or sound devices.

### Protocol and operational limits

Patched Mixxx plus the new mapping sends v3 packets carrying timing, weights,
load generation, decimal track ID and a bounded UTF-8 path together. The mapping
checks identity before/after reading numeric controls and skips inconsistent
samples. Paths are limited to 4096 UTF-8 bytes and MIDI-safe packed; packet length,
UTF-8, checksum, numeric bounds, local absolute paths, session and sequence are
validated. v1/v2 decoding remains supported for legacy following. Only local
regular video files are opened, with audio, scripts and networking disabled.

The feed is local MIDI, **not an authenticated file-opening interface**. With
automatic mode armed, a trusted local MIDI sender can cause local video files to
be opened. Do not attach untrusted MIDI clients. No path-based library guessing
or database polling is used. An MP4 extension does not prove it contains video;
audio-only MP4s produce a clear error and use the advert.

Up to five silent software decoders may run. Rehearse CPU/GPU load with local,
seek-friendly 720p/1080p media before live use. Mixer weights estimate fader
contribution, not sound power; custom curves/EQ/gain/silence/external routing may
differ. The OSD is drawn once and still uses Mixxx's broadcast title/artist, so
its title changeover can differ from the visual blend.

## Legacy single-video following (stock Mixxx)

The selected local video can now follow a Mixxx deck's source position, pause
state and nominal speed. **Select the matching video manually**—there is no
track-to-video library or automatic file switch on a deck/track change.
Use the same edit/timeline as the audio in Mixxx. An offset can fix a constant
start-time difference or display delay, not a different song arrangement.

### Start with one explicit deck

1. Start `mixxx-osd --gui --sync-midi`, with the working controller mapping enabled
   in Mixxx. Disable **Automatically play Mixxx videos** for this legacy mode.
2. Browse to the matching video and start a windowed test output first.
3. Enable **Follow Mixxx**, select **Deck 1**, then play/pause/seek deck 1 in Mixxx.
   The control window shows the active deck, target time, observed video time and
   drift. Positive drift means the video is behind its target.
4. Adjust **Video offset** if needed. Positive values advance the video:
   `video time = deck source time + offset`. The range is ±600 seconds.
5. **Resync** requests a new anchor. **Stop video** disarms following; disabling
   **Follow Mixxx** returns to silent 1× looping playback.

For explicit command-line arming:
`mixxx-osd --gui --follow-deck 1 --video /path/to/matching.mp4`.
Add `--video-offset-ms 100` to advance by 100 ms. The follow flags enable the MIDI
input automatically but do not start projection unless an output screen/window
was explicitly requested. Normal launches keep following off; its armed flag,
deck selection and offset are not saved.

### Automatic active-deck selection

For Auto, replace the earlier installed `mixxx-osd-sync.js` with the updated
version from `mixxx/` while Mixxx is closed. The v2 mapping adds a normalized
channel-fader/crossfader contribution estimate; it still never writes controls.
Then select **Auto (mixer estimate)**, or launch with `--gui --follow-auto`.

Auto prefers the highest estimated contribution among fresh, playing decks,
ignores effectively closed faders, retains the current deck near ties, and
requires a new winner to remain stable for about 200 ms. An initial tie is
ambiguous rather than arbitrarily picking a deck. A paused active deck can remain
selected when nothing else is playing. This is an **estimate**, not measured
audio power: custom crossfader curves, EQ, gain, actual silence, external mixing
and other routing can differ. Use explicit deck selection when in doubt.

The old v1 mapping still supports explicit deck following. Without mixer weights,
Auto can choose a single playing deck but holds when several are playing; it
cannot tell a headphone-only deck from an audible one. The broadcast title/OSD
also remains separate from the chosen deck—matching per-deck titles are not
available in these numeric reports.

### Synchronization behaviour and safety

- The follower compares fresh deck reports with observed libmpv time. It predicts
  forward briefly using nominal rate, never indefinitely after telemetry stops.
- Initial lock, deck/session/file/offset changes, play-state changes and large
  discontinuities trigger rate-limited exact seeks. Smaller drift outside a
  40 ms deadband uses speed corrections bounded to ±3% of the nominal rate;
  drift above roughly 350 ms is corrected by seeking.
- A new followed video loads paused with independent looping off. Media
  generations prevent commands queued for a previous video from acting on the
  replacement. Transport operations run in order on the media worker, not the GL
  thread. During seeks or unavailable/ambiguous timing, the audience sees branding
  rather than an obviously wrong video position.
- Stale/missing/unloaded deck data pauses and hides video. Fresh data re-anchors
  before resuming. The video also pauses/hides before its start or past its end;
  cueing back into range can resume it.
- Forward rates from 0.05× to 8× are accepted. Playing in reverse or at zero speed
  holds video safely. Nominal rate does not model instantaneous jog/pitch-bend
  speed, and fast scratching, very short loops and rapid seeks are not promised
  smooth. Seek performance depends on the codec, keyframes, resolution and CPU.
- Blackout and Branding only hide video without disarming its timeline following.
  The app never changes Mixxx's playback, audio routing, tempo or faders.

This is best-effort video following, **not sample-accurate genlock**. Rehearse
play/pause, forward/back hotcues, tempo changes, ordinary loops, stale-data recovery,
deck handover and offset calibration with the actual projector. Use local,
seek-friendly 720p/1080p files first. Physical HDMI recovery, projector latency and
a full set-length run remain live qualification tasks.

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

The patched Mixxx-to-OSD workflow has been tested with actual file detection,
advancing playheads, mixer-driven video crossfades, natural-EOF advert recovery,
and real broadcast artist/title overlays. Native Wayland/X11 playback has also
been smoke-tested. Physical HDMI recovery and a full club-length rehearsal remain
hardware-specific checks.

## Development

### Build from source

Normal operation uses the `mixxx-osd` executable, not Cargo. Developers need a
Rust toolchain supporting edition 2024 (Rust 1.85 or newer) and the native build
dependencies below. Build the application with `cargo build --locked --release`;
the executable is `target/release/mixxx-osd`. After building, run
`./target/release/mixxx-osd --gui --auto-video`.

### Checks and integration tests

- `python3 tests/osd_appearance_smoke.py` checks actual rendered text size/color,
  panel color/opacity, TTF loading, missing-font fallback and settings restoration
  using disposable media/configuration. It requires ffmpeg, fontconfig's
  `fc-match`, a graphical session and libmpv; it does not start Mixxx or open audio.
- `cargo fmt --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked`
- `node --test tests/mixxx-sync.test.cjs` (mapping tests; Node is a development tool only)

On Linux, building the MIDI input requires the ALSA development package and
pkg-config (usually `libasound2-dev` and `pkg-config`). The opt-in native MIDI test
requires access to `/dev/snd/seq`:
`cargo test --locked native_alsa_round_trip_reports_position_and_marks_it_stale -- --ignored`.
It creates temporary virtual ports and sends only numeric timing fixtures to its
own receiver; it does not operate DJ hardware or change Mixxx settings.

`cargo test --locked native_mpv_follow_transport_seeks_pauses_changes_speed_and_recovers_from_eof -- --ignored`
runs real libmpv transport and closed-loop tests with a disposable ffmpeg clip and
synthetic deck reports. It opens no audio or graphical output and checks seek,
pause, rate, EOF recovery, generation rejection, drift and stale holds.

Cargo.lock is included for reproducible application dependency resolution.

`python3 tests/graphics_smoke.py` is an opt-in graphical test. It builds a disposable
clip using ffmpeg, opens windowed controls/output, waits for decoded frames, checks
that playback stays alive through several loops, and verifies clean shutdown.
Add `--sync-midi` to include the timing input in this windowed startup/shutdown test.
Add `--follow` to drive real windowed following through synthetic MIDI packets
sent by `aplaymidi` (alsa-utils) to the test app's own virtual port. `--follow-auto`
also verifies a deck-1-to-deck-2 mixer-weight handover. These do not operate Mixxx
or physical MIDI devices. Test settings/media are isolated from the user's files.
Use `--deck-mix` separately to send v3 file identities and exercise independent
native players with automatic advert → deck 2 → deck 3 → advert transitions,
failed audio-only MP4 recovery, normal finish, unload and stale fallback. A
debug-only opt-in framebuffer probe checks actual red/blue/green and intermediate
crossfade pixels, including a final red advert rather than a black screen.
Add `--missing-advert` to verify black/branding fallback without blocking decks.
That test uses synthetic MIDI. `python3 tests/mixxx_integration.py` instead starts
the actual patched `../mixxx/build-osd/mixxx` with generated tagged MP4s and a fresh
disposable library. It verifies that the installed mapping files match this
repository, copies them into the disposable configuration, and uses a separate
test driver to operate only that Mixxx instance. Mixxx's internal network clock
runs with no hardware outputs; all broadcasting stays on loopback.
The test checks actual file identities, advancing playheads, decoded crossfade
pixels, natural-EOF advert return before unloading, and real Ogg/Icecast
artist/title updates rendered as OSD text. Sanitized logs and application-only
PPM frame captures are retained under `target/gui-smoke/`; temporary credentials,
settings and the test library are deleted. Nothing changes live Mixxx settings.
Native libshout's identical repeated `charset=UTF-8` query hint is supported;
conflicting charsets and other duplicate query fields remain rejected.
Add `--x11` to force the X11 path and request a resize with xdotool.
The optional `--capture` option saves screenshots under `target/gui-smoke/`
using ImageMagick, but can reproduce the Mesa/XWayland stall noted above.
Add `--interactive` to also test
pause/resume and closing/restarting output through injected input. That requires
a compositor that permits X11 window activation; some Wayland/XWayland sessions
refuse it. Interactive checks then fail rather than claiming they passed.
It briefly focuses and interacts with the application's own windows; do not run
it during a performance. Automated input checks are not qualified on the current
Wayland/XWayland session. Physical input and HDMI hotplug remain manual tests.
