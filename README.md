# mixxosd

A Rust companion for future Mixxx projector visuals. The initial implementation
is a **local Icecast metadata receiver only**. There is no video or UI yet.

## Run

Install a Rust toolchain supporting edition 2024 (Rust 1.85 or newer), then run
`cargo run --locked` from this directory. Use `cargo run --locked -- --help` for
environment options. Stop with Ctrl-C.

The receiver listens on `127.0.0.1:18765` by default. It generates an
owner-readable credential file at `$XDG_CONFIG_HOME/mixxosd/source-password`
(normally `~/.config/mixxosd/source-password`). Open that file privately to copy
the password into Mixxx; the application never prints its contents.

Alternatively, supply `MIXXOSD_PASSWORD` through your environment/secret manager.
Do not put real credentials in command-line arguments or checked-in files.
`MIXXOSD_PORT` changes the listen port; update the Mixxx connection to match.

## Mixxx setup

In Preferences → Live Broadcasting, add a connection:

- Type: Icecast 2
- Host: `127.0.0.1`
- Port: `18765`
- Login: `source`
- Mount: `/mixxosd`
- Password: the generated credential or the credential supplied through the environment
- Format: Ogg Vorbis; a low bitrate such as 32 kbps mono is sufficient
- Enable UTF-8 metadata and **Dynamically update Ogg Vorbis metadata**.
- Disable custom static artist/title metadata and enable automatic reconnect.
- Leave public-stream listing disabled.

Start mixxosd, enable Live Broadcasting in Mixxx, then play and change tracks.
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
building an unbounded backlog. The CLI emits these snapshots as JSON lines on
stdout; setup messages go to stderr.

Supported subset:

- HTTP Basic authentication for both source and metadata/status requests.
- SOURCE (`HTTP/1.0`, `HTTP/1.1`, or `ICE/1.0`) and HTTP PUT source connections.
- `Expect: 100-continue`, raw/length-delimited bodies and chunked transfer encoding
  without trailers; one active source per configured mount.
- GET `/admin/metadata?mount=/mixxosd&mode=updinfo&artist=...&title=...`.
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

Actual Mixxx/libshout interoperability and projector operation must be verified on
the DJ laptop before live use. Socket tests are not club qualification.

## Development

- `cargo fmt --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked`

Cargo.lock is included for reproducible application dependency resolution.
