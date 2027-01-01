/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The client side of a fetch: [`InstrumentedConnector`] turns a destination into a connection (name,
//! TCP, TLS), [`InstrumentedStream`] is that connection as hyper sees it, and
//! [`CertificateErrorOverrideManager`] holds the certificate exceptions a person has agreed to.
//!
//! LucinaNet: withdrawing an exception ends every connection that stood on it, both ways a hyper HTTP/1
//! connection can be busy. A connection idle in the pool is parked in its read, which answers the end of
//! stream and wakes. A connection handed a request writes, so its write, vectored write and flush refuse
//! with [`io::ErrorKind::BrokenPipe`] instead: the kind hyper itself reports for a connection whose write
//! side is gone (`hyper::proto::h2::upgrade`, 1.12.0:218 and :235). `InstrumentedStream::withdrawn` is
//! where both are decided.

use std::cell::RefCell;
use std::collections::HashSet;
use std::collections::hash_map::HashMap;
use std::convert::TryFrom;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use std::{fmt, io};

use futures::task::{Context, Poll, Waker};
use futures::{Future, TryFutureExt};
use http::uri::{Authority, Uri as Destination};
use http_body_util::combinators::BoxBody;
use hyper::body::Bytes;
use hyper::rt::Executor;
use hyper_rustls::{HttpsConnector as HyperRustlsHttpsConnector, MaybeHttpsStream};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::dns::Name;
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::legacy::connect::{
    Connected, Connection, HttpConnector as HyperHttpConnector,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use log::warn;
use parking_lot::Mutex;
use rand::Rng;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::{
    ClientConnection, ClientSessionMemoryCache, ClientSessionStore, EchStatus, Resumption,
    Tls12ClientSessionValue, Tls13ClientSessionValue,
};
use rustls::crypto::CryptoProvider;
use rustls::{CipherSuite, ClientConfig, NamedGroup, ProtocolVersion};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use servo_config::pref;
use tokio::net::TcpStream;
use tower::Service;

use crate::async_runtime::spawn_task;
use crate::dns_cache::{BoxFuture, DnsCache, NameLookup, Resolver};
use crate::hosts::replace_host;
use crate::origin_gate::{ConnSlot, OriginGate, OriginKey};

pub const BUF_SIZE: usize = 32768;

/// ALPN identifier for HTTP/2 (RFC 7540 §3.1).
pub const ALPN_H2: &str = "h2";

/// LucinaNet: hyper allows 16 KiB of response headers and resets the stream above that as a
/// protocol error. YouTube sends more. Chromium allows 256 KiB, so that is what we accept.
const HTTP2_MAX_HEADER_LIST_SIZE: u32 = 256 * 1024;

/// Name lookups as Chromium's system resolver makes them on POSIX: `getaddrinfo` with `AI_ADDRCONFIG`,
/// so that a host with no IPv6 asks for A records only. hyper's `GaiResolver` asks for every family:
/// one more query and one more answer to wait for, for addresses that cannot be reached. On Juno,
/// which has no IPv6, that second answer is sometimes lost and musl waits 2.5 s to ask again.
///
/// LucinaNet: the answers come from a [`Resolver`] (by default a [`DnsCache`] over `getaddrinfo`), so a name is
/// asked once a minute and once at a time.
#[derive(Clone)]
pub struct AddrConfigResolver {
    resolver: Arc<dyn Resolver>,
}

impl AddrConfigResolver {
    pub fn new(resolver: Arc<dyn Resolver>) -> Self {
        Self { resolver }
    }
}

impl Service<Name> for AddrConfigResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = std::pin::Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let host = name.as_str().to_owned();
        let answer = self.resolver.resolve(&host);
        Box::pin(async move {
            let started = Instant::now();
            let answer = answer.await;
            net_phase(&format!("dns-wait {host}"), started);
            match answer {
                Ok(addrs) => Ok(addrs.to_vec().into_iter()),
                Err(error) => Err(error.to_io()),
            }
        })
    }
}

/// The blocking lookup under the cache: `getaddrinfo` with `AI_ADDRCONFIG`.
pub struct GetAddrInfo;

impl NameLookup for GetAddrInfo {
    fn lookup(&self, host: &str) -> io::Result<Vec<SocketAddr>> {
        lookup_host(host).map(Iterator::collect)
    }
}

/// LucinaNet: with `LUCINANET_TIMING`, one line per step of a connection (`netphase <uptime> <step> <ms>`), the
/// steps Servo's navigation timing leaves at zero (domain lookup, connect, secure connection).
pub fn net_phase(step: &str, started: std::time::Instant) {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("LUCINANET_TIMING").is_some());
    if *ON {
        // CLOCK_MONOTONIC to the microsecond, the clock LucinaNet's own `phase` lines use.
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid clock id and a timespec to fill.
        #[allow(unsafe_code)]
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now)
        };
        eprintln!(
            "netphase {}.{:06} {step} {:.1} ms",
            now.tv_sec,
            now.tv_nsec / 1000,
            started.elapsed().as_secs_f64() * 1e3
        );
    }
}

#[allow(unsafe_code)]
fn lookup_host(host: &str) -> io::Result<std::vec::IntoIter<SocketAddr>> {
    let name = std::ffi::CString::new(host)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a host name with a NUL"))?;
    // SAFETY: an all-zero `addrinfo` is a valid set of hints.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_flags = libc::AI_ADDRCONFIG;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut found = std::ptr::null_mut();
    // SAFETY: a C string, the hints, and an out pointer whose list is freed below.
    let result = unsafe { libc::getaddrinfo(name.as_ptr(), std::ptr::null(), &hints, &mut found) };
    if result != 0 {
        return Err(io::Error::other(format!(
            "failed to look up address information: getaddrinfo error {result}"
        )));
    }
    let mut addrs = Vec::new();
    let mut next = found;
    while !next.is_null() {
        // SAFETY: a node of the list getaddrinfo returned, whose address matches its family.
        unsafe {
            let info = &*next;
            match info.ai_family {
                libc::AF_INET => {
                    let sin = &*(info.ai_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    addrs.push(SocketAddr::from((ip, 0)));
                },
                libc::AF_INET6 => {
                    let sin6 = &*(info.ai_addr as *const libc::sockaddr_in6);
                    let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    addrs.push(SocketAddr::V6(std::net::SocketAddrV6::new(
                        ip,
                        0,
                        sin6.sin6_flowinfo,
                        sin6.sin6_scope_id,
                    )));
                },
                _ => {},
            }
            next = info.ai_next;
        }
    }
    // SAFETY: the list getaddrinfo returned, freed once.
    unsafe { libc::freeaddrinfo(found) };
    Ok(addrs.into_iter())
}

#[derive(Clone)]
pub struct ServoHttpConnector {
    inner: HyperHttpConnector<AddrConfigResolver>,
}

impl ServoHttpConnector {
    fn new(resolver: Arc<dyn Resolver>) -> ServoHttpConnector {
        let mut inner = HyperHttpConnector::new_with_resolver(AddrConfigResolver::new(resolver));
        inner.enforce_http(false);
        inner.set_happy_eyeballs_timeout(None);
        inner.set_connect_timeout(Some(Duration::from_secs(pref!(network_connection_timeout))));
        ServoHttpConnector { inner }
    }
}

impl Service<Destination> for ServoHttpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn call(&mut self, dest: Destination) -> Self::Future {
        // Perform host replacement when making the actual TCP connection.
        let mut new_dest = dest.clone();
        let mut parts = dest.into_parts();

        if let Some(auth) = parts.authority {
            let host = auth.host();
            let host = replace_host(host);

            let authority = if let Some(port) = auth.port() {
                format!("{}:{}", host, port.as_str())
            } else {
                (*host).to_string()
            };

            if let Ok(authority) = Authority::from_maybe_shared(authority) {
                parts.authority = Some(authority);
                if let Ok(dest) = Destination::from_parts(parts) {
                    new_dest = dest
                }
            }
        }

        let started = std::time::Instant::now();
        let future = self.inner.call(new_dest);
        Box::pin(async move {
            let stream = future
                .await
                .map_err(|error| ConnectionError::HttpError(BoxError::from(error)));
            net_phase("dns+tcp", started);
            stream
        })
    }

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Ok(()).into()
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A connection opened ahead of the request that will want it: the TLS stream, its share of the
/// origin, and what its handshake left behind (which exception it stands on, if any).
type PrewarmedConnection<R> = (MaybeHttpsStream<R>, ConnSlot, ConnectReport);

/// How long a connection nobody asked for is kept: Chromium `ClientSocketPoolManager::unused_idle_socket_timeout`
/// (`kPreconnectIntervalSec` = 60, net/socket/client_socket_pool_manager.cc at c75b41dc).
pub const PRECONNECT_IDLE: Duration = Duration::from_secs(60);

struct PrewarmEntry<S> {
    ready: Vec<(Instant, S)>,
    connecting: usize,
    changed: tokio::sync::watch::Sender<u64>,
}

/// Connections opened ahead of requests, by origin, waiting for the connect that wants them.
pub struct Prewarmed<S> {
    entries: Mutex<HashMap<String, PrewarmEntry<S>>>,
}

impl<S> Default for Prewarmed<S> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<S> Prewarmed<S> {
    /// Claim the right to open one connection for `key`; none if there is one open or opening already.
    fn begin(&self, key: &str) -> bool {
        let mut entries = self.entries.lock();
        let entry = entries
            .entry(key.to_owned())
            .or_insert_with(|| PrewarmEntry {
                ready: Vec::new(),
                connecting: 0,
                changed: tokio::sync::watch::channel(0).0,
            });
        let now = Instant::now();
        entry
            .ready
            .retain(|(made, _)| now.duration_since(*made) < PRECONNECT_IDLE);
        if entry.ready.is_empty() && entry.connecting == 0 {
            entry.connecting = 1;
            true
        } else {
            false
        }
    }

    fn finish(&self, key: &str, made: Option<S>) {
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.get_mut(key) {
            entry.connecting = entry.connecting.saturating_sub(1);
            if let Some(stream) = made {
                entry.ready.push((Instant::now(), stream));
            }
            entry.changed.send_modify(|n| *n += 1);
            if entry.ready.is_empty() && entry.connecting == 0 {
                entries.remove(key);
            }
        }
    }

    /// Drop connections that waited too long.
    fn sweep(&self, key: &str) {
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.get_mut(key) {
            let now = Instant::now();
            entry
                .ready
                .retain(|(made, _)| now.duration_since(*made) < PRECONNECT_IDLE);
            if entry.ready.is_empty() && entry.connecting == 0 {
                entries.remove(key);
            }
        }
    }

    /// A connection for `key`: one already made, or the one being made. `None` when there is none.
    async fn take(&self, key: &str) -> Option<S> {
        loop {
            let mut changed;
            {
                let mut entries = self.entries.lock();
                let entry = entries.get_mut(key)?;
                let now = Instant::now();
                entry
                    .ready
                    .retain(|(made, _)| now.duration_since(*made) < PRECONNECT_IDLE);
                if let Some((_, stream)) = entry.ready.pop() {
                    if entry.ready.is_empty() && entry.connecting == 0 {
                        entries.remove(key);
                    }
                    return Some(stream);
                }
                if entry.connecting == 0 {
                    entries.remove(key);
                    return None;
                }
                changed = entry.changed.subscribe();
            }
            let _ = changed.changed().await;
        }
    }
}

/// `scheme://authority`, what the pool and the connector both key a connection by.
fn origin_string(dst: &Destination) -> Option<String> {
    Some(format!("{}://{}", dst.scheme_str()?, dst.authority()?))
}

/// The port an exception is bound to for this destination: the one the authority names, or the scheme's
/// default port (RFC 9110 section 2.7.2 and the URL Standard's default-port table, which is what the
/// connection would be opened on when the authority leaves the port out).
pub fn destination_port(dst: &Destination) -> Option<u16> {
    let authority = dst.authority()?;
    Some(match authority.port_u16() {
        Some(port) => port,
        None => match dst.scheme_str()? {
            "https" => 443,
            "http" => 80,
            _ => return None,
        },
    })
}

pub struct InstrumentedConnector<T, R = TokioIo<TcpStream>> {
    inner: HyperRustlsHttpsConnector<T>,
    gate: Arc<OriginGate>,
    prewarmed: Arc<Prewarmed<PrewarmedConnection<R>>>,
}

impl<T: Clone, R> Clone for InstrumentedConnector<T, R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            gate: self.gate.clone(),
            prewarmed: self.prewarmed.clone(),
        }
    }
}

impl<T, R> InstrumentedConnector<T, R> {
    fn new(inner: HyperRustlsHttpsConnector<T>, gate: Arc<OriginGate>) -> Self {
        Self {
            inner,
            gate,
            prewarmed: Arc::new(Prewarmed::default()),
        }
    }
}

pub struct InstrumentedStream<T> {
    inner: MaybeHttpsStream<T>,
    tls_info: RefCell<Option<TlsHandshakeInfo>>,
    /// LucinaNet: this stream's share of its origin's connection limit, given back when it closes.
    _slot: Option<ConnSlot>,
    /// LucinaNet: whether this connection speaks HTTP/1.x (plain, or TLS without h2 in ALPN). Only those carry
    /// a written request head whose Host line [HostFirst] moves up.
    h1: bool,
    host_first: HostFirst,
    /// LucinaNet: the certificate exception this connection stands on, if an exception is what let it
    /// through. Once the store says the exception is gone the connection reads as closed and refuses to
    /// write, which is how hyper is made to end it: see [`CertificateErrorOverrideManager`].
    exception: Option<Arc<ExceptionLink>>,
}

/// LucinaNet: hyper-util adds the HTTP/1.1 Host header last (HeaderMap::entry(HOST).or_insert after the request's
/// own headers), so every request went out as "GET ... / Accept / ... / User-Agent / Accept-Encoding / Host".
/// Browsers and curl write Host first, and Cloudflare's bot rules answer a Host-last request with a 403 challenge
/// page: r2.1hanime.com served "Just a moment..." for the episode MP4 (JW Player error 224003) while the same
/// rustls client with Host first got 206. This rewrites the head of each HTTP/1 request as it is written, moving
/// the Host line right after the request line; the length is unchanged, so the byte counts hyper sees stay true.
#[derive(Default)]
struct HostFirst {
    /// The rewritten head still being written, and how much of it is out.
    pending: Vec<u8>,
    sent: usize,
}

/// The request head at the start of buf with its Host line moved to just after the request line, or None
/// when buf does not start with a whole request head, Host is first already, or there is no Host line.
fn host_first_head(buf: &[u8]) -> Option<Vec<u8>> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 2;
    let head = &buf[..end];
    let first_end = head.windows(2).position(|w| w == b"\r\n")?;
    let request_line = &head[..first_end];
    let method_end = request_line.iter().position(|b| *b == b' ')?;
    if method_end == 0 || !request_line[..method_end].iter().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    if !(request_line.ends_with(b" HTTP/1.1") || request_line.ends_with(b" HTTP/1.0")) {
        return None;
    }
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut at = first_end + 2;
    while at < end {
        let len = head[at..].windows(2).position(|w| w == b"\r\n")?;
        lines.push(&head[at..at + len + 2]);
        at += len + 2;
    }
    let is_host = |line: &&[u8]| line.len() > 5 && line[..5].eq_ignore_ascii_case(b"host:");
    let host_at = lines.iter().position(is_host)?;
    if host_at == 0 {
        return None;
    }
    let host = lines.remove(host_at);
    let mut out = Vec::with_capacity(buf.len().min(end + 2));
    out.extend_from_slice(&head[..first_end + 2]);
    out.extend_from_slice(host);
    for line in lines {
        out.extend_from_slice(line);
    }
    debug_assert_eq!(out.len(), end);
    Some(out)
}

impl<T: Unpin> Unpin for InstrumentedStream<T> {}

impl<T> fmt::Debug for InstrumentedStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstrumentedStream")
            .field("tls_info", &self.tls_info)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct TlsHandshakeInfo {
    pub protocol_version: Option<ProtocolVersion>,
    pub cipher_suite: Option<CipherSuite>,
    pub kea_group_name: Option<NamedGroup>,
    pub signature_scheme_name: Option<String>,
    pub alpn_protocol: Option<String>,
    pub certificate_chain_der: Vec<Vec<u8>>,
    pub used_ech: bool,
    /// LucinaNet: the handshake resumed an earlier session (a TLS ticket), saving the certificate exchange.
    pub resumed: bool,
    /// LucinaNet: the certificate failed verification and a certificate exception for this host, port
    /// and certificate is what let the handshake through. The loader reports that as a security state
    /// of its own, not as plain success.
    pub used_certificate_exception: bool,
}

impl TlsHandshakeInfo {
    fn from_connection(conn: &ClientConnection) -> Self {
        let protocol_version = conn.protocol_version();
        let cipher_suite = conn.negotiated_cipher_suite().map(|suite| suite.suite());
        let kea_group_name = conn
            .negotiated_key_exchange_group()
            .map(|group| group.name());
        let certificate_chain_der = conn
            .peer_certificates()
            .map(|certs| certs.iter().map(|cert| cert.as_ref().to_vec()).collect())
            .unwrap_or_default();
        let alpn_protocol = conn
            .alpn_protocol()
            .map(|proto| String::from_utf8_lossy(proto).into_owned());
        let used_ech = matches!(conn.ech_status(), EchStatus::Accepted);
        let resumed = matches!(conn.handshake_kind(), Some(rustls::HandshakeKind::Resumed));

        Self {
            protocol_version,
            cipher_suite,
            kea_group_name,
            signature_scheme_name: None,
            alpn_protocol,
            certificate_chain_der,
            used_ech,
            resumed,
            // Set by the connect that made this handshake, which is where the verifier reported it.
            used_certificate_exception: false,
        }
    }
}

impl<T> InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    /// The error a withdrawn exception makes of a write, a vectored write or a flush, and None while the
    /// exception stands. `call` is the method that refuses, so the error an old connection hands back
    /// names the call it came from. The read side reports the end of stream instead, which is what ends a
    /// parked connection; it cannot say anything about a write that this connection takes in the poll in
    /// which it is withdrawn, because `hyper::proto::h1::dispatch::poll_loop` (1.12.0:173-175) reads, then
    /// writes, then flushes, and a link revoked after the read step of a poll is seen by none of the steps
    /// that follow it. `BrokenPipe` is the kind hyper itself reports for a connection whose write side is
    /// gone (`hyper::proto::h2::upgrade`, 1.12.0:218 and :235); nothing in this client path branches on the
    /// kind, and any error out of a write or a flush ends the connection task, which is what takes the
    /// connection out of the pool.
    fn withdrawn(&self, call: &str) -> Option<io::Error> {
        self.exception
            .as_ref()
            .filter(|exception| exception.revoked.load(std::sync::atomic::Ordering::Relaxed))
            .map(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("{call}: the certificate exception of this connection was withdrawn"),
                )
            })
    }

    /// The stream hyper is given, from what the connect and its verifier produced. The exception the
    /// verifier let this connection through is the one the stream stands on, and the store already holds
    /// its link: the verifier registered it when it named the host.
    fn from_maybe_https_stream(
        stream: MaybeHttpsStream<T>,
        slot: Option<ConnSlot>,
        report: ConnectReport,
    ) -> Self {
        let used_certificate_exception = report.exception.is_some();
        let exception = report.exception;
        match stream {
            MaybeHttpsStream::Http(inner) => {
                if let Some(slot) = &slot {
                    slot.negotiated(false);
                }
                Self {
                    inner: MaybeHttpsStream::Http(inner),
                    tls_info: RefCell::new(None),
                    _slot: slot,
                    h1: true,
                    host_first: HostFirst::default(),
                    exception,
                }
            },
            MaybeHttpsStream::Https(tls_stream) => {
                let (_tcp, tls) = tls_stream.inner().get_ref();
                let mut tls_info = TlsHandshakeInfo::from_connection(tls);
                tls_info.used_certificate_exception = used_certificate_exception;
                let h2 = tls.alpn_protocol() == Some(ALPN_H2.as_bytes());
                if let Some(slot) = &slot {
                    slot.negotiated(h2);
                }

                Self {
                    inner: MaybeHttpsStream::Https(tls_stream),
                    tls_info: RefCell::new(Some(tls_info)),
                    _slot: slot,
                    h1: !h2,
                    host_first: HostFirst::default(),
                    exception,
                }
            },
        }
    }
}

impl<T> Connection for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn connected(&self) -> Connected {
        let connected = match &self.inner {
            MaybeHttpsStream::Http(stream) => stream.connected(),
            MaybeHttpsStream::Https(stream) => {
                let (tcp, tls) = stream.inner().get_ref();
                if tls.alpn_protocol() == Some(ALPN_H2.as_bytes()) {
                    tcp.inner().connected().negotiated_h2()
                } else {
                    tcp.inner().connected()
                }
            },
        };
        if let Some(info) = self.tls_info.borrow_mut().take() {
            connected.extra(info)
        } else {
            connected
        }
    }
}

impl<T> hyper::rt::Read for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<Result<(), io::Error>> {
        let this = self.get_mut();
        // A connection whose certificate exception has been withdrawn reads as closed, which is what ends
        // it and takes it out of the pool, and refuses to write, which is what stops a request handed
        // over in the same poll as the withdrawal. The waker goes to the link for the same reason the
        // read is answered: an idle connection is parked in this read and would not look again until the
        // server sent something, so withdrawing an exception would otherwise leave its connection idle in
        // the pool.
        if let Some(exception) = &this.exception {
            if exception.revoked.load(std::sync::atomic::Ordering::Relaxed) {
                return Poll::Ready(Ok(()));
            }
            *exception.reader.lock() = Some(cx.waker().clone());
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<T> hyper::rt::Write for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        let this = self.get_mut();
        if let Some(error) = this.withdrawn("poll_write") {
            return Poll::Ready(Err(error));
        }
        if !this.h1 {
            return std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        if this.host_first.pending.is_empty() {
            match host_first_head(buf) {
                Some(head) => {
                    this.host_first.pending = head;
                    this.host_first.sent = 0;
                },
                None => return std::pin::Pin::new(&mut this.inner).poll_write(cx, buf),
            }
        }
        // hyper hands the same bytes again after a partial write, so offset sent of buf is offset sent of the head.
        let fix = &mut this.host_first;
        let take = (fix.pending.len() - fix.sent).min(buf.len());
        let out = &fix.pending[fix.sent..fix.sent + take];
        match std::pin::Pin::new(&mut this.inner).poll_write(cx, out) {
            Poll::Ready(Ok(n)) => {
                fix.sent += n;
                if fix.sent >= fix.pending.len() {
                    fix.pending.clear();
                    fix.sent = 0;
                }
                Poll::Ready(Ok(n))
            },
            other => other,
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        if let Some(error) = self.withdrawn("poll_flush") {
            return Poll::Ready(Err(error));
        }
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        // HTTP/1: hyper then flattens each request head into one buffer, which HostFirst rewrites in place.
        !self.h1 && self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        if let Some(error) = self.withdrawn("poll_write_vectored") {
            return Poll::Ready(Err(error));
        }
        if self.h1 {
            let first = bufs.iter().find(|b| !b.is_empty()).map(|b| &**b).unwrap_or(&[]);
            return self.poll_write(cx, first);
        }
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

#[cfg(test)]
mod host_first_tests {
    use super::host_first_head;

    #[test]
    fn host_moves_after_the_request_line() {
        let head = b"GET /a.mp4 HTTP/1.1\r\nRange: bytes=0-\r\nUser-Agent: x\r\nHost: r2.example\r\n\r\nBODY";
        let out = host_first_head(head).unwrap();
        assert_eq!(&out[..], &b"GET /a.mp4 HTTP/1.1\r\nHost: r2.example\r\nRange: bytes=0-\r\nUser-Agent: x\r\n"[..]);
    }

    #[test]
    fn left_alone() {
        assert!(host_first_head(b"GET / HTTP/1.1\r\nHost: a\r\nX: y\r\n\r\n").is_none());
        assert!(host_first_head(b"GET / HTTP/1.1\r\nX: y\r\n").is_none());
        assert!(host_first_head(b"some body bytes\r\nHost: a\r\n\r\n").is_none());
        assert!(host_first_head(b"GET / HTTP/1.1\r\nX: y\r\n\r\n").is_none());
    }
}

impl<T, R> Service<Destination> for InstrumentedConnector<T, R>
where
    T: Service<Destination, Response = R> + Clone + Send + 'static,
    R: Connection + hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    T::Future: Send + 'static,
    T::Error: Into<BoxError>,
{
    type Response = InstrumentedStream<R>;
    type Error = BoxError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<InstrumentedStream<R>, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Destination) -> Self::Future {
        let target = dst.to_string();
        let origin = OriginKey::from_uri(&dst);
        let pool_key = origin_string(&dst);
        let mut inner = self.inner.clone();
        let gate = self.gate.clone();
        let prewarmed = self.prewarmed.clone();
        Box::pin(async move {
            let started = Instant::now();
            // A connection opened ahead for this origin (rel=preconnect) goes first, unless the
            // exception it was made under has been withdrawn since.
            if let Some(key) = &pool_key
                && let Some((stream, slot, report)) = prewarmed.take(key).await
                && !report.withdrawn()
            {
                net_phase(&format!("preconnected {target} (used)"), started);
                return Ok(InstrumentedStream::from_maybe_https_stream(
                    stream,
                    Some(slot),
                    report,
                ));
            }
            // At most six connections for an origin: wait for a share before opening one.
            let slot = match &origin {
                Some(key) => Some(gate.acquire(key).await),
                None => None,
            };
            let (stream, report) = match destination_port(&dst) {
                Some(port) => connect_for_port(port, inner.call(dst)).await,
                None => (inner.call(dst).await, ConnectReport::default()),
            };
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) => return Err(report.into_error(error.into())),
            };
            net_phase(&format!("connected {target} (dns+tcp+tls)"), started);
            Ok(InstrumentedStream::from_maybe_https_stream(
                stream, slot, report,
            ))
        })
    }
}

impl<T, R> InstrumentedConnector<T, R>
where
    T: Service<Destination, Response = R> + Clone + Send + 'static,
    R: Connection + hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    T::Future: Send + 'static,
    T::Error: Into<BoxError>,
{
    /// Open the connection (name, TCP, TLS) for `dst` ahead of the request that will want it. Does nothing if
    /// the origin has a connection already or one is being made.
    pub async fn preconnect(&self, dst: Destination) {
        let (Some(origin), Some(key)) = (OriginKey::from_uri(&dst), origin_string(&dst)) else {
            return;
        };
        if self.gate.live(&origin) > 0 || !self.prewarmed.begin(&key) {
            return;
        }
        let started = Instant::now();
        let target = dst.to_string();
        let slot = self.gate.acquire(&origin).await;
        let mut inner = self.inner.clone();
        let (result, report) = match destination_port(&dst) {
            Some(port) => connect_for_port(port, inner.call(dst)).await,
            None => (inner.call(dst).await, ConnectReport::default()),
        };
        match result {
            Ok(stream) => {
                net_phase(&format!("preconnected {target} (made)"), started);
                self.prewarmed.finish(&key, Some((stream, slot, report)));
                // A connection nobody wants within the idle time is closed.
                let prewarmed = self.prewarmed.clone();
                tokio::time::sleep(PRECONNECT_IDLE + Duration::from_millis(100)).await;
                prewarmed.sweep(&key);
            },
            Err(error) => {
                let error: BoxError = report.into_error(error.into());
                log::debug!("preconnect to {target} failed: {error}");
                self.prewarmed.finish(&key, None);
            },
        }
    }
}

pub type Connector = InstrumentedConnector<ServoHttpConnector>;
pub type TlsConfig = ClientConfig;

/// How many certificate exceptions and recorded failures the store keeps. Each entry is one
/// navigation that ended in a certificate error, so a session needs a handful; the bound is here so
/// a page that keeps failing handshakes cannot grow it without limit. 150 is the bound this engine
/// already puts on session state of the same kind: the cookie jar (`CookieStorage::new(150)`,
/// `resource_thread.rs`).
pub const MAX_CERTIFICATE_EXCEPTIONS: usize = 150;

/// One certificate exception: the host name and port of one connection, and the end-entity
/// certificate that connection presented when verification failed. RFC 9110 section 4.3.4 asks the
/// client to verify the identity of the server of an `https` origin, so an exception has to name all
/// three: a certificate accepted for `host:443` says nothing about `host:8443`, and nothing about
/// the same port on another host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateException {
    pub server_name: ServerName<'static>,
    pub port: u16,
    pub certificate: CertificateDer<'static>,
}

/// The name the exception store keys a host under. The same conversion hyper-rustls applies to the
/// authority of the connection, so the name the verifier recorded is the name the loader looks up: a
/// DNS name stays a DNS name and an address literal stays an address literal.
pub fn server_name_for_host(host: &str) -> Option<ServerName<'static>> {
    ServerName::try_from(host.to_owned()).ok()
}

/// The name in a form the store can keep: a verifier borrows it for one handshake and an exception
/// outlives the handshake.
fn owned_server_name(server_name: &ServerName<'_>) -> Option<ServerName<'static>> {
    server_name_for_host(&server_name.to_str())
}

/// The store's key for a host: the name as the connection knows it, in text. `ServerName::to_str`
/// borrows, so a set that outlives the handshake keeps a copy.
fn host_key(server_name: &ServerName<'_>) -> String {
    server_name.to_str().into_owned()
}

impl CertificateException {
    fn new(
        server_name: &ServerName<'_>,
        port: u16,
        certificate: &CertificateDer<'_>,
    ) -> Option<Self> {
        Some(Self {
            server_name: owned_server_name(server_name)?,
            port,
            certificate: certificate.clone().into_owned(),
        })
    }
}

/// A certificate that failed verification, kept until the session ends. `token` names it: the engine
/// writes it into its own error document and the document's own request carries it back, so the
/// certificate itself never travels through the page for the network layer to trust.
#[derive(Clone, Debug)]
struct RecordedFailure {
    token: Vec<u8>,
    exception: CertificateException,
}

/// One connection that a certificate exception is what let through, as the exception store remembers
/// it: the exception it stands on, whether that exception still does, and the task reading from it.
///
/// The pool this engine connects through offers nothing that names a connection:
/// `hyper_util::client::legacy::Builder` (0.1.21) has `pool_max_idle_per_host`, `pool_idle_timeout`,
/// `pool_timer` and `retry_canceled_requests`, and `Client` itself only `request` and `get`, so an idle
/// connection cannot be listed, taken back or closed from here. What hyper does watch is the
/// connection's own reads: an idle HTTP/1 connection is polled for the peer closing
/// (`hyper::proto::h1::Dispatch::poll`, `poll_read_keep_alive` -> `Conn::require_empty_read`, "found EOF
/// on idle connection, closing"), and a connection task that has ended is what the pool drops on
/// checkout (`pool::Checkout::poll_waiter` -> `Error::CheckedOutClosedValue`, which
/// `Client::connection_for` retries with a new connection). So a withdrawn exception makes this
/// connection read as closed, and wakes the task parked in the read so an idle connection notices the
/// withdrawal now instead of when the server next sends a byte. A read alone is not enough: a withdrawal
/// that lands after the read step of a poll reaches no read in that poll, because
/// `hyper::proto::h1::dispatch::poll_loop` (1.12.0:173-175) reads, then writes, then flushes, so the
/// write and the flush are refused as well. See [`InstrumentedStream::withdrawn`].
#[derive(Debug)]
struct ExceptionLink {
    exception: CertificateException,
    revoked: std::sync::atomic::AtomicBool,
    reader: Mutex<Option<Waker>>,
}

/// 128 bits of the operating system random source as hex, so the token survives a trip through a JS
/// string unchanged and nobody can guess which failure comes next.
fn mint_failure_token() -> Vec<u8> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let mut token = Vec::with_capacity(bytes.len() * 2);
    for byte in bytes {
        token.push(DIGITS[usize::from(byte >> 4)]);
        token.push(DIGITS[usize::from(byte & 0x0f)]);
    }
    token
}

/// This data structure is used to track certificate verification errors and the exceptions a person
/// has agreed to for them. It tracks:
///  - The (host, port, certificate) triples to ignore verification errors for,
///  - The certificates that failed verification, each with the one-use token its error document got, and
///  - The live connections that stand on one of those exceptions, so that withdrawing one reaches every
///    connection the pool is holding, of that exception and of every other: the exception route makes a
///    connection read as closed and refuse to write, which is how hyper ends it, and wakes the task parked
///    in its read so an idle connection is noticed now rather than when the server next sends a byte.
#[derive(Clone, Debug, Default)]
pub struct CertificateErrorOverrideManager(Arc<Mutex<CertificateErrorOverrideManagerInternal>>);

#[derive(Clone, Debug, Default)]
struct CertificateErrorOverrideManagerInternal {
    exceptions: Vec<CertificateException>,
    failures: Vec<RecordedFailure>,
    /// The hosts a certificate exception has been made or used for, by name and without a port.
    /// rustls resumes a session without looking at the certificate again (`src/client/tls13.rs:580`
    /// of the rustls in `~/.cargo`: "We *don't* reverify the certificate chain here"), and it keys
    /// its sessions by server name alone (`src/client/handy.rs:74`), so a session of such a host
    /// would stand in for the certificate the exception is bound to. Nothing takes a host out of
    /// here: an exception that was withdrawn is still a reason to look at the next certificate.
    exception_hosts: HashSet<String>,
    /// The live connections that stand on an exception, so that withdrawing one can end them. Weak, and
    /// one link per connection rather than one per exception, because a connection parked in its read
    /// waits on the waker of its own link: two connections on one exception have two wakers to wake.
    /// A connection that ends by itself leaves nothing behind but a hole in this list, which the next
    /// registration or withdrawal sweeps away.
    exception_links: Vec<Weak<ExceptionLink>>,
}

impl CertificateErrorOverrideManagerInternal {
    /// Drop the exceptions over the bound, and end the connections that stood on one that was evicted:
    /// an exception the store gave up to stay bounded no longer vouches for anything.
    fn evict_overflow(&mut self) {
        let overflow = self
            .exceptions
            .len()
            .saturating_sub(MAX_CERTIFICATE_EXCEPTIONS);
        let evicted: Vec<CertificateException> = self.exceptions.drain(..overflow).collect();
        self.withdraw_exceptions(|kept| evicted.iter().any(|evicted| evicted == kept));
    }

    /// End the connections that stood on an exception this change removes, every one of them that this
    /// store can still reach: an exception of another host or port is untouched by it, and a connection
    /// that ended by itself is dropped from the list as the sweep goes by. An exception that leaves the
    /// store is replaced by an identical one only by `add_exception` and `accept_failure`, which do not
    /// call this: the same host, port and certificate still vouches for the same connection.
    fn withdraw_exceptions(&mut self, withdrawn: impl Fn(&CertificateException) -> bool) {
        self.exception_links.retain(|link| {
            let Some(link) = link.upgrade() else {
                return false;
            };
            if !withdrawn(&link.exception) {
                return true;
            }
            link.revoked
                .store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(reader) = link.reader.lock().take() {
                reader.wake();
            }
            false
        });
    }
}

impl CertificateErrorOverrideManager {
    pub fn new() -> Self {
        Self(Default::default())
    }

    /// Accept `certificate` for one host and port although normal verification failed. The internal
    /// exception route and the embedder's own tests are the only callers: an exception is made from
    /// a failure the network layer recorded itself, never from bytes a page sent.
    pub fn add_exception(
        &self,
        server_name: ServerName<'static>,
        port: u16,
        certificate: &CertificateDer<'static>,
    ) {
        let exception = CertificateException {
            server_name,
            port,
            certificate: certificate.clone(),
        };
        let mut internal = self.0.lock();
        internal
            .exception_hosts
            .insert(host_key(&exception.server_name));
        internal.exceptions.retain(|kept| *kept != exception);
        internal.exceptions.push(exception);
        internal.evict_overflow();
    }

    /// The link of a connection that an exception for exactly this host, port and certificate is what
    /// let through, and nothing if there is no such exception. Naming the host (which is how it loses
    /// TLS session resumption) and linking the connection (which is how it ends with its exception)
    /// happen in the one decision the verifier makes, under the one lock, so the two cannot disagree, and
    /// the link joins the store's live connections at the same moment: a withdrawal that lands before the
    /// handshake ends reaches the connection this handshake is making.
    fn note_exception_used(
        &self,
        server_name: &ServerName<'_>,
        port: u16,
        certificate: &CertificateDer<'_>,
    ) -> Option<Arc<ExceptionLink>> {
        let mut internal = self.0.lock();
        let exception = internal
            .exceptions
            .iter()
            .find(|exception| {
                exception.server_name == *server_name
                    && exception.port == port
                    && exception.certificate == *certificate
            })?
            .clone();
        internal.exception_hosts.insert(host_key(server_name));
        let link = Arc::new(ExceptionLink {
            exception,
            revoked: std::sync::atomic::AtomicBool::new(false),
            reader: Mutex::new(None),
        });
        internal
            .exception_links
            .retain(|kept| kept.strong_count() > 0);
        internal.exception_links.push(Arc::downgrade(&link));
        Some(link)
    }

    /// Whether a certificate exception has been made or used for this host, at any port. This is why
    /// the host is handed no TLS session: a resumed handshake shows nobody the certificate.
    fn is_exception_host(&self, server_name: &ServerName<'_>) -> bool {
        self.0
            .lock()
            .exception_hosts
            .contains(&host_key(server_name))
    }

    /// Drop the exception for exactly this host, port and certificate, and end the connections that
    /// stood on it. True if there was one.
    pub fn remove_exception(
        &self,
        server_name: &ServerName<'_>,
        port: u16,
        certificate: &CertificateDer<'_>,
    ) -> bool {
        let mut internal = self.0.lock();
        let named = |kept: &CertificateException| {
            kept.server_name == *server_name
                && kept.port == port
                && kept.certificate == *certificate
        };
        let before = internal.exceptions.len();
        internal.exceptions.retain(|kept| !named(kept));
        let removed = internal.exceptions.len() != before;
        if removed {
            internal.withdraw_exceptions(named);
        }
        removed
    }

    /// Drop every exception: the embedder calls this when it clears site data or ends a private
    /// session. Recorded failures go with them, since no exception may be made for a failure the
    /// person has left behind, and every connection standing on an exception ends, since the pool
    /// offers no other way to reach one.
    pub fn clear_exceptions(&self) {
        let mut internal = self.0.lock();
        internal.exceptions.clear();
        internal.failures.clear();
        internal.withdraw_exceptions(|_| true);
    }

    /// How many exceptions the store holds, so the embedder can report or bound what a session carries.
    pub fn exception_count(&self) -> usize {
        self.0.lock().exceptions.len()
    }

    /// How many failed certificates are waiting for a decision.
    pub fn failure_count(&self) -> usize {
        self.0.lock().failures.len()
    }

    /// Whether an exception covers exactly this host, port and end-entity certificate.
    pub fn has_exception(
        &self,
        server_name: &ServerName<'_>,
        port: u16,
        certificate: &CertificateDer<'_>,
    ) -> bool {
        self.0.lock().exceptions.iter().any(|exception| {
            exception.server_name == *server_name
                && exception.port == port
                && exception.certificate == *certificate
        })
    }

    /// Keep a certificate that failed verification for this host and port, named by a token nobody can
    /// guess. The token comes back, so the connect that recorded it is the only one that can name it.
    ///
    /// A certificate that fails again for the same host, port and certificate is the same failure and
    /// keeps the token it was given. One page can make more than one connect to a host that fails - the
    /// document, and the `/favicon.ico` the engine asks for once the page has loaded - and only the
    /// first one's token reached the error document, so a new token for the second connect would leave
    /// that page naming a failure the store no longer holds.
    ///
    /// A different certificate on the same host and port is a different failure and gets its own token:
    /// an exception is bound to one certificate, so the two cannot be decided together.
    fn record_failure(
        &self,
        server_name: &ServerName<'_>,
        port: u16,
        certificate: &CertificateDer<'_>,
    ) -> Option<Vec<u8>> {
        let Some(exception) = CertificateException::new(server_name, port, certificate) else {
            warn!("Could not keep a name for a certificate that failed verification");
            return None;
        };
        let mut internal = self.0.lock();
        if let Some(kept) = internal
            .failures
            .iter()
            .find(|kept| kept.exception == exception)
        {
            return Some(kept.token.clone());
        }
        let failure = RecordedFailure {
            token: mint_failure_token(),
            exception,
        };
        internal.failures.push(failure.clone());
        let overflow = internal
            .failures
            .len()
            .saturating_sub(MAX_CERTIFICATE_EXCEPTIONS);
        internal.failures.drain(..overflow);
        Some(failure.token)
    }

    /// The token that names the failure recorded for this host and port, for the error document of
    /// the navigation that hit it. `None` when the network layer recorded nothing for this pair.
    pub fn failure_token(&self, server_name: &ServerName<'_>, port: u16) -> Option<Vec<u8>> {
        self.0
            .lock()
            .failures
            .iter()
            .rev()
            .find(|failure| {
                failure.exception.server_name == *server_name && failure.exception.port == port
            })
            .map(|failure| failure.token.clone())
    }

    /// Make the exception for the recorded failure `token` names. The failure is taken out as it is
    /// used, so one token opens one connection and cannot be spent twice.
    pub fn accept_failure(&self, token: &[u8]) -> Option<CertificateException> {
        let mut internal = self.0.lock();
        let index = internal
            .failures
            .iter()
            .rposition(|failure| failure.token == token)?;
        let failure = internal.failures.remove(index);
        internal
            .exception_hosts
            .insert(host_key(&failure.exception.server_name));
        internal
            .exceptions
            .retain(|kept| *kept != failure.exception);
        internal.exceptions.push(failure.exception.clone());
        internal.evict_overflow();
        Some(failure.exception)
    }
}

/// The connection a `verify_server_cert` call belongs to. hyper's connector has the destination and
/// puts this around the connect: rustls hands a verifier the server name only, so the port an
/// exception is bound to has to come from the connection, and the fact that an exception is what let
/// a handshake through has to get back out of the verifier to reach the security information.
#[derive(Clone)]
struct ConnectContext {
    port: u16,
    exception: Arc<Mutex<Option<Arc<ExceptionLink>>>>,
    failure_token: Arc<Mutex<Option<Vec<u8>>>>,
}

tokio::task_local! {
    static CONNECTION: ConnectContext;
}

/// What a verifier, running inside the handshake, knows about this connection.
fn with_connection<T>(connect: impl FnOnce(&ConnectContext) -> T) -> Option<T> {
    CONNECTION.try_with(connect).ok()
}

/// What one TLS handshake left behind: the exception that let it through, if an exception is what let
/// it through, and the token of a certificate this handshake's verifier refused and recorded. The
/// token belongs to the connect that recorded it, so the request that comes after a refused
/// certificate cannot borrow the token of an earlier one for the same host and port.
#[derive(Debug, Default)]
pub struct ConnectReport {
    exception: Option<Arc<ExceptionLink>>,
    failure_token: Option<Vec<u8>>,
}

impl ConnectReport {
    /// Whether the exception this connection stands on is gone, which is how a connection opened ahead
    /// of a request (rel=preconnect) is refused once its exception has been withdrawn.
    fn withdrawn(&self) -> bool {
        self.exception
            .as_ref()
            .is_some_and(|exception| exception.revoked.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The error of a connect that failed, with this connect's recorded failure named in it, so the
    /// token reaches the request that caused it through the error and through nothing else.
    fn into_error(self, error: BoxError) -> BoxError {
        match self.failure_token {
            Some(token) => Box::new(RecordedCertificateFailure {
                token,
                source: error,
            }),
            None => error,
        }
    }
}

/// A certificate this connection's verifier refused and recorded, riding on the error the connect
/// failed with. It says nothing about the certificate: the token is the only thing the error document
/// of the navigation gets.
#[derive(Debug)]
pub struct RecordedCertificateFailure {
    token: Vec<u8>,
    source: BoxError,
}

impl RecordedCertificateFailure {
    /// The token naming the recorded failure, which the error document posts back to add the
    /// exception for exactly this host, port and certificate.
    pub fn token(&self) -> &[u8] {
        &self.token
    }
}

impl fmt::Display for RecordedCertificateFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.source)
    }
}

impl Error for RecordedCertificateFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.source)
    }
}

/// The recorded failure of the connect an error came out of, if that connect recorded one. A later
/// error for the same host and port - a reset, a refusal - names no failure and gets an ordinary
/// network error.
pub fn recorded_certificate_failure<'a>(
    error: &'a (dyn Error + 'static),
) -> Option<&'a RecordedCertificateFailure> {
    let mut cause = Some(error);
    while let Some(current) = cause {
        if let Some(failure) = current.downcast_ref::<RecordedCertificateFailure>() {
            return Some(failure);
        }
        cause = current.source();
    }
    None
}

/// Drive `connect` (name, TCP and TLS) as the connection to `port`, so that an exception is consulted
/// for this host and port only. Returns what the connect returned, with what its handshake left
/// behind.
pub async fn connect_for_port<F: Future>(port: u16, connect: F) -> (F::Output, ConnectReport) {
    let connection = ConnectContext {
        port,
        exception: Arc::new(Mutex::new(None)),
        failure_token: Arc::new(Mutex::new(None)),
    };
    let output = CONNECTION.scope(connection.clone(), connect).await;
    let report = ConnectReport {
        exception: connection.exception.lock().clone(),
        failure_token: connection.failure_token.lock().clone(),
    };
    (output, report)
}

#[derive(Clone, Debug, Default)]
pub enum CACertificates<'de> {
    #[default]
    Default,
    Override(Vec<CertificateDer<'de>>),
}

/// Create a [TlsConfig] to use for managing a HTTP connection. This currently creates
/// a rustls [ClientConfig].
///
/// FIXME: The `ignore_certificate_errors` argument ignores all certificate errors. This
/// is used when running the WPT tests, because rustls currently rejects the WPT certificiate.
/// See <https://github.com/servo/servo/issues/30080>
#[servo_tracing::instrument(skip_all)]
pub fn create_tls_config(
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
) -> TlsConfig {
    create_tls_config_with_sessions(
        ca_certificates,
        ignore_certificate_errors,
        override_manager.clone(),
        Resumption::store(Arc::new(ExceptionBoundSessions::new(
            TLS_SESSIONS_KEPT,
            override_manager,
        ))),
    )
}

/// How many TLS sessions (tickets) one client keeps. rustls' default is 256; Chromium keeps 1024 in its
/// `SSLClientSessionCache`.
pub const TLS_SESSIONS_KEPT: usize = 1024;

/// The sessions one client keeps, with the rule a certificate exception adds: a host an exception has
/// been made for is handed no session and keeps none. rustls shows its session store the server name
/// and nothing else - every method of `rustls::client::ClientSessionStore` (`src/client/client_conn.rs:44`
/// of the rustls in `~/.cargo`) takes a `ServerName` - and its own in-memory store is keyed by that
/// name alone (`src/client/handy.rs:74`), so a store of ours cannot tell one port of a host from
/// another and the rule falls on the whole host. That is the careful way round: a host that ever took
/// an exception is examined again on every connection instead.
#[derive(Debug)]
pub struct ExceptionBoundSessions {
    inner: ClientSessionMemoryCache,
    override_manager: CertificateErrorOverrideManager,
}

impl ExceptionBoundSessions {
    pub fn new(kept: usize, override_manager: CertificateErrorOverrideManager) -> Self {
        Self {
            inner: ClientSessionMemoryCache::new(kept),
            override_manager,
        }
    }

    fn blocked(&self, server_name: &ServerName<'_>) -> bool {
        self.override_manager.is_exception_host(server_name)
    }
}

impl ClientSessionStore for ExceptionBoundSessions {
    /// Which group the server chose for the key exchange: no key material and no certificate, so it
    /// is kept for every host.
    fn set_kx_hint(&self, server_name: ServerName<'static>, group: NamedGroup) {
        self.inner.set_kx_hint(server_name, group);
    }

    fn kx_hint(&self, server_name: &ServerName<'_>) -> Option<NamedGroup> {
        self.inner.kx_hint(server_name)
    }

    fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        if self.blocked(&server_name) {
            return;
        }
        self.inner.set_tls12_session(server_name, value);
    }

    fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        if self.blocked(server_name) {
            return None;
        }
        self.inner.tls12_session(server_name)
    }

    fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
        self.inner.remove_tls12_session(server_name);
    }

    fn insert_tls13_ticket(
        &self,
        server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        if self.blocked(&server_name) {
            return;
        }
        self.inner.insert_tls13_ticket(server_name, value);
    }

    fn take_tls13_ticket(
        &self,
        server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        if self.blocked(server_name) {
            return None;
        }
        self.inner.take_tls13_ticket(server_name)
    }
}

/// [`create_tls_config`] with the session store given: a [`Resumption`] over any
/// `rustls::client::ClientSessionStore`, so a Juno system service can hold the tickets for every app and a
/// second connection to a host, from any of them, skips the certificate exchange. A host a certificate
/// exception has been made for is the one thing such a store must not do that for, which is what
/// [`ExceptionBoundSessions`] is for.
#[servo_tracing::instrument(skip_all)]
pub fn create_tls_config_with_sessions(
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
    resumption: Resumption,
) -> TlsConfig {
    let verifier = CertificateVerificationOverrideVerifier::new(
        ca_certificates,
        ignore_certificate_errors,
        override_manager,
    );
    // TODO: After <https://github.com/rustls/rustls-platform-verifier/pull/204> is merged,
    // `dangerous` can be removed.
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.resumption = resumption;
    config
}

#[derive(Clone)]
struct TokioExecutor {}

impl<F> Executor<F> for TokioExecutor
where
    F: Future<Output = ()> + 'static + std::marker::Send,
{
    fn execute(&self, fut: F) {
        spawn_task(fut);
    }
}

static CRYPTO_PROVIDER_CACHE: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    CryptoProvider::get_default()
        .cloned()
        // The embedder should have initialized the default crypto provider before
        // initializing servo, so this should never fail.
        .unwrap_or_else(|| {
            warn!("Default crypto provider not initialized before first access in connector.");
            Arc::new(rustls_graviola::default_provider())
        })
});

/// A cache for the default rustls platform verifier.
///
/// Instantiating a new verifier can be expensive, since it can read through all certificates:
/// <https://github.com/rustls/rustls-platform-verifier/blob/996b1c903491641b17b3c9afb65d1352f6fc6b76/rustls-platform-verifier/src/verification/others.rs#L92>
static RUSTLS_PLATFORM_VERIFIER_CACHE: LazyLock<Arc<rustls_platform_verifier::Verifier>> =
    LazyLock::new(|| {
        Arc::new(
            // LucinaNet: Juno has no system CA store, so the roots travel with the binary. System roots
            // still count when a system has them.
            rustls_platform_verifier::Verifier::new_with_extra_roots(
                webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned(),
                CRYPTO_PROVIDER_CACHE.clone(),
            )
            .expect("Could not initialize platform certificate verifier"),
        )
    });

/// Prewarm the TLS stack to speed up the first connection
///
/// Currently, this force-seeds the crypto provider (from graviola),
/// which with aws-lc took around 30-50ms according to samply, spent in
/// `tree_jitter_initialize_once`. If we don't call this function, then
/// the initialization will happen much later, on a tokio runtime thread.
#[inline]
pub fn prewarm_tls() {
    #[servo_tracing::instrument]
    fn prewarm_tls_impl() {
        let mut sink = [0u8; 32];
        // The first access can be slow, if the provider needs to gather entropy.
        let _ = CRYPTO_PROVIDER_CACHE.secure_random.fill(&mut sink);
        // Note: We don't need to explicitly force initialize RUSTLS_PLATFORM_VERIFIER_CACHE,
        // since the resource manager thread will do that during startup.
    }

    if let Err(error) = std::thread::Builder::new()
        .name("Net-TLS-prewarm".into())
        .spawn(prewarm_tls_impl)
    {
        warn!("Failed to spawn thread to prewarm TLS: {error:?}");
    }
}

#[derive(Debug)]
struct CertificateVerificationOverrideVerifier {
    main_verifier: Arc<dyn ServerCertVerifier>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
}

impl CertificateVerificationOverrideVerifier {
    fn new(
        ca_certficates: CACertificates<'static>,
        ignore_certificate_errors: bool,
        override_manager: CertificateErrorOverrideManager,
    ) -> Self {
        // From <https://github.com/rustls/rustls-platform-verifier/blob/main/README.md>:
        // > Some manual setup is required, outside of cargo, to use this crate on
        // > Android. In order to use Android's certificate verifier, the crate needs to
        // > call into the JVM. A small Kotlin component must be included in your app's
        // > build to support rustls-platform-verifier.
        //
        // Since we cannot count on embedders to do this setup, just stick with webpki roots
        // on Android.
        let use_webpki_roots = cfg!(target_os = "android") || pref!(network_use_webpki_roots);
        let main_verifier = if !use_webpki_roots {
            let verifier = match ca_certficates {
                CACertificates::Default => RUSTLS_PLATFORM_VERIFIER_CACHE.clone(),
                // Android doesn't support `Verifier::new_with_extra_roots`, but currently Android
                // never uses the platform verifier at all.
                CACertificates::Override(_certificates) => {
                    #[cfg(target_os = "android")]
                    unreachable!("Android should always use the WebPKI verifier.");
                    #[cfg(not(target_os = "android"))]
                    {
                        let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
                            _certificates,
                            CRYPTO_PROVIDER_CACHE.clone(),
                        )
                        .expect("Could not initialize platform certificate verifier");
                        Arc::new(verifier)
                    }
                },
            };
            verifier as Arc<dyn ServerCertVerifier>
        } else {
            let mut root_store =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            match ca_certficates {
                CACertificates::Default => {},
                CACertificates::Override(certificates) => {
                    for certificate in certificates {
                        if root_store.add(certificate).is_err() {
                            log::error!("Could not add an override certificate.");
                        }
                    }
                },
            }
            rustls::client::WebPkiServerVerifier::builder(root_store.into())
                .build()
                .expect("Could not initialize platform certificate verifier.")
                as Arc<dyn ServerCertVerifier>
        };

        Self {
            main_verifier,
            ignore_certificate_errors,
            override_manager,
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for CertificateVerificationOverrideVerifier {
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.main_verifier.supported_verify_schemes()
    }

    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let started = std::time::Instant::now();
        let verified = self.main_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        net_phase("certificate verification", started);
        let error = match verified {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };

        if self.ignore_certificate_errors {
            warn!("Ignoring certficate error: {error:?}");
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }

        // The port of this connection. Without it an exception could not be bound to a port, so
        // nothing is accepted on one and nothing is recorded for the error document either.
        let Some(connection) = with_connection(|connection| connection.clone()) else {
            warn!("Certificate error on a connection with no port recorded: {error:?}");
            return Err(error);
        };

        // If there's an exception for this host, port and certificate, accept it, and remember that
        // this connection stands on it: taking the exception away ends the connection, and from now
        // on every connection to this host is examined by this verifier rather than by a session
        // ticket that skips the certificate.
        if let Some(exception) =
            self.override_manager
                .note_exception_used(server_name, connection.port, end_entity)
        {
            *connection.exception.lock() = Some(exception);
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        // The token of the failure this verifier recorded goes to the connect that made it, and
        // nowhere else.
        if let Some(token) =
            self.override_manager
                .record_failure(server_name, connection.port, end_entity)
        {
            *connection.failure_token.lock() = Some(token);
        }
        Err(error)
    }
}

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;

#[derive(Debug)]
/// The error type for the MaybeProxyConnector
pub enum ConnectionError {
    HttpError(BoxError),
    // It looks like currently the type is not exported.
    ProxyError(BoxError),
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ConnectionError::HttpError(error) => error.source(),
            ConnectionError::ProxyError(error) => error.source(),
        }
    }
}

#[derive(Clone)]
/// A proxy connector. This will automatically open a proxy connection if the uri matches the proxy uri.
/// Also respects 'no_proxy'.
pub struct ProxyConnector {
    /// A client without proxy for `no_proxy` matches.
    client: ServoHttpConnector,
    /// Matcher to see if we should forward to the proxy or not.
    matcher: std::sync::Arc<hyper_util::client::proxy::matcher::Matcher>,
}

impl ProxyConnector {
    fn new(resolver: Arc<dyn Resolver>) -> Self {
        let matcher_builder = hyper_util::client::proxy::matcher::Matcher::builder()
            .http(servo_config::pref!(network_http_proxy_uri))
            .https(servo_config::pref!(network_https_proxy_uri))
            .no(servo_config::pref!(network_http_no_proxy));
        ProxyConnector {
            client: ServoHttpConnector::new(resolver),
            matcher: std::sync::Arc::new(matcher_builder.build()),
        }
    }
}

// Just forward everything to the inner type except that we modify the errors returned.
impl Service<Destination> for ProxyConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.client
            .poll_ready(cx)
            .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)))
    }

    fn call(&mut self, req: Destination) -> Self::Future {
        match self.matcher.intercept(&req) {
            Some(intercept) => {
                let mut tunnel = Tunnel::new(intercept.uri().clone(), self.client.clone());
                let final_tunnel = if let Some(auth) = intercept.basic_auth() {
                    tunnel.with_auth(auth.clone())
                } else {
                    tunnel
                }
                .call(req)
                .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)));
                Box::pin(final_tunnel)
            },
            None => Box::pin(
                self.client
                    .call(req)
                    .map_err(|error| ConnectionError::ProxyError(BoxError::from(error))),
            ),
        }
    }
}

pub type HyperClient = Client<InstrumentedConnector<ProxyConnector>, BoxedBody>;

/// hyper's client behind the origin gate: what the fetch code sends requests through.
#[derive(Clone)]
pub struct ServoClient {
    client: HyperClient,
    gate: Arc<OriginGate>,
    connector: InstrumentedConnector<ProxyConnector>,
    resolver: Arc<dyn Resolver>,
}

type ClientResponse = http::Response<hyper::body::Incoming>;
type ClientError = hyper_util::client::legacy::Error;

impl ServoClient {
    /// Send a request. A request to an origin with no connection yet waits for the first request of that origin
    /// to make one (see [`OriginGate`]); the rest go straight to hyper.
    pub fn request(
        &self,
        request: http::Request<BoxedBody>,
    ) -> BoxFuture<Result<ClientResponse, ClientError>> {
        let client = self.client.clone();
        let gate = self.gate.clone();
        Box::pin(async move {
            let probe = match OriginKey::from_uri(request.uri()) {
                Some(key) => gate.enter(&key).await,
                None => None,
            };
            let result = client.request(request).await;
            // Headers are in (or the request failed): the connection is in hyper's pool for the others.
            drop(probe);
            result
        })
    }

    /// `rel=preconnect`: name, TCP and TLS for `url`'s origin now, for the first request to use.
    pub fn preconnect(&self, url: &url::Url) {
        let Some(dst) = origin_uri(url) else { return };
        let connector = self.connector.clone();
        crate::async_runtime::runtime_handle().spawn(async move {
            connector.preconnect(dst).await;
        });
    }

    /// `rel=dns-prefetch`: the address of `url`'s host, into the cache.
    pub fn dns_prefetch(&self, url: &url::Url) {
        if let Some(host) = url.host_str() {
            self.resolver.prefetch(&replace_host(host));
        }
    }

    /// The gate, for tests and for the memory report.
    pub fn gate(&self) -> &Arc<OriginGate> {
        &self.gate
    }
}

/// `scheme://host[:port]/` as the connector is asked for it.
fn origin_uri(url: &url::Url) -> Option<Destination> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    Destination::builder()
        .scheme(url.scheme())
        .authority(authority)
        .path_and_query("/")
        .build()
        .ok()
}

pub fn create_http_client(tls_config: TlsConfig) -> ServoClient {
    create_http_client_with_resolver(tls_config, Arc::new(DnsCache::system()))
}

/// [`create_http_client`] with the name service given, for a system-wide resolver or a test.
pub fn create_http_client_with_resolver(
    tls_config: TlsConfig,
    resolver: Arc<dyn Resolver>,
) -> ServoClient {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls_config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(ProxyConnector::new(resolver.clone()));
    let gate = Arc::new(OriginGate::default());
    let connector = InstrumentedConnector::new(connector, gate.clone());

    let client = Client::builder(TokioExecutor {})
        .http1_title_case_headers(true)
        .http2_max_header_list_size(HTTP2_MAX_HEADER_LIST_SIZE)
        // This is necessary to allow hyper to perform various background tasks for HTTP/2.
        .timer(TokioTimer::new())
        // This is necessary for hyper to reap unused idle keep-alive connections.
        .pool_timer(TokioTimer::new())
        // Other browsers control the maximum connections per host, typically set to 6, but hyper
        // does not allow controlling this directly. LucinaNet: the origin gate holds that limit
        // (`MAX_CONNECTIONS_PER_ORIGIN`); this one bounds the idle ones kept.
        .pool_max_idle_per_host(crate::origin_gate::MAX_CONNECTIONS_PER_ORIGIN)
        .build(connector.clone());
    ServoClient {
        client,
        gate,
        connector,
        resolver,
    }
}
