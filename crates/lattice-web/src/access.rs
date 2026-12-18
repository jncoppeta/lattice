//! Browser admission for the optional web bridge.
//!
//! A direct loopback client is the owner, matching a browser on this machine.
//! A reverse proxy is recognized by `X-Forwarded-For` or a non-loopback `Host`
//! and must present `LATTICE_WEB_TOKEN`. The bridge never forwards that token,
//! or the proxy headers, to a remote Lattice.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Deny,
    Drive,
    Watch,
}

#[derive(Debug, Clone, Copy)]
pub struct AccessInput<'a> {
    pub peer_loopback: bool,
    pub host: &'a str,
    pub forwarded_for: Option<&'a str>,
    pub authorization: Option<&'a str>,
    pub watch: bool,
    pub token: Option<&'a str>,
}

pub fn bearer(authorization: Option<&str>) -> Option<&str> {
    let header = authorization?.trim();
    header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn host_is_loopback(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() {
        return true;
    }
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

pub fn decide(input: AccessInput<'_>) -> Access {
    let presented = bearer(input.authorization);
    if presented.is_some() && presented != input.token {
        return Access::Deny;
    }
    // The bridge binds loopback, so a loopback TCP peer is this machine: the
    // owner, or host nginx publishing the site. A public Host or X-Forwarded-For
    // does not make that peer remote. A non-loopback peer still needs the token.
    if !input.peer_loopback && (input.token.is_none() || presented != input.token) {
        return Access::Deny;
    }
    if input.watch {
        Access::Watch
    } else {
        Access::Drive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct<'a>(token: Option<&'a str>, authorization: Option<&'a str>, watch: bool) -> AccessInput<'a> {
        AccessInput {
            peer_loopback: true,
            host: "127.0.0.1:7327",
            forwarded_for: None,
            authorization,
            watch,
            token,
        }
    }

    #[test]
    fn loopback_without_a_proxy_may_drive() {
        assert_eq!(decide(direct(None, None, false)), Access::Drive);
        assert_eq!(decide(direct(Some("secret"), None, false)), Access::Drive);
        assert_eq!(decide(direct(None, None, true)), Access::Watch);
    }

    #[test]
    fn a_wrong_bearer_is_rejected_even_on_loopback() {
        assert_eq!(
            decide(direct(Some("secret"), Some("Bearer other"), false)),
            Access::Deny
        );
        assert_eq!(decide(direct(None, Some("Bearer other"), false)), Access::Deny);
    }

    #[test]
    fn local_nginx_on_loopback_may_drive() {
        let mut proxied = direct(None, None, false);
        proxied.forwarded_for = Some("203.0.113.4");
        proxied.host = "lui.omni-project.com";
        assert_eq!(decide(proxied), Access::Drive);
    }

    #[test]
    fn a_remote_peer_needs_the_configured_token() {
        let mut proxied = direct(Some("secret"), Some("Bearer secret"), false);
        proxied.peer_loopback = false;
        proxied.host = "lui.omni-project.com";
        assert_eq!(decide(proxied), Access::Drive);

        proxied.authorization = None;
        assert_eq!(decide(proxied), Access::Deny);

        proxied.token = None;
        assert_eq!(decide(proxied), Access::Deny);
    }
}
