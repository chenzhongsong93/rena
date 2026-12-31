//! SERVICE 联邦 HTTP 执行器（批 CE Wave 3 收口，P3 #4；ADR-CE2）——
//! rena-sparql 零网络红线保持，本模块是装配层的生产 `ServiceExecutor` 实现：
//! reqwest blocking + std 线程垫片（批 AR provider_http 先例——blocking
//! client 在 tokio 上下文 panic，垫片线程消调用方上下文耦合）。
//!
//! 安全面（SSRF 守卫，军规 E 人审件）：
//! - 端点白名单 `--service-allowed-hosts`（缺省 = loopback only，与
//!   --mcp-allowed-hosts 先例同口径；docker/k8s 部署须显式配置）；
//! - 超时 10s / 结果行上限 100k（资源护栏——远端大结果不撑爆本机）；
//! - 只发 `application/sparql-results+json` 消费（SELECT/ASK 面——
//!   CONSTRUCT/DESCRIBE 图结果形态经 JSON 绑定列不支持，fail-closed）。

use rena_sparql::error::ExprError;
use rena_sparql::exec::service::ServiceExecutor;
use rena_sparql::exec::Bindings;
use std::time::Duration;

/// 端点白名单（host 粒度；空 = loopback only）
#[derive(Debug, Clone, Default)]
pub struct ServiceAllowedHosts(pub Vec<String>);

impl ServiceAllowedHosts {
    pub fn allows(&self, endpoint: &str) -> bool {
        let host = endpoint
            .split("://")
            .nth(1)
            .unwrap_or(endpoint)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("");
        let host = host.to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        if self.0.is_empty() {
            return matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]");
        }
        self.0.iter().any(|h| h.eq_ignore_ascii_case(&host))
    }
}

/// 生产 ServiceExecutor（白名单 + 超时 + 行上限 + blocking 垫片）
pub struct HttpServiceExecutor {
    allowed: ServiceAllowedHosts,
    timeout: Duration,
    max_rows: usize,
}

impl HttpServiceExecutor {
    pub fn new(allowed: ServiceAllowedHosts) -> Self {
        Self {
            allowed,
            timeout: Duration::from_secs(10),
            max_rows: 100_000,
        }
    }

    /// 测试面：超时/行上限覆盖
    pub fn with_limits(mut self, timeout: Duration, max_rows: usize) -> Self {
        self.timeout = timeout;
        self.max_rows = max_rows;
        self
    }
}

/// blocking 垫片（provider_http.rs run_blocking 同型——线程 panic → Err
/// 不跨线程传播）
fn run_blocking_http<T, F>(f: F) -> Result<T, ExprError>
where
    F: FnOnce() -> Result<T, ExprError> + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name("rena-service".to_string())
        .spawn(f)
        .map_err(|e| ExprError::Value(format!("SERVICE 工作线程启动失败：{e}")))?
        .join()
        .unwrap_or_else(|_| Err(ExprError::Value("SERVICE 工作线程 panic".to_string())))
}

impl ServiceExecutor for HttpServiceExecutor {
    fn execute(&self, endpoint: &str, query: &str) -> Result<Vec<Bindings>, ExprError> {
        if !self.allowed.allows(endpoint) {
            return Err(ExprError::Value(format!(
                "SERVICE 端点 host 不在白名单（SSRF 守卫 fail-closed）: {endpoint}"
            )));
        }
        let url = endpoint.to_string();
        let q = query.to_string();
        let timeout = self.timeout;
        let max_rows = self.max_rows;
        run_blocking_http(move || {
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(timeout)
                .build()
                .map_err(|e| ExprError::Value(format!("SERVICE client 构造失败：{e}")))?;
            let resp = client
                .get(&url)
                .query(&[("query", q.as_str())])
                .header(reqwest::header::ACCEPT, "application/sparql-results+json")
                .send()
                .map_err(|e| ExprError::Value(format!("SERVICE 远端不可达/失败：{e}")))?;
            let status = resp.status();
            let body = resp
                .text()
                .map_err(|e| ExprError::Value(format!("SERVICE 响应读取失败：{e}")))?;
            if !status.is_success() {
                return Err(ExprError::Value(format!("SERVICE 远端 HTTP {status}")));
            }
            parse_sparql_json(&body, max_rows)
        })
    }
}

fn parse_sparql_json_term(cell: &serde_json::Value) -> Result<rena_rdf::term::Term, ExprError> {
    use rena_rdf::term::{BaseDir, Literal, NamedNode, Term, RDF_DIR_LANG_STRING, XSD_STRING};
    use rena_rdf::triple_term::TripleTerm;
    use std::sync::Arc;

    let obj = cell
        .as_object()
        .ok_or_else(|| ExprError::Value("SERVICE 结果 term 非 JSON 对象".into()))?;
    let ty = obj
        .get("type")
        .and_then(|t| t.as_str())
        .ok_or_else(|| ExprError::Value("SERVICE 结果 term 缺字符串 type 字段".into()))?;
    match ty {
        "uri" => {
            let val = obj
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ExprError::Value("SERVICE uri term 缺字符串 value".into()))?;
            Ok(Term::NamedNode(NamedNode::new(val.to_string())))
        }
        "bnode" => {
            let val = obj
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ExprError::Value("SERVICE bnode term 缺字符串 value".into()))?;
            Ok(Term::BlankNode(val.to_string()))
        }
        "literal" | "typed-literal" => {
            let val = obj
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ExprError::Value("SERVICE literal term 缺字符串 value".into()))?;
            let lang = match obj.get("xml:lang") {
                None => None,
                Some(v) => Some(
                    v.as_str()
                        .ok_or_else(|| {
                            ExprError::Value("SERVICE literal xml:lang 必须为字符串".into())
                        })?
                        .to_string(),
                ),
            };
            let dir = match obj.get("its:dir") {
                None => None,
                Some(v) => {
                    let s = v.as_str().ok_or_else(|| {
                        ExprError::Value("SERVICE literal its:dir 必须为字符串".into())
                    })?;
                    match s {
                        "ltr" => Some(BaseDir::Ltr),
                        "rtl" => Some(BaseDir::Rtl),
                        _ => {
                            return Err(ExprError::Value(format!(
                                "SERVICE literal 非法 its:dir 值: {s:?}"
                            )))
                        }
                    }
                }
            };
            if dir.is_some() && lang.as_deref().is_none_or(str::is_empty) {
                return Err(ExprError::Value(
                    "SERVICE literal 含 its:dir 时必须附带非空 xml:lang".into(),
                ));
            }
            let datatype = match obj.get("datatype") {
                None => None,
                Some(v) => {
                    let s = v.as_str().ok_or_else(|| {
                        ExprError::Value("SERVICE literal datatype 必须为字符串".into())
                    })?;
                    // RDF 1.2 canonical 内部模型：lang / dir 置位时不附冗余 rdf:langString/dirLangString/xsd:string
                    if s == XSD_STRING || (lang.is_some() && s == RDF_DIR_LANG_STRING) {
                        None
                    } else {
                        Some(NamedNode::new(s.to_string()))
                    }
                }
            };
            Ok(Term::Literal(Literal {
                lexical: val.to_string(),
                datatype,
                lang,
                dir,
            }))
        }
        "triple" => {
            let inner = obj
                .get("value")
                .and_then(|v| v.as_object())
                .ok_or_else(|| ExprError::Value("SERVICE triple term 缺对象型 value".into()))?;
            let subj_val = inner
                .get("subject")
                .ok_or_else(|| ExprError::Value("SERVICE triple term 缺 subject".into()))?;
            let pred_val = inner
                .get("predicate")
                .ok_or_else(|| ExprError::Value("SERVICE triple term 缺 predicate".into()))?;
            let obj_val = inner
                .get("object")
                .ok_or_else(|| ExprError::Value("SERVICE triple term 缺 object".into()))?;
            let s = parse_sparql_json_term(subj_val)?;
            if matches!(s, Term::Literal(_)) {
                return Err(ExprError::Value(
                    "SERVICE triple term subject 不能为字面量".into(),
                ));
            }
            let p = match parse_sparql_json_term(pred_val)? {
                Term::NamedNode(nn) => nn,
                _ => {
                    return Err(ExprError::Value(
                        "SERVICE triple term predicate 必须为 uri".into(),
                    ))
                }
            };
            let o = parse_sparql_json_term(obj_val)?;
            Ok(Term::Triple(Arc::new(TripleTerm::new(s, p, o))))
        }
        other => Err(ExprError::Value(format!(
            "SERVICE 结果未知 term type: {other:?}"
        ))),
    }
}

/// sparql-results+json → Bindings（完整支持 RDF 1.2 uri/bnode/literal(含 its:dir)/triple 递归解码，
/// 非法形态 fail-closed 报错不静默吞错）
fn parse_sparql_json(body: &str, max_rows: usize) -> Result<Vec<Bindings>, ExprError> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| ExprError::Value(format!("结果 JSON 非法：{e}")))?;
    let Some(rows) = v.pointer("/results/bindings").and_then(|b| b.as_array()) else {
        return Err(ExprError::Value("结果缺 results.bindings".into()));
    };
    let mut out = Vec::new();
    for row in rows.iter().take(max_rows) {
        let Some(obj) = row.as_object() else {
            return Err(ExprError::Value(
                "SERVICE 结果 bindings 元素非 JSON 对象".into(),
            ));
        };
        let mut b = Bindings::new();
        for (k, cell) in obj {
            b.insert(k.clone(), parse_sparql_json_term(cell)?);
        }
        out.push(b);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::term::{BaseDir, Term};

    #[test]
    fn parse_sparql_json_decodes_triple_and_dir_and_rejects_malformed() {
        let json = r#"{
            "head": { "vars": ["t", "l"] },
            "results": {
                "bindings": [{
                    "t": {
                        "type": "triple",
                        "value": {
                            "subject": { "type": "uri", "value": "http://ex/s" },
                            "predicate": { "type": "uri", "value": "http://ex/p" },
                            "object": {
                                "type": "triple",
                                "value": {
                                    "subject": { "type": "bnode", "value": "b1" },
                                    "predicate": { "type": "uri", "value": "http://ex/q" },
                                    "object": { "type": "literal", "value": "مرحبا", "xml:lang": "ar", "its:dir": "rtl" }
                                }
                            }
                        }
                    },
                    "l": { "type": "literal", "value": "hello", "xml:lang": "en", "its:dir": "ltr" }
                }]
            }
        }"#;
        let rows = parse_sparql_json(json, 100).unwrap();
        assert_eq!(rows.len(), 1);
        match rows[0].get("l").unwrap() {
            Term::Literal(lit) => {
                assert_eq!(lit.lexical, "hello");
                assert_eq!(lit.lang.as_deref(), Some("en"));
                assert_eq!(lit.dir, Some(BaseDir::Ltr));
            }
            other => panic!("expected literal, got {other:?}"),
        }
        match rows[0].get("t").unwrap() {
            Term::Triple(outer) => match outer.o() {
                Term::Triple(inner) => match inner.o() {
                    Term::Literal(lit) => assert_eq!(lit.dir, Some(BaseDir::Rtl)),
                    other => panic!("expected inner dir literal, got {other:?}"),
                },
                other => panic!("expected inner triple, got {other:?}"),
            },
            other => panic!("expected outer triple, got {other:?}"),
        }

        // 非法 triple / 非法 its:dir / 未知 type 一律 fail-closed 报错
        for bad in [
            r#"{"results":{"bindings":[{"t":{"type":"triple","value":"bad"}}]}}"#,
            r#"{"results":{"bindings":[{"t":{"type":"triple","value":{"subject":{"type":"uri","value":"http://ex/s"},"predicate":{"type":"bnode","value":"b"},"object":{"type":"uri","value":"http://ex/o"}}}}]}}"#,
            r#"{"results":{"bindings":[{"l":{"type":"literal","value":"x","xml:lang":"en","its:dir":"auto"}}]}}"#,
            r#"{"results":{"bindings":[{"l":{"type":"literal","value":"x","its:dir":"ltr"}}]}}"#,
            r#"{"results":{"bindings":[{"x":{"type":"unknown","value":"v"}}]}}"#,
        ] {
            assert!(
                parse_sparql_json(bad, 100).is_err(),
                "expected err for {bad}"
            );
        }
    }
}
