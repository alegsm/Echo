//! The only way a live session reaches a provider: TLS to a compiled-in host name, straight
//! over TCP. It reads no proxy setting, follows no redirect and connects once.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::StatusCode;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::rustls::{
    self, crypto::ring, pki_types::ServerName, ClientConfig, RootCertStore,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::{
    self, client::IntoClientRequest, error::ProtocolError, http::Uri, protocol::WebSocketConfig,
};
use tokio_tungstenite::WebSocketStream;

use crate::providers::{status_error, ProviderErrorCode};

/// Covers the name lookup, TCP, TLS and the upgrade itself.
pub(crate) const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// Carries no detail, because the detail can hold a URL, a header or the provider's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransportError {
    Endpoint,
    Connect,
    KeyRefused,
    Upgrade,
    Disconnected,
    Oversized,
    Malformed,
}

impl From<tungstenite::Error> for TransportError {
    /// Reads an error of an open socket.
    fn from(error: tungstenite::Error) -> Self {
        use tungstenite::Error;
        match error {
            Error::Capacity(_) => Self::Oversized,
            Error::Protocol(
                ProtocolError::ResetWithoutClosingHandshake | ProtocolError::SendAfterClosing,
            ) => Self::Disconnected,
            Error::Protocol(_) | Error::Utf8(_) => Self::Malformed,
            _ => Self::Disconnected,
        }
    }
}

pub(crate) struct Endpoint {
    uri: Uri,
    host: String,
    port: u16,
    server: Server,
}

/// Who must be at the other end.
enum Server {
    /// The holder of a certificate for this name.
    Named(ServerName<'static>),
    /// The test itself, in plaintext.
    #[cfg(test)]
    Loopback,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Endpoint(<redacted>)")
    }
}

impl Endpoint {
    pub(crate) fn new(origin: &'static str, path_and_query: &str) -> Result<Self, TransportError> {
        #[cfg(not(test))]
        let endpoint = Self::parse(origin, path_and_query);
        #[cfg(test)]
        let endpoint = Self::parse(origin, path_and_query, true);
        endpoint
    }

    /// `plaintext` also admits `ws` to a literal loopback address. Only a test build has it.
    pub(super) fn parse(
        origin: &str,
        path_and_query: &str,
        #[cfg(test)] plaintext: bool,
    ) -> Result<Self, TransportError> {
        let refused = TransportError::Endpoint;
        let (scheme, authority) = origin.split_once("://").ok_or(refused)?;
        if authority.contains(['/', '?', '#', '@']) || !path_and_query.starts_with('/') {
            return Err(refused);
        }
        let uri: Uri = format!("{origin}{path_and_query}")
            .parse()
            .map_err(|_| refused)?;
        let host = uri.host().ok_or(refused)?.to_owned();
        let (server, default_port) = match scheme {
            "wss" => match ServerName::try_from(host.clone()) {
                Ok(name @ ServerName::DnsName(_)) => (Server::Named(name), 443),
                _ => return Err(refused),
            },
            #[cfg(test)]
            "ws" if plaintext
                && host
                    .parse()
                    .is_ok_and(|ip: std::net::Ipv4Addr| ip.is_loopback()) =>
            {
                (Server::Loopback, 80)
            }
            _ => return Err(refused),
        };
        let port = match uri.port_u16() {
            Some(port) => port,
            // `Uri` keeps a port it cannot read and then answers that there is none.
            None if authority.contains(':') => return Err(refused),
            None => default_port,
        };
        Ok(Self {
            port,
            uri,
            host,
            server,
        })
    }

    #[cfg(test)]
    pub(super) fn destination(&self) -> (&str, u16) {
        (&self.host, self.port)
    }
}

/// The roots `reqwest` compiles in for the HTTP client.
pub(super) fn root_store() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

pub(super) fn tls_connector() -> Result<TlsConnector, rustls::Error> {
    let provider = Arc::new(ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(root_store())
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

pub(crate) trait Connection: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Connection for T {}

pub(crate) type Socket = WebSocketStream<Box<dyn Connection>>;

pub(crate) use verified::Verified;

/// Connects and verifies the server. No credential is involved yet.
pub(crate) async fn connect(endpoint: &Endpoint) -> Result<Verified, TransportError> {
    let failed = TransportError::Connect;
    let stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|_| failed)?;
    stream.set_nodelay(true).map_err(|_| failed)?;
    verified::secure(endpoint, Box::new(stream)).await
}

/// `connect`, but over a connection the test may have opened itself.
#[cfg(test)]
pub(crate) async fn connect_over(
    opened: Option<Box<dyn Connection>>,
    endpoint: &Endpoint,
) -> Result<Verified, TransportError> {
    match opened {
        Some(stream) => verified::secure(endpoint, stream).await,
        None => connect(endpoint).await,
    }
}

/// Keeps the making of a `Verified` connection in one function. `upgrade`, which sends the key,
/// takes nothing else, so no way of connecting can carry the key over a `wss` origin without TLS.
mod verified {
    use super::{tls_connector, Connection, Endpoint, Server, TransportError};

    /// A connection that `secure` has returned.
    pub(crate) struct Verified(Box<dyn Connection>);

    impl Verified {
        pub(super) fn into_connection(self) -> Box<dyn Connection> {
            self.0
        }
    }

    /// Verifies the server at the other end of `stream`. Only a test build has an endpoint
    /// without a server name.
    pub(super) async fn secure(
        endpoint: &Endpoint,
        stream: Box<dyn Connection>,
    ) -> Result<Verified, TransportError> {
        let failed = TransportError::Connect;
        #[cfg(not(test))]
        let Server::Named(name) = &endpoint.server;
        #[cfg(test)]
        let name = match &endpoint.server {
            Server::Named(name) => name,
            Server::Loopback => return Ok(Verified(stream)),
        };
        let connector = tls_connector().map_err(|_| failed)?;
        let stream = connector
            .connect(name.clone(), stream)
            .await
            .map_err(|_| failed)?;
        Ok(Verified(Box::new(stream)))
    }
}

/// The first digit of an HTTP status, all that Echo keeps of an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatusClass(u16);

impl StatusClass {
    fn of(status: StatusCode) -> Option<Self> {
        let class = status.as_u16() / 100;
        (1..=5).contains(&class).then_some(Self(class))
    }
}

impl fmt::Display for StatusClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}xx", self.0)
    }
}

/// Sends the one request that carries the key. `dispatched` runs right before the request may start
/// to leave, and not when it could not be built. Any answer but the upgrade is an error, and
/// `answered` then tells its class.
pub(crate) async fn upgrade(
    endpoint: &Endpoint,
    connection: Verified,
    (name, value): (HeaderName, HeaderValue),
    answered: &mut Option<StatusClass>,
    dispatched: impl FnOnce(),
) -> Result<Socket, TransportError> {
    let connection = connection.into_connection();
    let mut request = (&endpoint.uri)
        .into_client_request()
        .map_err(|_| TransportError::Endpoint)?;
    request.headers_mut().insert(name, value);
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME_BYTES))
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        // Each message leaves at once instead of waiting for a full buffer.
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_MESSAGE_BYTES);
    dispatched();
    match tokio_tungstenite::client_async_with_config(request, connection, Some(config)).await {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::Error::Http(answer)) => {
            *answered = StatusClass::of(answer.status());
            Err(if refuses_key(answer.status()) {
                TransportError::KeyRefused
            } else {
                TransportError::Upgrade
            })
        }
        Err(_) => Err(TransportError::Upgrade),
    }
}

fn refuses_key(status: StatusCode) -> bool {
    status_error(status).code == ProviderErrorCode::CredentialRejected
}
