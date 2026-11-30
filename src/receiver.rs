use crate::metadata::TrackMetadata;
use crate::position::PositionSnapshot;
use crate::protocol::{
    http::{Request, invalid, read_line, read_request},
    ogg::OggReader,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::timeout,
};

/// The password is intentionally neither public nor included in Debug output.
pub struct ReceiverConfig {
    pub address: SocketAddr,
    pub mount: String,
    pub header_timeout: Duration,
    pub source_idle_timeout: Duration,
    authorization: String,
}

#[derive(Clone)]
pub struct PositionPublisher {
    state: watch::Sender<ReceiverSnapshot>,
    selector: Option<Arc<Mutex<crate::captions::CaptionSelector>>>,
}

impl PositionPublisher {
    /// A MIDI-only application needs shared snapshots, not a TCP listener or
    /// broadcasting credential. Keep this publisher alive while observing it.
    pub fn standalone() -> (Self, watch::Receiver<ReceiverSnapshot>) {
        let (state, updates) = watch::channel(ReceiverSnapshot::default());
        (
            Self {
                state,
                selector: Some(Arc::new(Mutex::new(Default::default()))),
            },
            updates,
        )
    }

    pub(crate) fn publish(&self, position: PositionSnapshot) {
        let caption = self.selector.as_ref().and_then(|selector| {
            selector
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .select(&position, Instant::now())
                .map(|deck| {
                    (
                        deck.deck,
                        deck.metadata
                            .clone()
                            .filter(|metadata| !metadata.is_empty()),
                    )
                })
        });
        let (deck, metadata) =
            caption.map_or((None, None), |(deck, metadata)| (Some(deck), metadata));
        let status = match position.status {
            crate::position::PositionStatus::Receiving => InputStatus::Connected,
            crate::position::PositionStatus::Stale => InputStatus::Disconnected,
            _ => InputStatus::Waiting,
        };
        let session = position
            .decks
            .iter()
            .flatten()
            .next()
            .map(|deck| u64::from(deck.session));
        self.state.send_if_modified(|state| {
            let midi = self.selector.is_some();
            if state.position == position
                && (!midi
                    || (state.status == status
                        && state.metadata == metadata
                        && state.metadata_deck == deck
                        && state.origin == Some(MetadataOrigin::Midi)))
            {
                return false;
            }
            if midi {
                state.status = status;
                state.metadata = metadata;
                state.metadata_deck = deck;
                state.origin = Some(MetadataOrigin::Midi);
                if let Some(session) = session {
                    state.session = session;
                }
            }
            state.position = position;
            true
        });
    }
}

impl ReceiverConfig {
    pub fn new(password: &str) -> io::Result<Self> {
        if password.is_empty() || password.len() > 1024 || password.chars().any(char::is_control) {
            return Err(invalid(
                "password must be nonempty and contain no control characters",
            ));
        }
        Ok(Self {
            address: ([127, 0, 0, 1], 18765).into(),
            mount: "/mixxx-osd".into(),
            header_timeout: Duration::from_secs(10),
            source_idle_timeout: Duration::from_secs(30),
            authorization: STANDARD.encode(format!("source:{password}")),
        })
    }

    fn authorized(&self, request: &Request) -> bool {
        let Some((scheme, value)) = request
            .header("authorization")
            .and_then(|header| header.split_once(' '))
        else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        let expected = self.authorization.as_bytes();
        let actual = value.as_bytes();
        actual.len() == expected.len()
            && actual
                .iter()
                .zip(expected)
                .fold(0u8, |diff, (a, b)| diff | (a ^ b))
                == 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputStatus {
    #[default]
    Waiting,
    Connected,
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataOrigin {
    Admin,
    Vorbis,
    Midi,
}

/// Latest-value state: slow consumers don't accumulate an event backlog.
/// Icecast metadata is retained on disconnect; MIDI captions clear when no
/// unambiguous fresh audible deck remains. Neither is measured audio power.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ReceiverSnapshot {
    pub status: InputStatus,
    pub session: u64,
    pub metadata: Option<TrackMetadata>,
    pub origin: Option<MetadataOrigin>,
    pub metadata_deck: Option<u8>,
    pub position: PositionSnapshot,
}

struct Shared {
    config: ReceiverConfig,
    state: watch::Sender<ReceiverSnapshot>,
}

impl Shared {
    fn acquire(self: &Arc<Self>) -> Option<SourceSession> {
        let mut acquired = None;
        self.state.send_if_modified(|state| {
            if state.status == InputStatus::Connected {
                return false;
            }
            state.session = state.session.wrapping_add(1);
            state.status = InputStatus::Connected;
            state.metadata = None;
            state.origin = None;
            acquired = Some(state.session);
            true
        });
        acquired.map(|id| SourceSession {
            shared: self.clone(),
            id,
        })
    }

    fn publish(&self, session: u64, metadata: TrackMetadata, origin: MetadataOrigin) {
        if metadata.is_empty() {
            return;
        }
        self.state.send_if_modified(|state| {
            if state.status != InputStatus::Connected || state.session != session {
                return false;
            }
            // Initial codec headers may arrive after an authoritative admin update.
            if origin == MetadataOrigin::Vorbis && state.origin == Some(MetadataOrigin::Admin) {
                return false;
            }
            if state.metadata.as_ref() == Some(&metadata) && state.origin == Some(origin) {
                return false;
            }
            state.metadata = Some(metadata);
            state.origin = Some(origin);
            true
        });
    }
}

struct SourceSession {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for SourceSession {
    fn drop(&mut self) {
        self.shared.state.send_if_modified(|state| {
            if state.session != self.id || state.status != InputStatus::Connected {
                return false;
            }
            state.status = InputStatus::Disconnected;
            true
        });
    }
}

pub struct Receiver {
    listener: TcpListener,
    shared: Arc<Shared>,
}

impl Receiver {
    pub async fn bind(config: ReceiverConfig) -> io::Result<Self> {
        if !config.address.ip().is_loopback()
            || !config.mount.starts_with('/')
            || config.mount.len() > 256
            || !config.mount.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.')
            })
            || matches!(
                config.mount.as_str(),
                "/admin/metadata" | "/status-json.xsl"
            )
            || config.header_timeout.is_zero()
            || config.source_idle_timeout.is_zero()
        {
            return Err(invalid("invalid loopback receiver configuration"));
        }
        let listener = TcpListener::bind(config.address).await?;
        let (state, _) = watch::channel(ReceiverSnapshot::default());
        Ok(Self {
            listener,
            shared: Arc::new(Shared { config, state }),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn subscribe(&self) -> watch::Receiver<ReceiverSnapshot> {
        self.shared.state.subscribe()
    }

    pub fn position_publisher(&self) -> PositionPublisher {
        PositionPublisher {
            state: self.shared.state.clone(),
            selector: None,
        }
    }

    /// Closing the supplied future cancels all connections and drops source guards.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        let result = loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break Ok(()),
                Some(_) = connections.join_next(), if !connections.is_empty() => {},
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((socket, _)) => {
                            // At capacity, close immediately rather than queue indefinitely.
                            if connections.len() < 16 {
                                let shared = self.shared.clone();
                                connections.spawn(async move {
                                    let _ = handle(socket, shared).await;
                                });
                            }
                        }
                        Err(error) => break Err(error),
                    }
                }
            }
        };
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        result
    }
}

async fn respond(socket: &mut TcpStream, status: &str, body: &str) -> io::Result<()> {
    let challenge = if status.starts_with("401") {
        "WWW-Authenticate: Basic realm=\"mixxx-osd\"\r\n"
    } else {
        ""
    };
    let response = format!(
        "HTTP/1.0 {status}\r\nServer: mixxx-osd\r\n{challenge}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    timeout(
        Duration::from_secs(5),
        socket.write_all(response.as_bytes()),
    )
    .await??;
    Ok(())
}

async fn handle(socket: TcpStream, shared: Arc<Shared>) -> io::Result<()> {
    let mut reader = BufReader::new(socket);
    let request = match timeout(shared.config.header_timeout, read_request(&mut reader)).await {
        Ok(Ok(request)) => request,
        Ok(Err(_)) => return respond(reader.get_mut(), "400 Bad Request", "{}").await,
        Err(_) => return respond(reader.get_mut(), "408 Request Timeout", "{}").await,
    };
    if !shared.config.authorized(&request) {
        return respond(reader.get_mut(), "401 Unauthorized", "{}").await;
    }
    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((&request.target, ""));
    match (request.method.as_str(), path) {
        ("SOURCE" | "PUT", path) if path == shared.config.mount && query.is_empty() => {
            let framing = match Framing::from_request(&request) {
                Ok(framing) => framing,
                Err(_) => return respond(reader.get_mut(), "400 Bad Request", "{}").await,
            };
            if request
                .header("expect")
                .is_some_and(|value| !value.eq_ignore_ascii_case("100-continue"))
            {
                return respond(reader.get_mut(), "417 Expectation Failed", "{}").await;
            }
            let Some(session) = shared.acquire() else {
                return respond(reader.get_mut(), "409 Conflict", "{}").await;
            };
            timeout(shared.config.header_timeout, async {
                if request.header("expect").is_some() {
                    reader
                        .get_mut()
                        .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                        .await?;
                }
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.0 200 OK\r\nServer: mixxx-osd\r\n\r\n")
                    .await
            })
            .await??;
            let result = drain_source(&mut reader, &session, framing).await;
            drop(session);
            result
        }
        ("GET", "/admin/metadata") => update_metadata(reader.get_mut(), query, &shared).await,
        ("GET", "/status-json.xsl") => {
            let snapshot = shared.state.borrow().clone();
            let source = if snapshot.status == InputStatus::Connected {
                Some(serde_json::json!({
                    "mount": shared.config.mount,
                    "artist": snapshot.metadata.as_ref().and_then(|m| m.artist.as_deref()),
                    "title": snapshot.metadata.as_ref().and_then(|m| m.title.as_deref()),
                    "song": snapshot.metadata.as_ref().and_then(|m| m.song.as_deref()),
                    "listeners": 0
                }))
            } else {
                None
            };
            let body = serde_json::json!({
                "icestats": { "server_id": "mixxx-osd", "source": source }
            })
            .to_string();
            respond(reader.get_mut(), "200 OK", &body).await
        }
        _ => respond(reader.get_mut(), "404 Not Found", "{}").await,
    }
}

async fn update_metadata(socket: &mut TcpStream, query: &str, shared: &Shared) -> io::Result<()> {
    let fields = match query_fields(query) {
        Ok(fields) => fields,
        Err(_) => return respond(socket, "400 Bad Request", "{}").await,
    };
    if fields.get("mount") != Some(&shared.config.mount)
        || fields.get("mode").map(String::as_str) != Some("updinfo")
    {
        return respond(socket, "400 Bad Request", "{}").await;
    }
    let snapshot = shared.state.borrow().clone();
    if snapshot.status != InputStatus::Connected {
        return respond(socket, "409 Conflict", "{}").await;
    }
    let mut metadata = TrackMetadata::default();
    for (key, value) in &fields {
        if metadata.set(key, value).is_err() {
            return respond(socket, "400 Bad Request", "{}").await;
        }
    }
    // Each update is a complete snapshot, never a merge with the previous track.
    shared.publish(snapshot.session, metadata, MetadataOrigin::Admin);
    respond(socket, "200 OK", "{\"ok\":true}").await
}

fn query_fields(query: &str) -> io::Result<BTreeMap<String, String>> {
    // form_urlencoded is deliberately forgiving; reject malformed input first.
    let bytes = query.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return Err(invalid("invalid percent encoding"));
        }
    }
    percent_encoding::percent_decode_str(query)
        .decode_utf8()
        .map_err(|_| invalid("invalid query UTF-8"))?;
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (index, (key, value)) in form_urlencoded::parse(bytes).enumerate() {
        if index >= 16 {
            return Err(invalid("too many or duplicate query fields"));
        }
        if let Some(previous) = fields.get(key.as_ref()) {
            // libshout may add charset itself as well as receiving it from
            // Mixxx. Only this redundant, identical hint may be repeated.
            if key == "charset" && previous == value.as_ref() {
                continue;
            }
            return Err(invalid("duplicate query fields"));
        }
        fields.insert(key.into_owned(), value.into_owned());
    }
    Ok(fields)
}

enum Framing {
    Raw(Option<u64>),
    Chunked { remaining: usize, needs_crlf: bool },
}

impl Framing {
    fn from_request(request: &Request) -> io::Result<Self> {
        match (
            request.header("transfer-encoding"),
            request.header("content-length"),
        ) {
            (Some(encoding), None) if encoding.eq_ignore_ascii_case("chunked") => {
                Ok(Self::Chunked {
                    remaining: 0,
                    needs_crlf: false,
                })
            }
            (None, length) => Ok(Self::Raw(
                length
                    .map(|value| {
                        value
                            .parse::<u64>()
                            .map_err(|_| invalid("invalid content length"))
                    })
                    .transpose()?,
            )),
            _ => Err(invalid("unsupported or ambiguous stream framing")),
        }
    }

    async fn read(
        &mut self,
        reader: &mut BufReader<TcpStream>,
        bytes: &mut [u8],
    ) -> io::Result<usize> {
        match self {
            Self::Raw(remaining) => {
                let limit = remaining.map_or(bytes.len(), |n| n.min(bytes.len() as u64) as usize);
                if limit == 0 {
                    return Ok(0);
                }
                let n = reader.read(&mut bytes[..limit]).await?;
                if let Some(remaining) = remaining {
                    *remaining -= n as u64;
                }
                Ok(n)
            }
            Self::Chunked {
                remaining,
                needs_crlf,
            } => {
                if *remaining == 0 {
                    if *needs_crlf && !read_line(reader, 2).await?.is_empty() {
                        return Err(invalid("invalid chunk terminator"));
                    }
                    let line = read_line(reader, 128).await?;
                    let line =
                        std::str::from_utf8(&line).map_err(|_| invalid("invalid chunk size"))?;
                    let size = line.split(';').next().unwrap_or("");
                    if size.is_empty() || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(invalid("invalid chunk size"));
                    }
                    *remaining = usize::from_str_radix(size, 16)
                        .map_err(|_| invalid("invalid chunk size"))?;
                    if *remaining > 1024 * 1024 {
                        return Err(invalid("chunk too large"));
                    }
                    *needs_crlf = true;
                    if *remaining == 0 {
                        // No trailers are needed by the supported source profile.
                        if !read_line(reader, 2).await?.is_empty() {
                            return Err(invalid("chunk trailers are unsupported"));
                        }
                        return Ok(0);
                    }
                }
                let limit = bytes.len().min(*remaining);
                let n = reader.read(&mut bytes[..limit]).await?;
                if n == 0 {
                    return Err(invalid("truncated chunk"));
                }
                *remaining -= n;
                Ok(n)
            }
        }
    }
}

async fn drain_source(
    reader: &mut BufReader<TcpStream>,
    session: &SourceSession,
    mut framing: Framing,
) -> io::Result<()> {
    let mut bytes = [0; 8192];
    let mut ogg = OggReader::default();
    loop {
        let n = timeout(
            session.shared.config.source_idle_timeout,
            framing.read(reader, &mut bytes),
        )
        .await??;
        if n == 0 {
            return Ok(());
        }
        for metadata in ogg.push(&bytes[..n])? {
            session
                .shared
                .publish(session.id, metadata, MetadataOrigin::Vorbis);
        }
    }
}
