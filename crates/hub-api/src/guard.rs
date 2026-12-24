//! Keeps other websites out. Reading the hub needs no token, so a page
//! open in a browser on the home network must not be able to do it:
//!
//! - Its own requests are "cross-origin" and the browser hides the
//!   answers, except for WebSockets, where the server has to look at
//!   `Origin` itself ([`same_origin`]).
//! - It can point its own domain at the hub's address ("DNS rebinding")
//!   and so become the same origin. The browser then still sends that
//!   domain as `Host`, which [`check_host`] refuses.
//!
//! It also tells who comes through Tailscale from who does not
//! ([`Access`]): the home network may look, but not use the token.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::header::{HOST, ORIGIN};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hub_core::config::ControlFrom;
use tracing::debug;

use crate::{ApiError, AppState};

/// Names nobody can make point at the hub from outside: they do not exist
/// in public DNS, or (Tailscale's) only ever point at tailnet machines.
const PRIVATE_SUFFIXES: [&str; 6] = [
    ".localhost",
    ".local",
    ".lan",
    ".internal",
    ".home.arpa",
    ".ts.net",
];

/// The host of `host[:port]`, IPv6 addresses without their brackets.
fn host_of(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or_default();
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

fn is_listed(host: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|name| name.eq_ignore_ascii_case(host))
}

/// Whether a request for `authority` (a `Host` header) is meant for this
/// hub. An address or a name without a dot cannot belong to a website.
fn is_ours(authority: &str, allowed: &[String]) -> bool {
    let host = host_of(authority).to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    !host.is_empty()
        && (host.parse::<Ipv4Addr>().is_ok()
            || host.parse::<Ipv6Addr>().is_ok()
            || !host.contains('.')
            || PRIVATE_SUFFIXES.iter().any(|name| host.ends_with(name))
            || is_listed(host, allowed))
}

/// Refuses requests that name a host the hub does not go by. A request
/// without `Host` passes: no browser leaves it out.
pub async fn check_host(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let host = request.headers().get(HOST);
    let ours = host.is_none_or(|host| {
        host.to_str()
            .is_ok_and(|host| is_ours(host, &app.allowed_hosts))
    });
    if ours {
        return next.run(request).await;
    }
    debug!(?host, "request for an unknown host name refused");
    ApiError::Command(
        StatusCode::FORBIDDEN,
        "unknown_host",
        "the hub does not know this host name; add it to allowed_hosts in the [api] section".into(),
    )
    .into_response()
}

/// Whether a WebSocket is opened by the hub's own dashboard, or by
/// something that is no browser and sends no `Origin`.
pub fn same_origin(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    let Some((_, authority)) = origin.to_str().ok().and_then(|o| o.split_once("://")) else {
        // `null`, or nothing a browser sends.
        return false;
    };
    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    host.is_some_and(|host| host.eq_ignore_ascii_case(authority))
        // A proxy in front of the hub may put its own name into `Host`.
        || is_listed(host_of(authority), allowed)
}

/// Whether the API token is accepted from where a request comes from.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub control: bool,
}

impl FromRequestParts<AppState> for Access {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        app: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        let control = match app.control_from {
            ControlFrom::Anywhere => true,
            // An unknown sender is a stranger.
            ControlFrom::Tailscale => {
                peer.is_some_and(|ConnectInfo(peer)| through_tailscale(peer.ip(), &parts.headers))
            }
        };
        Ok(Self { control })
    }
}

/// `tailscale serve` runs on the hub's machine and passes requests on from
/// there, so they arrive from the machine itself; nobody on the network can
/// send from that address. It puts the real sender into `X-Forwarded-For`,
/// replacing what the sender wrote there. So this also refuses what Funnel
/// lets in from the internet and what another proxy on the machine lets in
/// from the home network. Without that header it is a program on the hub's
/// machine.
fn through_tailscale(peer: IpAddr, headers: &HeaderMap) -> bool {
    peer.to_canonical().is_loopback()
        && !headers.contains_key("tailscale-funnel-request")
        && headers.get_all("x-forwarded-for").iter().all(|value| {
            value.to_str().is_ok_and(|senders| {
                senders
                    .split(',')
                    .all(|sender| sender.trim().parse().is_ok_and(is_tailnet))
            })
        })
}

/// The addresses Tailscale gives to machines: 100.64.0.0/10 and
/// fd7a:115c:a1e0::/48. The hub's own machine counts too.
fn is_tailnet(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback()
        || match address {
            IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
            IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tailscale_and_the_machine_itself_may_control() {
        let check = |peer: &str, headers: &[(&'static str, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.append(*name, value.parse().unwrap());
            }
            through_tailscale(peer.parse().unwrap(), &map)
        };
        const FROM: &str = "x-forwarded-for";
        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(check(peer, &[]), "{peer}");
            assert!(check(peer, &[(FROM, "100.64.0.1")]), "{peer}");
        }
        assert!(check("127.0.0.1", &[(FROM, "100.127.255.254")]));
        assert!(check("127.0.0.1", &[(FROM, "fd7a:115c:a1e0::53")]));

        // The home network, whatever it claims.
        for peer in ["192.168.1.9", "::ffff:192.168.1.9", "fe80::1", "100.64.0.1"] {
            assert!(!check(peer, &[]), "{peer}");
            assert!(!check(peer, &[(FROM, "100.64.0.1")]), "{peer}");
        }
        // Another proxy on the machine.
        for sender in [
            "192.168.1.9",
            "100.63.0.1",
            "100.128.0.1",
            "fd7a:115c:a1e1::1",
            "100.64.0.1, 192.168.1.9",
            "192.168.1.9, 100.64.0.1",
            "unknown",
            "",
        ] {
            assert!(!check("127.0.0.1", &[(FROM, sender)]), "{sender}");
        }
        assert!(!check(
            "127.0.0.1",
            &[(FROM, "100.64.0.1"), (FROM, "192.168.1.9")]
        ));
        // From the internet.
        assert!(!check("127.0.0.1", &[("tailscale-funnel-request", "?1")]));
    }

    #[test]
    fn addresses_and_private_names_are_ours() {
        for host in [
            "192.168.1.5:8080",
            "127.0.0.1",
            "[::1]:8080",
            "[fd00::1]",
            "localhost:8080",
            "pi",
            "pi:8080",
            "Pi.Local:8080",
            "pi.local.",
            "pi.my-tailnet.ts.net",
        ] {
            assert!(is_ours(host, &[]), "{host}");
        }
    }

    #[test]
    fn public_names_are_ours_only_when_listed() {
        for host in [
            "evil.example",
            "evil.example:8080",
            "192.168.1.5.evil.example",
            "pi.local.evil.example",
            "ts.net.evil.example",
            "evilts.net",
            "[evil.example]",
            "",
            ":8080",
        ] {
            assert!(!is_ours(host, &["hub.example".into()]), "{host}");
        }
        assert!(is_ours("Hub.example:443", &["hub.example".into()]));
        assert!(!is_ours("x.hub.example", &["hub.example".into()]));
    }

    #[test]
    fn origin_must_match_the_host() {
        let check = |origin: Option<&str>, host: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(HOST, host.parse().unwrap());
            if let Some(origin) = origin {
                headers.insert(ORIGIN, origin.parse().unwrap());
            }
            same_origin(&headers, &["hub.example".into()])
        };
        assert!(check(None, "pi:8080"));
        assert!(check(Some("http://pi:8080"), "pi:8080"));
        assert!(check(Some("https://pi.x.ts.net"), "pi.x.ts.net"));
        assert!(check(Some("https://hub.example"), "127.0.0.1:8080"));
        assert!(!check(Some("https://evil.example"), "pi:8080"));
        assert!(!check(Some("http://pi:9000"), "pi:8080"), "another port");
        assert!(!check(Some("null"), "pi:8080"));
    }
}
