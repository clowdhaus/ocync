//! MITM proxy core - TCP accept, HTTP/1.1 CONNECT handling, TLS
//! termination, upstream forwarding, and per-request JSONL logging.
//!
//! Each accepted TCP connection is driven by a single tokio task. After
//! the CONNECT handshake we hand the decrypted TLS stream to hyper's
//! HTTP/1.1 server, which calls [`handle_request`] once per request on
//! that connection. Keep-alive and pipelined requests work out of the
//! box because hyper owns the framing.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::header::{
    CONNECTION, CONTENT_LENGTH, HOST, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER,
    TRANSFER_ENCODING, UPGRADE,
};
use http::uri::Authority;
use http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyDataStream, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rustls::ServerConfig;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde::Serialize;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, warn};

use crate::ca::CaSigner;

/// Body type we build for proxied responses. Wraps a byte stream coming
/// from reqwest and reports per-chunk sizes upstream via the counter.
type ProxyBody = http_body_util::combinators::UnsyncBoxBody<Bytes, BodyError>;

/// Opaque error type for streamed proxy bodies.
#[derive(Debug, thiserror::Error)]
#[error("proxy body: {0}")]
pub(crate) struct BodyError(String);

/// Single proxied request/response, emitted as one JSONL entry.
///
/// Field names match `xtask::bench::proxy::ProxyEntry` so downstream
/// aggregation in the benchmark harness is unchanged.
#[derive(Debug, Serialize)]
struct ProxyEntry<'a> {
    timestamp: String,
    method: &'a str,
    host: &'a str,
    url: &'a str,
    request_bytes: u64,
    response_bytes: u64,
    status: u16,
    duration_ms: u64,
    /// CDN cache status from the upstream `X-Cache` response header
    /// (e.g. `"Hit from cloudfront"`, `"Miss from cloudfront"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    x_cache: Option<&'a str>,
    /// Seconds since the CDN cached this response, from the `Age` header.
    #[serde(skip_serializing_if = "Option::is_none")]
    age: Option<u64>,
}

/// Append-only JSONL log writer, shared across all proxy tasks.
///
/// Serializes all writes through a `Mutex` so concurrent requests don't
/// interleave partial JSON objects on disk. The mutex is held only for
/// the final serialize+write+newline - entries are built without the
/// lock held.
#[derive(Debug)]
pub(crate) struct LogWriter {
    file: Mutex<File>,
    path: PathBuf,
}

impl LogWriter {
    /// Open `path` for appending, truncating anything already there so a
    /// fresh benchmark run starts with a clean log.
    pub(crate) async fn create(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .await?;
        Ok(Self {
            file: Mutex::new(file),
            path: path.to_path_buf(),
        })
    }

    async fn write_entry(&self, entry: &ProxyEntry<'_>) {
        let line = match serde_json::to_string(entry) {
            Ok(s) => s,
            Err(e) => {
                error!(error = %e, "failed to serialize proxy entry");
                return;
            }
        };
        let mut guard = self.file.lock().await;
        if let Err(e) = guard.write_all(line.as_bytes()).await {
            error!(error = %e, path = %self.path.display(), "failed to write proxy log");
            return;
        }
        if let Err(e) = guard.write_all(b"\n").await {
            error!(error = %e, path = %self.path.display(), "failed to write proxy log newline");
        }
    }
}

/// Main accept loop. Spawns one task per inbound connection.
pub(crate) async fn serve(
    listen: SocketAddr,
    ca: Arc<CaSigner>,
    log: Arc<LogWriter>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Build a reqwest client once and share it. Native roots (via the
    // `rustls-tls-native-roots` feature in Cargo.toml) so origin certs
    // validate against the same trust store as the tools under test --
    // the proxy's own CA cert goes *in* the client's trust store, but
    // the proxy itself validates origin certs normally.
    //
    // `Policy::none()` is critical: Docker Hub responds to blob GETs
    // with 302 redirects to pre-signed S3 URLs that are tied to the
    // origin host. Following redirects inside the proxy would rewrite
    // the Host header and break the S3 signature. The client under
    // test (ocync) will follow the 302 itself and open a new CONNECT
    // for the S3 host, which is what lets the signature verify.
    //
    // `http1_only()`: the proxy serves HTTP/1.1 to clients (hyper
    // http1::Builder). Upstream must also be HTTP/1.1 to avoid protocol
    // mismatches. Cargo feature unification means the workspace `http2`
    // feature bleeds into this binary; without this pin, reqwest would
    // negotiate H2 with origins like cgr.dev (Google Frontend), which
    // returns 502 on H2 connections.
    let client = |max_idle| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .pool_max_idle_per_host(max_idle)
            .build()
            .map_err(|e| format!("reqwest client: {e}"))
    };
    let upstream = Upstream {
        pooled: client(32)?,
        fresh: client(0)?,
    };

    let listener = TcpListener::bind(listen).await?;
    tracing::info!(%listen, "bench-proxy listening");

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            accept = listener.accept() => {
                let (stream, peer) = match accept {
                    Ok(conn) => conn,
                    Err(e) => {
                        warn!(error = %e, "accept failed, skipping connection");
                        continue;
                    }
                };
                let ca = ca.clone();
                let log = log.clone();
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, ca, log, upstream).await {
                        debug!(%peer, error = %e, "connection closed with error");
                    }
                });
            }
            _ = &mut shutdown => {
                tracing::info!("shutdown signal received, exiting accept loop");
                return Ok(());
            }
        }
    }
}

/// Wait for SIGTERM or SIGINT, whichever comes first.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Handle a single client connection. Expects an HTTP/1.1 CONNECT; all
/// other methods are rejected with 405.
async fn handle_connection(
    stream: TcpStream,
    ca: Arc<CaSigner>,
    log: Arc<LogWriter>,
    upstream: Upstream,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Read the HTTP/1.1 request line + headers ourselves. hyper's server
    // doesn't expose CONNECT handling on the inbound connection so we
    // parse just enough to extract the CONNECT authority, reply 200,
    // then hand the raw socket to tokio-rustls.
    let mut stream = BufReader::new(stream);
    let mut request_line = String::new();
    stream.read_line(&mut request_line).await?;
    let request_line = request_line.trim_end_matches(&['\r', '\n'][..]).to_owned();

    let mut parts = request_line.splitn(3, ' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let _version = parts.next().unwrap_or("");

    // Drain the rest of the request headers (we don't need them).
    loop {
        let mut header = String::new();
        let n = stream.read_line(&mut header).await?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }

    if method != "CONNECT" {
        let resp =
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.get_mut().write_all(resp).await;
        return Ok(());
    }

    // Parse target as `host:port`. The CONNECT authority is what the
    // client will send in SNI on the upcoming TLS handshake.
    let authority: Authority = target
        .parse()
        .map_err(|e| format!("invalid CONNECT target {target:?}: {e}"))?;

    // Ack the CONNECT. Everything after this is TLS.
    stream
        .get_mut()
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;

    // Reclaim the inner TcpStream; there may be leftover bytes in the
    // BufReader from the client already sending ClientHello - they must
    // be preserved across the BufReader→TlsAcceptor boundary. We always
    // wrap in `PrefixedStream` (even when empty) so the outer type is
    // uniform regardless of whether we prefetched bytes.
    let (tcp, buffered) = into_parts(stream);
    let tls_acceptor = TlsAcceptor::from(Arc::new(build_server_config(ca.clone())));
    let prefixed = PrefixedStream::new(buffered, tcp);
    let tls_stream = tls_acceptor.accept(prefixed).await?;

    // Serve HTTP/1.1 over the decrypted stream. hyper owns framing, so
    // multiple requests (keep-alive / pipelined) work automatically.
    let target_authority = Arc::new(authority);
    hyper::server::conn::http1::Builder::new()
        .keep_alive(true)
        .serve_connection(
            TokioIo::new(tls_stream),
            service_fn(move |req| {
                let upstream = upstream.clone();
                let log = log.clone();
                let target = target_authority.clone();
                async move { handle_request(req, target, upstream, log).await }
            }),
        )
        .await?;

    Ok(())
}

/// Convert the buffered reader back into a `TcpStream` plus whatever
/// bytes had been consumed into the internal buffer but not yet returned
/// through `AsyncRead`.
fn into_parts(reader: BufReader<TcpStream>) -> (TcpStream, Vec<u8>) {
    // The buffered bytes are the client's ClientHello; they must be replayed
    // to the TLS acceptor or the handshake breaks.
    let buffered = reader.buffer().to_vec();
    let inner = reader.into_inner();
    (inner, buffered)
}

/// Build the TLS `ServerConfig` using the shared CA to resolve leaf
/// certs on demand (one per SNI host).
fn build_server_config(ca: Arc<CaSigner>) -> ServerConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(DynamicResolver { ca }));
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg
}

/// `ResolvesServerCert` impl that issues (or fetches from cache) a leaf
/// cert matching the `ClientHello`'s SNI.
#[derive(Debug)]
struct DynamicResolver {
    ca: Arc<CaSigner>,
}

impl ResolvesServerCert for DynamicResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let sni = client_hello.server_name()?;
        match self.ca.leaf_for(sni) {
            Ok(ck) => Some(ck),
            Err(e) => {
                warn!(sni = %sni, error = %e, "leaf cert generation failed");
                None
            }
        }
    }
}

/// The clients the proxy forwards through.
#[derive(Clone)]
struct Upstream {
    /// Keeps idle connections, so a tool's requests reuse them as they would
    /// without the proxy.
    pooled: reqwest::Client,
    /// Keeps none, so a request sent again cannot meet a second pooled
    /// connection the origin has closed.
    fresh: reqwest::Client,
}

/// Whether the proxy may send a request again after its first send fails
/// before any response arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Replay {
    /// A GET or HEAD without a body. Its first send can die on a pooled
    /// connection the origin had already closed, which is the proxy's
    /// failure and not the tool's, and sending it again repeats no side
    /// effect. Any send error qualifies, since none of them returned a
    /// response for the tool to see.
    Once,
    /// Anything else, which the proxy forwards exactly once.
    Never,
}

impl Replay {
    /// The replay rule for a request with this method and these headers. A
    /// body is absent only when no `Transfer-Encoding` is sent and any
    /// `Content-Length` is exactly `0`; a length that does not parse counts
    /// as a body.
    fn of(method: &Method, headers: &http::HeaderMap) -> Self {
        let bodiless = !headers.contains_key(TRANSFER_ENCODING)
            && headers
                .get(CONTENT_LENGTH)
                .is_none_or(|len| len.as_bytes() == b"0");
        if bodiless && (method == Method::GET || method == Method::HEAD) {
            Self::Once
        } else {
            Self::Never
        }
    }
}

/// Sends `first`, and `again` when there is one and `first` fails before a
/// response. The tool sent one request, so the failed attempt is a warning
/// and never a logged request of its own.
async fn send(
    first: reqwest::RequestBuilder,
    again: Option<reqwest::RequestBuilder>,
) -> Result<reqwest::Response, reqwest::Error> {
    match (first.send().await, again) {
        (Err(e), Some(again)) => {
            warn!(error = %error_chain(&e.without_url()), "upstream send failed; sending once more");
            again.send().await
        }
        (result, _) => result,
    }
}

/// `error` and every cause beneath it, joined by `: `.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut chain = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        chain.push_str(": ");
        chain.push_str(&next.to_string());
        cause = next.source();
    }
    chain
}

/// Process one HTTP/1.1 request arriving on a MITM'd connection:
/// forward it to the origin, stream the response back, and log.
async fn handle_request(
    req: Request<Incoming>,
    target: Arc<Authority>,
    upstream: Upstream,
    log: Arc<LogWriter>,
) -> Result<Response<ProxyBody>, Infallible> {
    let start = Instant::now();
    let method = req.method().clone();
    let uri = req.uri().clone();

    // Build the upstream URL. CONNECT pinned the authority; the
    // inbound request's URI is just a path+query (HTTP origin form).
    let host = target.host().to_owned();
    let path_and_query = uri
        .path_and_query()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| uri.path().to_owned());
    let url = format!("https://{}{}", target.as_str(), path_and_query);

    // Extract Content-Length before consuming the body. We must read
    // headers before `into_body()` since the borrow is consumed.
    let content_length: Option<u64> = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok());

    let replay = Replay::of(&method, req.headers());
    let mut headers = forward_request_headers(req.headers(), &host);

    // Strip Content-Length from forwarded headers. We set it explicitly
    // on the reqwest builder below when present. Sending both
    // Content-Length and chunked Transfer-Encoding violates RFC 7230
    // section 3.3.2 and confuses some registries.
    headers.remove(CONTENT_LENGTH);

    // Stream the request body to upstream, counting bytes via an
    // AtomicU64 counter instead of buffering the entire body in memory.
    // A monolithic PUT of a multi-GB blob would OOM the proxy otherwise.
    let request_counter = Arc::new(AtomicU64::new(0));
    let request = |client: &reqwest::Client| {
        let builder = client
            .request(method.clone(), &url)
            .headers(headers.clone());
        match content_length {
            Some(len) => builder.header(CONTENT_LENGTH, len),
            None => builder,
        }
    };
    let sent = match replay {
        Replay::Once => send(request(&upstream.pooled), Some(request(&upstream.fresh))).await,
        Replay::Never => {
            let counter_for_req = request_counter.clone();
            let body_stream = BodyDataStream::new(req.into_body()).map(move |chunk| {
                chunk
                    .inspect(|b| {
                        counter_for_req.fetch_add(b.len() as u64, Ordering::Relaxed);
                    })
                    .map_err(|e| e.to_string())
            });
            let builder = request(&upstream.pooled).body(reqwest::Body::wrap_stream(body_stream));
            send(builder, None).await
        }
    };

    let upstream_resp = match sent {
        Ok(r) => r,
        Err(e) => {
            // Log the failed hop too so benchmark analytics see the miss.
            let entry = ProxyEntry {
                timestamp: now_iso8601(),
                method: method.as_str(),
                host: &host,
                url: &path_and_query,
                request_bytes: request_counter.load(Ordering::Relaxed),
                response_bytes: 0,
                status: 0,
                duration_ms: start.elapsed().as_millis() as u64,
                x_cache: None,
                age: None,
            };
            log.write_entry(&entry).await;
            return Ok(error_response(
                502,
                format!(
                    "upstream request to {url}: {}",
                    error_chain(&e.without_url())
                ),
            ));
        }
    };

    let status = upstream_resp.status();
    let resp_headers = forward_headers(upstream_resp.headers());

    let x_cache = upstream_resp
        .headers()
        .get("x-cache")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_owned());
    let age = upstream_resp
        .headers()
        .get("age")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    // Stream the body back to the client, counting bytes, then log once
    // the stream fully drains.
    let byte_counter = Arc::new(AtomicU64::new(0));
    let counter_for_stream = byte_counter.clone();
    let log_for_stream = log.clone();
    let method_for_log = method.as_str().to_owned();
    let host_for_log = host.clone();
    let url_for_log = path_and_query.clone();

    let stream = upstream_resp.bytes_stream().map(move |item| {
        item.map(|b| {
            counter_for_stream.fetch_add(b.len() as u64, Ordering::Relaxed);
            Frame::data(b)
        })
        .map_err(|e| BodyError(e.to_string()))
    });
    let request_counter_for_log = request_counter.clone();
    let logging_stream = LogOnDrop::new(stream, move || {
        FinishedResponse {
            method: method_for_log,
            host: host_for_log,
            url: url_for_log,
            request_bytes: request_counter_for_log.load(Ordering::Relaxed),
            response_bytes: byte_counter.load(Ordering::Relaxed),
            status: status.as_u16(),
            duration_ms: start.elapsed().as_millis() as u64,
            x_cache,
            age,
        }
        .spawn_log(log_for_stream);
    });
    let body = StreamBody::new(logging_stream).boxed_unsync();

    let mut out = Response::builder().status(status);
    if let Some(h) = out.headers_mut() {
        *h = resp_headers;
    }
    Ok(out
        .body(body)
        .unwrap_or_else(|_| error_response(500, "failed to build response".into())))
}

/// Convert a synchronously-built error message into a simple response.
fn error_response(code: u16, msg: String) -> Response<ProxyBody> {
    let body = Full::new(Bytes::from(msg))
        .map_err(|e: Infallible| -> BodyError { match e {} })
        .boxed_unsync();
    Response::builder()
        .status(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .body(body)
        .expect("error response builder")
}

/// Hop-by-hop headers that must not be forwarded (RFC 7230  section6.1).
fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name,
        n if n == CONNECTION
            || n == PROXY_AUTHENTICATE
            || n == PROXY_AUTHORIZATION
            || n == TE
            || n == TRAILER
            || n == TRANSFER_ENCODING
            || n == UPGRADE
    ) || name.as_str().eq_ignore_ascii_case("keep-alive")
}

/// Build a forwarded header map from `incoming`, dropping hop-by-hop
/// headers and preserving multi-value headers via `append`.
///
/// `append` (not `insert`) is critical: Go's net/http sends each Accept
/// media type as a separate header line; `insert` would keep only the
/// last one, which for regclient/regsync is `v1+prettyjws` -- causing
/// quay.io to return Docker v1 manifests instead of OCI.
fn forward_headers(incoming: &http::HeaderMap) -> http::HeaderMap {
    let mut out = http::HeaderMap::new();
    for (name, value) in incoming {
        if is_hop_by_hop(name) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Build forwarded request headers: strip hop-by-hop, preserve
/// multi-value headers, and override `Host` to match the CONNECT
/// target authority.
fn forward_request_headers(incoming: &http::HeaderMap, target_host: &str) -> http::HeaderMap {
    let mut out = forward_headers(incoming);
    out.insert(
        HOST,
        HeaderValue::from_str(target_host).unwrap_or_else(|_| HeaderValue::from_static("")),
    );
    out
}

/// Current UTC time formatted as ISO-8601.
fn now_iso8601() -> String {
    let now = time::OffsetDateTime::now_utc();
    now.format(&time::format_description::well_known::Iso8601::DEFAULT)
        .unwrap_or_else(|_| String::new())
}

/// A response whose body has finished streaming, owned so it can move to the
/// task that logs it.
struct FinishedResponse {
    method: String,
    host: String,
    url: String,
    request_bytes: u64,
    response_bytes: u64,
    status: u16,
    duration_ms: u64,
    x_cache: Option<String>,
    age: Option<u64>,
}

impl FinishedResponse {
    /// Writes this response's entry on a spawned task, so the stream's drop
    /// path never blocks. Nothing is written outside a runtime.
    fn spawn_log(self, log: Arc<LogWriter>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let entry = ProxyEntry {
                timestamp: now_iso8601(),
                method: &self.method,
                host: &self.host,
                url: &self.url,
                request_bytes: self.request_bytes,
                response_bytes: self.response_bytes,
                status: self.status,
                duration_ms: self.duration_ms,
                x_cache: self.x_cache.as_deref(),
                age: self.age,
            };
            log.write_entry(&entry).await;
        });
    }
}

/// A `Stream` wrapper that fires `on_drop` once, when the inner stream ends
/// (yields `None`) or the value is dropped, whichever comes first. Logs a
/// proxy entry exactly once after the response body has drained.
struct LogOnDrop<S> {
    inner: S,
    on_drop: Option<Box<dyn FnOnce() + Send + 'static>>,
}

impl<S> LogOnDrop<S> {
    fn new(inner: S, on_drop: impl FnOnce() + Send + 'static) -> Self {
        Self {
            inner,
            on_drop: Some(Box::new(on_drop)),
        }
    }

    fn fire(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f();
        }
    }
}

impl<S> Drop for LogOnDrop<S> {
    fn drop(&mut self) {
        self.fire();
    }
}

impl<S> Stream for LogOnDrop<S>
where
    S: Stream + Unpin,
{
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let item = Pin::new(&mut self.inner).poll_next(cx);
        if let Poll::Ready(None) = &item {
            self.fire();
        }
        item
    }
}

/// An `AsyncRead`/`AsyncWrite` wrapper that emits `prefix` bytes first,
/// then defers to the underlying stream. Used to prepend bytes the
/// HTTP/1.1 parser already consumed (but hadn't yet returned) before
/// handing the socket to TLS.
struct PrefixedStream<S> {
    prefix: Vec<u8>,
    offset: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let n = std::cmp::min(remaining.len(), buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.offset += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use futures_util::StreamExt;
    use futures_util::stream;
    use http::HeaderValue;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn forward_headers_strips_hop_by_hop() {
        let mut incoming = http::HeaderMap::new();
        incoming.insert("content-type", HeaderValue::from_static("application/json"));
        incoming.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        incoming.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        incoming.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        incoming.insert(TE, HeaderValue::from_static("trailers"));

        let out = forward_headers(&incoming);
        assert_eq!(out.len(), 1);
        assert_eq!(out.get("content-type").unwrap(), "application/json");
        assert!(!out.contains_key(CONNECTION));
        assert!(!out.contains_key(TRANSFER_ENCODING));
        assert!(!out.contains_key("keep-alive"));
        assert!(!out.contains_key(TE));
    }

    /// Regression: Go's net/http sends Accept as separate header lines.
    /// `insert` would keep only the last one; `append` preserves all.
    /// This caused quay.io to return Docker v1 manifests instead of OCI
    /// when the proxy was using `insert`.
    #[test]
    fn forward_headers_preserves_multi_value_accept() {
        let mut incoming = http::HeaderMap::new();
        incoming.append(
            "accept",
            HeaderValue::from_static("application/vnd.oci.image.manifest.v1+json"),
        );
        incoming.append(
            "accept",
            HeaderValue::from_static("application/vnd.docker.distribution.manifest.v2+json"),
        );
        incoming.append(
            "accept",
            HeaderValue::from_static("application/vnd.oci.image.index.v1+json"),
        );

        let out = forward_headers(&incoming);
        let values: Vec<_> = out.get_all("accept").iter().collect();
        assert_eq!(values.len(), 3, "all Accept values must be preserved");
    }

    /// The client's Host header must be replaced with the CONNECT target
    /// authority. Without this, the origin sees the proxy's hostname,
    /// breaking SNI/Host matching and cert validation.
    #[test]
    fn forward_request_headers_overrides_host() {
        let mut incoming = http::HeaderMap::new();
        incoming.insert(HOST, HeaderValue::from_static("proxy.local:8080"));
        incoming.insert("accept", HeaderValue::from_static("*/*"));

        let out = forward_request_headers(&incoming, "registry.example.com");
        assert_eq!(out.get(HOST).unwrap(), "registry.example.com");
        assert!(out.contains_key("accept"));
    }

    /// A local origin whose first connection is closed as soon as a request
    /// arrives, as an origin closing an idle pooled connection does, and
    /// whose later connections answer 200. Returns its URL and a count of
    /// the connections it accepted.
    async fn origin_dropping_first_connection() -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v2/", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicU64::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let nth = counter.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await;
                if nth > 0 {
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                }
            }
        });
        (url, accepted)
    }

    #[tokio::test]
    async fn a_bodiless_get_is_sent_again_after_a_dropped_connection() {
        let (url, accepted) = origin_dropping_first_connection().await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();

        let response = send(client.get(&url), Some(client.get(&url)))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_replay_that_fails_too_returns_its_error_after_two_sends() {
        // Catches: a replay that loops, or that hides the second failure.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v2/", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicU64::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await;
            }
        });
        let client = reqwest::Client::builder().http1_only().build().unwrap();

        let err = send(client.head(&url), Some(client.head(&url)))
            .await
            .unwrap_err();

        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        assert!(
            !error_chain(&err.without_url()).contains("http://"),
            "the chain names no URL"
        );
    }

    #[tokio::test]
    async fn a_request_that_may_not_be_replayed_is_sent_once() {
        // Catches: an upload replayed after a failure, which would repeat
        // its side effect at the registry.
        let (url, accepted) = origin_dropping_first_connection().await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();

        assert!(send(client.post(&url), None).await.is_err());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn only_a_bodiless_get_or_head_may_be_replayed() {
        let none = http::HeaderMap::new();
        let mut chunked = http::HeaderMap::new();
        chunked.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));

        let length = |value: &'static str| {
            let mut headers = http::HeaderMap::new();
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static(value));
            headers
        };

        assert_eq!(Replay::of(&Method::GET, &none), Replay::Once);
        assert_eq!(Replay::of(&Method::HEAD, &length("0")), Replay::Once);
        assert_eq!(Replay::of(&Method::GET, &length("5")), Replay::Never);
        // Catches: a length that does not parse read as no body, which would
        // drop the body the tool sent.
        assert_eq!(Replay::of(&Method::GET, &length("five")), Replay::Never);
        assert_eq!(Replay::of(&Method::GET, &chunked), Replay::Never);
        assert_eq!(Replay::of(&Method::PUT, &none), Replay::Never);
        assert_eq!(Replay::of(&Method::POST, &none), Replay::Never);
    }

    #[tokio::test]
    async fn prefixed_stream_emits_prefix_then_inner() {
        let prefix = b"hello".to_vec();
        let inner = Cursor::new(b" world");
        let mut stream = PrefixedStream::new(prefix, inner);

        let mut out = vec![0u8; 11];
        let n = stream.read(&mut out).await.unwrap();
        assert_eq!(&out[..n], b"hello");

        let n2 = stream.read(&mut out).await.unwrap();
        assert_eq!(&out[..n2], b" world");
    }

    #[tokio::test]
    async fn prefixed_stream_partial_prefix_read() {
        let prefix = b"abcdef".to_vec();
        let inner = Cursor::new(b"ghij");
        let mut stream = PrefixedStream::new(prefix, inner);

        let mut small = vec![0u8; 3];
        let n1 = stream.read(&mut small).await.unwrap();
        assert_eq!(&small[..n1], b"abc");

        let n2 = stream.read(&mut small).await.unwrap();
        assert_eq!(&small[..n2], b"def");

        let n3 = stream.read(&mut small).await.unwrap();
        assert_eq!(&small[..n3], b"ghi");

        let n4 = stream.read(&mut small).await.unwrap();
        assert_eq!(&small[..n4], b"j");
    }

    #[tokio::test]
    async fn prefixed_stream_eof_after_drain() {
        let prefix = b"ab".to_vec();
        let inner = Cursor::new(b"cd");
        let mut stream = PrefixedStream::new(prefix, inner);

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"abcd");

        let mut trailing = vec![0u8; 8];
        let n = stream.read(&mut trailing).await.unwrap();
        assert_eq!(n, 0, "read after EOF must return 0");
    }

    /// Writes must pass through to the inner stream without any prefix
    /// contamination. If a refactor accidentally routes writes through
    /// the prefix buffer, TLS handshakes would silently corrupt.
    #[tokio::test]
    async fn prefixed_stream_write_passes_through() {
        let (client, mut server) = tokio::io::duplex(64);
        let mut stream = PrefixedStream::new(b"prefix-bytes".to_vec(), client);

        stream.write_all(b"hello").await.unwrap();
        stream.shutdown().await.unwrap();

        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"hello");
    }

    /// A stream of `items` wrapped to count how often its callback fires.
    fn counting_stream(
        items: i32,
    ) -> (
        LogOnDrop<stream::Iter<std::vec::IntoIter<i32>>>,
        Arc<AtomicU64>,
    ) {
        let fired = Arc::new(AtomicU64::new(0));
        let fired_in_callback = fired.clone();
        let wrapper = LogOnDrop::new(stream::iter((1..=items).collect::<Vec<_>>()), move || {
            fired_in_callback.fetch_add(1, Ordering::SeqCst);
        });
        (wrapper, fired)
    }

    #[tokio::test]
    async fn log_on_drop_fires_when_stream_ends_and_not_before() {
        let (mut wrapper, fired) = counting_stream(2);

        assert_eq!(wrapper.next().await, Some(1));
        assert_eq!(wrapper.next().await, Some(2));
        assert_eq!(fired.load(Ordering::SeqCst), 0, "fired mid-stream");
        assert_eq!(wrapper.next().await, None);
        assert_eq!(fired.load(Ordering::SeqCst), 1, "not fired at the end");
    }

    #[tokio::test]
    async fn log_on_drop_fires_on_early_drop() {
        let (mut wrapper, fired) = counting_stream(3);

        assert_eq!(wrapper.next().await, Some(1));
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        drop(wrapper);
        assert_eq!(fired.load(Ordering::SeqCst), 1, "not fired on drop");
    }

    #[tokio::test]
    async fn log_on_drop_does_not_double_fire() {
        let (mut wrapper, fired) = counting_stream(1);

        assert_eq!(wrapper.next().await, Some(1));
        assert_eq!(wrapper.next().await, None);
        drop(wrapper);
        assert_eq!(fired.load(Ordering::SeqCst), 1, "callback must fire once");
    }

    /// A finished response written through the production path lands in the
    /// log as one JSONL entry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn log_on_drop_spawns_async_log_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spawn.jsonl");
        let log = Arc::new(LogWriter::create(&path).await.unwrap());

        let mut wrapper = LogOnDrop::new(stream::iter([1]), move || {
            FinishedResponse {
                method: "GET".to_owned(),
                host: "registry.test".to_owned(),
                url: "/v2/".to_owned(),
                request_bytes: 0,
                response_bytes: 7,
                status: 200,
                duration_ms: 1,
                x_cache: None,
                age: None,
            }
            .spawn_log(log);
        });

        let _ = wrapper.next().await;
        let _ = wrapper.next().await; // None - fires callback

        // The callback spawns an async task; wait for its whole line, bounded
        // so a missing write fails instead of hanging.
        let content = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let content = tokio::fs::read_to_string(&path).await.unwrap_or_default();
                if content.ends_with('\n') {
                    return content;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("spawned task never wrote its entry");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "spawned task should write one JSONL entry");
        let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed["response_bytes"], 7);
    }

    /// Build a [`ProxyEntry`] with sensible defaults for tests.
    fn test_entry(method: &str, status: u16) -> ProxyEntry<'_> {
        ProxyEntry {
            timestamp: String::new(),
            method,
            host: "registry.test",
            url: "/v2/",
            x_cache: None,
            age: None,
            request_bytes: 0,
            response_bytes: 0,
            status,
            duration_ms: 1,
        }
    }

    #[tokio::test]
    async fn log_writer_writes_valid_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let writer = LogWriter::create(&path).await.unwrap();

        let mut entry = test_entry("GET", 200);
        entry.host = "example.com";
        entry.url = "/v2/repo/manifests/latest";
        entry.response_bytes = 1234;
        entry.duration_ms = 42;
        writer.write_entry(&entry).await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "should have exactly one JSONL line");

        let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed["method"], "GET");
        assert_eq!(parsed["host"], "example.com");
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["response_bytes"], 1234);
        assert_eq!(parsed["duration_ms"], 42);
    }

    #[tokio::test]
    async fn log_writer_truncates_on_create() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        tokio::fs::write(&path, b"stale data\n").await.unwrap();

        let writer = LogWriter::create(&path).await.unwrap();
        writer.write_entry(&test_entry("HEAD", 200)).await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(
            !content.contains("stale data"),
            "create should truncate existing content"
        );
        assert_eq!(content.lines().count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn log_writer_concurrent_writes_produce_valid_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.jsonl");
        let writer = Arc::new(LogWriter::create(&path).await.unwrap());

        let n = 50;
        let mut handles = Vec::with_capacity(n);
        for i in 0..n {
            let w = Arc::clone(&writer);
            handles.push(tokio::spawn(async move {
                let method = if i % 2 == 0 { "GET" } else { "HEAD" };
                let mut entry = test_entry(method, 200);
                entry.response_bytes = i as u64;
                entry.duration_ms = i as u64;
                w.write_entry(&entry).await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), n, "expected {n} JSONL lines");
        for (i, line) in lines.iter().enumerate() {
            assert!(
                serde_json::from_str::<serde_json::Value>(line).is_ok(),
                "line {i} is not valid JSON: {line}"
            );
        }
    }
}
