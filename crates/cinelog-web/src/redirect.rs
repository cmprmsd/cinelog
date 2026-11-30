//! Plain HTTP on the HTTPS port: instead of a TLS alert it cannot read, a client that
//! speaks HTTP gets a `307` to the same path over https. Host and port are the request's
//! when the Host allowlist accepts it (port forwards keep working), else the server URL's
//! host and the port the client connected to. Other bytes that are not a TLS handshake
//! close the connection.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use axum_server::accept::Accept;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::hosts::{self, HostAllowlist};
use crate::server::bracket_v6;

/// First byte of a TLS record that carries a handshake message (the ClientHello).
const TLS_HANDSHAKE: u8 = 0x16;
/// From the connection to the end of a plain request head, or to the first TLS byte.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 8 * 1024;
/// After the answer, the rest of the request (a body) is read and dropped for this long,
/// so that closing does not reset the connection before the client has read the answer.
const LINGER: Duration = Duration::from_secs(1);
const LINGER_BYTES: usize = 64 * 1024;

/// The inner acceptor of the TLS acceptor: passes TLS on, answers plain HTTP itself.
#[derive(Debug, Clone)]
pub struct HttpsRedirect {
    hosts: HostAllowlist,
    /// Host of the server's URL (IPv6 in brackets).
    url_host: String,
}

impl HttpsRedirect {
    pub fn new(hosts: HostAllowlist, url_host: String) -> Self {
        Self { hosts, url_host }
    }

    async fn answer(&self, mut stream: TcpStream, deadline: Instant) {
        let Ok(Some(req)) = tokio::time::timeout_at(deadline, read_request(&mut stream)).await else {
            return;
        };
        let local_port = stream.local_addr().map_or(0, |a| a.port());
        let location = self.location(&req, local_port);
        if stream
            .write_all(response(&location, req.head).as_bytes())
            .await
            .is_err()
        {
            return;
        }
        let _ = stream.shutdown().await;
        let _ = tokio::time::timeout(LINGER, drain(&mut stream)).await;
    }

    fn location(&self, req: &PlainRequest, local_port: u16) -> String {
        let allowed = req
            .host
            .as_deref()
            .and_then(|a| Some((a, hosts::host_of_authority(a)?)))
            .filter(|(_, h)| self.hosts.allows(h));
        let (host, port) = match allowed {
            Some((authority, h)) => (bracket_v6(&h), port_of(authority).unwrap_or(local_port)),
            None => (self.url_host.clone(), local_port),
        };
        format!("https://{host}:{port}{}", path_of(&req.target))
    }
}

/// The port of an authority (`box:1`, `[::1]:1`), if it names one.
fn port_of(authority: &str) -> Option<u16> {
    let tail = authority.rsplit_once(']').map_or(authority, |(_, t)| t);
    tail.rsplit_once(':')?.1.parse().ok()
}

async fn drain(stream: &mut TcpStream) {
    let mut sink = [0u8; 4096];
    let mut left = LINGER_BYTES;
    while left > 0 {
        match stream.read(&mut sink).await {
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n),
        }
    }
}

impl<S: Send + 'static> Accept<TcpStream, S> for HttpsRedirect {
    type Stream = TcpStream;
    type Service = S;
    type Future = Pin<Box<dyn Future<Output = io::Result<(TcpStream, S)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let this = self.clone();
        Box::pin(async move {
            let deadline = Instant::now() + READ_TIMEOUT;
            let mut first = [0u8; 1];
            match tokio::time::timeout_at(deadline, stream.peek(&mut first)).await {
                Ok(Ok(1)) if first[0] == TLS_HANDSHAKE => return Ok((stream, service)),
                Ok(Ok(1)) => {}
                Ok(Ok(_)) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(io::ErrorKind::TimedOut.into()),
            }
            this.answer(stream, deadline).await;
            Err(io::Error::other("plain HTTP on the HTTPS port"))
        })
    }
}

struct PlainRequest {
    target: String,
    host: Option<String>,
    head: bool,
}

/// The request line and Host of a plain HTTP request; `None` when the connection ends
/// first, the head exceeds [`MAX_HEAD`] or it is not HTTP.
async fn read_request(stream: &mut TcpStream) -> Option<PlainRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while buf.len() < MAX_HEAD {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(_)) => {
                let host = req
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("host"))
                    .and_then(|h| std::str::from_utf8(h.value).ok())
                    .map(|h| h.trim().to_owned());
                return Some(PlainRequest {
                    target: req.path?.to_owned(),
                    host,
                    head: req.method == Some("HEAD"),
                });
            }
            Ok(httparse::Status::Partial) => {}
            Err(_) => return None,
        }
    }
    None
}

/// The path and query of a request target (origin or absolute form); `/` for anything else.
fn path_of(target: &str) -> &str {
    let path = if target.starts_with('/') {
        Some(target)
    } else {
        target
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
    };
    path.filter(|p| p.is_ascii()).unwrap_or("/")
}

// Temporary: browsers cache a permanent redirect, and another service may take this port later.
fn response(location: &str, head: bool) -> String {
    let body = format!("This server speaks HTTPS only: {location}\n");
    format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        if head { "" } else { body.as_str() }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    use crate::state::WebContext;

    fn exchange(port: u16, request: &[u8]) -> String {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(request).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn targets() {
        assert_eq!(path_of("/s/x?cmd=2"), "/s/x?cmd=2");
        assert_eq!(path_of("http://box:1/a/b?c"), "/a/b?c");
        assert_eq!(path_of("http://box:1"), "/");
        assert_eq!(path_of("*"), "/");
        assert_eq!(path_of("/caf\u{e9}"), "/");
        assert_eq!(port_of("box:8443"), Some(8443));
        assert_eq!(port_of("[::1]:8443"), Some(8443));
        for none in ["box", "[::1]", "box:", "box:x"] {
            assert_eq!(port_of(none), None, "{none}");
        }
    }

    #[test]
    fn plain_http_gets_a_redirect_to_https() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = WebContext::for_tests(dir.path());
        ctx.config.server.bind = vec!["127.0.0.1:0".into()];
        let server = crate::server::spawn(ctx).unwrap();
        let port = server.info().port;
        assert_eq!(
            server.info().url,
            format!("https://127.0.0.1:{port}"),
            "the only address served"
        );

        let r = exchange(
            port,
            format!("GET /s/x?cmd=2 HTTP/1.1\r\nHost: LocalHost:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"), "{r}");
        let location = format!("https://localhost:{port}/s/x?cmd=2");
        assert!(r.contains(&format!("\r\nLocation: {location}\r\n")), "{r}");
        assert!(
            r.ends_with(&format!("\r\n\r\nThis server speaks HTTPS only: {location}\n")),
            "{r}"
        );

        // A host outside the allowlist, or none, gets the server's own host.
        for req in [
            "GET /x HTTP/1.1\r\nHost: evil.example\r\n\r\n",
            "GET http://evil.example/x HTTP/1.0\r\n\r\n",
        ] {
            let r = exchange(port, req.as_bytes());
            assert!(
                r.contains(&format!("\r\nLocation: https://127.0.0.1:{port}/x\r\n")),
                "{r}"
            );
        }
        let r = exchange(port, b"HEAD / HTTP/1.1\r\nHost: [::1]\r\n\r\n");
        assert!(r.contains(&format!("\r\nLocation: https://[::1]:{port}/\r\n")), "{r}");
        assert!(r.ends_with("\r\n\r\n"), "HEAD has no body: {r}");
        // Through a port forward (ssh -L 8443:…, docker -p): the port the client used.
        let r = exchange(port, b"GET /a HTTP/1.1\r\nHost: localhost:8443\r\n\r\n");
        assert!(r.contains("\r\nLocation: https://localhost:8443/a\r\n"), "{r}");

        // A body the redirect never reads must not reset the connection before the answer.
        let mut post = b"POST /api/login HTTP/1.1\r\nHost: localhost\r\nContent-Length: 30000\r\n\r\n".to_vec();
        post.resize(post.len() + 30_000, b'x');
        let r = exchange(port, &post);
        assert!(r.starts_with("HTTP/1.1 307 "), "{r}");

        assert_eq!(exchange(port, b"\x01\x02 not http\r\n\r\n"), "");
        let mut big = b"GET / HTTP/1.1\r\nX: ".to_vec();
        big.resize(MAX_HEAD + 100, b'a');
        assert_eq!(exchange(port, &big), "", "an endless head is dropped");
        server.shutdown();
    }
}
