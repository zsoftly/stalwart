/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#![warn(clippy::large_futures)]

pub mod body;
pub mod context;
pub mod request;
pub mod response;

pub use form_urlencoded;

use common::network::{ServerInstance, forwarded::RemoteIpSource};
use hyper::{HeaderMap, StatusCode, body::Bytes};
use std::{net::IpAddr, sync::Arc};

pub type HttpRequest = hyper::Request<hyper::body::Incoming>;

pub struct JsonResponse<T: serde::Serialize> {
    status: StatusCode,
    inner: T,
    no_cache: bool,
}

pub struct HtmlResponse {
    status: StatusCode,
    body: String,
}

pub enum HttpResponseBody {
    Text(String),
    Binary(Bytes),
    Prefixed(body::PrefixedBody),
    Stream(http_body_util::combinators::BoxBody<hyper::body::Bytes, hyper::Error>),
    WebsocketUpgrade(String),
    Empty,
}

pub struct HttpResponse {
    status: StatusCode,
    builder: hyper::http::response::Builder,
    body: HttpResponseBody,
}

pub struct HttpContext<'x> {
    pub session: &'x HttpSessionData,
    pub req: &'x HttpRequest,
}

pub struct HttpSessionData {
    pub instance: Arc<ServerInstance>,
    pub local_ip: IpAddr,
    pub local_port: u16,
    pub remote_ip: IpAddr,
    // Captured before HTTP forwarding, including on a WebSocket upgrade.
    pub direct_loopback: bool,
    pub remote_port: u16,
    pub is_tls: bool,
    pub session_id: u64,
}

impl HttpSessionData {
    pub fn verify_loopback(
        local: IpAddr,
        peer: IpAddr,
        proxy_protocol: bool,
        source: RemoteIpSource,
        headers: &HeaderMap,
    ) -> bool {
        // PROXY protocol can replace both endpoints before HTTP sees them.
        !proxy_protocol
            && source.is_peer()
            && local.is_loopback()
            && peer.is_loopback()
            && !headers.keys().any(|name| {
                matches!(name.as_str(), "forwarded" | "x-real-ip" | "via")
                    || name.as_str().starts_with("x-forwarded-")
            })
    }
}

pub struct DownloadResponse {
    pub filename: String,
    pub content_type: String,
    pub prefix: Option<Bytes>,
    pub blob: Bytes,
}

pub struct JsonProblemResponse(pub StatusCode);

impl<T: serde::Serialize> JsonResponse<T> {
    pub fn new(inner: T) -> Self {
        JsonResponse {
            inner,
            status: StatusCode::OK,
            no_cache: false,
        }
    }

    pub fn with_status(status: StatusCode, inner: T) -> Self {
        JsonResponse {
            inner,
            status,
            no_cache: false,
        }
    }

    pub fn no_cache(mut self) -> Self {
        self.no_cache = true;
        self
    }
}

impl HtmlResponse {
    pub fn new(body: String) -> Self {
        HtmlResponse {
            body,
            status: StatusCode::OK,
        }
    }

    pub fn with_status(status: StatusCode, body: String) -> Self {
        HtmlResponse { body, status }
    }
}

pub trait ToHttpResponse {
    fn into_http_response(self) -> HttpResponse;
}

#[cfg(test)]
mod list_sender_transport {
    use super::*;
    use common::network::forwarded::ClientIp;
    use std::{
        net::{Ipv4Addr, Ipv6Addr},
        num::NonZeroU8,
    };

    #[test]
    fn provisioning_requires_a_direct_loopback_listener_and_peer() {
        let headers = HeaderMap::new();
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let external = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8));
        let verify = |listener, peer, proxies| {
            HttpSessionData::verify_loopback(
                listener,
                peer,
                proxies,
                RemoteIpSource::Peer,
                &headers,
            )
        };
        assert!(verify(local, local, false));
        let ipv6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert!(verify(ipv6, ipv6, false));
        assert!(!verify(local, external, false));
        assert!(!verify(external, local, false));
        assert!(!verify(IpAddr::V4(Ipv4Addr::UNSPECIFIED), local, false));
        assert!(!verify(local, local, true));
    }

    #[test]
    fn forwarded_addresses_never_prove_local_access_for_http_or_websocket() {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let external = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8));
        for websocket in [false, true] {
            for (source, name, value) in [
                (
                    RemoteIpSource::Forwarded {
                        hops: NonZeroU8::MIN,
                    },
                    "forwarded",
                    "for=127.0.0.1",
                ),
                (
                    RemoteIpSource::XForwardedFor {
                        hops: NonZeroU8::MIN,
                    },
                    "x-forwarded-for",
                    "127.0.0.1",
                ),
            ] {
                let mut headers = HeaderMap::new();
                if websocket {
                    headers.insert("upgrade", "websocket".parse().unwrap());
                    headers.insert("connection", "upgrade".parse().unwrap());
                }
                assert!(HttpSessionData::verify_loopback(
                    local,
                    local,
                    false,
                    RemoteIpSource::Peer,
                    &headers
                ));
                assert!(!HttpSessionData::verify_loopback(
                    local, local, false, source, &headers
                ));
                headers.insert(name, value.parse().unwrap());
                // The normal header parser already rejects claimed loopback.
                // Provisioning also rejects valid forwarded addresses.
                assert_eq!(source.resolve(&headers), ClientIp::Invalid);
                assert!(!HttpSessionData::verify_loopback(
                    local, external, false, source, &headers
                ));
                headers.insert(
                    name,
                    value.replace("127.0.0.1", "192.0.2.8").parse().unwrap(),
                );
                assert_eq!(source.resolve(&headers), ClientIp::Forwarded(external));
                assert!(!HttpSessionData::verify_loopback(
                    local, local, false, source, &headers
                ));
                assert!(!HttpSessionData::verify_loopback(
                    local,
                    local,
                    false,
                    RemoteIpSource::Peer,
                    &headers
                ));
            }
        }
    }
}
