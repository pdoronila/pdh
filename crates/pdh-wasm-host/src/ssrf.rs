//! The `net_public_only` guard on outgoing HTTP (ADR 0028).
//!
//! A plugin whose manifest says `net_public_only` may only reach public
//! addresses. The host resolves the name itself, refuses the request if *any*
//! resolved address is not public, and then connects to an address it checked
//! ([`send_pinned`]), so a second DNS answer cannot swap in another one.

use std::future::{Future, poll_fn};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use http::header::HOST;
use http_body::Body;
use tokio::net::TcpStream;
use wasmtime_wasi_http::io::TokioIo;
use wasmtime_wasi_http::{Error as HttpError, RequestOptions};

/// What the guest is told when the address is refused.
pub(crate) const BLOCKED: &str = "blocked: address is private";

pub type ResolveFuture<'a> =
    Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send + 'a>>;

/// Turns a host name into addresses. Injectable so tests need no real DNS.
pub trait Resolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str) -> ResolveFuture<'a>;
}

/// The system resolver (`getaddrinfo`), run on a blocking thread so the async
/// executor is never stalled.
#[derive(Debug, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, 0)).await?;
            Ok(addrs.map(|a| a.ip()).collect())
        })
    }
}

/// A shared [`Resolver`].
#[derive(Clone)]
pub struct SharedResolver(pub Arc<dyn Resolver>);

impl std::fmt::Debug for SharedResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedResolver(..)")
    }
}

/// Whether `ip` is a public, globally routable address. Loopback, private,
/// link-local (cloud metadata included), CGNAT, unique-local, unspecified,
/// multicast, broadcast, documentation and reserved ranges are not, and an
/// IPv6 address that embeds an IPv4 one (v4-mapped, NAT64, 6to4) is judged by
/// the IPv4 address inside.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // 0.0.0.0/8 "this network"
        || (a == 100 && (b & 0xc0) == 64) // CGNAT 100.64.0.0/10
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b & 0xfe) == 18) // benchmarking 198.18.0.0/15
        || a >= 240) // reserved
}

fn v4_from(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    // ::a.b.c.d (deprecated v4-compatible), 64:ff9b::/96 (NAT64), 2002::/16 (6to4)
    let embedded = if s[..6] == [0; 6] || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        Some(v4_from(s[6], s[7]))
    } else if s[0] == 0x2002 {
        Some(v4_from(s[1], s[2]))
    } else {
        None
    };
    if let Some(v4) = embedded
        && !is_public_v4(v4)
    {
        return false;
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // unique-local fc00::/7 (fd00:ec2::254 included)
        || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (s[0] & 0xffc0) == 0xfec0 // deprecated site-local
        || (s[0] == 0x2001 && s[1] == 0x0db8)) // documentation
}

/// Resolves `host` and returns the addresses to connect to (each with `port`),
/// or an error if the name does not resolve or any address is not public.
pub(crate) async fn check(
    resolver: &dyn Resolver,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, HttpError> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let ips = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match resolver.resolve(host).await {
            Ok(ips) => ips,
            Err(error) => {
                tracing::warn!(%host, %error, "name did not resolve");
                return Err(HttpError::DestinationNotFound);
            }
        },
    };
    if ips.is_empty() {
        return Err(HttpError::DestinationNotFound);
    }
    if let Some(ip) = ips.iter().find(|ip| !is_public(**ip)) {
        tracing::warn!(%host, %ip, "outgoing HTTP blocked: address is not public");
        return Err(HttpError::InternalError(Some(BLOCKED.to_owned())));
    }
    Ok(ips
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect())
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.into(),
            };
            Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

trait Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Sync + Unpin + 'static {}
impl<T> Stream for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Sync + Unpin + 'static
{
}

/// Sends `req` over a connection to one of `addrs`, the addresses
/// [`check`] approved: no name is resolved again. The request keeps its
/// authority, so the `Host` header and the TLS server name are the
/// original ones. Timeouts follow `options`, as in
/// `wasmtime_wasi_http::default_send_request`.
pub(crate) async fn send_pinned(
    mut req: http::Request<impl Body<Data = Bytes, Error = HttpError> + Send + 'static>,
    options: Option<RequestOptions>,
    addrs: Vec<SocketAddr>,
) -> Result<
    (
        http::Response<impl Body<Data = Bytes, Error = HttpError>>,
        impl Future<Output = Result<(), HttpError>> + Send,
    ),
    HttpError,
> {
    let uri = req.uri();
    let host = uri
        .host()
        .ok_or(HttpError::HttpRequestUriInvalid)?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let use_tls = uri.scheme_str() == Some("https");
    let authority = uri
        .authority()
        .ok_or(HttpError::HttpRequestUriInvalid)?
        .to_string();
    let secs = |d: Option<Duration>| d.unwrap_or(Duration::from_secs(600));
    let connect_timeout = secs(options.and_then(|o| o.connect_timeout));
    let first_byte_timeout = secs(options.and_then(|o| o.first_byte_timeout));
    let between_bytes_timeout = secs(options.and_then(|o| o.between_bytes_timeout));

    let connect = async {
        let mut last = None;
        for addr in &addrs {
            match TcpStream::connect(addr).await {
                Ok(stream) => return Ok(stream),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no addresses")))
    };
    let stream = tokio::time::timeout(connect_timeout, connect)
        .await
        .map_err(|_| HttpError::ConnectionTimeout)?
        .map_err(HttpError::Connect)?;
    let stream: Box<dyn Stream> = if use_tls {
        let name = match host.parse::<IpAddr>() {
            Ok(ip) => rustls::pki_types::ServerName::from(ip),
            Err(_) => rustls::pki_types::ServerName::try_from(host.clone())?,
        };
        let tls = tokio_rustls::TlsConnector::from(tls_config())
            .connect(name, stream)
            .await
            .map_err(HttpError::Tls)?;
        Box::new(tls)
    } else {
        Box::new(stream)
    };
    let (mut sender, conn) = tokio::time::timeout(
        connect_timeout,
        hyper::client::conn::http1::Builder::new().handshake(TokioIo::new(stream)),
    )
    .await
    .map_err(|_| HttpError::ConnectionTimeout)??;

    if !req.headers().contains_key(HOST)
        && let Ok(value) = http::HeaderValue::from_str(&authority)
    {
        req.headers_mut().insert(HOST, value);
    }
    let path = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned());
    *req.uri_mut() = path
        .parse::<http::Uri>()
        .map_err(|_| HttpError::HttpRequestUriInvalid)?;

    let send = async move {
        let res = tokio::time::timeout(first_byte_timeout, sender.send_request(req))
            .await
            .map_err(|_| HttpError::ConnectionReadTimeout)?
            .map_err(HttpError::from)?;
        // `interval` panics on a zero period.
        let between = between_bytes_timeout.max(Duration::from_nanos(1));
        let mut timeout = tokio::time::interval(between);
        timeout.reset();
        Ok::<_, HttpError>(res.map(|incoming| TimedBody { incoming, timeout }))
    };
    let mut send = pin!(send);
    let mut conn = Some(conn);
    let res = poll_fn(|cx| match send.as_mut().poll(cx) {
        Poll::Ready(r) => Poll::Ready(r),
        Poll::Pending => {
            let Some(fut) = conn.as_mut() else {
                return Poll::Pending;
            };
            let res = ready!(Pin::new(fut).poll(cx));
            conn = None;
            match res {
                Ok(()) => send.as_mut().poll(cx),
                Err(err) => Poll::Ready(Err(HttpError::from(err))),
            }
        }
    })
    .await?;
    Ok((res, async move {
        let Some(conn) = conn.take() else {
            return Ok(());
        };
        match conn.await {
            Ok(()) => Ok(()),
            Err(err) if err.is_timeout() => Err(HttpError::HttpResponseTimeout),
            Err(err) => Err(err.into()),
        }
    }))
}

/// The response body, with the between-bytes timeout applied.
struct TimedBody {
    incoming: hyper::body::Incoming,
    timeout: tokio::time::Interval,
}

impl Body for TimedBody {
    type Data = Bytes;
    type Error = HttpError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, HttpError>>> {
        match Pin::new(&mut self.incoming).poll_frame(cx) {
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(if err.is_timeout() {
                HttpError::HttpResponseTimeout
            } else {
                HttpError::from(err)
            }))),
            Poll::Ready(Some(Ok(frame))) => {
                self.timeout.reset();
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Pending => {
                ready!(self.timeout.poll_tick(cx));
                Poll::Ready(Some(Err(HttpError::ConnectionReadTimeout)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.incoming.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.incoming.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use http_body_util::BodyExt;

    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("test address")
    }

    #[test]
    fn classifies_addresses() {
        for bad in [
            "127.0.0.1",
            "127.1.2.3",
            "10.0.0.1",
            "172.16.5.4",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.7",
            "203.0.113.9",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd00:ec2::254",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.1.2.3",
            "::ffff:169.254.169.254",
            "::ffff:192.168.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::1",
            "::7f00:1",
        ] {
            assert!(!is_public(ip(bad)), "{bad} should be refused");
        }
        for good in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "100.63.0.1",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public(ip(good)), "{good} should be allowed");
        }
    }

    struct Fake(HashMap<&'static str, Vec<IpAddr>>);

    impl Resolver for Fake {
        fn resolve<'a>(&'a self, host: &'a str) -> ResolveFuture<'a> {
            Box::pin(async move {
                self.0
                    .get(host)
                    .cloned()
                    .ok_or_else(|| std::io::Error::other("no such name"))
            })
        }
    }

    fn fake() -> Fake {
        Fake(HashMap::from([
            ("evil.test", vec![ip("127.0.0.1")]),
            ("mixed.test", vec![ip("8.8.8.8"), ip("10.0.0.5")]),
            ("meta.test", vec![ip("169.254.169.254")]),
            ("mapped.test", vec![ip("::ffff:10.0.0.1")]),
            ("good.test", vec![ip("8.8.8.8"), ip("2606:4700:4700::1111")]),
        ]))
    }

    fn blocked(r: Result<Vec<SocketAddr>, HttpError>) -> bool {
        matches!(r, Err(HttpError::InternalError(Some(m))) if m == BLOCKED)
    }

    #[tokio::test]
    async fn refuses_names_and_literals_that_are_not_public() {
        let r = fake();
        // A public-looking name that resolves to loopback.
        assert!(blocked(check(&r, "evil.test", 80).await));
        // One bad address among good ones refuses the whole name.
        assert!(blocked(check(&r, "mixed.test", 443).await));
        assert!(blocked(check(&r, "meta.test", 80).await));
        assert!(blocked(check(&r, "mapped.test", 80).await));
        for literal in [
            "[::1]",
            "::1",
            "169.254.169.254",
            "10.1.2.3",
            "[fd00:ec2::254]",
            "[::ffff:127.0.0.1]",
            "127.0.0.1",
        ] {
            assert!(blocked(check(&r, literal, 80).await), "{literal}");
        }
    }

    #[tokio::test]
    async fn allows_public_addresses_and_returns_them_with_the_port() {
        let r = fake();
        let addrs = check(&r, "good.test", 443).await.expect("public");
        assert_eq!(
            addrs,
            vec![
                SocketAddr::new(ip("8.8.8.8"), 443),
                SocketAddr::new(ip("2606:4700:4700::1111"), 443)
            ]
        );
        assert!(check(&r, "8.8.4.4", 80).await.is_ok());
        // An unknown name is not a policy refusal.
        assert!(matches!(
            check(&r, "nowhere.test", 80).await,
            Err(HttpError::DestinationNotFound)
        ));
    }

    /// The connection goes to the pinned address, not to the name in the URL,
    /// and the request still says `Host: evil.test`.
    #[tokio::test]
    async fn pinned_send_connects_to_the_checked_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.expect("read");
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .expect("write");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let req = http::Request::builder()
            .uri(format!("http://evil.test:{}/path?q=1", addr.port()))
            .body(
                http_body_util::Empty::<Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed_unsync(),
            )
            .expect("request");
        let (res, io) = send_pinned(req, None, vec![addr]).await.expect("sent");
        assert_eq!(res.status(), 200);
        let body = res.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(&body[..], b"ok");
        drop(io);
        let seen = server.await.expect("server").to_ascii_lowercase();
        assert!(seen.starts_with("get /path?q=1 http/1.1"), "{seen}");
        assert!(
            seen.contains(&format!("host: evil.test:{}", addr.port())),
            "{seen}"
        );
    }
}
