use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
};

struct Server {
    listener: TcpListener,
}

impl Server {
    fn new() -> Self {
        Self {
            listener: TcpListener::bind("127.0.0.1:0").unwrap(),
        }
    }

    fn url(&self) -> Url {
        Url::parse(&format!(
            "http://{}/model",
            self.listener.local_addr().unwrap()
        ))
        .unwrap()
    }

    fn client(&self, dir: &TempDir, idle: Duration) -> Client {
        Client::new(
            dir,
            Fixture {
                origin: Some(self.url()),
                idle: Some(idle),
                ..Fixture::default()
            },
        )
    }

    fn accept(&self) -> (TcpStream, String) {
        let listener = self.listener.try_clone().unwrap();
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(listener.accept());
        });
        let (socket, _) = recv.recv_timeout(WAIT).unwrap().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut request = String::new();
        let mut reader = BufReader::new(&socket);
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        (socket, request.to_ascii_lowercase())
    }

    fn reply(&self, text: &str) -> String {
        let (mut socket, request) = self.accept();
        socket.write_all(text.as_bytes()).unwrap();
        request
    }

    fn untouched(&self) {
        self.listener.set_nonblocking(true).unwrap();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn production_url_policy_is_exact() {
    for url in [
        "https://huggingface.co:443/path",
        "https://us.aws.cdn.hf.co/file?x=1",
    ] {
        assert!(transport::allowed(&Url::parse(url).unwrap()));
    }
    for url in [
        "http://huggingface.co/",
        "https://huggingface.co:444/",
        "https://sub.huggingface.co/",
        "https://huggingface.co.invalid/",
        "https://huggingface.co./",
        "https://cdn.hf.co/",
        "https://user@huggingface.co/",
        "https://127.0.0.1/",
    ] {
        assert!(!transport::allowed(&Url::parse(url).unwrap()));
    }
}

#[test]
fn identity_range_and_no_identifying_headers_survive_redirect() {
    let dir = root();
    seed(&dir, b"a");
    let server = Server::new();
    let m = server.client(&dir, WAIT);
    m.start();
    let first = server.reply(
        "HTTP/1.1 302 Found\r\nLocation: /cdn\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let second = server.reply(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-2/3\r\nConnection: close\r\n\r\nbc",
    );
    let events: Vec<_> = std::iter::from_fn(|| Some(m.events.recv_timeout(WAIT).unwrap()))
        .take_while(|event| event.status.state != Phase::Installed)
        .map(|event| (event.status.state, event.status.downloaded_bytes))
        .collect();
    assert!(events.contains(&(Phase::Downloading, 3)));
    assert!(events.contains(&(Phase::Verifying, 3)));
    assert_eq!(m.read().state, Phase::Installed);
    assert!(first.starts_with("get /model "));
    assert!(second.starts_with("get /cdn "));
    for request in [first, second] {
        assert!(request.contains("\r\nrange: bytes=1-\r\n"));
        assert!(request.contains("\r\naccept-encoding: identity\r\n"));
        for name in ["referer:", "authorization:", "cookie:", "user-agent:"] {
            assert!(!request.contains(name));
        }
    }
    assert_eq!(fs::read(installed(&dir)).unwrap(), b"abc");
}

#[test]
fn refuses_foreign_redirect_before_contact_and_caps_same_origin_hops() {
    let dir = root();
    let server = Server::new();
    let other = Server::new();
    let m = server.client(&dir, Duration::from_secs(2));
    m.start();
    server.reply(&format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {}\r\nContent-Length: 0\r\n\r\n",
        other.url()
    ));
    assert_eq!(m.finish().error.unwrap(), Error::Redirect);
    other.untouched();
    m.start();
    for _ in 0..=5 {
        server.reply("HTTP/1.1 302 Found\r\nLocation: /again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    assert_eq!(m.finish().error.unwrap(), Error::Redirect);
    server.untouched();
    assert!(!installed(&dir).exists());
}

#[test]
fn exact_size_without_length_is_required_and_errors_are_sanitized() {
    for (response, expected) in [
        ("200 OK\r\nConnection: close\r\n\r\nab", Error::Incomplete),
        ("200 OK\r\nConnection: close\r\n\r\nabcd", Error::Overflow),
        (
            "503 Unavailable\r\nRetry-After: 0\r\nConnection: close\r\n\r\nprivate detail",
            Error::Http,
        ),
        (
            "200 OK\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\nabc",
            Error::Protocol,
        ),
    ] {
        let dir = root();
        let server = Server::new();
        let m = server.client(&dir, Duration::from_secs(2));
        m.start();
        let request = server.reply(&format!("HTTP/1.1 {response}"));
        assert!(!request.contains("range:"));
        let error = m.finish().error.unwrap();
        assert_eq!(error, expected);
        let printed = format!("{error:?}");
        assert!(!printed.contains("private detail") && !printed.contains("127.0.0.1"));
        server.untouched();
        assert!(!installed(&dir).exists());
    }
}

#[test]
fn broken_connection_has_no_retry_or_url_in_error() {
    let dir = root();
    let server = Server::new();
    let m = server.client(&dir, Duration::from_secs(2));
    m.start();
    drop(server.accept());
    let failure = m.finish().error.unwrap();
    assert_eq!(failure, Error::Network);
    assert!(!format!("{failure:?}").contains("127.0.0.1"));
    server.untouched();
}

#[test]
fn invalid_ranges_and_lengths_preserve_the_prefix() {
    for range in [
        "bytes 0-2/3",
        "bytes 1-1/3",
        "bytes 1-2/4",
        "bytes 1-2/3\r\nContent-Length: 1",
        "bytes 1-2/3\r\nContent-Encoding: br",
    ] {
        let dir = root();
        seed(&dir, b"a");
        let server = Server::new();
        let client = server.client(&dir, WAIT);
        client.start();
        server.reply(&format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: {range}\r\nConnection: close\r\n\r\nbc"
        ));
        assert_eq!(client.finish().error, Some(Error::Protocol));
        assert_eq!(fs::read(part(&dir)).unwrap(), b"a");
        assert!(!installed(&dir).exists());
    }
}

#[test]
fn ignored_range_restarts_and_bad_digest_clears_partial() {
    for body in ["abc", "bad"] {
        let dir = root();
        seed(&dir, b"x");
        let server = Server::new();
        let client = server.client(&dir, WAIT);
        client.start();
        let request = server.reply(&format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{body}"
        ));
        assert!(request.contains("range: bytes=1-"));
        let status = client.finish();
        if body == "abc" {
            assert_eq!(status.state, Phase::Installed);
            assert_eq!(fs::read(installed(&dir)).unwrap(), b"abc");
        } else {
            assert_eq!(status.error, Some(Error::Checksum));
            assert!(!installed(&dir).exists());
        }
        assert!(!part(&dir).exists());
    }
}

#[test]
fn shutdown_preserves_prefix_and_stale_cancel_cannot_stop_new_writer() {
    let dir = root();
    let server = Server::new();
    let (send, ready) = mpsc::channel();
    let client = Client::new(
        &dir,
        Fixture {
            origin: Some(server.url()),
            hook: Some(Box::new(move |stage| {
                if stage == Point::Written {
                    send.send(()).unwrap();
                }
                Ok(())
            })),
            ..Fixture::default()
        },
    );
    let id = client.start();
    let (mut socket, _) = server.accept();
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na")
        .unwrap();
    ready.recv_timeout(WAIT).unwrap();
    assert_eq!(client.read().downloaded_bytes, 1);
    client.manager.shutdown();
    assert_eq!(client.finish().state, Phase::Partial);
    assert_eq!(fs::read(part(&dir)).unwrap(), b"a");
    let next = server.client(&dir, WAIT);
    let next_id = next.start();
    let (_stalled, request) = server.accept();
    assert!(request.contains("range: bytes=1-"));
    assert_eq!(
        next.request(Action::Cancel(id)).unwrap_err(),
        Error::Conflict
    );
    next.request(Action::Cancel(next_id)).unwrap();
    assert_eq!(next.finish().state, Phase::Missing);
    assert!(!part(&dir).exists());
}

#[test]
fn idle_timeout_retains_resumable_bytes() {
    let dir = root();
    seed(&dir, b"a");
    let server = Server::new();
    let client = server.client(&dir, Duration::from_millis(500));
    client.start();
    let (_stalled, _) = server.accept();
    assert_eq!(client.finish().error, Some(Error::Timeout));
    assert_eq!(fs::read(part(&dir)).unwrap(), b"a");
}

#[test]
fn insufficient_space_refuses_before_contact_and_preserves_partial() {
    let dir = root();
    seed(&dir, b"a");
    let server = Server::new();
    let client = Client::new(
        &dir,
        Fixture {
            origin: Some(server.url()),
            disk_full: true,
            ..Fixture::default()
        },
    );
    client.start();
    let status = client.finish();
    assert_eq!(status.state, Phase::Partial);
    assert_eq!(status.error, Some(Error::Space));
    assert_eq!(fs::read(part(&dir)).unwrap(), b"a");
    server.untouched();
}
