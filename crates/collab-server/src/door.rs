//! The plain-HTTP half in front of the upgrade: `/healthz`, `/metrics`, refusals.
//!
//! Nothing here knows the relay. The listener reads one request head from a settled socket (the
//! adapter's [`TcpWebSocket::read_handshake`](photocraft_collab_adapter::TcpWebSocket::read_handshake)),
//! decides whether it is a health probe, a metrics scrape or a WebSocket upgrade, and writes an
//! answer for the first two. A health probe never needs a ticket, so a load balancer can check the
//! room without holding a secret; a refusal names a fixed reason and never repeats the request
//! target, because that is where the ticket travels.

use std::io::Write;
use std::net::TcpStream;

/// What one request head asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// `GET /healthz`: liveness of the listener.
    Health,
    /// `GET /metrics`: the counters the door and the connections keep.
    Metrics,
    /// An RFC 6455 upgrade; the target carries the cabinet's ticket.
    Upgrade { target: &'a str },
    /// A request this listener does not serve.
    Other,
}

/// Classify a head already read.
pub fn route(head: &str) -> Route<'_> {
    let line = head.split("\r\n").next().unwrap_or_default();
    let mut parts = line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else { return Route::Other };
    match target.split('?').next().unwrap_or_default() {
        "/healthz" => return Route::Health,
        "/metrics" => return Route::Metrics,
        _ => {}
    }
    if header_value(head, "upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")) { Route::Upgrade { target } } else { Route::Other }
}

/// One header's value, case-insensitively.
fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().filter_map(|line| line.split_once(':')).find(|(field, _)| field.eq_ignore_ascii_case(name)).map(|(_, value)| value.trim())
}

/// Answer a request this listener does not upgrade, then let the socket drop.
///
/// The body is a fixed string the caller chose: no request target, no ticket, no document.
pub fn answer(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::{Route, header_value, route};

    #[test]
    fn the_route_separates_the_probes_from_the_upgrade() {
        assert_eq!(route("GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n"), Route::Health);
        assert_eq!(route("GET /metrics?x=1 HTTP/1.1\r\nHost: x\r\n\r\n"), Route::Metrics);
        match route("GET /session?peer=a&ticket=b HTTP/1.1\r\nUpgrade: websocket\r\n\r\n") {
            Route::Upgrade { target } => assert_eq!(target, "/session?peer=a&ticket=b"),
            other => panic!("an upgrade routed as {other:?}"),
        }
        assert_eq!(route("GET / HTTP/1.1\r\nHost: x\r\n\r\n"), Route::Other);
        assert_eq!(route("POST /session HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"), Route::Other);
        assert_eq!(route("garbage"), Route::Other);
    }

    #[test]
    fn headers_are_matched_case_insensitively() {
        let head = "GET / HTTP/1.1\r\nupgrade: WebSocket\r\nSec-WebSocket-Key: abc\r\n\r\n";
        assert_eq!(header_value(head, "Upgrade"), Some("WebSocket"));
        assert_eq!(header_value(head, "sec-websocket-key"), Some("abc"));
        assert_eq!(header_value(head, "missing"), None);
    }
}
