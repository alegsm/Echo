use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::ServerName;

use super::transport::{self, Endpoint, TransportError};

const PATH: &str = "/fixture?term=nebulosa";

// Keep: the origin decides who receives the key and the microphone audio.
#[test]
fn only_verified_tls_names_are_reachable_and_plaintext_needs_a_test_build_and_loopback() {
    for secure in ["wss://live.invalid", "wss://live.invalid:8443"] {
        for plaintext in [false, true] {
            assert!(Endpoint::parse(secure, PATH, plaintext).is_ok(), "{secure}");
        }
    }
    let loopback = "ws://127.0.0.1:9";
    assert!(Endpoint::parse(loopback, PATH, true).is_ok());
    assert!(Endpoint::new(loopback, PATH).is_ok());
    assert_eq!(
        Endpoint::parse(loopback, PATH, false).unwrap_err(),
        TransportError::Endpoint,
        "a release build must refuse plaintext, even to loopback"
    );
    for (case, refused) in [
        "ws://192.0.2.7:9",
        "ws://10.0.0.7:9",
        "ws://localhost:9",
        "ws://live.invalid:9",
        "wss://127.0.0.1:9",
        "wss://user:secret@live.invalid",
        "wss://live.invalid/path",
        "wss://live.invalid?query",
        // A port that is not one must not turn into the default port.
        "wss://live.invalid:99999",
        "wss://live.invalid:",
        "ws://127.0.0.1:99999",
        "https://live.invalid",
        "http://127.0.0.1:9",
        "live.invalid",
        "",
    ]
    .into_iter()
    .enumerate()
    {
        // One of these holds a password, so a failure names only its place.
        assert_eq!(
            Endpoint::parse(refused, PATH, true).err(),
            Some(TransportError::Endpoint),
            "refused origin {case}"
        );
    }
    for path in ["", ".other.invalid/fixture", "/a b"] {
        assert!(
            Endpoint::parse("wss://live.invalid", path, true).is_err(),
            "{path}"
        );
    }
}

// Keep: tungstenite writes the upgrade request, key header included, at trace, and what the
// provider says when it closes at debug. src/lib.rs asserts the same for every build.
#[test]
fn no_build_can_emit_a_debug_or_trace_record() {
    assert!(log::STATIC_MAX_LEVEL <= log::LevelFilter::Info);
}

/// What a TLS client offers: the cipher suites, then the extensions for key groups, signature
/// algorithms and protocol versions. A different crypto provider or rustls changes them.
fn offer(hello: &[u8]) -> Vec<Vec<u8>> {
    let length = |at: usize| usize::from(u16::from_be_bytes([hello[at], hello[at + 1]]));
    // Record header, handshake header, version and random, then the session ID.
    let mut at = 5 + 4 + 2 + 32;
    at += 1 + usize::from(hello[at]);
    let ciphers = hello[at + 2..at + 2 + length(at)].to_vec();
    at += 2 + length(at);
    at += 1 + usize::from(hello[at]);
    let end = at + 2 + length(at);
    at += 2;
    let mut extensions = std::collections::BTreeMap::new();
    while at < end {
        let body = at + 4;
        extensions.insert(length(at), hello[body..body + length(at + 2)].to_vec());
        at = body + length(at + 2);
    }
    let mut offer = vec![ciphers];
    offer.extend([10, 13, 43].map(|extension| extensions.remove(&extension).unwrap()));
    offer
}

async fn client_hello(listener: &TcpListener) -> Vec<u8> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut hello = Vec::new();
    loop {
        if hello.len() > 5 {
            let record = 5 + usize::from(u16::from_be_bytes([hello[3], hello[4]]));
            if hello.len() >= record {
                return hello;
            }
        }
        stream.readable().await.unwrap();
        let mut part = [0; 4096];
        match stream.try_read(&mut part) {
            Ok(0) => panic!("the client closed before its hello"),
            Ok(read) => hello.extend_from_slice(&part[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("{error}"),
        }
    }
}

// Keep: the live socket must not fall behind the HTTP client's TLS backend or roots.
#[test]
fn the_live_socket_offers_the_same_tls_and_trusts_the_same_roots_as_the_http_client() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (http, live) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("https://{address}");
        let client = crate::providers::http_client().unwrap();
        let request = tokio::spawn(async move { client.get(url).send().await.is_err() });
        let http = client_hello(&listener).await;
        assert!(request.await.unwrap());
        let connection = tokio::spawn(async move {
            let stream = TcpStream::connect(address).await.unwrap();
            let name = ServerName::try_from("live.invalid").unwrap();
            let connector = transport::tls_connector().unwrap();
            connector.connect(name, stream).await.is_err()
        });
        let live = client_hello(&listener).await;
        assert!(connection.await.unwrap());
        (offer(&http), offer(&live))
    });
    assert_eq!(live, http);
    assert_eq!(
        transport::root_store().roots,
        webpki_roots::TLS_SERVER_ROOTS
    );
    let lock = include_str!("../../../Cargo.lock").replace("\r\n", "\n");
    for shared in ["rustls", "tokio-rustls", "ring", "webpki-roots"] {
        let entry = format!("\nname = \"{shared}\"\n");
        assert_eq!(lock.matches(&entry).count(), 1, "{shared}");
    }
}
