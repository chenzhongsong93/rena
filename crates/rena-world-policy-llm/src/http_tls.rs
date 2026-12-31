use crate::http_parse::{parse_and_validate_http_response, MAX_HEADER_BYTES};
use rena_world_spi::{SpiError, SpiResult};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, RootCertStore,
    SignatureScheme, StreamOwned,
};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

const READ_CHUNK_SIZE: usize = 4096;

/// Fail-closed safe HTTPS/TLS 1.3 client configuration for external LLM policy calls.
#[derive(Clone)]
pub struct SafeHttpConfig {
    /// Disabled by default so offline runs never perform unexpected network/paid I/O.
    pub enabled: bool,
    pub endpoint_url: String,
    pub model: String,
    pub api_key: String,
    pub timeout_ms: u64,
    pub max_response_bytes: usize,
    pub max_tokens: Option<u32>,
    pub disable_thinking: bool,
    /// Optional expected lowercase SHA-256 hex digest of the leaf DER certificate.
    pub expected_leaf_sha256_hex: Option<String>,
    /// Explicit DER-encoded root/CA certificates trusted by WebPKI verification.
    pub trusted_root_certs_der: Vec<Vec<u8>>,
}

impl Default for SafeHttpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            timeout_ms: 10_000,
            max_response_bytes: 64 * 1024,
            max_tokens: Some(1024),
            disable_thinking: true,
            expected_leaf_sha256_hex: None,
            trusted_root_certs_der: Vec::new(),
        }
    }
}

impl fmt::Debug for SafeHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SafeHttpConfig")
            .field("enabled", &self.enabled)
            .field("endpoint_url", &self.endpoint_url)
            .field("model", &self.model)
            .field("api_key", &"[REDACTED]")
            .field("timeout_ms", &self.timeout_ms)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_tokens", &self.max_tokens)
            .field("disable_thinking", &self.disable_thinking)
            .field("expected_leaf_sha256_hex", &self.expected_leaf_sha256_hex)
            .field(
                "trusted_root_certs_count",
                &self.trusted_root_certs_der.len(),
            )
            .finish()
    }
}

/// Serialized HTTP wire buffer whose credential-bearing bytes are wiped on drop.
pub struct EncodedWireRequest {
    bytes: Vec<u8>,
}

impl EncodedWireRequest {
    pub fn build(
        endpoint: &ParsedHttpsEndpoint,
        api_key: &str,
        body_json: &[u8],
    ) -> SpiResult<Self> {
        if api_key.is_empty() {
            return Err(SpiError::PolicyError("api_key must not be empty".into()));
        }
        if has_ctl(api_key) {
            return Err(SpiError::PolicyError(
                "api_key contains illegal control characters".into(),
            ));
        }
        let header = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            endpoint.path,
            endpoint.host_header(),
            api_key,
            body_json.len()
        );
        let mut bytes = Vec::with_capacity(header.len() + body_json.len());
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(body_json);
        Ok(Self { bytes })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn zeroize_in_place(&mut self) {
        self.bytes.fill(0);
        std::hint::black_box(self.bytes.as_slice());
    }
}

impl Drop for EncodedWireRequest {
    fn drop(&mut self) {
        self.zeroize_in_place();
    }
}

impl fmt::Debug for EncodedWireRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodedWireRequest")
            .field("byte_len", &self.bytes.len())
            .field("redacted", &true)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpsEndpoint {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedHttpsEndpoint {
    pub fn parse(url: &str) -> SpiResult<Self> {
        if has_ctl(url) {
            return Err(SpiError::PolicyError(
                "endpoint_url contains illegal control characters".into(),
            ));
        }
        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| SpiError::PolicyError("endpoint_url must use https:// scheme".into()))?;
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(SpiError::PolicyError("invalid HTTPS authority".into()));
        }
        let (host, port) = parse_host_port(authority)?;
        Ok(Self {
            host,
            port,
            path: path.to_string(),
        })
    }

    pub fn host_header(&self) -> String {
        let bare = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 443 {
            bare
        } else {
            format!("{bare}:{}", self.port)
        }
    }
}

fn parse_host_port(authority: &str) -> SpiResult<(String, u16)> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| SpiError::PolicyError("unclosed IPv6 literal".into()))?;
        let host = after_open[..close].to_string();
        let rem = &after_open[close + 1..];
        let port = if rem.is_empty() {
            443
        } else {
            let p_str = rem
                .strip_prefix(':')
                .ok_or_else(|| SpiError::PolicyError("invalid IPv6 host:port".into()))?;
            parse_port(p_str)?
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => Ok((h.to_string(), parse_port(p)?)),
        _ => Ok((authority.to_string(), 443)),
    }
}

fn parse_port(s: &str) -> SpiResult<u16> {
    let p: u16 = s
        .parse()
        .map_err(|_| SpiError::PolicyError(format!("invalid port '{s}'")))?;
    if p == 0 {
        return Err(SpiError::PolicyError("port 0 is invalid".into()));
    }
    Ok(p)
}

#[derive(Debug)]
struct PinningServerCertVerifier {
    inner: Arc<WebPkiServerVerifier>,
    expected_leaf_sha256_hex: Option<String>,
}

impl ServerCertVerifier for PinningServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        if let Some(expected) = &self.expected_leaf_sha256_hex {
            let actual = sha256_hex(end_entity.as_ref());
            if !constant_time_eq_ascii(actual.as_bytes(), expected.as_bytes()) {
                return Err(RustlsError::InvalidCertificate(
                    rustls::CertificateError::ApplicationVerificationFailure,
                ));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Performs one fail-closed TLS 1.3 HTTP/1.1 POST request without redirects.
pub fn post_json_tls13(config: &SafeHttpConfig, body_json: &[u8]) -> SpiResult<(u16, Vec<u8>)> {
    if !config.enabled {
        return Err(SpiError::PolicyError(
            "external HTTP LLM policy is disabled (SafeHttpConfig.enabled=false)".into(),
        ));
    }
    if config.max_response_bytes == 0 {
        return Err(SpiError::PolicyError(
            "max_response_bytes must be > 0".into(),
        ));
    }
    let endpoint = ParsedHttpsEndpoint::parse(&config.endpoint_url)?;
    let expected_pin = normalize_pin(config.expected_leaf_sha256_hex.as_deref())?;
    let tls_config = build_tls13_client_config(&config.trusted_root_certs_der, expected_pin)?;
    let server_name = ServerName::try_from(endpoint.host.clone())
        .map_err(|e| SpiError::PolicyError(format!("invalid TLS server name: {e}")))?;

    let timeout = Duration::from_millis(config.timeout_ms.max(100));
    let deadline = Instant::now() + timeout;
    let tcp = connect_bounded(&endpoint.host, endpoint.port, timeout)?;
    let conn = ClientConnection::new(Arc::new(tls_config), server_name)
        .map_err(|e| SpiError::PolicyError(format!("TLS init failed: {e}")))?;
    let mut tls_stream = StreamOwned::new(conn, tcp);

    let wire = EncodedWireRequest::build(&endpoint, &config.api_key, body_json)?;
    tls_stream
        .write_all(wire.as_bytes())
        .and_then(|_| tls_stream.flush())
        .map_err(|e| SpiError::PolicyError(format!("TLS/HTTP write failed: {e}")))?;
    drop(wire);

    let raw = read_bounded_http_response(&mut tls_stream, config.max_response_bytes, deadline)?;
    parse_and_validate_http_response(&raw, config.max_response_bytes)
}

fn build_tls13_client_config(
    trusted_roots_der: &[Vec<u8>],
    expected_leaf_sha256_hex: Option<String>,
) -> SpiResult<ClientConfig> {
    if trusted_roots_der.is_empty() {
        return Err(SpiError::PolicyError(
            "no trusted_root_certs_der configured; failing closed".into(),
        ));
    }
    let mut roots = RootCertStore::empty();
    for der in trusted_roots_der {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| SpiError::PolicyError(format!("invalid trusted root DER cert: {e}")))?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|e| SpiError::PolicyError(format!("WebPKI verifier build failed: {e}")))?;
    let verifier = Arc::new(PinningServerCertVerifier {
        inner,
        expected_leaf_sha256_hex,
    });
    ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| SpiError::PolicyError(format!("TLS 1.3 setup failed: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth()
        .pipe(Ok)
}

trait PipeExt: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl PipeExt for ClientConfig {}

fn connect_bounded(host: &str, port: u16, timeout: Duration) -> SpiResult<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| SpiError::PolicyError(format!("DNS resolve failed: {e}")))?
        .collect();
    let addr = addrs
        .first()
        .ok_or_else(|| SpiError::PolicyError("resolved address list empty".into()))?;
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| SpiError::PolicyError(format!("TCP socket alloc failed: {e}")))?;
    socket
        .connect_timeout(&(*addr).into(), timeout)
        .map_err(|e| SpiError::PolicyError(format!("TCP connect failed: {e}")))?;
    socket
        .set_nonblocking(false)
        .map_err(|e| SpiError::PolicyError(format!("set blocking failed: {e}")))?;
    let stream: TcpStream = socket.into();
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| SpiError::PolicyError(format!("set read timeout failed: {e}")))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| SpiError::PolicyError(format!("set write timeout failed: {e}")))?;
    Ok(stream)
}

fn read_bounded_http_response<R: Read>(
    reader: &mut R,
    max_body_bytes: usize,
    deadline: Instant,
) -> SpiResult<Vec<u8>> {
    let max_total = MAX_HEADER_BYTES
        .saturating_add(max_body_bytes.saturating_mul(2))
        .saturating_add(4096);
    let mut raw = Vec::new();
    let mut buf = [0u8; READ_CHUNK_SIZE];
    loop {
        if Instant::now() > deadline {
            return Err(SpiError::PolicyError(
                "HTTP/TLS read deadline exceeded".into(),
            ));
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > max_total {
                    return Err(SpiError::PolicyError(
                        "HTTP response exceeded max_response_bytes budget".into(),
                    ));
                }
                raw.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if is_tls_close_eof(&e) => break,
            Err(e) => return Err(SpiError::PolicyError(format!("TLS/HTTP read failed: {e}"))),
        }
    }
    Ok(raw)
}

fn is_tls_close_eof(err: &std::io::Error) -> bool {
    err.kind() == ErrorKind::UnexpectedEof || err.to_string().contains("close_notify")
}

fn normalize_pin(pin: Option<&str>) -> SpiResult<Option<String>> {
    let Some(raw) = pin else {
        return Ok(None);
    };
    let clean = raw.trim().to_ascii_lowercase();
    if clean.len() != 64 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SpiError::PolicyError(
            "expected_leaf_sha256_hex must be 64 hex chars".into(),
        ));
    }
    Ok(Some(clean))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn constant_time_eq_ascii(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}
