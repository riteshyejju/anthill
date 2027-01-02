use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anthill_core::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const FORBIDDEN_RESPONSE: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 27\r\nConnection: close\r\n\r\nBlocked by anthill egress\r\n";

/// Normalize a host (optionally with `:port` or `[ipv6]:port`) for allowlist matching.
fn normalize_host(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }

    let without_port = if let Some(rest) = s.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let inner = &rest[..end];
            let after = &rest[end + 1..];
            if after.is_empty() || after.starts_with(':') {
                inner
            } else {
                s
            }
        } else {
            s
        }
    } else if let Some((h, p)) = s.split_once(':') {
        if !p.contains(':') && p.trim_end_matches('.').bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            s
        }
    } else {
        s
    };

    without_port
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Normalize an allowlist pattern entry.
fn normalize_pattern(raw: &str) -> String {
    let s = raw.trim();
    let s = s
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(s);
    s.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Check whether `host` matches any exact hostname or `*.domain` pattern in `allowlist`.
pub fn is_host_allowed(host: &str, allowlist: &[String]) -> bool {
    let host = normalize_host(host);
    if host.is_empty() || allowlist.is_empty() {
        return false;
    }

    for entry in allowlist {
        let pattern = normalize_pattern(entry);
        if pattern.is_empty() {
            continue;
        }
        if let Some(suffix) = pattern.strip_prefix("*.") {
            if suffix.is_empty() {
                continue;
            }
            if host.len() > suffix.len() + 1 && host.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if host == pattern {
            return true;
        }
    }

    false
}

/// Domain-allowlist HTTP and HTTPS `CONNECT` forward proxy for sandboxed chambers.
pub struct AllowlistProxy;

/// Active proxy listener with graceful shutdown handle.
pub struct RunningProxy {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RunningProxy {
    /// Returns the local socket address the proxy is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Gracefully stop the proxy accept loop and await task completion.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

impl AllowlistProxy {
    /// Bind and start the allowlist forward proxy on `bind_addr`.
    pub async fn start(bind_addr: SocketAddr, allowlist: Vec<String>) -> Result<RunningProxy> {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let allowlist = Arc::new(allowlist);

        let task = tokio::spawn(async move {
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _peer)) => {
                                let allowlist = Arc::clone(&allowlist);
                                tokio::spawn(async move {
                                    handle_connection(stream, &allowlist).await;
                                });
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(RunningProxy {
            local_addr,
            shutdown_tx,
            task,
        })
    }
}

enum HeaderReadError {
    TooLarge,
    Timeout,
    ClosedOrIo,
}

async fn read_http_head(
    client: &mut TcpStream,
) -> std::result::Result<(Vec<u8>, usize), HeaderReadError> {
    let fut = async {
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 4096];
        loop {
            let n = client
                .read(&mut chunk)
                .await
                .map_err(|_| HeaderReadError::ClosedOrIo)?;
            if n == 0 {
                return Err(HeaderReadError::ClosedOrIo);
            }
            let search_start = buf.len().saturating_sub(3);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(rel_pos) = buf[search_start..]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
            {
                let header_end_excl = search_start + rel_pos;
                if header_end_excl > MAX_HEADER_BYTES {
                    return Err(HeaderReadError::TooLarge);
                }
                return Ok((buf, header_end_excl));
            }
            if buf.len() > MAX_HEADER_BYTES {
                return Err(HeaderReadError::TooLarge);
            }
        }
    };

    match tokio::time::timeout(HEADER_READ_TIMEOUT, fut).await {
        Ok(res) => res,
        Err(_) => Err(HeaderReadError::Timeout),
    }
}

async fn write_error_response(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn parse_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }

    if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket.find(']')?;
        let host = &after_bracket[..end];
        if host.is_empty() {
            return None;
        }
        let rest = &after_bracket[end + 1..];
        let port = if rest.is_empty() {
            default_port
        } else {
            let p = rest.strip_prefix(':')?;
            p.parse::<u16>().ok()?
        };
        return Some((host.to_string(), port));
    }

    if let Some((h, p)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Some((authority.to_string(), default_port));
        }
        if h.is_empty() {
            return None;
        }
        let port = p.parse::<u16>().ok()?;
        Some((h.to_string(), port))
    } else {
        Some((authority.to_string(), default_port))
    }
}

fn parse_http_proxy_target(target: &str) -> Option<(String, u16, String)> {
    if target.len() < 7 || !target[..7].eq_ignore_ascii_case("http://") {
        return None;
    }
    let rest = &target[7..];
    let (authority_raw, origin_path) = match rest.find(['/', '?']) {
        Some(idx) if rest.as_bytes()[idx] == b'/' => (&rest[..idx], rest[idx..].to_string()),
        Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
        None => (rest, "/".to_string()),
    };
    let authority = authority_raw
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority_raw);
    let (host, port) = parse_authority(authority, 80)?;
    Some((host, port, origin_path))
}

async fn handle_connection(mut client: TcpStream, allowlist: &[String]) {
    let (buf, header_end_excl) = match read_http_head(&mut client).await {
        Ok(res) => res,
        Err(HeaderReadError::TooLarge) => {
            write_error_response(
                &mut client,
                "431 Request Header Fields Too Large",
                "Request Header Fields Too Large",
            )
            .await;
            return;
        }
        Err(HeaderReadError::Timeout) => {
            write_error_response(&mut client, "408 Request Timeout", "Request Timeout").await;
            return;
        }
        Err(HeaderReadError::ClosedOrIo) => return,
    };

    let Ok(header_str) = std::str::from_utf8(&buf[..header_end_excl]) else {
        write_error_response(&mut client, "400 Bad Request", "Bad Request").await;
        return;
    };
    let buffered_body = &buf[header_end_excl + 4..];

    let (request_line, rest_headers) = match header_str.split_once("\r\n") {
        Some((first, rest)) => (first, rest),
        None => (header_str, ""),
    };

    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        write_error_response(&mut client, "400 Bad Request", "Bad Request").await;
        return;
    };
    if !version.starts_with("HTTP/1.") {
        write_error_response(&mut client, "400 Bad Request", "Bad Request").await;
        return;
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = parse_authority(target, 443) else {
            write_error_response(&mut client, "400 Bad Request", "Bad Request").await;
            return;
        };

        if !is_host_allowed(&host, allowlist) {
            let _ = client.write_all(FORBIDDEN_RESPONSE).await;
            let _ = client.shutdown().await;
            return;
        }

        let mut upstream = match TcpStream::connect((host.as_str(), port)).await {
            Ok(s) => s,
            Err(_) => {
                write_error_response(&mut client, "502 Bad Gateway", "Bad Gateway").await;
                return;
            }
        };

        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        if !buffered_body.is_empty() && upstream.write_all(buffered_body).await.is_err() {
            return;
        }

        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return;
    }

    let Some((host, port, origin_path)) = parse_http_proxy_target(target) else {
        write_error_response(&mut client, "400 Bad Request", "Bad Request").await;
        return;
    };

    if !is_host_allowed(&host, allowlist) {
        let _ = client.write_all(FORBIDDEN_RESPONSE).await;
        let _ = client.shutdown().await;
        return;
    }

    let mut upstream = match TcpStream::connect((host.as_str(), port)).await {
        Ok(s) => s,
        Err(_) => {
            write_error_response(&mut client, "502 Bad Gateway", "Bad Gateway").await;
            return;
        }
    };

    let mut req_head = format!("{method} {origin_path} {version}\r\n");
    if !rest_headers.is_empty() {
        req_head.push_str(rest_headers);
        req_head.push_str("\r\n");
    }
    req_head.push_str("\r\n");

    if upstream.write_all(req_head.as_bytes()).await.is_err() {
        return;
    }
    if !buffered_body.is_empty() && upstream.write_all(buffered_body).await.is_err() {
        return;
    }

    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_exact_and_normalization_edge_cases() {
        let allowlist = vec!["api.github.com".to_string(), "Example.COM.".to_string()];

        assert!(is_host_allowed("api.github.com", &allowlist));
        assert!(is_host_allowed("  API.GITHUB.COM.:443  ", &allowlist));
        assert!(is_host_allowed("example.com:80", &allowlist));
        assert!(is_host_allowed("example.com.", &allowlist));

        assert!(!is_host_allowed("sub.api.github.com", &allowlist));
        assert!(!is_host_allowed("evilgithub.com", &allowlist));
        assert!(!is_host_allowed("", &allowlist));
        assert!(!is_host_allowed("   ", &allowlist));
        assert!(!is_host_allowed(":443", &allowlist));
        assert!(!is_host_allowed("api.github.com", &[]));
    }

    #[test]
    fn allowlist_wildcard_subdomain_edge_cases() {
        let allowlist = vec!["*.openai.com".to_string(), " *.anthropic.com. ".to_string()];

        assert!(is_host_allowed("api.openai.com", &allowlist));
        assert!(is_host_allowed("v1.api.openai.com:443", &allowlist));
        assert!(is_host_allowed("API.ANTHROPIC.COM.", &allowlist));

        // Wildcard must NOT match bare suffix or evilsuffix or leading-dot suffix.
        assert!(!is_host_allowed("openai.com", &allowlist));
        assert!(!is_host_allowed("evilopenai.com", &allowlist));
        assert!(!is_host_allowed(".openai.com", &allowlist));
        assert!(!is_host_allowed("anthropic.com", &allowlist));

        // Degenerate patterns must not match.
        assert!(!is_host_allowed(
            "anything.com",
            &["*.".to_string(), "".to_string()]
        ));
    }

    #[test]
    fn allowlist_ipv6_and_port_stripping() {
        let allowlist = vec!["::1".to_string(), "[2001:db8::1]".to_string()];
        assert!(is_host_allowed("[::1]:8080", &allowlist));
        assert!(is_host_allowed("[::1]", &allowlist));
        assert!(is_host_allowed("::1", &allowlist));
        assert!(is_host_allowed("[2001:db8::1]:443", &allowlist));
        assert!(!is_host_allowed("[::2]:8080", &allowlist));
    }

    async fn spawn_mock_http_server() -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("PING ") {
                        let _ = sock.write_all(b"PONG\n").await;
                    } else {
                        let body = format!("UPSTREAM:{first_line}");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn proxy_allows_and_blocks_connect_and_http_get() {
        let (mock_addr, mock_task) = spawn_mock_http_server().await;
        let proxy = AllowlistProxy::start(
            "127.0.0.1:0".parse().unwrap(),
            vec!["127.0.0.1".to_string()],
        )
        .await
        .unwrap();
        let proxy_addr = proxy.local_addr();

        // 1. Allowed CONNECT
        {
            let mut client = TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!("CONNECT {mock_addr} HTTP/1.1\r\nHost: {mock_addr}\r\n\r\n");
            client.write_all(req.as_bytes()).await.unwrap();

            let mut buf = vec![0u8; 1024];
            let n = client.read(&mut buf).await.unwrap();
            let resp = String::from_utf8_lossy(&buf[..n]);
            assert!(
                resp.starts_with("HTTP/1.1 200 Connection Established\r\n\r\n"),
                "unexpected CONNECT response: {resp:?}"
            );

            client
                .write_all(b"PING /tunnel HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            let mut tunnel_out = Vec::new();
            client.read_to_end(&mut tunnel_out).await.unwrap();
            assert_eq!(String::from_utf8_lossy(&tunnel_out), "PONG\n");
        }

        // 2. Blocked CONNECT (403)
        {
            let mut client = TcpStream::connect(proxy_addr).await.unwrap();
            client
                .write_all(b"CONNECT blocked.example.com:443 HTTP/1.1\r\nHost: blocked.example.com:443\r\n\r\n")
                .await
                .unwrap();
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let resp_str = String::from_utf8_lossy(&resp);
            assert!(
                resp_str.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "unexpected blocked CONNECT response: {resp_str:?}"
            );
            assert!(resp_str.contains("Blocked by anthill egress"));
        }

        // 3. Allowed HTTP GET
        {
            let mut client = TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!(
                "GET http://{mock_addr}/v1/test?x=1 HTTP/1.1\r\nHost: {mock_addr}\r\nConnection: close\r\n\r\n"
            );
            client.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let resp_str = String::from_utf8_lossy(&resp);
            assert!(
                resp_str.starts_with("HTTP/1.1 200 OK\r\n"),
                "unexpected HTTP GET response: {resp_str:?}"
            );
            assert!(
                resp_str.contains("UPSTREAM:GET /v1/test?x=1 HTTP/1.1"),
                "rewritten request line missing in: {resp_str:?}"
            );
        }

        // 4. Blocked HTTP GET (403)
        {
            let mut client = TcpStream::connect(proxy_addr).await.unwrap();
            client
                .write_all(b"GET http://blocked.example.com/secret HTTP/1.1\r\nHost: blocked.example.com\r\n\r\n")
                .await
                .unwrap();
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let resp_str = String::from_utf8_lossy(&resp);
            assert!(
                resp_str.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "unexpected blocked HTTP GET response: {resp_str:?}"
            );
            assert!(resp_str.contains("Blocked by anthill egress"));
        }

        proxy.shutdown().await;
        mock_task.abort();
    }
}
