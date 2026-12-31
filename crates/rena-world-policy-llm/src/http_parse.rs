use httparse::{Response, Status, EMPTY_HEADER};
use rena_world_spi::{SpiError, SpiResult};

pub(crate) const MAX_HEADER_BYTES: usize = 16 * 1024;

pub(crate) fn parse_and_validate_http_response(
    raw: &[u8],
    max_body_bytes: usize,
) -> SpiResult<(u16, Vec<u8>)> {
    let mut headers = [EMPTY_HEADER; 64];
    let mut resp = Response::new(&mut headers);
    let body_offset = match resp.parse(raw) {
        Ok(Status::Complete(offset)) => offset,
        Ok(Status::Partial) => {
            return Err(SpiError::PolicyError(
                "incomplete HTTP response headers".into(),
            ))
        }
        Err(e) => return Err(SpiError::PolicyError(format!("invalid HTTP headers: {e}"))),
    };
    if body_offset > MAX_HEADER_BYTES {
        return Err(SpiError::PolicyError(
            "HTTP headers exceeded 16 KiB limit".into(),
        ));
    }
    let status = resp
        .code
        .ok_or_else(|| SpiError::PolicyError("missing HTTP status code".into()))?;
    if (300..400).contains(&status) {
        return Err(SpiError::PolicyError(format!(
            "HTTP redirect status {status} rejected"
        )));
    }
    let (content_length, chunked) = inspect_framing(resp.headers)?;
    let raw_body = &raw[body_offset..];
    let body = if chunked {
        decode_chunked_bounded(raw_body, max_body_bytes)?
    } else if let Some(cl) = content_length {
        if cl > max_body_bytes {
            return Err(SpiError::PolicyError(
                "declared Content-Length exceeds max_response_bytes".into(),
            ));
        }
        if raw_body.len() < cl {
            return Err(SpiError::PolicyError(
                "truncated HTTP body before Content-Length".into(),
            ));
        }
        raw_body[..cl].to_vec()
    } else {
        if raw_body.len() > max_body_bytes {
            return Err(SpiError::PolicyError(
                "HTTP response body exceeded max_response_bytes".into(),
            ));
        }
        raw_body.to_vec()
    };
    if !(200..300).contains(&status) {
        return Err(SpiError::PolicyError(format!(
            "unexpected HTTP status {status}"
        )));
    }
    Ok((status, body))
}

fn inspect_framing(headers: &[httparse::Header<'_>]) -> SpiResult<(Option<usize>, bool)> {
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for h in headers {
        if h.name.eq_ignore_ascii_case("content-length") {
            let val = std::str::from_utf8(h.value)
                .map_err(|_| SpiError::PolicyError("non-UTF8 Content-Length".into()))?
                .trim();
            let parsed: usize = val
                .parse()
                .map_err(|_| SpiError::PolicyError("invalid Content-Length".into()))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(SpiError::PolicyError(
                        "conflicting Content-Length headers".into(),
                    ));
                }
            }
            content_length = Some(parsed);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            let val = std::str::from_utf8(h.value)
                .map_err(|_| SpiError::PolicyError("non-UTF8 Transfer-Encoding".into()))?;
            if val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    if chunked && content_length.is_some() {
        return Err(SpiError::PolicyError(
            "ambiguous HTTP framing: both chunked and Content-Length".into(),
        ));
    }
    Ok((content_length, chunked))
}

fn decode_chunked_bounded(input: &[u8], max_body_bytes: usize) -> SpiResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let rel_crlf = find_crlf(&input[pos..])
            .ok_or_else(|| SpiError::PolicyError("malformed chunked header".into()))?;
        let line = std::str::from_utf8(&input[pos..pos + rel_crlf])
            .map_err(|_| SpiError::PolicyError("non-UTF8 chunk size".into()))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| SpiError::PolicyError("invalid chunk size hex".into()))?;
        pos += rel_crlf + 2;
        if chunk_len == 0 {
            if pos + 2 <= input.len() && &input[pos..pos + 2] == b"\r\n" {
                return Ok(out);
            }
            return Err(SpiError::PolicyError(
                "incomplete chunked terminator".into(),
            ));
        }
        if out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(SpiError::PolicyError(
                "chunked HTTP body exceeded max_response_bytes".into(),
            ));
        }
        if pos + chunk_len + 2 > input.len() {
            return Err(SpiError::PolicyError("truncated HTTP chunk".into()));
        }
        out.extend_from_slice(&input[pos..pos + chunk_len]);
        pos += chunk_len;
        if &input[pos..pos + 2] != b"\r\n" {
            return Err(SpiError::PolicyError("missing chunk trailing CRLF".into()));
        }
        pos += 2;
    }
}

fn find_crlf(slice: &[u8]) -> Option<usize> {
    slice.windows(2).position(|w| w == b"\r\n")
}
