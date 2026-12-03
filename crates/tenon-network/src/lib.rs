#![forbid(unsafe_code)]
use reqwest::{Client, Url, redirect::Policy};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Loopback,
    PublicHttps,
}
#[derive(Debug)]
pub enum ConnectError {
    Denied,
    Unavailable,
    Timeout,
}

/// Constructs a client for requests to this configured endpoint only. Remote TLS
/// uses the validated DNS answers; retries, redirects and ambient proxies are disabled.
pub async fn pinned_client(
    endpoint: &Url,
    network: Network,
    timeout: Duration,
) -> Result<Client, ConnectError> {
    if !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || !matches!(
            (network, endpoint.scheme()),
            (Network::PublicHttps, "https") | (Network::Loopback, "http" | "https")
        )
        || network == Network::Loopback && !endpoint.host_str().is_some_and(loopback_host)
    {
        return Err(ConnectError::Denied);
    }
    let host = endpoint.host_str().ok_or(ConnectError::Denied)?;
    let port = endpoint
        .port_or_known_default()
        .ok_or(ConnectError::Denied)?;
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .timeout(timeout);
    match network {
        Network::Loopback if host.eq_ignore_ascii_case("localhost") => {
            builder = builder.resolve(host, SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port));
        }
        Network::PublicHttps => {
            let host = host.trim_matches(['[', ']']);
            let addrs: Vec<_> = match host.parse::<IpAddr>() {
                Ok(ip) => vec![SocketAddr::new(ip, port)],
                Err(_) => tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
                    .await
                    .map_err(|_| ConnectError::Timeout)?
                    .map_err(|_| ConnectError::Unavailable)?
                    .collect(),
            };
            if addrs.is_empty() || addrs.iter().any(|addr| !public_ip(addr.ip())) {
                return Err(ConnectError::Denied);
            }
            builder = builder.resolve_to_addrs(host, &addrs);
        }
        _ => {}
    }
    builder.build().map_err(|_| ConnectError::Unavailable)
}

pub fn loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 192 && (b == 0 && c == 0 || b == 88 && c == 99))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            // Global unicast only, excluding transition, documentation and special-use prefixes.
            a >> 13 == 1
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}
