use base64::{Engine, engine::general_purpose::STANDARD};
use mixxx_osd::receiver::{
    InputStatus, MetadataOrigin, Receiver, ReceiverConfig, ReceiverSnapshot,
};
use std::{io, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{oneshot, watch},
    task::JoinHandle,
    time::timeout,
};

// Fixture credential, not a user secret.
const PASSWORD: &str = "test-fixture-only";

struct Server {
    address: SocketAddr,
    updates: watch::Receiver<ReceiverSnapshot>,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<io::Result<()>>,
}

impl Server {
    async fn start() -> Self {
        Self::with_timeouts(Duration::from_secs(2)).await
    }

    async fn with_timeouts(duration: Duration) -> Self {
        let mut config = ReceiverConfig::new(PASSWORD).unwrap();
        config.address.set_port(0);
        config.header_timeout = duration;
        config.source_idle_timeout = duration;
        let receiver = Receiver::bind(config).await.unwrap();
        let address = receiver.local_addr().unwrap();
        let updates = receiver.subscribe();
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(receiver.run(async {
            let _ = stopped.await;
        }));
        Self {
            address,
            updates,
            shutdown: Some(shutdown),
            task,
        }
    }

    async fn request(&self, target: &str, authenticated: bool) -> String {
        let mut socket = TcpStream::connect(self.address).await.unwrap();
        let auth = if authenticated {
            authorization()
        } else {
            String::new()
        };
        socket
            .write_all(format!("GET {target} HTTP/1.0\r\n{auth}\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(2), socket.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        response
    }

    async fn source(&self, method: &str, headers: &str) -> TcpStream {
        let mut socket = TcpStream::connect(self.address).await.unwrap();
        socket.write_all(format!(
            "{method} /mixxx-osd HTTP/1.1\r\n{}Content-Type: application/ogg\r\n{headers}\r\n",
            authorization()
        ).as_bytes()).await.unwrap();
        let mut response = read_header(&mut socket).await;
        if response.contains("100 Continue") {
            response = read_header(&mut socket).await;
        }
        assert!(response.starts_with("HTTP/1.0 200"), "{response}");
        socket
    }

    async fn wait_for(
        &mut self,
        condition: impl Fn(&ReceiverSnapshot) -> bool,
    ) -> ReceiverSnapshot {
        timeout(Duration::from_secs(2), async {
            loop {
                let state = self.updates.borrow_and_update().clone();
                if condition(&state) {
                    return state;
                }
                self.updates.changed().await.unwrap();
            }
        })
        .await
        .expect("state transition timed out")
    }

    async fn stop(&mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        timeout(Duration::from_secs(2), &mut self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn authorization() -> String {
    format!(
        "Authorization: Basic {}\r\n",
        STANDARD.encode(format!("source:{PASSWORD}"))
    )
}

async fn read_header(socket: &mut TcpStream) -> String {
    timeout(Duration::from_secs(2), async {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            let byte = socket.read_u8().await.unwrap();
            bytes.push(byte);
            assert!(bytes.len() < 16 * 1024);
        }
        String::from_utf8(bytes).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn requires_basic_authentication() {
    let mut server = Server::start().await;
    let response = server.request("/status-json.xsl", false).await;
    assert!(response.starts_with("HTTP/1.0 401"));
    assert!(response.contains("WWW-Authenticate: Basic"));
    assert!(
        server
            .request("/status-json.xsl", true)
            .await
            .starts_with("HTTP/1.0 200")
    );
    assert_eq!(server.updates.borrow().status, InputStatus::Waiting);
    server.stop().await;
}

#[tokio::test]
async fn replaces_metadata_and_retains_raw_song() {
    let mut server = Server::start().await;
    let _source = server.source("SOURCE", "").await;
    let response = server.request(
        "/admin/metadata?mount=%2Fmixxx-osd&mode=updinfo&artist=Bj%C3%B6rk&title=J%C3%B3ga&album=Homogenic&year=1997",
        true
    ).await;
    assert!(response.starts_with("HTTP/1.0 200"));
    let snapshot = server.wait_for(|s| s.metadata.is_some()).await;
    assert_eq!(snapshot.metadata.unwrap().artist.as_deref(), Some("Björk"));
    assert_eq!(snapshot.origin, Some(MetadataOrigin::Admin));
    server
        .request(
            "/admin/metadata?mount=/mixxx-osd&mode=updinfo&song=A+-+B+-+Remix",
            true,
        )
        .await;
    let snapshot = server
        .wait_for(|s| s.metadata.as_ref().is_some_and(|m| m.song.is_some()))
        .await;
    let metadata = snapshot.metadata.unwrap();
    assert_eq!(metadata.song.as_deref(), Some("A - B - Remix"));
    assert!(metadata.artist.is_none());
    assert!(metadata.album.is_none());
    server.stop().await;
}

#[tokio::test]
async fn rejects_missing_source_wrong_mount_and_malformed_queries() {
    let mut server = Server::start().await;
    assert!(
        server
            .request(
                "/admin/metadata?mount=/mixxx-osd&mode=updinfo&title=A",
                true
            )
            .await
            .starts_with("HTTP/1.0 409")
    );
    let _source = server.source("SOURCE", "").await;
    for query in [
        "mount=/other&mode=updinfo&title=A",
        "mount=/mixxx-osd&mode=wrong&title=A",
        "mount=/mixxx-osd&mode=updinfo&title=%FF",
        "mount=/mixxx-osd&mode=updinfo&title=%XX",
        "mount=/mixxx-osd&mode=updinfo&title=%00",
        "mount=/mixxx-osd&mode=updinfo&title=A&title=B",
    ] {
        assert!(
            server
                .request(&format!("/admin/metadata?{query}"), true)
                .await
                .starts_with("HTTP/1.0 400"),
            "{query}"
        );
    }
    assert!(server.updates.borrow().metadata.is_none());
    server.stop().await;
}

#[tokio::test]
async fn empty_updates_and_duplicates_do_not_blank_track_or_notify() {
    let mut server = Server::start().await;
    let _source = server.source("SOURCE", "").await;
    let target = "/admin/metadata?mount=/mixxx-osd&mode=updinfo&title=Same";
    server.request(target, true).await;
    server.wait_for(|s| s.metadata.is_some()).await;
    server.request(target, true).await;
    server
        .request("/admin/metadata?mount=/mixxx-osd&mode=updinfo&song=", true)
        .await;
    assert!(!server.updates.has_changed().unwrap());
    assert_eq!(
        server
            .updates
            .borrow()
            .metadata
            .as_ref()
            .unwrap()
            .title
            .as_deref(),
        Some("Same")
    );
    server.stop().await;
}

#[tokio::test]
async fn accepts_libshout_repeated_charset_but_rejects_ambiguous_queries() {
    let mut server = Server::start().await;
    let _source = server.source("SOURCE", "").await;
    let native = "/admin/metadata?mode=updinfo&charset=UTF-8&mount=%2Fmixxx-osd&charset=UTF-8&artist=Test+Artist&title=Native+Mixxx";
    assert!(
        server
            .request(native, true)
            .await
            .starts_with("HTTP/1.0 200")
    );
    let state = server.wait_for(|state| state.metadata.is_some()).await;
    assert_eq!(
        state.metadata.unwrap().title.as_deref(),
        Some("Native Mixxx")
    );
    for suffix in [
        "&charset=ISO-8859-1",
        "&mount=/mixxx-osd",
        "&mode=updinfo",
        "&title=Native+Mixxx",
        "&artist=Test+Artist",
    ] {
        assert!(
            server
                .request(&format!("{native}{suffix}"), true)
                .await
                .starts_with("HTTP/1.0 400")
        );
    }
    let too_many = format!("{native}{}", "&charset=UTF-8".repeat(16));
    assert!(
        server
            .request(&too_many, true)
            .await
            .starts_with("HTTP/1.0 400")
    );
    server.stop().await;
}

#[tokio::test]
async fn source_disconnect_and_reconnect_reset_session_metadata() {
    let mut server = Server::start().await;
    let source = server.source("SOURCE", "").await;
    server
        .request(
            "/admin/metadata?mount=/mixxx-osd&mode=updinfo&title=Old",
            true,
        )
        .await;
    let first = server.wait_for(|s| s.metadata.is_some()).await.session;
    drop(source);
    let snapshot = server
        .wait_for(|s| s.status == InputStatus::Disconnected)
        .await;
    assert!(snapshot.metadata.is_some());
    let _source = server.source("PUT", "").await;
    let snapshot = server
        .wait_for(|s| s.status == InputStatus::Connected)
        .await;
    assert!(snapshot.session > first);
    assert!(snapshot.metadata.is_none());
    server.stop().await;
    assert_eq!(server.updates.borrow().status, InputStatus::Disconnected);
}

#[tokio::test]
async fn concurrent_source_is_rejected_without_disconnecting_first() {
    let mut server = Server::start().await;
    let _source = server.source("SOURCE", "").await;
    let mut other = TcpStream::connect(server.address).await.unwrap();
    other
        .write_all(format!("SOURCE /mixxx-osd ICE/1.0\r\n{}\r\n", authorization()).as_bytes())
        .await
        .unwrap();
    assert!(read_header(&mut other).await.starts_with("HTTP/1.0 409"));
    assert_eq!(server.updates.borrow().status, InputStatus::Connected);
    server.stop().await;
}

fn vorbis_page() -> Vec<u8> {
    let mut packet = b"\x03vorbis".to_vec();
    packet.extend(0u32.to_le_bytes());
    packet.extend(1u32.to_le_bytes());
    packet.extend(11u32.to_le_bytes());
    packet.extend(b"TITLE=Hello");
    packet.push(1);
    let mut page = vec![0; 27];
    page[..4].copy_from_slice(b"OggS");
    page[5] = 2;
    page[14..18].copy_from_slice(&7u32.to_le_bytes());
    page[26] = 1;
    page.push(packet.len() as u8);
    page.extend(packet);
    page
}

#[tokio::test]
async fn fragmented_source_headers_and_coalesced_vorbis_data() {
    let mut server = Server::start().await;
    let mut source = TcpStream::connect(server.address).await.unwrap();
    source.write_all(b"SOUR").await.unwrap();
    let mut rest = format!("CE /mixxx-osd ICE/1.0\r\n{}\r\n", authorization()).into_bytes();
    rest.extend(vorbis_page());
    source.write_all(&rest).await.unwrap();
    assert!(read_header(&mut source).await.starts_with("HTTP/1.0 200"));
    let snapshot = server.wait_for(|s| s.metadata.is_some()).await;
    assert_eq!(snapshot.metadata.unwrap().title.as_deref(), Some("Hello"));
    assert_eq!(snapshot.origin, Some(MetadataOrigin::Vorbis));
    server.stop().await;
}

#[tokio::test]
async fn chunked_put_with_expect_parses_vorbis_and_finishes() {
    let mut server = Server::start().await;
    let mut source = server
        .source(
            "PUT",
            "Expect: 100-continue\r\nTransfer-Encoding: chunked\r\n",
        )
        .await;
    let page = vorbis_page();
    source
        .write_all(format!("{:x}\r\n", page.len()).as_bytes())
        .await
        .unwrap();
    for fragment in page.chunks(3) {
        source.write_all(fragment).await.unwrap();
    }
    source.write_all(b"\r\n").await.unwrap();
    server.wait_for(|s| s.metadata.is_some()).await;
    source.write_all(b"0\r\n\r\n").await.unwrap();
    server
        .wait_for(|s| s.status == InputStatus::Disconnected)
        .await;
    server.stop().await;
}

#[tokio::test]
async fn source_header_metadata_does_not_overwrite_admin_update() {
    let mut server = Server::start().await;
    let mut source = server.source("SOURCE", "").await;
    server
        .request(
            "/admin/metadata?mount=/mixxx-osd&mode=updinfo&title=Authoritative",
            true,
        )
        .await;
    source.write_all(&vorbis_page()).await.unwrap();
    // An authenticated status round trip also exercises concurrent source draining.
    let response = server.request("/status-json.xsl", true).await;
    assert!(response.contains("Authoritative"));
    drop(source);
    let snapshot = server
        .wait_for(|s| s.status == InputStatus::Disconnected)
        .await;
    assert_eq!(snapshot.origin, Some(MetadataOrigin::Admin));
    assert_eq!(
        snapshot.metadata.unwrap().title.as_deref(),
        Some("Authoritative")
    );
    server.stop().await;
}

#[tokio::test]
async fn rejects_ambiguous_framing_and_duplicate_headers() {
    let mut server = Server::start().await;
    for headers in [
        "Content-Length: 10\r\nTransfer-Encoding: chunked\r\n",
        "Content-Length: 1\r\nContent-Length: 2\r\n",
        "Transfer-Encoding: gzip\r\n",
    ] {
        let mut socket = TcpStream::connect(server.address).await.unwrap();
        socket
            .write_all(
                format!(
                    "PUT /mixxx-osd HTTP/1.1\r\n{}{headers}\r\n",
                    authorization()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert!(read_header(&mut socket).await.starts_with("HTTP/1.0 400"));
    }
    assert_eq!(server.updates.borrow().status, InputStatus::Waiting);
    server.stop().await;
}

#[tokio::test]
async fn source_idle_and_header_timeouts_release_connections() {
    let mut server = Server::with_timeouts(Duration::from_millis(100)).await;
    let mut slow = TcpStream::connect(server.address).await.unwrap();
    slow.write_all(b"SOURCE ").await.unwrap();
    assert!(read_header(&mut slow).await.starts_with("HTTP/1.0 408"));
    let _source = server.source("SOURCE", "").await;
    server
        .wait_for(|s| s.status == InputStatus::Disconnected)
        .await;
    server.stop().await;
}

#[tokio::test]
async fn rejects_oversized_headers() {
    let mut server = Server::start().await;
    let mut socket = TcpStream::connect(server.address).await.unwrap();
    let request = format!(
        "GET / HTTP/1.0\r\nX-Large: {}\r\n\r\n",
        "a".repeat(17 * 1024)
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    assert!(read_header(&mut socket).await.starts_with("HTTP/1.0 400"));
    server.stop().await;
}

#[tokio::test]
async fn refuses_non_loopback_listener() {
    let mut config = ReceiverConfig::new(PASSWORD).unwrap();
    config.address = ([0, 0, 0, 0], 0).into();
    assert!(Receiver::bind(config).await.is_err());
    assert!(ReceiverConfig::new("").is_err());
}
