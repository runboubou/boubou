//! Decide who may use a validated API route before looking at the model or any saved approval.

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use super::{IpAddr, Robot};
use super::{KEY_PROTOCOL, Refusal, Route, Transport, protocols, same};
use std::borrow::Cow;
use std::net::SocketAddr;

#[derive(Debug, PartialEq)]
pub(super) enum Access {
    /// The client sent the key.
    Key,
    /// A native app on this computer, which may omit the key.
    Keyless,
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    DeviceApproval(Robot),
}

impl Route {
    pub(super) fn access(
        &self,
        headers: &[httparse::Header<'_>],
        query: &str,
        transport: &Transport,
        key: &str,
        require_key: bool,
        _robots: bool,
    ) -> Result<Access, Refusal> {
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

        // Only a direct robot may request approval over plaintext on the LAN.
        // An extra credential, even an empty one, rules out both exceptions.
        let direct = !require_key
            && !ambiguous
            && key_value.is_none()
            && !headers.iter().any(|h| requires_key(h.name));
        // Only someone at the terminal can approve a robot.
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        if direct
            && _robots
            && matches!(self, Self::Realtime)
            && matches!(authorization, None | Some(b"Bearer DUMMY"))
            && let IpAddr::V4(peer) = transport.peer
            && peer.is_private()
            && matches!(transport.local.ip(), IpAddr::V4(ip) if ip.is_private())
        {
            return Ok(Access::DeviceApproval(Robot::realtime(
                peer,
                transport.encrypted,
            )));
        }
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
            return Ok(Access::Key);
        }

        // Only a Bearer header can carry a placeholder. Match the original bytes so a
        // malformed header cannot look like a client that sent nothing.
        if direct
            && matches!(authorization, None | Some(b"Bearer unused"))
            && loopback
            && loopback_host(headers, transport.local.port())
        {
            return Ok(Access::Keyless);
        }
        Err(Refusal::InvalidKey)
    }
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
            Route::Realtime.access(&headers, "", &transport, "secret", false, true)
        };
        for host in [
            "127.0.0.1:2682",
            "127.0.0.2:2682",
            "LocalHost:2682",
            "[::1]:2682",
        ] {
            assert_eq!(check(here.ip(), here, host), Ok(Access::Keyless), "{host}");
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
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        assert_eq!(
            check(lan.ip(), lan, "device:2682"),
            Ok(Access::DeviceApproval(Robot::realtime(
                [192, 168, 1, 20].into(),
                false
            )))
        );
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
                Route::Realtime.access(&headers, "", &transport, "secret", false, true)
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
    fn without_robots_a_lan_realtime_upgrade_needs_the_key_over_tls() {
        let here: SocketAddr = "127.0.0.1:2682".parse().unwrap();
        let lan: SocketAddr = "192.168.1.20:2682".parse().unwrap();
        let check = |at: SocketAddr, auth: Option<&'static [u8]>, encrypted, robots| {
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
            Route::Realtime.access(&headers, "", &transport, "secret", false, robots)
        };
        for auth in [None, Some(&b"Bearer DUMMY"[..])] {
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            assert!(matches!(
                check(lan, auth, true, true),
                Ok(Access::DeviceApproval(_))
            ));
            assert_eq!(check(lan, auth, false, false), Err(Refusal::TlsRequired));
            assert_eq!(check(lan, auth, true, false), Err(Refusal::InvalidKey));
        }
        let key = Some(&b"Bearer secret"[..]);
        assert_eq!(check(lan, key, true, false), Ok(Access::Key));
        assert_eq!(check(lan, key, false, false), Err(Refusal::TlsRequired));
        // Apps on this computer keep their access.
        assert_eq!(check(here, None, false, false), Ok(Access::Keyless));
        assert_eq!(
            check(here, Some(b"Bearer unused"), false, false),
            Ok(Access::Keyless)
        );
    }
}
