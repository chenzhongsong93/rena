//! SPARQL Protocol query parameters: one decoder for all three transports.
//! Dataset parameters override both FROM collections, including the omitted side.
use axum::http::StatusCode;
use rena_sparql::ast::DatasetClause;
use rena_sparql::parser::SparqlVersionProfile;
use std::collections::HashSet;

type Error = (StatusCode, String);

#[derive(Default)]
pub(crate) struct QueryOptions {
    pub explain: bool,
    pub analyze: bool,
    pub version: Option<u64>,
    pub ct_version: Option<SparqlVersionProfile>,
    pub dataset: Option<DatasetClause>,
}

pub(crate) struct QueryRequest {
    pub query: String,
    pub options: QueryOptions,
}

/// 判断原始 query 字符串中是否显式携带 `query` 参数（区分无参 SD 请求与空 `?query=`）
pub(crate) fn has_query_param(raw: Option<&str>) -> bool {
    raw.unwrap_or("")
        .split('&')
        .filter(|field| !field.is_empty())
        .any(|field| {
            let key = field.split_once('=').map_or(field, |(k, _)| k);
            key == "query" || decode(key).as_deref() == Ok("query")
        })
}

fn bad(message: impl Into<String>) -> Error {
    (StatusCode::BAD_REQUEST, message.into())
}

/// `body=None`: GET; `form=true`: form POST; otherwise raw query POST.
/// URL and form fields share a parameter bag. Singleton ambiguity is rejected;
/// repeated graph parameters are retained as a graph set.
pub(crate) fn parse(
    raw: Option<&str>,
    body: Option<&str>,
    form: bool,
) -> Result<QueryRequest, Error> {
    let mut fields = decode_fields(raw.unwrap_or(""))?;
    if form {
        fields.extend(decode_fields(body.unwrap_or(""))?);
    }
    let query_param = singleton(&fields, "query")?;
    let query = if let Some(body) = body.filter(|_| !form) {
        if query_param.is_some() {
            return Err(bad("query parameter conflicts with raw SPARQL query body"));
        }
        body.to_string()
    } else {
        query_param
            .ok_or_else(|| bad("missing query parameter"))?
            .to_string()
    };
    let mut dataset = DatasetClause::default();
    let mut seen_default = HashSet::new();
    let mut seen_named = HashSet::new();
    let mut explicit = false;
    for (key, iri) in &fields {
        let (target, seen) = match key.as_str() {
            "default-graph-uri" => (&mut dataset.default, &mut seen_default),
            "named-graph-uri" => (&mut dataset.named, &mut seen_named),
            _ => continue,
        };
        explicit = true;
        oxiri::Iri::parse(iri.as_str())
            .map_err(|_| bad(format!("{key} must be a valid absolute IRI")))?;
        if seen.insert(iri.as_str()) {
            target.push(iri.clone());
        }
    }
    let version = singleton(&fields, "version")?
        .map(crate::routes::parse_version_param)
        .transpose()?;
    Ok(QueryRequest {
        query,
        options: QueryOptions {
            explain: matches!(singleton(&fields, "explain")?, Some("true" | "1")),
            analyze: matches!(singleton(&fields, "analyze")?, Some("true" | "1")),
            version,
            ct_version: None,
            // A valid graph parameter always supplies at least one nonempty IRI;
            // the executor therefore recognizes named-only/default-only datasets.
            dataset: explicit.then_some(dataset),
        },
    })
}

#[derive(Default)]
pub(crate) struct UpdateProtocolParams {
    pub update: Option<String>,
    pub using_graph_uri: Vec<String>,
    pub using_named_graph_uri: Vec<String>,
    pub has_version_param: bool,
}

/// 解析 SPARQL 1.2 Update 请求参数（URL query 与可选 form 表单共用参数包）：
/// 提取 `using-graph-uri` / `using-named-graph-uri`（允许多值、保序去重、校验绝对 IRI），
/// 并提取更新正文与保留 `version` 参数拒绝探针。
pub(crate) fn parse_update_params(
    raw: Option<&str>,
    body: &str,
    form: bool,
) -> Result<UpdateProtocolParams, Error> {
    let mut fields = decode_fields(raw.unwrap_or(""))?;
    let has_version_param = fields.iter().any(|(k, _)| k == "version");
    if form {
        fields.extend(decode_fields(body)?);
    }
    let update = if form {
        singleton(&fields, "update")?.map(str::to_string)
    } else {
        Some(body.to_string())
    };
    let mut using_graph_uri = Vec::new();
    let mut using_named_graph_uri = Vec::new();
    let mut seen_default = HashSet::new();
    let mut seen_named = HashSet::new();
    for (key, iri) in &fields {
        let (target, seen) = match key.as_str() {
            "using-graph-uri" => (&mut using_graph_uri, &mut seen_default),
            "using-named-graph-uri" => (&mut using_named_graph_uri, &mut seen_named),
            _ => continue,
        };
        oxiri::Iri::parse(iri.as_str())
            .map_err(|_| bad(format!("{key} must be a valid absolute IRI")))?;
        if seen.insert(iri.as_str()) {
            target.push(iri.clone());
        }
    }
    Ok(UpdateProtocolParams {
        update,
        using_graph_uri,
        using_named_graph_uri,
        has_version_param,
    })
}

fn singleton<'a>(fields: &'a [(String, String)], name: &str) -> Result<Option<&'a str>, Error> {
    let mut matches = fields.iter().filter(|(key, _)| key == name);
    let value = matches.next().map(|(_, value)| value.as_str());
    if matches.next().is_some() {
        return Err(bad(format!("duplicate {name} parameter")));
    }
    Ok(value)
}

fn decode_fields(raw: &str) -> Result<Vec<(String, String)>, Error> {
    raw.split('&')
        .filter(|field| !field.is_empty())
        .map(|field| {
            let (key, value) = field.split_once('=').unwrap_or((field, ""));
            Ok((decode(key)?, decode(value)?))
        })
        .collect()
}

/// SPARQL Protocol percent-encoded URL/form parameters use HTML form encoding.
/// Reject malformed escapes and UTF-8 instead of silently repairing the scope.
fn decode(raw: &str) -> Result<String, Error> {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut input = raw.as_bytes().iter().copied();
    while let Some(byte) = input.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let mut hex = || input.next().and_then(|c| (c as char).to_digit(16));
                let high =
                    hex().ok_or_else(|| bad("invalid percent encoding in query parameters"))?;
                let low =
                    hex().ok_or_else(|| bad("invalid percent encoding in query parameters"))?;
                bytes.push((high * 16 + low) as u8);
            }
            _ => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).map_err(|_| bad("query parameters must be valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Covers design §3: exact decoding and no scope repair on malformed input.
    #[test]
    fn decoding_is_strict_and_singletons_are_unambiguous() {
        assert_eq!(decode("urn%3Atest%3AA%2BB").unwrap(), "urn:test:A+B");
        assert_eq!(decode("SELECT+%3Fv").unwrap(), "SELECT ?v");
        for bad in ["%", "%G0", "%FF", "%C0%AF"] {
            assert!(decode(bad).is_err());
        }
        assert!(parse(Some("query=ASK%7B%7D&query=ASK%7B%7D"), None, false).is_err());
        assert!(parse(Some("query=ASK%7B%7D"), Some("ASK{}"), false).is_err());
        assert!(parse(Some("version=1"), Some("query=ASK%7B%7D&version=2"), true).is_err());
    }

    // Review P2: graph identities are sets while preserving first-seen order;
    // separate sets keep the same IRI reachable in both dataset positions.
    #[test]
    fn large_repeated_graph_parameters_preserve_both_sets_and_order() {
        let mut raw = String::from("query=ASK%7B%7D");
        for n in 0..4096 {
            for key in ["default-graph-uri", "named-graph-uri"] {
                raw.push_str(&format!("&{key}=urn%3Ap%3A{n}&{key}=urn%3Ap%3A{n}"));
            }
        }
        let request = parse(Some(&raw), None, false).unwrap();
        let dataset = request.options.dataset.unwrap();
        let expected: Vec<_> = (0..4096).map(|n| format!("urn:p:{n}")).collect();
        assert_eq!(dataset.default, expected);
        assert_eq!(dataset.named, expected);
    }
}
