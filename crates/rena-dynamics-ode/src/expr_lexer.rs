use crate::expr::{MAX_EXPR_LEN, MAX_EXPR_TOKENS};
use rena_world_spi::{SpiError, SpiResult};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    Number(f64, Option<String>),
    Ident(String),
    StringLit(String),
    Dot,
    Comma,
    LParen,
    RParen,
    Plus,
    Minus,
    Star,
    Slash,
    Lt,
    Le,
    Gt,
    Ge,
    EqEq,
    Ne,
}

fn push_token(out: &mut Vec<Token>, tok: Token) -> SpiResult<()> {
    if out.len() >= MAX_EXPR_TOKENS {
        return Err(SpiError::ParseError(format!(
            "expression token count exceeds MAX_EXPR_TOKENS ({MAX_EXPR_TOKENS})"
        )));
    }
    out.push(tok);
    Ok(())
}

pub(crate) fn tokenize(src: &str) -> SpiResult<Vec<Token>> {
    if src.len() > MAX_EXPR_LEN {
        return Err(SpiError::ParseError(format!(
            "expression length {} exceeds MAX_EXPR_LEN ({MAX_EXPR_LEN})",
            src.len()
        )));
    }
    let bytes = src.as_bytes();
    let (mut i, mut out) = (0usize, Vec::new());
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let simple = match b {
            b'.' if !bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => Some(Token::Dot),
            b',' => Some(Token::Comma),
            b'(' => Some(Token::LParen),
            b')' => Some(Token::RParen),
            b'+' => Some(Token::Plus),
            b'-' => Some(Token::Minus),
            b'*' => Some(Token::Star),
            b'/' => Some(Token::Slash),
            _ => None,
        };
        if let Some(tok) = simple {
            push_token(&mut out, tok)?;
            i += 1;
            continue;
        }
        match b {
            b'<' if bytes.get(i + 1) == Some(&b'=') => {
                push_token(&mut out, Token::Le)?;
                i += 2;
            }
            b'<' => {
                push_token(&mut out, Token::Lt)?;
                i += 1;
            }
            b'>' if bytes.get(i + 1) == Some(&b'=') => {
                push_token(&mut out, Token::Ge)?;
                i += 2;
            }
            b'>' => {
                push_token(&mut out, Token::Gt)?;
                i += 1;
            }
            b'=' if bytes.get(i + 1) == Some(&b'=') => {
                push_token(&mut out, Token::EqEq)?;
                i += 2;
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                push_token(&mut out, Token::Ne)?;
                i += 2;
            }
            b'"' => {
                i += 1;
                let mut lit = String::new();
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    lit.push(bytes[i] as char);
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(SpiError::ParseError("unclosed string literal '\"'".into()));
                }
                i += 1;
                push_token(&mut out, Token::StringLit(lit))?;
            }
            b'0'..=b'9' | b'.' => {
                let (tok, next_i) = parse_number_token(src, bytes, i)?;
                push_token(&mut out, tok)?;
                i = next_i;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                push_token(&mut out, Token::Ident(src[start..i].to_string()))?;
            }
            other => {
                return Err(SpiError::ParseError(format!(
                    "unexpected character '{}' in '{src}'",
                    other as char
                )));
            }
        }
    }
    Ok(out)
}

fn parse_number_token(src: &str, bytes: &[u8], mut i: usize) -> SpiResult<(Token, usize)> {
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let save = i;
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_digits = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_digits {
            i = save;
        }
    }
    let num_str = &src[start..i];
    let val: f64 = num_str
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid number literal '{num_str}'")))?;
    if !val.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "non-finite numeric literal '{num_str}'"
        )));
    }
    let unit = if i < bytes.len() && bytes[i] == b'[' {
        i += 1;
        let u_start = i;
        while i < bytes.len() && bytes[i] != b']' {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(SpiError::ParseError("unclosed unit bracket '['".into()));
        }
        let u_str = src[u_start..i].trim().to_string();
        i += 1;
        Some(u_str)
    } else {
        None
    };
    Ok((Token::Number(val, unit), i))
}
