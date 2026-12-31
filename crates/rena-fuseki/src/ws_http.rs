//! 批 BX（ADR-BX2）：WebSocket streaming——单跳邻域低延迟路径。
//!
//! 设计圣经：`specs/2026-09-03-batchbx-mcp-streaming-design/spec.md`
//! §2 + 深查 03 §10.3（streaming 帧协议）。
//!
//! ## 端点
//!
//! `GET /dataset/{ds}/agent/stream`——`WebSocketUpgrade` → `on_upgrade`
//! （每连接独立 task；无订阅推送 = v1 无后台任务）。auth/ACL：WS upgrade
//! 请求经既有中间件层（GET → Read 档，auth.rs classify_agent_sub）。
//!
//! ## 帧协议（深查 03 §10.3 原文形态，大端）
//!
//! ```text
//! [magic: u16 = 0x524E]['R''N'][type: u8][txid: u64][payload_len: u32][payload: JSON]
//! ```
//!
//! | type | 名称 | payload | 方向 |
//! |---|---|---|---|
//! | 0x01 | Request | `{"op":"neighborhood","seed":"IRI","depth?":u8≤3,"limit?":≤10000}` 或 `{"op":"ping"}` | C→S |
//! | 0x02 | Response | neighborhood = `{nodes:[], edges:[[s,p,o]], truncated}`（Term = N-Triples 词法——批 BW context 端点同源 term_to_nt）；ping = `{pong:true, serverTimeMs}` | S→C |
//! | 0x03 | Error | `{code, message}` | S→C |
//! | 0x04 | Notification | 预留（订阅推送 v3） | S→C |
//!
//! - 文本帧 → Error `{code:"protocol", message:"binary frames only"}` 后
//!   close（1003）；坏 magic / 截断帧 / 非法 type → Error + close(1003)；
//! - **payload 级错误不 close**（可续请求）：depth/limit 超界、JSON 坏、
//!   未知 op、seed 非法——Error 帧（txid 原样回）后继续服务；
//! - 邻域执行：`ds.default_graph()` **最新视图** BFS（无会话语义——v1 不绑
//!   快照；BFS 本体 = rena-oag `neighborhood_bfs` 单源，与批 BW context
//!   端点同一函数，行为锁 INT-224）；
//! - 延迟验收口径（诚实）：「单跳邻域 <10ms」= 本机 loopback、warm 连接
//!   （已 upgrade）、服务端处理 p50——不含建连与 upgrade；e2e 断言宽松上限
//!   <50ms（INT-225），真值 println 报告。
//!
//! ## 不做（spec 登记）
//!
//! 订阅推送/增量物化视图（type 0x04 预留）、快照钉扎（WS 无会话语义）、
//! gRPC（协议定版在册 batchAU）。

use crate::state::AppState;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use rena_oag::memory::neighborhood_bfs;
use rena_rdf::term::NamedNode;
use rena_storage::Dataset;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 帧魔数 `"RN"`（rena——深查 03 §10.3 原文形态）
const FRAME_MAGIC: u16 = 0x524E;
/// 帧类型：C→S 请求
const FRAME_TYPE_REQUEST: u8 = 0x01;
/// 帧类型：S→C 响应
const FRAME_TYPE_RESPONSE: u8 = 0x02;
/// 帧类型：S→C 错误
const FRAME_TYPE_ERROR: u8 = 0x03;
/// 帧头字节数（magic 2 + type 1 + txid 8 + len 4）
const FRAME_HEADER_LEN: usize = 15;

/// GET /dataset/{ds}/agent/stream——WS upgrade（升级前置 dataset 存在性
/// 判定：404 先于 101）
pub async fn agent_stream<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    ws: WebSocketUpgrade,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    Ok(ws.on_upgrade(move |socket| handle_socket(dataset, socket)))
}

/// close(1003) 帧（协议级错误关闭——unsupported data 语义）
fn close_protocol() -> Message {
    Message::Close(Some(CloseFrame {
        code: 1003,
        reason: "protocol".into(),
    }))
}

/// 每连接独立 task：帧循环（请求同步执行——BFS 有界毫秒级，spec §2 裁决）
async fn handle_socket<D>(dataset: Arc<D>, mut socket: WebSocket)
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            Message::Binary(data) => {
                let (frame_type, txid, payload) = match decode_frame(&data) {
                    Ok(x) => x,
                    Err(e) => {
                        // 帧级协议错误（坏 magic/截断/非法 type）→ Error + close(1003)
                        let _ = send_error(&mut socket, 0, "protocol", &e).await;
                        let _ = socket.send(close_protocol()).await;
                        return;
                    }
                };
                if frame_type != FRAME_TYPE_REQUEST {
                    let _ = send_error(
                        &mut socket,
                        txid,
                        "protocol",
                        &format!("帧 type 0x{frame_type:02X} 非请求帧（服务端只接受 0x01）"),
                    )
                    .await;
                    let _ = socket.send(close_protocol()).await;
                    return;
                }
                // payload 级处理（错误不 close——可续请求）
                match handle_op(dataset.as_ref(), payload).await {
                    Ok(resp_payload) => {
                        let payload_bytes = serde_json::to_vec(&resp_payload).unwrap_or_default();
                        let frame = encode_frame(FRAME_TYPE_RESPONSE, txid, &payload_bytes);
                        if socket.send(Message::Binary(frame.into())).await.is_err() {
                            return;
                        }
                    }
                    Err((code, message)) => {
                        if send_error(&mut socket, txid, &code, &message)
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
            Message::Text(_) => {
                // 文本帧 → Error 后 close(1003)——spec §2 钉版
                let _ = send_error(&mut socket, 0, "protocol", "binary frames only").await;
                let _ = socket.send(close_protocol()).await;
                return;
            }
            Message::Ping(p) => {
                // 协议保活（tungstenite 自动应答外的显式回包——双保险零语义差）
                if socket.send(Message::Pong(p)).await.is_err() {
                    return;
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => return,
        }
    }
}

/// 单 op 处理：payload JSON → Response payload JSON（Err = (code, message)
/// ——Error 帧不 close）
async fn handle_op<D>(dataset: &D, payload: &[u8]) -> Result<Value, (String, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let v: Value = serde_json::from_slice(payload).map_err(|e| {
        (
            "bad_payload".to_string(),
            format!("payload JSON 解析失败: {e}"),
        )
    })?;
    match v.get("op").and_then(|o| o.as_str()) {
        Some("ping") => Ok(json!({
            "pong": true,
            "serverTimeMs": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        })),
        Some("neighborhood") => {
            // 参数面（缺省 depth=1 / limit=1000——批 BW context 端点同口径；
            // 超界 = payload 级错误不 close）
            let seed_s = v
                .get("seed")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ("invalid_params".to_string(), "缺 seed 字段（IRI）".into()))?;
            if !crate::gsp::is_absolute_iri(seed_s) {
                return Err((
                    "invalid_params".to_string(),
                    format!("seed 非绝对 IRI: {seed_s}"),
                ));
            }
            let depth: u8 = match v.get("depth") {
                None | Some(Value::Null) => 1,
                Some(d) => d
                    .as_u64()
                    .and_then(|d| u8::try_from(d).ok())
                    .ok_or_else(|| {
                        (
                            "invalid_params".to_string(),
                            "depth 须为整数（0..=3）".into(),
                        )
                    })?,
            };
            if depth > 3 {
                return Err((
                    "invalid_params".to_string(),
                    "depth must be <= 3".to_string(),
                ));
            }
            let limit: usize = match v.get("limit") {
                None | Some(Value::Null) => 1000,
                Some(l) => l
                    .as_u64()
                    .and_then(|l| usize::try_from(l).ok())
                    .ok_or_else(|| {
                        (
                            "invalid_params".to_string(),
                            "limit 须为整数（1..=10000）".into(),
                        )
                    })?,
            };
            if !(1..=10_000).contains(&limit) {
                return Err((
                    "invalid_params".to_string(),
                    "limit must be in 1..=10000".to_string(),
                ));
            }
            let seed = NamedNode::new(seed_s);
            // 最新视图 BFS（neighborhood_bfs 单源——批 BW context 同函数）。
            // WebSocket upgrade 时已 clone dataset Arc，连接存续期间无需注册表锁。
            let g = dataset
                .default_graph()
                .map_err(|e| ("internal".to_string(), format!("默认图读视图获取失败: {e}")))?;
            let result = neighborhood_bfs(&g, &seed, depth, limit)
                .map_err(|e| ("invalid_params".to_string(), e))?;
            // Term 呈现与 HTTP context 端点同源（term_to_nt 单源——INT-224
            // 逐字段相等锁的呈现面）
            let nodes: Vec<String> = result
                .nodes
                .iter()
                .map(crate::agent_http::term_to_nt)
                .collect();
            let edges: Vec<Value> = result
                .edges
                .iter()
                .map(|(s, p, o)| {
                    json!([
                        crate::agent_http::term_to_nt(s),
                        crate::agent_http::term_to_nt(p),
                        crate::agent_http::term_to_nt(o),
                    ])
                })
                .collect();
            Ok(json!({
                "nodes": nodes,
                "edges": edges,
                "truncated": result.truncated,
            }))
        }
        Some(other) => Err((
            "unknown_op".to_string(),
            format!("未知 op: {other}（合法值 ping|neighborhood）"),
        )),
        None => Err(("bad_payload".to_string(), "payload 缺 op 字段".into())),
    }
}

/// Error 帧发送（code/message + txid 原样回）
async fn send_error(
    socket: &mut WebSocket,
    txid: u64,
    code: &str,
    message: &str,
) -> Result<(), axum::Error> {
    let payload = json!({ "code": code, "message": message });
    let frame = encode_frame(FRAME_TYPE_ERROR, txid, payload.to_string().as_bytes());
    socket.send(Message::Binary(frame.into())).await
}

/// 帧编码（大端：magic u16 + type u8 + txid u64 + len u32 + payload）
fn encode_frame(frame_type: u8, txid: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&FRAME_MAGIC.to_be_bytes());
    out.push(frame_type);
    out.extend_from_slice(&txid.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// 帧解码（帧级校验：长度 ≥ 头 / magic / len 与实际 payload 一致——
/// Err = 协议级，调用方 Error + close(1003)）
fn decode_frame(data: &[u8]) -> Result<(u8, u64, &[u8]), String> {
    if data.len() < FRAME_HEADER_LEN {
        return Err(format!(
            "帧截断（{} 字节 < 头 {} 字节）",
            data.len(),
            FRAME_HEADER_LEN
        ));
    }
    let magic = u16::from_be_bytes([data[0], data[1]]);
    if magic != FRAME_MAGIC {
        return Err(format!(
            "帧 magic 非法（期望 0x{FRAME_MAGIC:04X}，实得 0x{magic:04X}）"
        ));
    }
    let frame_type = data[2];
    let txid = u64::from_be_bytes([
        data[3], data[4], data[5], data[6], data[7], data[8], data[9], data[10],
    ]);
    let len = u32::from_be_bytes([data[11], data[12], data[13], data[14]]) as usize;
    let payload = &data[FRAME_HEADER_LEN..];
    if payload.len() != len {
        return Err(format!(
            "帧长度不符（len 声明 {len}，实际 payload {} 字节）",
            payload.len()
        ));
    }
    Ok((frame_type, txid, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 帧编解码 roundtrip + 坏帧面（magic/截断/长度不符）
    #[test]
    fn frame_codec_roundtrip_and_bad_frames() {
        let payload = br#"{"op":"ping"}"#;
        let frame = encode_frame(FRAME_TYPE_REQUEST, 42, payload);
        let (t, txid, p) = decode_frame(&frame).expect("解码成功");
        assert_eq!(t, FRAME_TYPE_REQUEST);
        assert_eq!(txid, 42);
        assert_eq!(p, payload);
        // 截断
        assert!(decode_frame(&frame[..10]).is_err());
        // 坏 magic
        let mut bad = frame.clone();
        bad[0] = 0x00;
        assert!(decode_frame(&bad).is_err());
        // 长度不符（多带一字节）
        let mut over = frame.clone();
        over.push(0);
        assert!(decode_frame(&over).is_err());
    }
}
