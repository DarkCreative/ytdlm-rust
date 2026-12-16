//! HTTP/3 (QUIC) transport for latency-sensitive Innertube search requests.
//!
//! A fresh QUIC connection combines the transport and TLS handshakes into a single
//! round trip, so the first search in a short-lived CLI process reaches YouTube's
//! application layer roughly 100 ms sooner than a cold TCP + TLS + HTTP/2 stack.
//! When UDP is unavailable the caller falls back to the pooled `reqwest` HTTP/2 client.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::sync::Mutex;

use crate::{Result, YtdlmError, unix_time_ms};

/// Maximum time spent establishing the QUIC connection before falling back to HTTP/2.
const CONNECT_BUDGET: Duration = Duration::from_millis(500);
/// Maximum time spent on one HTTP/3 request before falling back to HTTP/2.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(3_000);
/// How long to skip HTTP/3 after a transport failure (for example, blocked UDP).
const FAILURE_COOLDOWN_MS: u64 = 15_000;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

type H3SendRequest = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

struct H3Connection {
    send: H3SendRequest,
    driver: tokio::task::JoinHandle<()>,
}

impl Drop for H3Connection {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

pub(crate) struct Http3Client {
    endpoint: quinn::Endpoint,
    host: String,
    port: u16,
    connection: Mutex<Option<H3Connection>>,
    disabled_until_ms: AtomicU64,
    /// Serialises connection establishment so concurrent first searches share one handshake.
    connecting: Mutex<()>,
}

impl std::fmt::Debug for Http3Client {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Http3Client")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl Http3Client {
    pub(crate) fn new(host: &str, port: u16) -> Result<Arc<Self>> {
        crate::ensure_crypto_provider();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 TLS setup failed: {error}")))?
            .with_platform_verifier()
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 verifier setup failed: {error}")))?
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic_crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|error| {
                YtdlmError::Server(format!("HTTP/3 TLS configuration failed: {error}"))
            })?;
        let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(
            Duration::from_secs(20)
                .try_into()
                .map_err(|error| YtdlmError::Server(format!("HTTP/3 timeout invalid: {error}")))?,
        ));
        transport.keep_alive_interval(Some(Duration::from_secs(5)));
        client_config.transport_config(Arc::new(transport));
        let bind: SocketAddr = "0.0.0.0:0"
            .parse()
            .expect("static IPv4 bind address is valid");
        let mut endpoint = quinn::Endpoint::client(bind)?;
        endpoint.set_default_client_config(client_config);
        Ok(Arc::new(Self {
            endpoint,
            host: host.to_owned(),
            port,
            connection: Mutex::new(None),
            disabled_until_ms: AtomicU64::new(0),
            connecting: Mutex::new(()),
        }))
    }

    fn is_disabled(&self) -> bool {
        unix_time_ms() < self.disabled_until_ms.load(Ordering::Acquire)
    }

    fn mark_failure(&self) {
        self.disabled_until_ms
            .store(unix_time_ms() + FAILURE_COOLDOWN_MS, Ordering::Release);
    }

    async fn send_request_handle(&self) -> Result<H3SendRequest> {
        if self.is_disabled() {
            return Err(YtdlmError::Server("HTTP/3 temporarily disabled".into()));
        }
        {
            let mut guard = self.connection.lock().await;
            if let Some(connection) = guard.as_ref() {
                if !connection.driver.is_finished() {
                    return Ok(connection.send.clone());
                }
            }
            *guard = None;
        }
        // Only one task performs the handshake; others wait and reuse the result.
        let _serial = self.connecting.lock().await;
        {
            let guard = self.connection.lock().await;
            if let Some(connection) = guard.as_ref() {
                if !connection.driver.is_finished() {
                    return Ok(connection.send.clone());
                }
            }
        }
        let connection = match self.connect().await {
            Ok(connection) => connection,
            Err(error) => {
                self.mark_failure();
                return Err(error);
            }
        };
        let send = connection.send.clone();
        *self.connection.lock().await = Some(connection);
        Ok(send)
    }

    async fn connect(&self) -> Result<H3Connection> {
        let lookup = tokio::time::timeout(
            CONNECT_BUDGET,
            tokio::net::lookup_host((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| YtdlmError::Server("HTTP/3 DNS lookup timed out".into()))?
        .map_err(|error| YtdlmError::Server(format!("HTTP/3 DNS lookup failed: {error}")))?;
        let addrs: Vec<SocketAddr> = lookup.filter(SocketAddr::is_ipv4).collect();
        let deadline = tokio::time::Instant::now() + CONNECT_BUDGET;
        let mut last_error = None;
        for addr in addrs {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let connecting = match self.endpoint.connect(addr, &self.host) {
                Ok(connecting) => connecting,
                Err(error) => {
                    last_error = Some(error.to_string());
                    continue;
                }
            };
            match tokio::time::timeout(remaining, connecting).await {
                Ok(Ok(connection)) => {
                    let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(connection))
                        .await
                        .map_err(|error| {
                            YtdlmError::Server(format!("HTTP/3 handshake failed: {error}"))
                        })?;
                    let driver = tokio::spawn(async move {
                        let _ = futures_util::future::poll_fn(|cx| driver.poll_close(cx)).await;
                    });
                    return Ok(H3Connection { send, driver });
                }
                Ok(Err(error)) => last_error = Some(error.to_string()),
                Err(_) => last_error = Some("connection timed out".into()),
            }
        }
        Err(YtdlmError::Server(format!(
            "HTTP/3 connection failed: {}",
            last_error.unwrap_or_else(|| "no IPv4 address".into())
        )))
    }

    /// Sends a JSON POST over HTTP/3 and returns the status and decoded body.
    pub(crate) async fn post(
        &self,
        path_and_query: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u16, Bytes)> {
        self.request(http::Method::POST, path_and_query, headers, body)
            .await
    }

    /// Sends a GET over HTTP/3 and returns the status and decoded body.
    pub(crate) async fn get(
        &self,
        path_and_query: &str,
        headers: &[(&str, &str)],
    ) -> Result<(u16, Bytes)> {
        self.request(http::Method::GET, path_and_query, headers, &[])
            .await
    }

    async fn request(
        &self,
        method: http::Method,
        path_and_query: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u16, Bytes)> {
        let response = tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.request_inner(method, path_and_query, headers, body),
        )
        .await
        .map_err(|_| YtdlmError::Server("HTTP/3 request timed out".into()))??;
        Ok(response)
    }

    async fn request_inner(
        &self,
        method: http::Method,
        path_and_query: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u16, Bytes)> {
        let mut last_error = None;
        for attempt in 0..2 {
            let mut send = match self.send_request_handle().await {
                Ok(send) => send,
                Err(error) => return Err(error),
            };
            match self
                .exchange(&mut send, method.clone(), path_and_query, headers, body)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) => {
                    // Drop a possibly stale connection and retry once with a fresh handshake.
                    *self.connection.lock().await = None;
                    last_error = Some(error);
                    if attempt == 1 {
                        self.mark_failure();
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| YtdlmError::Server("HTTP/3 request failed".into())))
    }

    async fn exchange(
        &self,
        send: &mut H3SendRequest,
        method: http::Method,
        path_and_query: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u16, Bytes)> {
        let uri = format!("https://{}{path_and_query}", self.authority());
        let mut builder = http::Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(())
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 request invalid: {error}")))?;
        let mut stream = send
            .send_request(request)
            .await
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 send failed: {error}")))?;
        if !body.is_empty() {
            stream
                .send_data(Bytes::copy_from_slice(body))
                .await
                .map_err(|error| YtdlmError::Server(format!("HTTP/3 body send failed: {error}")))?;
        }
        stream
            .finish()
            .await
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 finish failed: {error}")))?;
        let response = stream
            .recv_response()
            .await
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 response failed: {error}")))?;
        let status = response.status().as_u16();
        let encoding = response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase);
        let mut compressed = BytesMut::new();
        while let Some(mut chunk) = stream
            .recv_data()
            .await
            .map_err(|error| YtdlmError::Server(format!("HTTP/3 body read failed: {error}")))?
        {
            let remaining = chunk.remaining();
            if compressed.len() + remaining > MAX_RESPONSE_BYTES {
                return Err(YtdlmError::Server(
                    "HTTP/3 response exceeds size limit".into(),
                ));
            }
            compressed.extend_from_slice(&chunk.copy_to_bytes(remaining));
        }
        let decoded = match encoding.as_deref() {
            None | Some("identity") => compressed.freeze(),
            Some("br") => {
                let mut output = Vec::new();
                let mut input = std::io::Cursor::new(compressed.as_ref());
                brotli_decompressor::BrotliDecompress(&mut input, &mut output).map_err(
                    |error| YtdlmError::Server(format!("HTTP/3 brotli decode failed: {error}")),
                )?;
                Bytes::from(output)
            }
            Some(other) => {
                return Err(YtdlmError::Server(format!(
                    "HTTP/3 unsupported content encoding: {other}"
                )));
            }
        };
        Ok((status, decoded))
    }

    fn authority(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}
