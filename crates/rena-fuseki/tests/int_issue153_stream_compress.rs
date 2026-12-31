//! `#153`（`RENA-DATASET-09`）SPARQL 出口有界流式分块、RFC 9110 压缩协商与边界集成测试。
//!
//! 覆盖：
//! - 多头 `Accept-Encoding` 合并、`zstd > gzip > identity`、显式低 q 与 `q=0` 不复活、全排 406；
//! - 短体（`< 1024 B`）在 `identity` 可接受时跳过压缩，但 `identity;q=0` 时必须压缩；
//! - `1023 B` / `1024 B` 边界、单行 6 MiB 超大字面量、129 行极短 CSV、6 MB 重复 JSON `>= 80%` 压缩率与 zstd RFC 9659 `<= 8 MiB` 窗口；
//! - GSP GET / CONSTRUCT 压缩与跨块 `BlankNodeScope` 发头前拒绝 + `traceId` 5xx 注入；
//! - 未知流长 `HEAD`（`/data`、`/query`、`/sparql`）绝不伪造 `Content-Length: 0`；
//! - `401 / 403 / 404` 优先级高于压缩协商 `406`，以及 CORS 预检/暴露头与 `Vary` 令牌合并；
//! - 11 路并发大流响应期间 `/$/ping` 与点查低延迟隔离，以及客户端断连后 `Semaphore` 许可归零释放。

use axum::http::header;
use flate2::read::GzDecoder;
use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op};
use rena_fuseki::routes::router as build_app_router;
use rena_fuseki::state::AppState;
use rena_fuseki::{build_router, build_router_with_auth_options, stream_encode_available_permits};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use reqwest::Method;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn spawn_server(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

fn seed_large_dataset(num_triples: usize, payload_len: usize) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let filler = "rena_knowledge_graph_payload_segment_".repeat((payload_len / 36).max(1));
    for i in 0..num_triples {
        let q = Quad::triple(
            Term::NamedNode(NamedNode::new(format!("http://ex/entity/{i:06}"))),
            NamedNode::new("http://ex/description"),
            Term::Literal(Literal {
                lexical: format!("row-{i:06}-{filler}"),
                datatype: None,
                lang: None,
                dir: None,
            }),
        );
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn decode_zstd(bytes: &[u8]) -> Vec<u8> {
    zstd::stream::decode_all(std::io::Cursor::new(bytes)).expect("valid zstd stream")
}

fn decode_gzip(bytes: &[u8]) -> Vec<u8> {
    let mut dec = GzDecoder::new(bytes);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).expect("valid gzip stream");
    out
}

/// 依据 RFC 8878 §3.1.1.1 解析首个 zstd 帧头的 Window_Size（不引入额外依赖）
fn parse_zstd_window_size(bytes: &[u8]) -> u64 {
    assert!(bytes.len() >= 6, "zstd frame too short");
    assert_eq!(&bytes[0..4], &[0x28, 0xB5, 0x2F, 0xFD], "bad zstd magic");
    let fhd = bytes[4];
    let single_segment = (fhd & 0x20) != 0;
    let fcs_flag = fhd >> 6;
    let did_flag = fhd & 0x03;
    let mut pos = 5usize;
    if single_segment {
        let did_len = match did_flag {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 4,
            _ => unreachable!(),
        };
        pos += did_len;
        match fcs_flag {
            0 => bytes[pos] as u64,
            1 => u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as u64 + 256,
            2 => u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as u64,
            3 => u64::from_le_bytes([
                bytes[pos],
                bytes[pos + 1],
                bytes[pos + 2],
                bytes[pos + 3],
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]),
            _ => unreachable!(),
        }
    } else {
        let wd = bytes[pos];
        let exponent = (wd >> 3) as u32;
        let mantissa = (wd & 0x07) as u64;
        let window_log = 10 + exponent;
        let window_base = 1u64 << window_log;
        let window_add = (window_base / 8) * mantissa;
        window_base + window_add
    }
}

fn vary_has_tokens(headers: &reqwest::header::HeaderMap, required: &[&str]) -> bool {
    let combined: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .collect();
    required
        .iter()
        .all(|req| combined.iter().any(|tok| tok == &req.to_ascii_lowercase()))
}

#[tokio::test]
async fn int_issue153_accept_encoding_matrix_and_multi_header() {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_large_dataset(120, 80));
    let base = spawn_server(build_router(datasets)).await;
    let client = reqwest::Client::new();
    let url = format!(
        "{base}/dataset/default/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );

    // 1. 无 Accept-Encoding → identity
    let r_id = client.get(&url).send().await.unwrap();
    assert_eq!(r_id.status(), 200);
    assert!(r_id.headers().get(header::CONTENT_ENCODING).is_none());
    assert!(vary_has_tokens(
        r_id.headers(),
        &["Accept", "Accept-Encoding"]
    ));
    let raw_body = r_id.bytes().await.unwrap().to_vec();
    assert!(raw_body.len() > 10_000);

    // 2. zstd 单头 + RFC 9659 <= 8 MiB 窗口
    let r_zstd = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_zstd.status(), 200);
    assert_eq!(
        r_zstd.headers().get(header::CONTENT_ENCODING).unwrap(),
        "zstd"
    );
    assert!(vary_has_tokens(
        r_zstd.headers(),
        &["Accept", "Accept-Encoding"]
    ));
    let zstd_wire = r_zstd.bytes().await.unwrap().to_vec();
    assert!(zstd_wire.len() < raw_body.len() / 3);
    assert!(
        parse_zstd_window_size(&zstd_wire) <= 8 * 1024 * 1024,
        "zstd window must respect RFC 9659 <= 8 MiB"
    );
    assert_eq!(decode_zstd(&zstd_wire), raw_body);

    // 3. gzip 单头
    let r_gzip = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(r_gzip.status(), 200);
    assert_eq!(
        r_gzip.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    let gzip_wire = r_gzip.bytes().await.unwrap().to_vec();
    assert_eq!(decode_gzip(&gzip_wire), raw_body);

    // 4. gzip, zstd → 优先 zstd；多行 Accept-Encoding 头同样合并优先 zstd
    let r_both = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_both.status(), 200);
    assert_eq!(
        r_both.headers().get(header::CONTENT_ENCODING).unwrap(),
        "zstd"
    );
    assert_eq!(decode_zstd(&r_both.bytes().await.unwrap()), raw_body);

    // 5. zstd;q=0.5, gzip;q=0.9 → gzip 胜出
    let r_q = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "zstd;q=0.5, gzip;q=0.9")
        .send()
        .await
        .unwrap();
    assert_eq!(r_q.status(), 200);
    assert_eq!(r_q.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert_eq!(decode_gzip(&r_q.bytes().await.unwrap()), raw_body);

    // 6. gzip;q=0, *;q=1 → zstd（q=0 不被通配复活）
    let r_star = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "gzip;q=0, *;q=1")
        .send()
        .await
        .unwrap();
    assert_eq!(r_star.status(), 200);
    assert_eq!(
        r_star.headers().get(header::CONTENT_ENCODING).unwrap(),
        "zstd"
    );

    // 7. br, *;q=0 与 identity;q=0 → 406
    for bad in ["br, *;q=0", "identity;q=0"] {
        let r_406 = client
            .get(&url)
            .header(header::ACCEPT_ENCODING, bad)
            .send()
            .await
            .unwrap();
        assert_eq!(r_406.status(), 406, "Accept-Encoding: {bad} should be 406");
    }
}

#[tokio::test]
async fn int_issue153_short_body_and_probe_boundaries() {
    // 1. 短体 ASK：identity 可接受时跳过压缩；identity;q=0 时必须压缩
    let mut datasets = HashMap::new();
    datasets.insert("small".to_string(), seed_large_dataset(2, 10));

    // 2. 1 行 6 MiB 超大字面量
    let ds_huge_lit = MemoryDataset::new(1);
    {
        let mut tx = ds_huge_lit.begin_write().unwrap();
        let huge = "X".repeat(6 * 1024 * 1024);
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex/huge")),
            NamedNode::new("http://ex/blob"),
            Term::Literal(Literal {
                lexical: huge,
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    datasets.insert("huge_lit".to_string(), ds_huge_lit);

    // 3. 129 行极短 CSV（总长 < 1024 B）
    let ds_129 = MemoryDataset::new(1);
    {
        let mut tx = ds_129.begin_write().unwrap();
        for i in 0..129 {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(format!("http://a/{i}"))),
                NamedNode::new("http://a/p"),
                Term::Literal(Literal {
                    lexical: "a".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    datasets.insert("short129".to_string(), ds_129);

    // 4. ~6 MB 重复 SELECT JSON（验证 >= 80% 压缩率）
    datasets.insert("rep6m".to_string(), seed_large_dataset(8_000, 560));

    let base = spawn_server(build_router(datasets)).await;
    let client = reqwest::Client::new();

    // 短 ASK + zstd (identity acceptable) → 跳过压缩
    let ask_url = format!("{base}/dataset/small/query?query=ASK%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D");
    let r_ask_skip = client
        .get(&ask_url)
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ask_skip.status(), 200);
    assert!(
        r_ask_skip.headers().get(header::CONTENT_ENCODING).is_none(),
        "short ASK with acceptable identity should skip compression"
    );
    assert!(r_ask_skip.headers().get(header::CONTENT_LENGTH).is_some());

    // 短 ASK + gzip, identity;q=0 → 必须压缩
    let r_ask_must = client
        .get(&ask_url)
        .header(header::ACCEPT_ENCODING, "gzip, identity;q=0")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ask_must.status(), 200);
    assert_eq!(
        r_ask_must.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    let ask_plain = decode_gzip(&r_ask_must.bytes().await.unwrap());
    let ask_json: serde_json::Value = serde_json::from_slice(&ask_plain).unwrap();
    assert_eq!(ask_json["boolean"], serde_json::Value::Bool(true));

    // 1 行 6 MiB 超大字面量 → 流式压缩与 identity 一致
    let huge_url = format!(
        "{base}/dataset/huge_lit/query?query=SELECT%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    let huge_id = client
        .get(&huge_url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(huge_id.len() > 6 * 1024 * 1024);
    let r_huge_z = client
        .get(&huge_url)
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_huge_z.status(), 200);
    assert_eq!(
        r_huge_z.headers().get(header::CONTENT_ENCODING).unwrap(),
        "zstd"
    );
    let huge_z = r_huge_z.bytes().await.unwrap();
    assert!(
        huge_z.len() < 10_000,
        "6 MiB repeated X should compress tiny"
    );
    assert_eq!(decode_zstd(&huge_z), huge_id.as_ref());

    // 129 行极短 CSV（SELECT ?o → 每行 "a\r\n" = 3B，129 行 + 表头 = 391B < 1024B）→ 跳过压缩
    let csv129_url = format!(
        "{base}/dataset/short129/query?query=SELECT%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    let r_csv129 = client
        .get(&csv129_url)
        .header(header::ACCEPT, "text/csv")
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_csv129.status(), 200);
    assert!(
        r_csv129.headers().get(header::CONTENT_ENCODING).is_none(),
        "129-row short CSV (< 1024 B) should skip compression when identity acceptable"
    );
    let csv_bytes = r_csv129.bytes().await.unwrap();
    assert!(csv_bytes.len() < 1024);
    assert_eq!(
        csv_bytes
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .count(),
        130
    );

    // 6 MB 重复 JSON：压缩率 >= 80% + zstd 窗口 <= 8 MiB
    let rep_url = format!(
        "{base}/dataset/rep6m/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    let rep_id = client
        .get(&rep_url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(
        rep_id.len() >= 5_000_000,
        "expected >= 5 MB raw JSON, got {}",
        rep_id.len()
    );
    let r_rep_z = client
        .get(&rep_url)
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_rep_z.status(), 200);
    assert_eq!(
        r_rep_z.headers().get(header::CONTENT_ENCODING).unwrap(),
        "zstd"
    );
    let rep_z = r_rep_z.bytes().await.unwrap();
    assert!(parse_zstd_window_size(&rep_z) <= 8 * 1024 * 1024);
    let ratio = (rep_z.len() as f64) / (rep_id.len() as f64);
    assert!(
        ratio <= 0.20,
        "expected >= 80% wire reduction, got ratio={ratio:.4} ({} / {})",
        rep_z.len(),
        rep_id.len()
    );
    assert_eq!(decode_zstd(&rep_z), rep_id.as_ref());
}

#[tokio::test]
async fn int_issue153_gsp_and_construct_compression_and_bnode_prevalidation() {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_large_dataset(100, 64));

    // 构造跨块 BlankNodeScope 冲突数据集（先 40 条正常填充超过 1024B，且含 BlankNode("b") 与 BlankNode("_:b")）
    let ds_bad = MemoryDataset::new(1);
    {
        let mut tx = ds_bad.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::BlankNode("b".into()),
            NamedNode::new("http://ex/p"),
            Term::Literal(Literal {
                lexical: "first".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        for i in 0..40 {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(format!("http://ex/pad/{i:04}"))),
                NamedNode::new("http://ex/p"),
                Term::Literal(Literal {
                    lexical: "padding_value_to_cross_probe_threshold_1024_bytes".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        tx.insert(&Quad::triple(
            Term::BlankNode("_:b".into()),
            NamedNode::new("http://ex/p"),
            Term::Literal(Literal {
                lexical: "collision".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    datasets.insert("bad_bnode".to_string(), ds_bad);

    let base = spawn_server(build_router(datasets)).await;
    let client = reqwest::Client::new();

    // GSP GET (N-Triples & Turtle) with zstd + gzip
    for accept in ["application/n-triples", "text/turtle"] {
        let gsp_url = format!("{base}/dataset/default/data?default");
        let id_bytes = client
            .get(&gsp_url)
            .header(header::ACCEPT, accept)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let rz = client
            .get(&gsp_url)
            .header(header::ACCEPT, accept)
            .header(header::ACCEPT_ENCODING, "zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(rz.status(), 200);
        assert_eq!(rz.headers().get(header::CONTENT_ENCODING).unwrap(), "zstd");
        assert_eq!(decode_zstd(&rz.bytes().await.unwrap()), id_bytes.as_ref());

        let rg = client
            .get(&gsp_url)
            .header(header::ACCEPT, accept)
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(rg.status(), 200);
        assert_eq!(rg.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
        assert_eq!(decode_gzip(&rg.bytes().await.unwrap()), id_bytes.as_ref());
    }

    // CONSTRUCT N-Triples with zstd
    let c_url = format!(
        "{base}/dataset/default/query?query=CONSTRUCT%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    let c_id = client
        .get(&c_url)
        .header(header::ACCEPT, "application/n-triples")
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let c_z = client
        .get(&c_url)
        .header(header::ACCEPT, "application/n-triples")
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(c_z.status(), 200);
    assert_eq!(c_z.headers().get(header::CONTENT_ENCODING).unwrap(), "zstd");
    assert_eq!(decode_zstd(&c_z.bytes().await.unwrap()), c_id.as_ref());

    // 跨块 BlankNodeScope 冲突：发头前即返回 500 且 trace_id_layer 仍注入 traceId
    let bad_url = format!("{base}/dataset/bad_bnode/data?default");
    let r_bad = client
        .get(&bad_url)
        .header(header::ACCEPT, "application/n-triples")
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_bad.status(),
        500,
        "cross-block BlankNodeScope collision must fail before 200 headers"
    );
    let bad_text = r_bad.text().await.unwrap();
    assert!(
        bad_text.contains("traceId"),
        "5xx error body must still carry traceId from trace_id_layer: {bad_text}"
    );
}

async fn raw_http_head(addr: &str, path: &str, extra_headers: &str) -> (u16, String, Vec<u8>) {
    let host = addr.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(host).await.unwrap();
    let req =
        format!("HEAD {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra_headers}\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let sep = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("valid HTTP response");
    let head = String::from_utf8_lossy(&buf[..sep]).to_string();
    let body = buf[sep + 4..].to_vec();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, head, body)
}

#[tokio::test]
async fn int_issue153_head_unknown_len_no_fake_content_length() {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_large_dataset(120, 80));
    datasets.insert("small".to_string(), seed_large_dataset(1, 8));
    let base = spawn_server(build_router(datasets)).await;

    // 1. 未知流长 HEAD：/data?default (large N-Triples + zstd), /query, /sparql
    for (path, hdrs) in [
        (
            "/dataset/default/data?default",
            "Accept: application/n-triples\r\nAccept-Encoding: zstd\r\n",
        ),
        (
            "/dataset/default/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
            "Accept: application/sparql-results+json\r\nAccept-Encoding: zstd\r\n",
        ),
        (
            "/dataset/default/sparql?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
            "Accept: text/csv\r\nAccept-Encoding: gzip\r\n",
        ),
    ] {
        let (status, head, body) = raw_http_head(&base, path, hdrs).await;
        assert_eq!(status, 200, "HEAD {path} failed: {head}");
        assert!(body.is_empty(), "HEAD {path} must return empty body");
        let lower = head.to_ascii_lowercase();
        assert!(
            !lower.contains("content-length:"),
            "unknown-length streaming HEAD {path} MUST NOT emit fake Content-Length: 0:\n{head}"
        );
        assert!(
            lower.contains("content-encoding:"),
            "streaming HEAD {path} must declare negotiated Content-Encoding:\n{head}"
        );
    }

    // 2. 短体已知长度 HEAD：/query ASK 应保留准确 Content-Length
    let (status, head, body) = raw_http_head(
        &base,
        "/dataset/small/query?query=ASK%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
        "Accept-Encoding: zstd\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.is_empty());
    let lower = head.to_ascii_lowercase();
    assert!(
        lower.contains("content-length:") && !lower.contains("content-length: 0"),
        "short known-length HEAD should include exact non-zero Content-Length:\n{head}"
    );
}

#[tokio::test]
async fn int_issue153_error_priority_and_cors_vary() {
    struct RejectAuth;
    impl AuthPolicy for RejectAuth {
        fn verify(&self, _h: &axum::http::HeaderMap) -> Result<(), String> {
            Err("unauth".into())
        }
    }
    struct AllowAuth;
    impl AuthPolicy for AllowAuth {
        fn verify(&self, _h: &axum::http::HeaderMap) -> Result<(), String> {
            Ok(())
        }
    }
    struct RejectAcl;
    impl AclPolicy for RejectAcl {
        fn authorize(&self, _tenant: &str, _user: &str, _ds: &str, _op: Op) -> bool {
            false
        }
    }

    // 1. 401 优先于 Accept-Encoding 406
    let mut ds1 = HashMap::new();
    ds1.insert("default".to_string(), seed_large_dataset(5, 16));
    let base_401 = spawn_server(build_router_with_auth_options(
        ds1,
        vec![],
        Default::default(),
        None,
        false,
        Some(Arc::new(RejectAuth)),
    ))
    .await;
    let client = reqwest::Client::new();
    let r401 = client
        .get(format!(
            "{base_401}/dataset/default/query?query=ASK%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
        ))
        .header(header::ACCEPT_ENCODING, "br, *;q=0")
        .send()
        .await
        .unwrap();
    assert_eq!(r401.status(), 401, "401 must precede Accept-Encoding 406");

    // 2. 403 优先于 Accept-Encoding 406
    let mut ds2 = HashMap::new();
    ds2.insert("default".to_string(), seed_large_dataset(5, 16));
    let st_403 = AppState::with_admin(
        ds2,
        vec![],
        Default::default(),
        None,
        false,
        Some(Arc::new(AllowAuth)),
    )
    .with_acl(Some(Arc::new(RejectAcl)));
    let base_403 = spawn_server(build_app_router(st_403)).await;
    let r403 = client
        .get(format!(
            "{base_403}/dataset/default/query?query=ASK%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
        ))
        .header(header::ACCEPT_ENCODING, "br, *;q=0")
        .send()
        .await
        .unwrap();
    assert_eq!(r403.status(), 403, "403 must precede Accept-Encoding 406");

    // 3. 404（缺失数据集与缺失命名图）优先于 Accept-Encoding 406
    let mut ds3 = HashMap::new();
    ds3.insert("default".to_string(), seed_large_dataset(5, 16));
    let base_open = spawn_server(build_router(ds3)).await;
    for path in [
        "/dataset/missing/query?query=ASK%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
        "/dataset/missing/data?default",
        "/dataset/default/data?graph=http%3A%2F%2Fex%2Fmissing",
    ] {
        let r404 = client
            .get(format!("{base_open}{path}"))
            .header(header::ACCEPT_ENCODING, "br, *;q=0")
            .send()
            .await
            .unwrap();
        assert_eq!(
            r404.status(),
            404,
            "404 on {path} must precede Accept-Encoding 406"
        );
    }

    // 4. CORS preflight 允许 Accept-Encoding，正式响应暴露 Content-Encoding / Vary / Content-Type
    let r_opt = client
        .request(
            Method::OPTIONS,
            format!("{base_open}/dataset/default/query"),
        )
        .header(header::ORIGIN, "http://example.test")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .header(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "accept, accept-encoding",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_opt.status(), 200);
    let allow_hdrs = r_opt
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        allow_hdrs.contains("accept-encoding"),
        "CORS allow-headers must include accept-encoding: {allow_hdrs}"
    );

    let r_cors = client
        .get(format!(
            "{base_open}/dataset/default/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
        ))
        .header(header::ORIGIN, "http://example.test")
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_cors.status(), 200);
    let expose = r_cors
        .headers()
        .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
        .expect("CORS expose-headers missing")
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    for expected in ["content-encoding", "vary", "content-type"] {
        assert!(
            expose.contains(expected),
            "CORS expose-headers missing {expected}: {expose}"
        );
    }
}

#[tokio::test]
async fn int_issue153_concurrent_isolation_and_disconnect_cleanup() {
    let mut datasets = HashMap::new();
    datasets.insert("big".to_string(), seed_large_dataset(3_000, 300));
    let base = spawn_server(build_router(datasets)).await;
    let client = reqwest::Client::new();
    let big_url = format!(
        "{base}/dataset/big/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    let ping_url = format!("{base}/$/ping");

    let permits_before = stream_encode_available_permits();

    // 1. 11 路并发大查询流式压缩期间穿插 /$/ping 延迟探测
    let mut big_tasks = Vec::new();
    for _ in 0..11 {
        let c = client.clone();
        let u = big_url.clone();
        big_tasks.push(tokio::spawn(async move {
            let r = c
                .get(&u)
                .header(header::ACCEPT_ENCODING, "zstd")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.headers().get(header::CONTENT_ENCODING).unwrap(), "zstd");
            let wire = r.bytes().await.unwrap();
            let plain = decode_zstd(&wire);
            assert!(plain.len() > 1_000_000);
        }));
    }

    let mut ping_ms = Vec::new();
    for _ in 0..20 {
        let t0 = Instant::now();
        let r = client.get(&ping_url).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let _ = r.bytes().await.unwrap();
        ping_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    for t in big_tasks {
        t.await.unwrap();
    }
    ping_ms.sort_by(|a, b| a.total_cmp(b));
    let ping_p99 = ping_ms[(ping_ms.len() as f64 * 0.99)
        .floor()
        .min((ping_ms.len() - 1) as f64) as usize];
    assert!(
        ping_p99 < 500.0,
        "/$/ping p99 under 11-way streaming zstd was too high: {ping_p99:.2} ms"
    );

    // 2. 慢客户端读取少量响应头后强行断连，验证 Semaphore 许可迅速回收无泄漏
    let host = base.strip_prefix("http://").unwrap();
    {
        let mut s = TcpStream::connect(host).await.unwrap();
        let req = format!(
            "GET /dataset/big/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: zstd\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut tiny = [0u8; 64];
        let _ = s.read(&mut tiny).await.unwrap();
        // 立刻 drop 关闭 TCP 套接字
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while stream_encode_available_permits() < permits_before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        stream_encode_available_permits(),
        permits_before,
        "streaming encoder Semaphore permit leaked after client disconnect"
    );
}

#[tokio::test]
async fn int_issue153_us3_compact_json_and_rsrb_http_matrix() {
    use rena_rdf::term::BaseDir;
    use rena_rdf::triple_term::TripleTerm;
    use rena_sparql::results_bin::{decode_bin, RsrbDecoded};

    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_large_dataset(150, 64));

    // 数据集末尾行含 RDF 1.2 TripleTerm 与方向字面量（测 plan_cache 命中 + 末行 1.1 拒答 406）
    let ds_rdf12 = MemoryDataset::new(1);
    {
        let mut tx = ds_rdf12.begin_write().unwrap();
        for i in 0..80 {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(format!("http://ex/n/{i:04}"))),
                NamedNode::new("http://ex/p"),
                Term::Literal(Literal {
                    lexical: format!("plain-{i:04}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        // 末行放 RDF 1.2 词项
        let tt = TripleTerm::new(
            Term::NamedNode(NamedNode::new("http://ex/a")),
            NamedNode::new("http://ex/b"),
            Term::Literal(Literal {
                lexical: "hello".into(),
                datatype: None,
                lang: Some("en".into()),
                dir: Some(BaseDir::Ltr),
            }),
        );
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex/z_last")),
            NamedNode::new("http://ex/p"),
            Term::Triple(Arc::new(tt)),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    datasets.insert("rdf12".to_string(), ds_rdf12);

    let base = spawn_server(build_router(datasets)).await;
    let client = reqwest::Client::new();
    let q_url = format!(
        "{base}/dataset/default/query?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    let ask_url =
        format!("{base}/dataset/default/query?query=ASK%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D");

    // 1. 缺省 / */* 保持 Pretty JSON，永不被 compact/vnd.rena 抢占
    let r_star = client
        .get(&q_url)
        .header(header::ACCEPT, "*/*")
        .send()
        .await
        .unwrap();
    assert_eq!(r_star.status(), 200);
    assert_eq!(
        r_star.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/sparql-results+json"
    );
    let pretty_bytes = r_star.bytes().await.unwrap();
    assert!(
        pretty_bytes.windows(3).any(|w| w == b"\n  "),
        "default */* must stay Pretty JSON"
    );
    let pretty_val: serde_json::Value = serde_json::from_slice(&pretty_bytes).unwrap();

    // 2. application/sparql-results+json; format=compact → Content-Type 为标准 JSON，体为无空白紧凑 JSON
    let r_cmp = client
        .get(&q_url)
        .header(
            header::ACCEPT,
            "application/sparql-results+json; format=compact",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_cmp.status(), 200);
    assert_eq!(
        r_cmp.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/sparql-results+json"
    );
    let cmp_bytes = r_cmp.bytes().await.unwrap();
    assert!(
        !cmp_bytes.contains(&b'\n'),
        "compact JSON must have no pretty newlines"
    );
    assert!(cmp_bytes.len() < pretty_bytes.len());
    let cmp_val: serde_json::Value = serde_json::from_slice(&cmp_bytes).unwrap();
    assert_eq!(cmp_val, pretty_val);

    // 3. application/vnd.rena.sparql-results+json
    let r_vnd_json = client
        .get(&q_url)
        .header(header::ACCEPT, "application/vnd.rena.sparql-results+json")
        .send()
        .await
        .unwrap();
    assert_eq!(r_vnd_json.status(), 200);
    assert_eq!(
        r_vnd_json.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.rena.sparql-results+json"
    );
    assert_eq!(r_vnd_json.bytes().await.unwrap(), cmp_bytes);

    // 4. application/vnd.rena.sparql-results+bin (identity + zstd 叠加)
    let r_bin = client
        .get(&q_url)
        .header(header::ACCEPT, "application/vnd.rena.sparql-results+bin")
        .send()
        .await
        .unwrap();
    assert_eq!(r_bin.status(), 200);
    assert_eq!(
        r_bin.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.rena.sparql-results+bin"
    );
    let bin_bytes = r_bin.bytes().await.unwrap();
    match decode_bin(&bin_bytes).unwrap() {
        RsrbDecoded::Select { vars, rows } => {
            assert_eq!(vars, vec!["s", "p", "o"]);
            assert_eq!(rows.len(), 150);
        }
        other => panic!("expected Select RSRB, got {other:?}"),
    }

    let r_bin_z = client
        .get(&q_url)
        .header(header::ACCEPT, "application/vnd.rena.sparql-results+bin")
        .header(header::ACCEPT_ENCODING, "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(r_bin_z.status(), 200);
    assert_eq!(
        r_bin_z.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.rena.sparql-results+bin"
    );
    assert_eq!(
        r_bin_z.headers().get(header::CONTENT_ENCODING).unwrap(),
        "zstd"
    );
    let bin_z_plain = decode_zstd(&r_bin_z.bytes().await.unwrap());
    assert_eq!(bin_z_plain, bin_bytes.as_ref());

    // 5. ASK 走 compact / vnd json / RSRB 13 字节
    let r_ask_bin = client
        .get(&ask_url)
        .header(header::ACCEPT, "application/vnd.rena.sparql-results+bin")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ask_bin.status(), 200);
    assert_eq!(
        r_ask_bin.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.rena.sparql-results+bin"
    );
    let ask_bin = r_ask_bin.bytes().await.unwrap();
    assert_eq!(ask_bin.len(), 13);
    assert_eq!(decode_bin(&ask_bin).unwrap(), RsrbDecoded::Ask(true));

    // 6. Accept 真值表：
    // 6a. format=compact;q=0 仅排除紧凑变体，不排除 Pretty
    let r_no_cmp = client
        .get(&q_url)
        .header(
            header::ACCEPT,
            "application/sparql-results+json; format=compact; q=0, */*; q=1",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_no_cmp.status(), 200);
    assert_eq!(
        r_no_cmp.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/sparql-results+json"
    );
    assert!(r_no_cmp
        .bytes()
        .await
        .unwrap()
        .windows(3)
        .any(|w| w == b"\n  "));

    // 6b. 精确低 q 不被 */* 高 q 覆盖（RFC 9110 §12.5.1）
    let r_low_q = client
        .get(&q_url)
        .header(
            header::ACCEPT,
            "application/sparql-results+json; q=0.2, */*; q=1.0",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_low_q.status(), 200);
    assert_eq!(
        r_low_q.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/sparql-results+xml"
    );

    // 6c. 未知 format 参数 → 406
    let r_bad_fmt = client
        .get(&q_url)
        .header(
            header::ACCEPT,
            "application/sparql-results+json; format=weird",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_fmt.status(), 406);

    // 7. plan_cache 命中 + 末行 RDF 1.2 词项在 version=1.1 下发头前返回 406
    let r12_url = format!(
        "{base}/dataset/rdf12/query?query=SELECT%20%3Fs%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D"
    );
    // 先预热 plan_cache（合法 1.2 请求）
    let warm = client
        .get(&r12_url)
        .header(header::ACCEPT, "application/vnd.rena.sparql-results+bin")
        .send()
        .await
        .unwrap();
    assert_eq!(warm.status(), 200);
    // 再两次（含 plan_cache 命中）带 version=1.1 请求 → 必须均返 406
    for _ in 0..2 {
        let rej = client
            .get(&r12_url)
            .header(
                header::ACCEPT,
                "application/vnd.rena.sparql-results+bin; version=1.1",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(
            rej.status(),
            406,
            "last-row RDF 1.2 term with version=1.1 must return 406 even on plan_cache hit"
        );
    }
}
