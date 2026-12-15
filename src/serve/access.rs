//! Decide who may use a validated API route before looking at the model or any saved approval.

use super::{Refusal, Route, same};
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, PartialEq)]
pub(super) enum Access {
    Granted,
    DeviceApproval,
}

impl Route {
    pub(super) fn access(
        &self,
        headers: &[httparse::Header<'_>],
        query: &str,
        peer: IpAddr,
        local: SocketAddr,
        key: &str,
    ) -> Result<Access, Refusal> {
        // Count even empty or malformed credentials. A valid key cannot excuse a second one.
        let mut authorizations = headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("Authorization"))
            .flat_map(|h| h.value.split(|&byte| byte == b','));
        let mut keys = form_urlencoded::parse(query.as_bytes())
            .filter(|(name, _)| name == "key")
            .map(|(_, value)| value);
        let authorization = authorizations.next();
        let query_key = keys.next();
        if authorizations.next().is_some()
            || keys.next().is_some()
            || authorization.is_some() && query_key.is_some()
        {
            return Err(Refusal::AmbiguousCredentials);
        }
        let bearer = authorization.and_then(|v| str::from_utf8(v).ok()?.strip_prefix("Bearer "));
        if bearer
            .or(query_key.as_deref())
            .is_some_and(|v| same(v, key))
        {
            return Ok(Access::Granted);
        }

        // Only a Bearer header can carry a placeholder. Match the original bytes so a
        // malformed header cannot look like a client that sent nothing.
        if query_key.is_some() || headers.iter().any(|h| requires_key(h.name)) {
            return Err(Refusal::InvalidKey);
        }
        if matches!(authorization, None | Some(b"Bearer unused"))
            && peer.is_loopback()
            && local.ip().is_loopback()
            && loopback_host(headers, local.port())
        {
            return Ok(Access::Granted);
        }
        let private = |ip| matches!(ip, IpAddr::V4(ip) if ip.is_private());
        if matches!(self, Self::Realtime)
            && matches!(authorization, None | Some(b"Bearer DUMMY"))
            && private(peer)
            && private(local.ip())
        {
            return Ok(Access::DeviceApproval);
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
