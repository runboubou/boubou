//! Authenticate before model selection or preparation.
use super::{
    Refusal, Transport,
    websocket::{KEY_PROTOCOL, protocols},
};
use std::borrow::Cow;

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
        && matches("Origin", &format!("https://{address}"), true)
}

pub(super) fn authorize(
    headers: &[httparse::Header<'_>],
    query: &str,
    transport: &Transport,
    key: &str,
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

    if ambiguous
        || headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("Boubou-Runner-Key"))
    {
        return Err(Refusal::AmbiguousCredentials);
    }
    if key_in_url && transport.local.ip().is_loopback() {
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

    Err(Refusal::InvalidKey)
}

#[cfg(test)]
mod tests {
    use super::*;
    use httparse::Header;
    use std::net::SocketAddr;

    #[test]
    fn local_and_lan_connections_need_the_key_over_tls() {
        let here: SocketAddr = "127.0.0.1:2682".parse().unwrap();
        let lan: SocketAddr = "192.168.1.20:2682".parse().unwrap();
        let check = |at: SocketAddr, auth: Option<&'static [u8]>| {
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
                encrypted: true,
            };
            authorize(&headers, "", &transport, "secret")
        };
        for socket in [here, lan] {
            for auth in [
                None,
                Some(&b"Bearer unused"[..]),
                Some(&b"Bearer DUMMY"[..]),
            ] {
                assert_eq!(check(socket, auth), Err(Refusal::InvalidKey));
            }
            let key = Some(&b"Bearer secret"[..]);
            assert_eq!(check(socket, key), Ok(()));
        }
    }

    #[test]
    fn the_windows_listener_requires_one_exact_host_and_at_most_one_matching_origin() {
        let address: SocketAddr = "127.0.0.1:2682".parse().unwrap();
        let transport = Transport {
            peer: address.ip(),
            local: address,
            encrypted: true,
        };
        let host = Header {
            name: "Host",
            value: b"127.0.0.1:2682",
        };
        let origin = Header {
            name: "Origin",
            value: b"https://127.0.0.1:2682",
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
