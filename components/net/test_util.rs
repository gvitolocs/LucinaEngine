/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use core::convert::Infallible;
use std::io::{self, Cursor};
use std::net::TcpListener as StdTcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crossbeam_channel::unbounded;
use embedder_traits::{EmbedderMsg, EmbedderProxy, EventLoopWaker, GenericEmbedderProxy};
use futures::future::ready;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request as HyperRequest, Response as HyperResponse};
use hyper_util::rt::tokio::TokioIo;
use net_traits::AsyncRuntime;
use net_traits::blob_url_store::UrlWithBlobClaim;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use servo_default_resources as _;
use servo_url::ServoUrl;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{self, TlsAcceptor};

use crate::async_runtime::{
    async_runtime_initialized, init_async_runtime, spawn_blocking_task, spawn_task,
};
pub use crate::hosts::replace_host_table;

static CRT_FILE: &[u8] = include_bytes!("tests/self_signed_certificate_for_testing.crt");
static PEM_FILE: &[u8] = include_bytes!("tests/privatekey_for_testing.key");
/// A second self-signed test certificate and its key. rustls puts one certificate in one
/// `ServerConfig`, so a server that has to present two different certificates on one host and one port
/// needs a second pair to alternate with: to the exception store a different certificate is a different
/// failure, whatever it shares with the first.
static SECOND_CRT_FILE: &[u8] =
    include_bytes!("tests/second_self_signed_certificate_for_testing.crt");
static SECOND_PEM_FILE: &[u8] = include_bytes!("tests/second_privatekey_for_testing.key");

static ASYNC_RUNTIME: LazyLock<Arc<Mutex<Box<dyn AsyncRuntime>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(init_async_runtime())));

pub fn create_embedder_proxy() -> EmbedderProxy {
    create_generic_embedder_proxy::<EmbedderMsg>()
}

pub fn create_generic_embedder_proxy<T>() -> GenericEmbedderProxy<T> {
    if !async_runtime_initialized() {
        let _init = ASYNC_RUNTIME.clone();
    }
    let (sender, _) = unbounded();
    let event_loop_waker = || {
        struct DummyEventLoopWaker {}
        impl DummyEventLoopWaker {
            fn new() -> DummyEventLoopWaker {
                DummyEventLoopWaker {}
            }
        }
        impl EventLoopWaker for DummyEventLoopWaker {
            fn wake(&self) {}
            fn clone_box(&self) -> Box<dyn EventLoopWaker> {
                Box::new(DummyEventLoopWaker {})
            }
        }

        Box::new(DummyEventLoopWaker::new())
    };

    GenericEmbedderProxy {
        sender: sender,
        event_loop_waker: event_loop_waker(),
    }
}

#[derive(Debug)]
pub struct Server {
    pub close_channel: tokio::sync::oneshot::Sender<()>,
    pub certificates: Option<Vec<CertificateDer<'static>>>,
}

impl Server {
    pub fn close(self) {
        self.close_channel.send(()).expect("err closing server:");
    }
}

pub fn make_server<H>(handler: H) -> (Server, UrlWithBlobClaim)
where
    H: Fn(HyperRequest<Incoming>, &mut HyperResponse<BoxBody<Bytes, hyper::Error>>)
        + Send
        + Sync
        + 'static,
{
    if !async_runtime_initialized() {
        let _ = &*ASYNC_RUNTIME;
    }
    let handler = Arc::new(handler);

    let listener = StdTcpListener::bind("0.0.0.0:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = spawn_blocking_task(async move { TcpListener::from_std(listener).unwrap() });

    let url_string = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let url = UrlWithBlobClaim::new(ServoUrl::parse(&url_string).unwrap(), None);

    let graceful = hyper_util::server::graceful::GracefulShutdown::new();

    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let server = async move {
        loop {
            let stream = tokio::select! {
                stream = listener.accept() => stream.unwrap().0,
                _val = &mut rx => {
                    let _ = graceful.shutdown();
                    break;
                }
            };

            let handler = handler.clone();

            let stream = stream.into_std().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::new(5, 0)))
                .unwrap();
            let stream = TcpStream::from_std(stream).unwrap();
            let http = http1::Builder::new();
            let conn = http.serve_connection(
                TokioIo::new(stream),
                service_fn(move |req: HyperRequest<Incoming>| {
                    let mut response =
                        HyperResponse::new(Empty::new().map_err(|_| unreachable!()).boxed());
                    handler(req, &mut response);
                    ready(Ok::<_, Infallible>(response))
                }),
            );
            let conn = graceful.watch(conn);
            spawn_task(async move {
                let _ = conn.await;
            });
        }
    };

    let _ = spawn_task(server);
    (
        Server {
            close_channel: tx,
            certificates: None,
        },
        url,
    )
}

/// Given the bytes of a file containing PEM certificates, load and parse them into
/// a vector of RusTLS [Certificate]s.
fn load_certificates_from_pem(
    pem: &[u8],
) -> Result<Vec<CertificateDer<'static>>, Box<dyn std::error::Error>> {
    let mut cursor = Cursor::new(pem);
    Ok(CertificateDer::pem_reader_iter(&mut cursor).collect::<Result<Vec<_>, _>>()?)
}

/// Given the bytes of a file containing PEM keys, load and parse them into
/// a vector of RusTLS [PrivateKey]s.
fn load_private_key_from_file(
    pem: &[u8],
) -> Result<PrivateKeyDer<'static>, Box<dyn std::error::Error>> {
    let mut cursor = Cursor::new(pem);
    let mut keys =
        PrivatePkcs8KeyDer::pem_reader_iter(&mut cursor).collect::<Result<Vec<_>, _>>()?;

    match keys.len() {
        0 => Err(format!("No PKCS8-encoded private key found").into()),
        1 => Ok(PrivateKeyDer::try_from(keys.remove(0))?),
        _ => Err(format!("More than one PKCS8-encoded private key found").into()),
    }
}

pub fn make_ssl_server<H>(handler: H) -> (Server, UrlWithBlobClaim)
where
    H: Fn(HyperRequest<Incoming>, &mut HyperResponse<BoxBody<Bytes, hyper::Error>>)
        + Send
        + Sync
        + 'static,
{
    if !async_runtime_initialized() {
        let _ = &*ASYNC_RUNTIME;
    }
    let handler = Arc::new(handler);
    let listener = StdTcpListener::bind("[::0]:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = spawn_blocking_task(async move { TcpListener::from_std(listener).unwrap() });

    let url_string = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let url = UrlWithBlobClaim::new(ServoUrl::parse(&url_string).unwrap(), None);

    let certificates = load_certificates_from_pem(CRT_FILE).expect("Invalid certificate");
    let key = load_private_key_from_file(PEM_FILE).expect("Invalid key");

    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates.clone(), key)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))
        .expect("Could not create rustls ServerConfig");
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let server = async move {
        loop {
            let stream = tokio::select! {
                stream = listener.accept() => stream.unwrap().0,
                _ = &mut rx => break
            };

            let stream = stream.into_std().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::new(5, 0)))
                .unwrap();
            let stream = TcpStream::from_std(stream).unwrap();

            let handler = handler.clone();
            let acceptor = acceptor.clone();

            let stream = match acceptor.accept(stream).await {
                Ok(stream) => stream,
                Err(_) => {
                    eprintln!("Error handling TLS stream.");
                    continue;
                },
            };

            let _ = http1::Builder::new()
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req: HyperRequest<Incoming>| {
                        let mut response =
                            HyperResponse::new(Empty::new().map_err(|_| unreachable!()).boxed());
                        handler(req, &mut response);
                        ready(Ok::<_, Infallible>(response))
                    }),
                )
                .await;
        }
    };

    spawn_task(server);

    (
        Server {
            close_channel: tx,
            certificates: Some(certificates),
        },
        url,
    )
}

/// What a [`make_counting_tls_server`] has seen.
#[derive(Default)]
pub struct ServerStats {
    /// TCP connections accepted.
    pub connections: AtomicUsize,
    /// TLS handshakes that resumed an earlier session.
    pub resumed: AtomicUsize,
    /// Requests answered.
    pub requests: AtomicUsize,
    /// Connections whose serving task has ended, so connections the client or the server closed. A test
    /// waits on this when it needs a connection to be gone rather than merely idle.
    pub closed: AtomicUsize,
    /// Accept loops that have stopped, with their listener already closed. A test asks for a connection
    /// that has to be refused only once this has moved, because until then the port is still open.
    pub stopped: AtomicUsize,
}

impl ServerStats {
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
    pub fn resumed(&self) -> usize {
        self.resumed.load(Ordering::SeqCst)
    }
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
    pub fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }
    pub fn stopped(&self) -> usize {
        self.stopped.load(Ordering::SeqCst)
    }
}

/// LucinaNet: an HTTPS server (the test certificate) that serves every connection at once, speaks HTTP/2 when
/// `h2` (ALPN `h2`) or HTTP/1.1 otherwise, answers each request after `delay`, and counts connections, resumed
/// handshakes and requests. `https://localhost:<port>`.
pub fn make_counting_tls_server(h2: bool, delay: Duration) -> (Server, ServoUrl, Arc<ServerStats>) {
    if !async_runtime_initialized() {
        let _ = &*ASYNC_RUNTIME;
    }
    let certificates = load_certificates_from_pem(CRT_FILE).expect("Invalid certificate");
    let stats = Arc::new(ServerStats::default());
    let (listener, port) = tls_listener_on_an_unused_port();
    let url = ServoUrl::parse(&format!("https://localhost:{port}")).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();

    serve_tls_listener(
        listener,
        TlsAcceptor::from(tls_server_config(h2)),
        &stats,
        h2,
        delay,
        rx,
    );

    (
        Server {
            close_channel: tx,
            certificates: Some(certificates),
        },
        url,
        stats,
    )
}

/// Two HTTPS test servers on two ports the OS picked, from one `rustls::ServerConfig` and counting into
/// one [`ServerStats`], speaking HTTP/1.1. A TLS session ticket names a host and no port, and a server
/// accepts a ticket it issued whichever port it is asked for it on, so two ports of one server are what
/// shows whether a session kept on one port of a host is offered on another port of the same host.
/// `Server::close` stops both listeners.
pub fn make_counting_tls_server_pair() -> (Server, ServoUrl, ServoUrl, Arc<ServerStats>) {
    if !async_runtime_initialized() {
        let _ = &*ASYNC_RUNTIME;
    }
    let certificates = load_certificates_from_pem(CRT_FILE).expect("Invalid certificate");
    let stats = Arc::new(ServerStats::default());
    let (first, first_port) = tls_listener_on_an_unused_port();
    let (second, second_port) = tls_listener_on_an_unused_port();
    let acceptor = TlsAcceptor::from(tls_server_config(false /* h2 */));

    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let server_stats = stats.clone();
    spawn_task(async move {
        loop {
            let stream = tokio::select! {
                stream = first.accept() => stream.unwrap().0,
                stream = second.accept() => stream.unwrap().0,
                _ = &mut rx => break,
            };
            server_stats.connections.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            let stats = server_stats.clone();
            spawn_task(serve_counted_tls_connection(
                stream,
                acceptor,
                stats,
                false, /* h2 */
                Duration::ZERO,
            ));
        }
        drop((first, second));
        server_stats.stopped.fetch_add(1, Ordering::SeqCst);
    });

    let url_on = |port: u16| ServoUrl::parse(&format!("https://localhost:{port}")).unwrap();
    (
        Server {
            close_channel: tx,
            certificates: Some(certificates),
        },
        url_on(first_port),
        url_on(second_port),
        stats,
    )
}

/// The `rustls::ServerConfig` of an HTTPS test server: the test certificate, and ALPN for HTTP/2 or
/// HTTP/1.1.
fn tls_server_config(h2: bool) -> Arc<rustls::ServerConfig> {
    let certificates = load_certificates_from_pem(CRT_FILE).expect("Invalid certificate");
    let key = load_private_key_from_file(PEM_FILE).expect("Invalid key");
    tls_server_config_with(certificates, key, h2)
}

/// A `rustls::ServerConfig` for a certificate chain and key the caller holds, for a server that has to
/// present a certificate other than the default test one.
fn tls_server_config_with(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    h2: bool,
) -> Arc<rustls::ServerConfig> {
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .expect("Could not create rustls ServerConfig");
    config.alpn_protocols = if h2 {
        vec![b"h2".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Arc::new(config)
}

/// One HTTPS test server on one host and one port that presents two different self-signed certificates,
/// alternating by connection: the first connection it accepts gets the first, the second gets the second,
/// the third the first again. rustls puts one certificate in one `ServerConfig`, so the two are two
/// acceptors, and a host and port whose certificate changes is what a test needs to see whether the
/// exception store tells two certificates apart. Returns the URL, the two certificates in the order they
/// are presented, and the connection count, which is how a test knows each fetch made its own handshake.
/// `Server::certificates` holds the certificate the first connection sees. `https://localhost:<port>`.
pub fn make_alternating_certificate_tls_server() -> (
    Server,
    ServoUrl,
    [CertificateDer<'static>; 2],
    Arc<ServerStats>,
) {
    if !async_runtime_initialized() {
        let _ = &*ASYNC_RUNTIME;
    }
    let chains = [
        load_certificates_from_pem(CRT_FILE).expect("Invalid certificate"),
        load_certificates_from_pem(SECOND_CRT_FILE).expect("Invalid second certificate"),
    ];
    let keys = [
        load_private_key_from_file(PEM_FILE).expect("Invalid key"),
        load_private_key_from_file(SECOND_PEM_FILE).expect("Invalid second key"),
    ];
    let presented = [chains[0][0].clone(), chains[1][0].clone()];
    let acceptors: Vec<TlsAcceptor> = chains
        .into_iter()
        .zip(keys)
        .map(|(certificates, key)| {
            TlsAcceptor::from(tls_server_config_with(
                certificates,
                key,
                false, /* h2 */
            ))
        })
        .collect();

    let stats = Arc::new(ServerStats::default());
    let (listener, port) = tls_listener_on_an_unused_port();
    let url = ServoUrl::parse(&format!("https://localhost:{port}")).unwrap();
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let connection = Arc::new(AtomicUsize::new(0));

    let server_stats = stats.clone();
    let server_connection = connection.clone();
    spawn_task(async move {
        loop {
            let stream = tokio::select! {
                stream = listener.accept() => stream.unwrap().0,
                _ = &mut rx => break,
            };
            server_stats.connections.fetch_add(1, Ordering::SeqCst);
            let index = server_connection.fetch_add(1, Ordering::SeqCst) % acceptors.len();
            let acceptor = acceptors[index].clone();
            let stats = server_stats.clone();
            spawn_task(serve_counted_tls_connection(
                stream,
                acceptor,
                stats,
                false, /* h2 */
                Duration::ZERO,
            ));
        }
        drop(listener);
        server_stats.stopped.fetch_add(1, Ordering::SeqCst);
    });

    (
        Server {
            close_channel: tx,
            certificates: Some(vec![presented[0].clone()]),
        },
        url,
        presented,
        stats,
    )
}

/// The listener of an HTTPS test server, on a port the OS picked: `https://localhost:<port>`.
fn tls_listener_on_an_unused_port() -> (TcpListener, u16) {
    let listener = StdTcpListener::bind("[::0]:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = spawn_blocking_task(async move { TcpListener::from_std(listener).unwrap() });
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// Accepts on `listener` until `stop` is sent, counting and serving every connection it accepts.
fn serve_tls_listener(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    stats: &Arc<ServerStats>,
    h2: bool,
    delay: Duration,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let stats = stats.clone();
    spawn_task(async move {
        loop {
            let stream = tokio::select! {
                stream = listener.accept() => stream.unwrap().0,
                _ = &mut stop => break,
            };
            stats.connections.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            let stats = stats.clone();
            spawn_task(serve_counted_tls_connection(
                stream, acceptor, stats, h2, delay,
            ));
        }
        drop(listener);
        stats.stopped.fetch_add(1, Ordering::SeqCst);
    });
}

/// One connection of a counting test server: finish the TLS handshake, note whether it resumed, and
/// answer each request with `ok` after `delay`.
async fn serve_counted_tls_connection(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    stats: Arc<ServerStats>,
    h2: bool,
    delay: Duration,
) {
    let Ok(stream) = acceptor.accept(stream).await else {
        return;
    };
    if matches!(
        stream.get_ref().1.handshake_kind(),
        Some(rustls::HandshakeKind::Resumed)
    ) {
        stats.resumed.fetch_add(1, Ordering::SeqCst);
    }
    let served_stats = stats.clone();
    let service = service_fn(move |_req: HyperRequest<Incoming>| {
        let stats = served_stats.clone();
        async move {
            tokio::time::sleep(delay).await;
            stats.requests.fetch_add(1, Ordering::SeqCst);
            Ok::<HyperResponse<BoxBody<Bytes, hyper::Error>>, Infallible>(HyperResponse::new(
                Full::new(Bytes::from_static(b"ok"))
                    .map_err(|_| unreachable!())
                    .boxed(),
            ))
        }
    });
    if h2 {
        let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
            .serve_connection(TokioIo::new(stream), service)
            .await;
    } else {
        let _ = http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    }
    // Serving this connection ended, which for a keep-alive connection means one side closed it.
    stats.closed.fetch_add(1, Ordering::SeqCst);
}

pub fn make_body(bytes: Vec<u8>) -> BoxBody<Bytes, hyper::Error> {
    Full::new(Bytes::from(bytes))
        .map_err(|_| unreachable!())
        .boxed()
}
