//! Authenticate before model selection or preparation.
use super::{
    Refusal, Transport,
    websocket::{KEY_PROTOCOL, protocols},
};
use std::{borrow::Cow, net::SocketAddr};

/// Compares without stopping at the first difference.
fn same(given: &str, key: &str) -> bool {
    given.len() == key.len()
        && given
            .bytes()
            .zip(key.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// The Windows listener checks this even with a valid key.
pub(super) fn local_address(headers: &[httparse::Header<'_>], transport: &Transport) -> bool {
    let matches = |name: &str, expected: &str, optional| {
        let mut fields = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
        match fields.next() {
            None => optional,
            Some(field) => field.value == expected.as_bytes() && fields.next().is_none(),
        }
    };
    let address = transport.local;
    transport.peer.is_loopback()
        && address.ip().is_loopback()
        && matches("Host", &address.to_string(), false)
        && matches("Origin", &format!("http://{address}"), true)
}

pub(super) fn authorize(
    headers: &[httparse::Header<'_>],
    query: &str,
    transport: &Transport,
    key: &str,
    require_key: bool,
) -> Result<(), Refusal> {
    // Count even empty or malformed credentials. A valid key cannot excuse a second one.
    let mut authorizations = headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("Authorization"))
        .flat_map(|h| h.value.split(|&byte| byte == b','));
    let offered = protocols(headers).filter_map(|name| name.strip_prefix(KEY_PROTOCOL));
    let mut query_keys = form_urlencoded::parse(query.as_bytes())
        .filter(|(name, _)| name == "key")
        .peekable();
    let key_in_url = query_keys.peek().is_some();
    let mut keys = query_keys
        .map(|(_, value)| value)
        .chain(offered.map(Cow::Borrowed));
    let authorization = authorizations.next();
    let key_value = keys.next();
    let ambiguous = authorizations.next().is_some()
        || keys.next().is_some()
        || authorization.is_some() && key_value.is_some();

    if headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("Boubou-Runner-Key"))
    {
        return Err(Refusal::AmbiguousCredentials);
    }

    let direct = !require_key
        && !ambiguous
        && key_value.is_none()
        && !headers.iter().any(|h| requires_key(h.name));
    let loopback = transport.peer.is_loopback() && transport.local.ip().is_loopback();
    if !loopback && !transport.encrypted {
        return Err(Refusal::TlsRequired);
    }
    if ambiguous {
        return Err(Refusal::AmbiguousCredentials);
    }
    if key_in_url && !transport.encrypted {
        return Err(Refusal::KeyInUrl);
    }
    let bearer = authorization.and_then(|value| {
        let (scheme, token) = str::from_utf8(value).ok()?.split_once(' ')?;
        scheme
            .eq_ignore_ascii_case("Bearer")
            .then(|| token.trim_start_matches(' '))
    });
    if bearer
        .or(key_value.as_deref())
        .is_some_and(|v| same(v, key))
    {
        return Ok(());
    }

    // Only a Bearer header can carry a placeholder. Match the original bytes so a
    // malformed header cannot look like a client that sent nothing.
    if direct
        && matches!(authorization, None | Some(b"Bearer unused"))
        && loopback
        && loopback_host(headers, transport.local.port())
    {
        return Ok(());
    }
    Err(Refusal::InvalidKey)
}

fn requires_key(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "origin"
            | "forwarded"
            | "via"
            | "x-forwarded"
            | "x-real-ip"
            | "x-client-ip"
            | "true-client-ip"
            | "cf-connecting-ip"
    ) || name.starts_with("sec-fetch-")
        || name.starts_with("forwarded-")
        || name.starts_with("x-forwarded-")
        || name.starts_with("proxy-")
}

fn loopback_host(headers: &[httparse::Header<'_>], port: u16) -> bool {
    let mut hosts = headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("Host"));
    let Some(host) = hosts.next().and_then(|h| str::from_utf8(h.value).ok()) else {
        return false;
    };
    hosts.next().is_none()
        && (host.eq_ignore_ascii_case(&format!("localhost:{port}"))
            || host
                .parse::<SocketAddr>()
                .is_ok_and(|addr| addr.ip().is_loopback() && addr.port() == port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use httparse::Header;

    #[test]
    fn a_local_app_needs_two_loopback_addresses_and_one_loopback_host_at_this_port() {
        let here: SocketAddr = "127.0.0.1:2682".parse().unwrap();
        let lan: SocketAddr = "192.168.1.20:2682".parse().unwrap();
        let check = |peer, local, host: &str| {
            let headers = [Header {
                name: "HOST",
                value: host.as_bytes(),
            }];
            let transport = Transport {
                peer,
                local,
                encrypted: false,
            };
            authorize(&headers, "", &transport, "secret", false)
        };
        for host in [
            "127.0.0.1:2682",
            "127.0.0.2:2682",
            "LocalHost:2682",
            "[::1]:2682",
        ] {
            assert_eq!(check(here.ip(), here, host), Ok(()), "{host}");
            assert_eq!(check(here.ip(), lan, host), Err(Refusal::TlsRequired));
            assert_eq!(check(lan.ip(), here, host), Err(Refusal::TlsRequired));
        }
        for host in [
            "localhost",
            "localhost:2683",
            "localhost.test:2682",
            "app@localhost:2682",
            "192.168.1.20:2682",
            "0.0.0.0:2682",
            "127.1:2682",
            "::1:2682",
        ] {
            assert_eq!(
                check(here.ip(), here, host),
                Err(Refusal::InvalidKey),
                "{host}"
            );
        }
        for outside in ["192.0.2.1:2682", "[2001:db8::1]:2682"] {
            let other: SocketAddr = outside.parse().unwrap();
            assert_eq!(
                check(other.ip(), lan, "device:2682"),
                Err(Refusal::TlsRequired)
            );
            assert_eq!(
                check(lan.ip(), other, "device:2682"),
                Err(Refusal::TlsRequired)
            );
        }
    }

    #[test]
    fn browser_and_forwarding_headers_require_a_key_on_both_paths() {
        for local in ["127.0.0.1:2682", "10.0.0.2:2682"] {
            let local: SocketAddr = local.parse().unwrap();
            let check = |name, value| {
                let headers = [
                    Header {
                        name: "Host",
                        value: b"localhost:2682",
                    },
                    Header { name, value },
                ];
                let transport = Transport {
                    peer: local.ip(),
                    local,
                    encrypted: true,
                };
                authorize(&headers, "", &transport, "secret", false)
            };
            for name in [
                "oRiGin",
                "Sec-Fetch-Site",
                "sec-fetch-Mode",
                "Sec-Fetch-User",
                "Forwarded",
                "x-FoRwarDed-For",
                "X-Forwarded-Host",
                "X-Forwarded-Proto",
                "X-Real-IP",
                "Via",
                "True-Client-IP",
                "CF-Connecting-IP",
                "Proxy-Connection",
            ] {
                assert_eq!(check(name, b""), Err(Refusal::InvalidKey), "{name}");
            }
            assert_eq!(
                check("Authorization", b"Bearer \xff"),
                Err(Refusal::InvalidKey)
            );
        }
    }

    #[test]
    fn a_lan_upgrade_needs_the_key_over_tls() {
        let here: SocketAddr = "127.0.0.1:2682".parse().unwrap();
        let lan: SocketAddr = "192.168.1.20:2682".parse().unwrap();
        let check = |at: SocketAddr, auth: Option<&'static [u8]>, encrypted| {
            let mut headers = vec![Header {
                name: "Host",
                value: b"localhost:2682",
            }];
            headers.extend(auth.map(|value| Header {
                name: "Authorization",
                value,
            }));
            let transport = Transport {
                peer: at.ip(),
                local: at,
                encrypted,
            };
            authorize(&headers, "", &transport, "secret", false)
        };
        for auth in [None, Some(&b"Bearer DUMMY"[..])] {
            assert_eq!(check(lan, auth, false), Err(Refusal::TlsRequired));
            assert_eq!(check(lan, auth, true), Err(Refusal::InvalidKey));
        }
        let key = Some(&b"Bearer secret"[..]);
        assert_eq!(check(lan, key, true), Ok(()));
        assert_eq!(check(lan, key, false), Err(Refusal::TlsRequired));
        // Apps on this computer keep their access.
        assert_eq!(check(here, None, false), Ok(()));
        assert_eq!(check(here, Some(b"Bearer unused"), false), Ok(()));
    }

    #[test]
    fn the_windows_listener_requires_one_exact_host_and_at_most_one_matching_origin() {
        let address: SocketAddr = "127.0.0.1:2682".parse().unwrap();
        let transport = Transport {
            peer: address.ip(),
            local: address,
            encrypted: false,
        };
        let host = Header {
            name: "Host",
            value: b"127.0.0.1:2682",
        };
        let origin = Header {
            name: "Origin",
            value: b"http://127.0.0.1:2682",
        };
        for accepted in [&[host][..], &[host, origin]] {
            assert!(local_address(accepted, &transport));
        }
        for denied in [
            &[][..],
            &[origin],
            &[host, host],
            &[host, origin, origin],
            &[Header {
                value: b"localhost:2682",
                ..host
            }],
            &[Header {
                value: b"127.0.0.1:2683",
                ..host
            }],
            &[
                host,
                Header {
                    value: b"https://app.test",
                    ..origin
                },
            ],
            &[
                host,
                Header {
                    value: b"null",
                    ..origin
                },
            ],
        ] {
            assert!(!local_address(denied, &transport));
        }
    }
}
