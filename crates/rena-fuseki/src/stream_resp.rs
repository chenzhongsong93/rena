//! `#153`（`RENA-DATASET-09`）SPARQL 与 GSP 读出口有界异步流式响应与实时压缩管线。
//!
//! 核心架构（严格遵循 `routes.rs` ADR-BJ2 与 GPT 6.2 Astra Ultra 审查定案）：
//! - 发头前在当前 `spawn_blocking` 执行线程执行 `1024 B` 前缀预探测（Prefix Probe）：
//!   `<= 1024 B` 完结走单包直通零流式开销（仅当 `identity` 可接受时跳过压缩，若 `identity;q=0` 则单次压缩短体）；
//! - 超过 `1024 B` 升级至受控 `spawn_blocking` 生产者（全局 `Semaphore` 并发上限 + `mpsc::channel(4)` `≤ 256 KiB` 在途），
//!   `Body::from_stream` 在 Tokio async worker 上仅做零 CPU 的 `poll_recv`；
//! - `zstd` 显式遵守 RFC 9659 §3（`window_log = 19` = 512 KiB `≤ 8 MiB`），首块 `>= 64 KiB` 原始输入确保低 TTFB flush，
//!   仅在正常 EOS 调用 `finish()` 一次并传播全部 `io::Error`；
//! - 客户端断连触发 `Receiver` Drop 后，生产者立即退出并释放剩余行/quads、压缩器与 `Semaphore` 许可。

use crate::negotiate::{ContentEncoding, EncodingDecision, NegotiatedRdf, RdfOut};
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_core::Stream;
use rena_rdf::serializer::jsonld::JsonLdSerializer;
use rena_rdf::serializer::nquads_star::NQuadsStarSerializer;
use rena_rdf::serializer::ntriples_star::NTriplesStarSerializer;
use rena_rdf::serializer::rdfxml::RdfXmlSerializer;
use rena_rdf::serializer::trig_star::TriGStarSerializer;
use rena_rdf::serializer::turtle_star::TurtleStarSerializer;
use rena_rdf::serializer::RdfSerializer;
use rena_rdf::term::{Quad, Term};
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{current_memory_lease, QueryGuardSnapshot, QueryMemoryLease};
use rena_sparql::exec::{Bindings, SelectRowStream};
use rena_sparql::results::{SelectRowWriter, SelectTextFormat};
use rena_sparql::results_bin::{SelectBinStreamEncoder, DEFAULT_ROW_GROUP_SIZE};
use rena_storage::Graph;
use std::collections::HashMap;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

/// 发头前前缀探测阈值：<= 1024 B 且达 EOF 时直通单包（统一小包直通与最小压缩阈值）
pub(crate) const PROBE_BYTES: usize = 1024;
/// 流式未压缩切块目标大小（64 KiB）
pub(crate) const TARGET_CHUNK_BYTES: usize = 64 * 1024;
/// 压缩后拆块发送阈值（16 KiB）
pub(crate) const COMPRESSED_FLUSH_THRESHOLD: usize = 16 * 1024;
/// 有界异步通道容量（4 × 64 KiB ≤ 256 KiB 在途字节）
pub(crate) const STREAM_CHANNEL_CAPACITY: usize = 4;
/// zstd 流式压缩级别（level 1 兼顾高吞吐与 >90% 重复 IRI 压缩比）
pub(crate) const ZSTD_LEVEL: i32 = 1;
/// RFC 9659 §3 HTTP zstd 窗口上限 <= 8 MiB（2^23）；显式锁 2^19 = 512 KiB
pub(crate) const ZSTD_WINDOW_LOG: u32 = 19;

fn stream_encode_semaphore() -> Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(SEM.get_or_init(|| {
        let cap = std::thread::available_parallelism()
            .map(|n| (n.get() * 4).max(32))
            .unwrap_or(32);
        Arc::new(Semaphore::new(cap))
    }))
}

pub(crate) fn stream_encode_available_permits() -> usize {
    stream_encode_semaphore().available_permits()
}

/// 测试钩子（H9）：占满全部流式编码许可，用于验证“等待许可期间客户端断连”可取消且归还内存租约
pub(crate) fn debug_acquire_all_stream_permits() -> Vec<OwnedSemaphorePermit> {
    let sem = stream_encode_semaphore();
    let mut held = Vec::new();
    while let Ok(p) = Arc::clone(&sem).try_acquire_owned() {
        held.push(p);
    }
    held
}

/// 合并 `Vary` 响应头 token（大小写不敏感去重，保留 `CorsLayer` 等写入的既有 token）
pub(crate) fn merge_vary_header(headers: &mut HeaderMap, tokens: &[&str]) {
    let mut existing: Vec<String> = Vec::new();
    for val in headers.get_all(header::VARY) {
        if let Ok(s) = val.to_str() {
            for tok in s.split(',') {
                let t = tok.trim();
                if !t.is_empty() && !existing.iter().any(|e| e.eq_ignore_ascii_case(t)) {
                    existing.push(t.to_string());
                }
            }
        }
    }
    for &tok in tokens {
        if !existing.iter().any(|e| e.eq_ignore_ascii_case(tok)) {
            existing.push(tok.to_string());
        }
    }
    if !existing.is_empty() {
        let joined = existing.join(", ");
        if let Ok(hv) = HeaderValue::from_str(&joined) {
            headers.insert(header::VARY, hv);
        }
    }
}

/// 请求级流式查询延迟与慢查询遥测守卫（在后台生产者彻底收尾/释放租约与许可后记账一次）。
pub(crate) struct QueryTelemetryGuard {
    ds_label: String,
    form: &'static str,
    sparql: String,
    slow_query_ms: u64,
    start: Instant,
    recorded: bool,
}

impl QueryTelemetryGuard {
    pub(crate) fn new(
        ds_label: String,
        form: &'static str,
        sparql: String,
        slow_query_ms: u64,
        start: Instant,
    ) -> Self {
        Self {
            ds_label,
            form,
            sparql,
            slow_query_ms,
            start,
            recorded: false,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.recorded = true;
    }

    pub(crate) fn record_now(&mut self) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        let elapsed = self.start.elapsed();
        crate::observability::record_slow_query(
            self.slow_query_ms,
            elapsed,
            Some(self.form),
            &self.sparql,
        );
        crate::observability::record_query(&self.ds_label, self.form, elapsed);
    }
}

impl Drop for QueryTelemetryGuard {
    fn drop(&mut self) {
        self.record_now();
    }
}

/// Tokio async worker 上零 CPU 阻塞的字节流包装（H9：绑定 `Arc<QueryMemoryLease>` 直至流消费完或断连 Drop；
/// 携带可选取消标志，未收尾前提前 Drop 立即通知生产者终止拉流）。
struct MpscByteStream {
    rx: mpsc::Receiver<Result<Bytes, io::Error>>,
    _lease: Option<Arc<QueryMemoryLease>>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Stream for MpscByteStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = self.rx.poll_recv(cx);
        if matches!(poll, Poll::Ready(None)) {
            self.cancel = None;
        }
        poll
    }
}

impl Drop for MpscByteStream {
    fn drop(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }
}

/// 供短体 `Full` 响应使用的所有权载体（实现 `AsRef<[u8]>` 后经 `Bytes::from_owner`
/// 恢复 Hyper 原生 `Full<Bytes>` 单包写出，同时绑定 `Arc<QueryMemoryLease>` 至最后字节释放，H9）
struct LeasedPayload {
    data: Vec<u8>,
    _lease: Option<Arc<QueryMemoryLease>>,
}

impl AsRef<[u8]> for LeasedPayload {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// 供未知长度 `HEAD` 响应使用的空流（`size_hint` 上界为 `None`，防止 Hyper 自动补写 `Content-Length: 0`；同时绑定租约，H9）
struct EmptyUnknownLenStream {
    _lease: Option<Arc<QueryMemoryLease>>,
}

impl Stream for EmptyUnknownLenStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

/// 未压缩 64 KiB 有界分块写出器
struct RawChannelWriter {
    tx: mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
    wire_bytes: usize,
}

impl RawChannelWriter {
    fn new(tx: mpsc::Sender<Result<Bytes, io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(TARGET_CHUNK_BYTES),
            wire_bytes: 0,
        }
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(TARGET_CHUNK_BYTES));
        self.wire_bytes += chunk.len();
        self.tx
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client disconnected"))
    }

    fn finish(mut self) -> io::Result<usize> {
        self.flush_chunk()?;
        Ok(self.wire_bytes)
    }
}

impl Write for RawChannelWriter {
    fn write(&mut self, mut src: &[u8]) -> io::Result<usize> {
        let total = src.len();
        while !src.is_empty() {
            let space = TARGET_CHUNK_BYTES.saturating_sub(self.buf.len());
            if space == 0 {
                self.flush_chunk()?;
                continue;
            }
            let take = src.len().min(space);
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() >= TARGET_CHUNK_BYTES {
                self.flush_chunk()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}

/// 压缩器底层写出器：将压缩后的密文按 `16 KiB` 阈值分块送入有界 `mpsc` 通道
struct CompressedChannelWriter {
    tx: mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
    wire_bytes: usize,
}

impl CompressedChannelWriter {
    fn new(tx: mpsc::Sender<Result<Bytes, io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(COMPRESSED_FLUSH_THRESHOLD),
            wire_bytes: 0,
        }
    }

    fn emit_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(
            &mut self.buf,
            Vec::with_capacity(COMPRESSED_FLUSH_THRESHOLD),
        );
        self.wire_bytes += chunk.len();
        self.tx
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client disconnected"))
    }

    fn finish(mut self) -> io::Result<usize> {
        self.emit_buf()?;
        Ok(self.wire_bytes)
    }
}

impl Write for CompressedChannelWriter {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(src);
        if self.buf.len() >= COMPRESSED_FLUSH_THRESHOLD {
            self.emit_buf()?;
        }
        Ok(src.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit_buf()
    }
}

/// 统一流式输出槽（Identity / Zstd / Gzip）
enum StreamingSink {
    Identity {
        writer: RawChannelWriter,
        raw_bytes: usize,
    },
    Zstd {
        encoder: zstd::stream::write::Encoder<'static, CompressedChannelWriter>,
        raw_bytes: usize,
        flushed_first: bool,
    },
    Gzip {
        encoder: flate2::write::GzEncoder<CompressedChannelWriter>,
        raw_bytes: usize,
        flushed_first: bool,
    },
}

impl StreamingSink {
    fn new(
        tx: mpsc::Sender<Result<Bytes, io::Error>>,
        encoding: ContentEncoding,
    ) -> io::Result<Self> {
        match encoding {
            ContentEncoding::Identity => Ok(Self::Identity {
                writer: RawChannelWriter::new(tx),
                raw_bytes: 0,
            }),
            ContentEncoding::Zstd => {
                let mut enc = zstd::stream::write::Encoder::new(
                    CompressedChannelWriter::new(tx),
                    ZSTD_LEVEL,
                )?;
                enc.window_log(ZSTD_WINDOW_LOG)?;
                Ok(Self::Zstd {
                    encoder: enc,
                    raw_bytes: 0,
                    flushed_first: false,
                })
            }
            ContentEncoding::Gzip => Ok(Self::Gzip {
                encoder: flate2::write::GzEncoder::new(
                    CompressedChannelWriter::new(tx),
                    flate2::Compression::fast(),
                ),
                raw_bytes: 0,
                flushed_first: false,
            }),
        }
    }

    fn finish(self) -> io::Result<(usize, usize)> {
        match self {
            Self::Identity { writer, raw_bytes } => {
                let wire = writer.finish()?;
                Ok((raw_bytes, wire))
            }
            Self::Zstd {
                encoder, raw_bytes, ..
            } => {
                let inner = encoder.finish()?;
                let wire = inner.finish()?;
                Ok((raw_bytes, wire))
            }
            Self::Gzip {
                encoder, raw_bytes, ..
            } => {
                let inner = encoder.finish()?;
                let wire = inner.finish()?;
                Ok((raw_bytes, wire))
            }
        }
    }
}

impl Write for StreamingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Identity { writer, raw_bytes } => {
                let n = writer.write(buf)?;
                *raw_bytes += n;
                Ok(n)
            }
            Self::Zstd {
                encoder,
                raw_bytes,
                flushed_first,
            } => {
                let n = encoder.write(buf)?;
                *raw_bytes += n;
                // 首次达到 64 KiB 原始输入时触发一次 flush 保证首块低 TTFB，后续自然压缩维持高压缩比
                if !*flushed_first && *raw_bytes >= TARGET_CHUNK_BYTES {
                    *flushed_first = true;
                    encoder.flush()?;
                }
                Ok(n)
            }
            Self::Gzip {
                encoder,
                raw_bytes,
                flushed_first,
            } => {
                let n = encoder.write(buf)?;
                *raw_bytes += n;
                if !*flushed_first && *raw_bytes >= TARGET_CHUNK_BYTES {
                    *flushed_first = true;
                    encoder.flush()?;
                }
                Ok(n)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Identity { writer, .. } => writer.flush(),
            Self::Zstd { encoder, .. } => encoder.flush(),
            Self::Gzip { encoder, .. } => encoder.flush(),
        }
    }
}

/// 单次全量压缩（用于小体/中等体直通路径）
pub(crate) fn compress_bytes_once(data: &[u8], encoding: ContentEncoding) -> io::Result<Vec<u8>> {
    match encoding {
        ContentEncoding::Identity => Ok(data.to_vec()),
        ContentEncoding::Zstd => {
            let mut enc = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
            enc.window_log(ZSTD_WINDOW_LOG)?;
            enc.write_all(data)?;
            enc.finish()
        }
        ContentEncoding::Gzip => {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            enc.write_all(data)?;
            enc.finish()
        }
    }
}

/// `#148`（H9）：可取消、有界等待流式编码许可——每 20ms 复核 `QueryGuard` 取消与墙钟 deadline，
/// 客户端断连时立即退出释放已物化结果与内存租约，绝不死等。
fn acquire_stream_permit() -> Result<OwnedSemaphorePermit, (StatusCode, String)> {
    let sem = stream_encode_semaphore();
    if let Ok(p) = Arc::clone(&sem).try_acquire_owned() {
        return Ok(p);
    }
    let handle = tokio::runtime::Handle::current();
    loop {
        if let Some(reason) = rena_sparql::exec::guard::check_cancelled_or_expired() {
            return Err((StatusCode::BAD_REQUEST, reason));
        }
        match handle.block_on(tokio::time::timeout(
            std::time::Duration::from_millis(20),
            Arc::clone(&sem).acquire_owned(),
        )) {
            Ok(Ok(permit)) => return Ok(permit),
            Ok(Err(_)) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "streaming encoder semaphore closed".to_string(),
                ));
            }
            Err(_) => continue, // 20ms 醒来继续检查 cancel / deadline
        }
    }
}

fn build_response_headers(
    content_type: &'static str,
    active_encoding: ContentEncoding,
    content_len: Option<usize>,
) -> Result<HeaderMap, (StatusCode, String)> {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(enc_val) = active_encoding.as_header_value() {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(enc_val));
    }
    if let Some(len) = content_len {
        let hv = HeaderValue::from_str(&len.to_string())
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        headers.insert(header::CONTENT_LENGTH, hv);
    }
    merge_vary_header(&mut headers, &["Accept", "Accept-Encoding"]);
    Ok(headers)
}

fn finalize_full_response(
    content_type: &'static str,
    raw: Vec<u8>,
    decision: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    let should_compress = decision.preferred != ContentEncoding::Identity
        && (raw.len() >= PROBE_BYTES || !decision.identity_acceptable);
    let (active_encoding, payload) = if should_compress {
        let compressed = compress_bytes_once(&raw, decision.preferred)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        (decision.preferred, compressed)
    } else {
        (ContentEncoding::Identity, raw)
    };
    let len = payload.len();
    let headers = build_response_headers(content_type, active_encoding, Some(len))?;
    let lease = current_memory_lease();
    let body = if head_only {
        if lease.is_some() {
            Body::from_stream(EmptyUnknownLenStream { _lease: lease })
        } else {
            Body::empty()
        }
    } else if lease.is_some() {
        Body::from(Bytes::from_owner(LeasedPayload {
            data: payload,
            _lease: lease,
        }))
    } else {
        Body::from(Bytes::from(payload))
    };
    let mut resp = Response::new(body);
    *resp.headers_mut() = headers;
    Ok(resp)
}

fn spawn_streaming_response<F>(
    content_type: &'static str,
    active_encoding: ContentEncoding,
    head_only: bool,
    produce: F,
) -> Result<Response, (StatusCode, String)>
where
    F: FnOnce(&mut StreamingSink) -> io::Result<()> + Send + 'static,
{
    let mut no_telemetry = None;
    spawn_streaming_response_guarded(
        content_type,
        active_encoding,
        head_only,
        None,
        None,
        &mut no_telemetry,
        produce,
    )
}

fn spawn_streaming_response_guarded<F>(
    content_type: &'static str,
    active_encoding: ContentEncoding,
    head_only: bool,
    cancel_flag: Option<Arc<AtomicBool>>,
    guard_snap: Option<QueryGuardSnapshot>,
    telemetry: &mut Option<QueryTelemetryGuard>,
    produce: F,
) -> Result<Response, (StatusCode, String)>
where
    F: FnOnce(&mut StreamingSink) -> io::Result<()> + Send + 'static,
{
    let headers = build_response_headers(content_type, active_encoding, None)?;
    let lease = current_memory_lease();
    if head_only {
        // 未知流长度的 HEAD 响应使用无上界 size_hint 的空流，避免 Hyper 补写 Content-Length: 0
        let mut resp = Response::new(Body::from_stream(EmptyUnknownLenStream { _lease: lease }));
        *resp.headers_mut() = headers;
        return Ok(resp);
    }
    let permit = acquire_stream_permit()?;
    // H9：流式编码器启动前对压缩窗口/通道缓冲做增量预扣（超全局池则在发头前直接返 503！）
    if let Some(ref l) = lease {
        let enc_overhead: u64 = match active_encoding {
            ContentEncoding::Zstd => {
                512 * 1024 + (STREAM_CHANNEL_CAPACITY as u64) * (TARGET_CHUNK_BYTES as u64)
            }
            ContentEncoding::Gzip => {
                64 * 1024 + (STREAM_CHANNEL_CAPACITY as u64) * (TARGET_CHUNK_BYTES as u64)
            }
            ContentEncoding::Identity => {
                (STREAM_CHANNEL_CAPACITY as u64) * (TARGET_CHUNK_BYTES as u64)
            }
        };
        if let Err(e) = l.charge(enc_overhead) {
            return Err((StatusCode::SERVICE_UNAVAILABLE, e.to_string()));
        }
    }
    let telemetry_guard = telemetry.take();
    let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(STREAM_CHANNEL_CAPACITY);
    let tx_err = tx.clone();
    let producer_lease = lease.clone();
    tokio::task::spawn_blocking(move || {
        // Drop 逆序契约：先卸线程守卫 `_guard` → 释 `_producer_lease` → 释 `_permit` → 最后 `_telemetry` 记完整总耗时
        let _telemetry = telemetry_guard;
        let _permit = permit;
        let _producer_lease = producer_lease;
        let _guard = guard_snap.map(QueryGuardSnapshot::reinstall);
        let t0 = Instant::now();
        let enc_label = active_encoding.as_header_value().unwrap_or("identity");
        let run = (|| -> io::Result<(usize, usize)> {
            let mut sink = StreamingSink::new(tx, active_encoding)?;
            produce(&mut sink)?;
            sink.finish()
        })();
        let stream_ms = t0.elapsed().as_secs_f64() * 1000.0;
        match run {
            Ok((raw_bytes, wire_bytes)) => {
                tracing::debug!(
                    encoding = enc_label,
                    raw_bytes,
                    wire_bytes,
                    stream_ms,
                    status = "eos",
                    "sparql stream completed"
                );
            }
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                tracing::debug!(
                    encoding = enc_label,
                    stream_ms,
                    status = "aborted",
                    "sparql stream aborted by client disconnect"
                );
            }
            Err(e) => {
                tracing::error!(
                    encoding = enc_label,
                    stream_ms,
                    error = %e,
                    status = "error",
                    "sparql stream producer failed"
                );
                let _ = tx_err.blocking_send(Err(e));
            }
        }
    });
    let mut resp = Response::new(Body::from_stream(MpscByteStream {
        rx,
        _lease: lease,
        cancel: cancel_flag,
    }));
    *resp.headers_mut() = headers;
    Ok(resp)
}

/// 小/中等已物化载荷响应（用于 ASK 或全图结构式 RDF；大于 64 KiB 时流式切块/压缩避免单次大分配）
pub(crate) fn build_buffer_response(
    content_type: &'static str,
    raw: Vec<u8>,
    decision: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    if raw.len() <= TARGET_CHUNK_BYTES {
        return finalize_full_response(content_type, raw, decision, head_only);
    }
    let active_encoding = decision.preferred;
    spawn_streaming_response(content_type, active_encoding, head_only, move |sink| {
        for chunk in raw.chunks(TARGET_CHUNK_BYTES) {
            sink.write_all(chunk)?;
        }
        Ok(())
    })
}

/// SELECT 文本结果响应：发头前 `1024 B` 前缀探测，小体直通 `Full`，大体转受控 `spawn_blocking` 有界异步流
pub(crate) fn build_select_text_response(
    content_type: &'static str,
    format: SelectTextFormat,
    vars: Vec<String>,
    rows: Vec<Bindings>,
    decision: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    let mut writer = SelectRowWriter::new(format, vars);
    let mut probe = Vec::with_capacity(PROBE_BYTES * 2);
    writer
        .write_header(&mut probe)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut rows_iter = rows.into_iter();
    let mut reached_eof = false;
    while probe.len() < PROBE_BYTES {
        match rows_iter.next() {
            Some(row) => {
                writer
                    .write_row(&mut probe, &row)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            None => {
                reached_eof = true;
                break;
            }
        }
    }

    if reached_eof {
        writer
            .write_footer(&mut probe)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return build_buffer_response(content_type, probe, decision, head_only);
    }

    // 已超 1024 B 且仍有剩余行（或单行即超大词项）：立即升级受控 spawn_blocking 流式发送
    let active_encoding = decision.preferred;
    spawn_streaming_response(content_type, active_encoding, head_only, move |sink| {
        for slice in probe.chunks(TARGET_CHUNK_BYTES) {
            sink.write_all(slice)?;
        }
        drop(probe);
        for row in rows_iter {
            writer.write_row(sink, &row)?;
        }
        writer.write_footer(sink)
    })
}

/// SELECT `RSRB` v1 二进制结果响应：与文本流共享 1024 B 前缀探测 + 受控 `spawn_blocking` 有界流式压缩管线
pub(crate) fn build_select_bin_response(
    content_type: &'static str,
    vars: Vec<String>,
    rows: Vec<Bindings>,
    decision: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    let mut enc = SelectBinStreamEncoder::new(&vars, DEFAULT_ROW_GROUP_SIZE);
    let mut probe = Vec::with_capacity(PROBE_BYTES * 2);
    enc.write_header(&mut probe)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut rows_iter = rows.into_iter();
    let mut reached_eof = false;
    while probe.len() < PROBE_BYTES {
        match rows_iter.next() {
            Some(row) => {
                enc.push_row(&mut probe, &row)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            None => {
                reached_eof = true;
                break;
            }
        }
    }

    if reached_eof {
        enc.finish(&mut probe)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return build_buffer_response(content_type, probe, decision, head_only);
    }

    let active_encoding = decision.preferred;
    spawn_streaming_response(content_type, active_encoding, head_only, move |sink| {
        for slice in probe.chunks(TARGET_CHUNK_BYTES) {
            sink.write_all(slice)?;
        }
        drop(probe);
        for row in rows_iter {
            enc.push_row(sink, &row)?;
        }
        enc.finish(sink)
    })
}

/// `#147 + #20`：端到端真流式 SELECT 文本响应（1024 B 探针后直接逐行消费 `SelectRowStream<G>`）。
pub(crate) fn build_select_text_stream_response<G>(
    content_type: &'static str,
    format: SelectTextFormat,
    mut stream: SelectRowStream<G>,
    decision: EncodingDecision,
    head_only: bool,
    telemetry: &mut Option<QueryTelemetryGuard>,
    map_query_err: fn(QueryError) -> (StatusCode, String),
) -> Result<Response, (StatusCode, String)>
where
    G: Graph + Send + Sync + 'static,
{
    let vars = stream.vars().to_vec();
    let mut row_buf: Vec<Option<Term>> = Vec::with_capacity(vars.len());
    let mut writer = SelectRowWriter::new(format, vars);
    let mut probe = Vec::with_capacity(PROBE_BYTES * 2);
    writer
        .write_header(&mut probe)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut reached_eof = false;
    while probe.len() < PROBE_BYTES {
        match stream.next_decoded_row(&mut row_buf) {
            Ok(true) => {
                writer
                    .write_row_slice(&mut probe, &row_buf)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            Ok(false) => {
                reached_eof = true;
                break;
            }
            Err(e) => return Err(map_query_err(e)),
        }
    }

    if reached_eof {
        drop(stream);
        writer
            .write_footer(&mut probe)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return build_buffer_response(content_type, probe, decision, head_only);
    }

    if head_only {
        drop(stream);
        return spawn_streaming_response_guarded(
            content_type,
            decision.preferred,
            true,
            None,
            None,
            &mut None,
            |_| Ok(()),
        );
    }

    let guard_snap = QueryGuardSnapshot::capture_current();
    let cancel_flag = guard_snap.as_ref().and_then(|s| s.cancel.clone());
    let active_encoding = decision.preferred;
    spawn_streaming_response_guarded(
        content_type,
        active_encoding,
        false,
        cancel_flag,
        guard_snap,
        telemetry,
        move |sink| {
            for slice in probe.chunks(TARGET_CHUNK_BYTES) {
                sink.write_all(slice)?;
            }
            drop(probe);
            loop {
                match stream.next_decoded_row(&mut row_buf) {
                    Ok(true) => writer.write_row_slice(sink, &row_buf)?,
                    Ok(false) => break,
                    Err(e) => {
                        drop(stream);
                        return Err(io::Error::other(e.to_string()));
                    }
                }
            }
            drop(stream);
            writer.write_footer(sink)
        },
    )
}

/// `#147 + #20`：端到端真流式 `RSRB` v1 SELECT 二进制响应（1024 B / 单行组探针后逐行流式输出）。
pub(crate) fn build_select_bin_stream_response<G>(
    content_type: &'static str,
    mut stream: SelectRowStream<G>,
    decision: EncodingDecision,
    head_only: bool,
    telemetry: &mut Option<QueryTelemetryGuard>,
    map_query_err: fn(QueryError) -> (StatusCode, String),
) -> Result<Response, (StatusCode, String)>
where
    G: Graph + Send + Sync + 'static,
{
    let vars = stream.vars().to_vec();
    let mut row_buf: Vec<Option<Term>> = Vec::with_capacity(vars.len());
    let mut enc = SelectBinStreamEncoder::new(&vars, DEFAULT_ROW_GROUP_SIZE);
    let mut probe = Vec::with_capacity(PROBE_BYTES * 2);
    enc.write_header(&mut probe)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut reached_eof = false;
    let mut probed_rows = 0usize;
    while probe.len() < PROBE_BYTES && probed_rows < DEFAULT_ROW_GROUP_SIZE {
        match stream.next_decoded_row(&mut row_buf) {
            Ok(true) => {
                enc.push_row_slice(&mut probe, &row_buf)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                probed_rows += 1;
            }
            Ok(false) => {
                reached_eof = true;
                break;
            }
            Err(e) => return Err(map_query_err(e)),
        }
    }

    if reached_eof {
        drop(stream);
        enc.finish(&mut probe)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return build_buffer_response(content_type, probe, decision, head_only);
    }

    if head_only {
        drop(stream);
        return spawn_streaming_response_guarded(
            content_type,
            decision.preferred,
            true,
            None,
            None,
            &mut None,
            |_| Ok(()),
        );
    }

    let guard_snap = QueryGuardSnapshot::capture_current();
    let cancel_flag = guard_snap.as_ref().and_then(|s| s.cancel.clone());
    let active_encoding = decision.preferred;
    spawn_streaming_response_guarded(
        content_type,
        active_encoding,
        false,
        cancel_flag,
        guard_snap,
        telemetry,
        move |sink| {
            for slice in probe.chunks(TARGET_CHUNK_BYTES) {
                sink.write_all(slice)?;
            }
            drop(probe);
            loop {
                match stream.next_decoded_row(&mut row_buf) {
                    Ok(true) => enc.push_row_slice(sink, &row_buf)?,
                    Ok(false) => break,
                    Err(e) => {
                        drop(stream);
                        return Err(io::Error::other(e.to_string()));
                    }
                }
            }
            drop(stream);
            enc.finish(sink)
        },
    )
}

/// 文档级行式 RDF 发头前预检（与 `rena_rdf::serializer` 保持同口径：
/// 覆盖跨块 `BlankNodeScope` 别名冲突、W3C `BLANK_NODE_LABEL` 词法、RDF 1.2 主语/字面量/方向标签约束，
/// 以及 N-Triples 命名图禁止，防止发头后才暴露流中错误）
fn prevalidate_line_rdf(quads: &[Quad], out: RdfOut) -> Result<(), String> {
    fn pn_chars_base(c: char) -> bool {
        matches!(
            c,
            'A'..='Z'
                | 'a'..='z'
                | '\u{00C0}'..='\u{00D6}'
                | '\u{00D8}'..='\u{00F6}'
                | '\u{00F8}'..='\u{02FF}'
                | '\u{0370}'..='\u{037D}'
                | '\u{037F}'..='\u{1FFF}'
                | '\u{200C}'..='\u{200D}'
                | '\u{2070}'..='\u{218F}'
                | '\u{2C00}'..='\u{2FEF}'
                | '\u{3001}'..='\u{D7FF}'
                | '\u{F900}'..='\u{FDCF}'
                | '\u{FDF0}'..='\u{FFFD}'
                | '\u{10000}'..='\u{EFFFF}'
        )
    }
    fn pn_chars(c: char) -> bool {
        pn_chars_base(c)
            || c.is_ascii_digit()
            || matches!(
                c,
                '_' | '-' | '\u{00B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}'
            )
    }
    fn validate_term(
        term: &Term,
        subject_pos: bool,
        seen: &mut HashMap<String, bool>,
    ) -> Result<(), String> {
        match term {
            Term::Triple(_) if subject_pos => {
                Err("RDF 1.2 forbids triple terms in subject position".to_string())
            }
            Term::Literal(_) if subject_pos => {
                Err("RDF 1.2 forbids literals in subject position".to_string())
            }
            Term::BlankNode(raw) => {
                let label = raw.strip_prefix("_:").unwrap_or(raw);
                let mut chars = label.chars();
                let valid_first = chars
                    .next()
                    .is_some_and(|c| pn_chars_base(c) || c == '_' || c.is_ascii_digit());
                if !valid_first || label.ends_with('.') || !chars.all(|c| pn_chars(c) || c == '.') {
                    return Err("invalid blank node label".to_string());
                }
                let prefixed = raw.starts_with("_:");
                match seen.entry(label.to_owned()) {
                    std::collections::hash_map::Entry::Occupied(entry)
                        if *entry.get() != prefixed =>
                    {
                        return Err("blank node prefix normalization collision".to_string());
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(prefixed);
                    }
                    _ => {}
                }
                Ok(())
            }
            Term::Literal(l) => {
                if matches!(l.lang.as_deref(), Some("")) {
                    return Err("RDF 1.2 language tag must not be empty".to_string());
                }
                if l.dir.is_some() && l.lang.is_none() {
                    return Err(
                        "RDF 1.2 directional literal requires non-empty language tag".to_string(),
                    );
                }
                if l.lang.is_none()
                    && l.datatype.as_ref().is_some_and(|d| {
                        d.0 == rena_rdf::term::RDF_LANG_STRING
                            || d.0 == rena_rdf::term::RDF_DIR_LANG_STRING
                    })
                {
                    return Err(
                        "RDF 1.2 forbids explicit rdf:langString/rdf:dirLangString datatype"
                            .to_string(),
                    );
                }
                Ok(())
            }
            Term::Triple(tt) => {
                validate_term(tt.s(), true, seen)?;
                validate_term(tt.o(), false, seen)
            }
            Term::NamedNode(_) => Ok(()),
        }
    }

    let mut bnode_seen: HashMap<String, bool> = HashMap::new();
    for q in quads {
        if matches!(out, RdfOut::NTriples) && q.g.is_some() {
            return Err("RDF 1.2 N-Triples cannot serialize named graphs; use N-Quads".to_string());
        }
        validate_term(&q.s, true, &mut bnode_seen)?;
        validate_term(&q.o, false, &mut bnode_seen)?;
    }
    Ok(())
}

/// RDF 六格式出口响应（`CONSTRUCT`/`DESCRIBE` 与 `GSP GET/HEAD` 共用）：
/// - 行式格式（`NTriples` / `NQuads`）：发头前全量预检文档级 `BlankNodeScope` 与词项合法性，随后 `1024 B` 预探测 + 受控 `spawn_blocking` 流式写出；
/// - 全图结构式格式（`Turtle` / `TriG` / `RdfXml` / `JsonLd`）：单次直接序列化进字节缓冲（零二次 `String::from_utf8` 拷贝）并交 `build_buffer_response` 处理压缩/分块。
pub(crate) fn build_rdf_response_owned(
    quads: Vec<Quad>,
    negotiated: NegotiatedRdf,
    content_type: &'static str,
    decision: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    match negotiated.out {
        RdfOut::NTriples | RdfOut::NQuads => {
            prevalidate_line_rdf(&quads, negotiated.out)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            let is_nt = matches!(negotiated.out, RdfOut::NTriples);
            let mut probe = Vec::with_capacity(PROBE_BYTES * 2);
            let mut iter = quads.into_iter();
            let mut reached_eof = false;
            while probe.len() < PROBE_BYTES {
                match iter.next() {
                    Some(q) => {
                        let mut one = std::iter::once(q);
                        let res = if is_nt {
                            NTriplesStarSerializer.serialize(&mut one, &mut probe)
                        } else {
                            NQuadsStarSerializer.serialize(&mut one, &mut probe)
                        };
                        res.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                    }
                    None => {
                        reached_eof = true;
                        break;
                    }
                }
            }
            if reached_eof {
                return build_buffer_response(content_type, probe, decision, head_only);
            }
            let active_encoding = decision.preferred;
            spawn_streaming_response(content_type, active_encoding, head_only, move |sink| {
                for slice in probe.chunks(TARGET_CHUNK_BYTES) {
                    sink.write_all(slice)?;
                }
                drop(probe);
                let res = if is_nt {
                    NTriplesStarSerializer.serialize(&mut iter, sink)
                } else {
                    NQuadsStarSerializer.serialize(&mut iter, sink)
                };
                res.map_err(|e| io::Error::other(e.to_string()))
            })
        }
        RdfOut::Turtle | RdfOut::RdfXml | RdfOut::JsonLd | RdfOut::TriG => {
            let serializer: &dyn RdfSerializer = match negotiated.out {
                RdfOut::Turtle => &TurtleStarSerializer,
                RdfOut::RdfXml => &RdfXmlSerializer,
                RdfOut::JsonLd => &JsonLdSerializer,
                RdfOut::TriG => &TriGStarSerializer,
                RdfOut::NTriples | RdfOut::NQuads => unreachable!(),
            };
            let mut buf: Vec<u8> = Vec::new();
            serializer
                .serialize(&mut quads.into_iter(), &mut buf)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            build_buffer_response(content_type, buf, decision, head_only)
        }
    }
}
