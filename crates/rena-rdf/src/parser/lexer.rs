//! Turtle 系共享词法器（RDF 1.1 Turtle 全规格 token 流；TriG/Turtle-star 直接消费）
//!
//! 与 `line.rs` 分工：line.rs 服务 N-Triples/N-Quads 行式严格语法；
//! 本词法器服务 Turtle 多行语法（注释/长短字符串/IRI/前缀名/数字/集合与图块括号）。
//! 转义与 IRI 字符集规则与 line.rs 保持同一语义（两处的 \\u/\\U、字符串转义表、
//! IRI 禁用字符表逐条对齐），但因迭代单位不同（token 流 vs 行内游标）不强行共码。

use crate::error::RdfError;

/// Turtle 系 token（`<<`/`>>`/`{}`/GRAPH 一次到位，T3 TriG 与 T7 Turtle-star 直接消费）
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    IriRef(String),
    /// 已在词法层结合已知 `@prefix`/`PREFIX` 表直展的完整 IRI（免分配临时 prefix/local）
    ExpandedIri(String),
    /// `ex:` 或空前缀 `:`（无本地名）
    PNameNs(String),
    /// (prefix, local)，本地名已解码 PN_LOCAL 转义
    PNameLn(String, String),
    /// `_:label` 空白节点
    BNode(String),
    Str {
        lex: String,
        lang: Option<String>,
        dt: Option<Box<Tok>>,
        /// 长串形态（'''/"""三引号）——RDF 1.2 VERSION 子句只收短串（version-bad-02/03/05/06）
        long: bool,
    },
    Int(String),
    Dec(String),
    Dbl(String),
    Bool(bool),
    A,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Semicolon,
    Comma,
    Dot,
    DCaret,
    /// `<<` `>>`（Turtle-star，T7；RDF 1.2 复用承载 reifiedTriple/tripleTerm 括号对）
    LtLt,
    GtGt,
    /// `{|` / `|}` annotation 块界（RDF 1.2，批 P）
    AnnStart,
    AnnEnd,
    /// `~` reifier 简写（RDF 1.2，批 P）
    Tilde,
    /// `VERSION`/`version`（RDF 1.2 SPARQL 风格版本指令，无尾点）
    VersionKw,
    /// `@version`（RDF 1.2 @ 风格版本指令，有尾点）
    AtVersion,
    /// `{` `}` GRAPH（TriG，T3）
    LBrace,
    RBrace,
    GraphKw,
    AtPrefix,
    AtBase,
    PrefixKw,
    BaseKw,
    Eof,
}

pub struct Lexer<'a> {
    s: &'a str,
    i: usize,
    pub line: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(s: &'a str) -> Self {
        Self { s, i: 0, line: 1 }
    }

    fn err(&self, kind: impl Into<String>) -> RdfError {
        RdfError::Parse {
            line: self.line,
            col: self.i,
            kind: kind.into(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    fn peek2(&self) -> Option<char> {
        self.s[self.i..].chars().nth(1)
    }

    fn peek3(&self) -> Option<char> {
        self.s[self.i..].chars().nth(2)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.i += c.len_utf8();
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn skip_ws_comments(&mut self) {
        let bytes = self.s.as_bytes();
        let mut i = self.i;
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                match b {
                    b' ' | b'\t' | b'\r' | 0x0B | 0x0C => {
                        i += 1;
                    }
                    b'\n' => {
                        i += 1;
                        self.line += 1;
                    }
                    b'#' => {
                        i += 1;
                        while i < bytes.len() {
                            let c = bytes[i];
                            i += 1;
                            if c == b'\n' {
                                self.line += 1;
                                break;
                            }
                        }
                    }
                    _ => break,
                }
            } else if let Some(c) = self.s[i..].chars().next() {
                if c.is_whitespace() {
                    i += c.len_utf8();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        self.i = i;
    }

    pub fn next_tok(&mut self) -> Result<Tok, RdfError> {
        self.next_tok_inner(None)
    }

    pub fn next_tok_with_prefixes(
        &mut self,
        prefixes: &std::collections::HashMap<String, String>,
    ) -> Result<Tok, RdfError> {
        self.next_tok_inner(Some(prefixes))
    }

    fn next_tok_inner(
        &mut self,
        prefixes: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<Tok, RdfError> {
        self.skip_ws_comments();
        let bytes = self.s.as_bytes();
        let b = match bytes.get(self.i).copied() {
            None => return Ok(Tok::Eof),
            Some(b) => b,
        };
        if b < 0x80 {
            let next_b = bytes.get(self.i + 1).copied();
            match b {
                b'<' if next_b == Some(b'<') => {
                    self.i += 2;
                    Ok(Tok::LtLt)
                }
                b'>' if next_b == Some(b'>') => {
                    self.i += 2;
                    Ok(Tok::GtGt)
                }
                b'<' => self.iri_ref(),
                b'(' => {
                    self.i += 1;
                    Ok(Tok::LParen)
                }
                b')' => {
                    self.i += 1;
                    Ok(Tok::RParen)
                }
                b'[' => {
                    self.i += 1;
                    Ok(Tok::LBracket)
                }
                b']' => {
                    self.i += 1;
                    Ok(Tok::RBracket)
                }
                b'{' if next_b == Some(b'|') => {
                    self.i += 2;
                    Ok(Tok::AnnStart)
                }
                b'{' => {
                    self.i += 1;
                    Ok(Tok::LBrace)
                }
                b'|' if next_b == Some(b'}') => {
                    self.i += 2;
                    Ok(Tok::AnnEnd)
                }
                b'~' => {
                    self.i += 1;
                    Ok(Tok::Tilde)
                }
                b'}' => {
                    self.i += 1;
                    Ok(Tok::RBrace)
                }
                b';' => {
                    self.i += 1;
                    Ok(Tok::Semicolon)
                }
                b',' => {
                    self.i += 1;
                    Ok(Tok::Comma)
                }
                b'^' if next_b == Some(b'^') => {
                    self.i += 2;
                    Ok(Tok::DCaret)
                }
                b'"' | b'\'' => self.string(b as char, prefixes),
                b'@' => self.at_word(),
                b'+' | b'-' | b'0'..=b'9' => self.number(),
                b'.' if next_b.is_some_and(|n| n.is_ascii_digit()) => self.number(),
                b'.' => {
                    self.i += 1;
                    Ok(Tok::Dot)
                }
                // `a` 仅在后随 token 边界（空白/EOF/标点）时作 rdf:type 关键字，
                // 否则落入 word_or_pname（如 `a:b` 前缀名）
                b'a' if match next_b {
                    None => true,
                    Some(n) if n < 0x80 => matches!(
                        n,
                        b' ' | b'\t'
                            | b'\n'
                            | b'\r'
                            | 0x0B
                            | 0x0C
                            | b';'
                            | b','
                            | b'('
                            | b')'
                            | b'['
                            | b']'
                            | b'{'
                            | b'}'
                            | b'#'
                    ),
                    Some(_) => self.peek2().is_none_or(|c| c.is_whitespace()),
                } =>
                {
                    self.i += 1;
                    Ok(Tok::A)
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'_' | b':' => self.word_or_pname(prefixes),
                _ => Err(self.err(format!("unexpected char: {:?}", b as char))),
            }
        } else {
            let c = self.s[self.i..].chars().next().unwrap();
            if c.is_alphabetic() {
                self.word_or_pname(prefixes)
            } else {
                Err(self.err(format!("unexpected char: {c:?}")))
            }
        }
    }

    /// `<iri>`，含 \u/\U 转义解码；禁用字符表与 line.rs 的 Cursor::iri 对齐
    fn iri_ref(&mut self) -> Result<Tok, RdfError> {
        self.i += 1; // '<'
        let bytes = self.s.as_bytes();
        let start = self.i;
        let mut j = start;
        while j < bytes.len() {
            let b = bytes[j];
            if b == b'>' {
                let iri = self.s[start..j].to_string();
                self.i = j + 1;
                return Ok(Tok::IriRef(iri));
            }
            if b == b'\\' {
                let mut out = String::with_capacity((j - start) + 16);
                out.push_str(&self.s[start..j]);
                self.i = j;
                loop {
                    let c = self.bump().ok_or_else(|| self.err("unclosed iri"))?;
                    match c {
                        '>' => return Ok(Tok::IriRef(out)),
                        '\\' => out.push(self.unicode_escape()?),
                        c if c <= '\u{20}'
                            || matches!(c, '<' | '"' | '{' | '}' | '|' | '^' | '`') =>
                        {
                            return Err(self.err("illegal iri char"));
                        }
                        c => out.push(c),
                    }
                }
            }
            if b <= 0x20 || matches!(b, b'<' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`') {
                self.i = j + 1;
                return Err(self.err("illegal iri char"));
            }
            j += 1;
        }
        self.i = bytes.len();
        Err(self.err("unclosed iri"))
    }

    /// \uXXXX / \UXXXXXXXX 解码（语义与 line.rs Cursor::unicode_escape 一致）
    fn unicode_escape(&mut self) -> Result<char, RdfError> {
        let kind = self.bump().ok_or_else(|| self.err("bad escape"))?;
        let n = match kind {
            'u' => 4,
            'U' => 8,
            _ => return Err(self.err("expected \\u/\\U")),
        };
        let mut v = 0u32;
        for _ in 0..n {
            let d = self
                .bump()
                .and_then(|c| c.to_digit(16))
                .ok_or_else(|| self.err("bad hex"))?;
            v = v * 16 + d;
        }
        char::from_u32(v).ok_or_else(|| self.err("bad codepoint"))
    }

    /// 字符串字面量（'..' / ".." / '''..''' / \"\"\"..\"\"\"），可选 @lang / ^^dt
    fn string(
        &mut self,
        quote: char,
        prefixes: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<Tok, RdfError> {
        let qb = quote as u8;
        let bytes = self.s.as_bytes();
        let long = bytes.get(self.i + 1) == Some(&qb) && bytes.get(self.i + 2) == Some(&qb);
        if long {
            self.i += 3;
        } else {
            self.i += 1;
        }
        let mut lex = if !long {
            let start = self.i;
            let mut j = start;
            let mut fast_done = None;
            while j < bytes.len() {
                let b = bytes[j];
                if b == qb {
                    let s = self.s[start..j].to_string();
                    self.i = j + 1;
                    fast_done = Some(s);
                    break;
                }
                if b == b'\\' {
                    let mut buf = String::with_capacity((j - start) + 16);
                    buf.push_str(&self.s[start..j]);
                    self.i = j;
                    fast_done = Some(self.finish_string_slow(quote, long, buf)?);
                    break;
                }
                if b == b'\n' || b == b'\r' {
                    if b == b'\n' {
                        self.line += 1;
                    }
                    self.i = j + 1;
                    return Err(self.err("raw newline in short string"));
                }
                j += 1;
            }
            match fast_done {
                Some(s) => s,
                None => {
                    self.i = bytes.len();
                    return Err(self.err("unclosed string"));
                }
            }
        } else {
            self.finish_string_slow(quote, long, String::new())?
        };
        let mut lang = None;
        let mut dt = None;
        let bytes = self.s.as_bytes();
        if bytes.get(self.i) == Some(&b'@') {
            self.i += 1;
            let start = self.i;
            while self.i < bytes.len()
                && (bytes[self.i].is_ascii_alphanumeric() || bytes[self.i] == b'-')
            {
                self.i += 1;
            }
            let tag = &self.s[start..self.i];
            // 批 P：词法层只做非空/首字母校验；子标签段级校验（含 `--` dir 后缀的
            // 1.1 拒收 / 1.2 拆分与 BCP47 ≤8 良构）下放 TurtleDoc 按模式分流——
            // 词法器在 1.1/1.2 两模式间共享，段级语义不在本层裁决
            if tag.is_empty() || !bytes[start].is_ascii_alphabetic() {
                return Err(self.err("bad lang tag"));
            }
            lang = Some(tag.to_string());
        } else if bytes.get(self.i) == Some(&b'^') && bytes.get(self.i + 1) == Some(&b'^') {
            self.i += 2;
            self.skip_ws_comments();
            dt = Some(Box::new(self.next_tok_inner(prefixes)?));
        }
        let _ = &mut lex;
        Ok(Tok::Str {
            lex,
            lang,
            dt,
            long,
        })
    }

    fn finish_string_slow(
        &mut self,
        quote: char,
        long: bool,
        mut lex: String,
    ) -> Result<String, RdfError> {
        loop {
            let c = self.bump().ok_or_else(|| self.err("unclosed string"))?;
            if c == quote {
                if long {
                    if self.peek() == Some(quote) && self.peek2() == Some(quote) {
                        self.bump();
                        self.bump();
                        break;
                    }
                    lex.push(c);
                    continue; // 长串内至多两个连续引号是内容
                }
                break;
            }
            if !long && (c == '\n' || c == '\r') {
                return Err(self.err("raw newline in short string"));
            }
            if c == '\\' {
                let e = self.bump().ok_or_else(|| self.err("bad escape"))?;
                lex.push(match e {
                    't' => '\t',
                    'b' => '\u{8}',
                    'n' => '\n',
                    'r' => '\r',
                    'f' => '\u{C}',
                    '"' => '"',
                    '\'' => '\'',
                    '\\' => '\\',
                    'u' | 'U' => {
                        self.i -= e.len_utf8();
                        self.unicode_escape()?
                    }
                    _ => return Err(self.err(format!("illegal escape \\{e}"))),
                });
            } else {
                lex.push(c);
            }
        }
        Ok(lex)
    }

    /// `@prefix` / `@base`（@ 形态指令仅小写；大写两式走 SPARQL 风格 PREFIX/BASE 关键字）
    fn at_word(&mut self) -> Result<Tok, RdfError> {
        self.i += 1; // @
        let bytes = self.s.as_bytes();
        let start = self.i;
        while self.i < bytes.len() && bytes[self.i].is_ascii_alphabetic() {
            self.i += 1;
        }
        let w = &self.s[start..self.i];
        match w {
            "prefix" => Ok(Tok::AtPrefix),
            "base" => Ok(Tok::AtBase),
            "version" => Ok(Tok::AtVersion),
            _ => Err(self.err(format!("unknown directive @{w}"))),
        }
    }

    /// 数字三态：INTEGER / DECIMAL / DOUBLE（含符号；指数必须带数字）
    fn number(&mut self) -> Result<Tok, RdfError> {
        let start = self.i;
        if matches!(self.peek(), Some('+') | Some('-')) {
            self.bump();
        }
        let mut seen_dot = false;
        let mut seen_exp = false;
        while let Some(c) = self.peek() {
            match c {
                '0'..='9' => {
                    self.bump();
                }
                '.' if !seen_dot
                    && !seen_exp
                    && (self.peek2().is_some_and(|n| n.is_ascii_digit())
                        // DOUBLE 形态 [0-9]+'.'[eE]：点后无数字但紧跟指数（W3C turtle-syntax-number-11）
                        || (self.peek2().is_some_and(|n| matches!(n, 'e' | 'E'))
                            && self.peek3().is_some_and(|n| n.is_ascii_digit() || matches!(n, '+' | '-')))) =>
                {
                    seen_dot = true;
                    self.bump();
                }
                // 指数：e/E 后必须有数字（允许中间一个符号），否则 'e' 不归本 token
                'e' | 'E'
                    if !seen_exp
                        && (self.peek2().is_some_and(|n| n.is_ascii_digit())
                            || (matches!(self.peek2(), Some('+') | Some('-'))
                                && self.peek3().is_some_and(|n| n.is_ascii_digit()))) =>
                {
                    seen_exp = true;
                    self.bump();
                    if matches!(self.peek(), Some('+') | Some('-')) {
                        self.bump();
                    }
                }
                _ => break,
            }
        }
        let txt = &self.s[start..self.i];
        if txt.is_empty() || matches!(txt, "+" | "-" | "." | "+." | "-.") {
            return Err(self.err(format!("bad number: {txt}")));
        }
        Ok(if seen_exp {
            Tok::Dbl(txt.into())
        } else if seen_dot {
            Tok::Dec(txt.into())
        } else {
            Tok::Int(txt.into())
        })
    }

    /// 关键字 / 前缀名 / `_:label` 空白节点
    fn word_or_pname(
        &mut self,
        prefixes: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<Tok, RdfError> {
        let bytes = self.s.as_bytes();
        let start = self.i;
        if bytes.get(start) == Some(&b':') {
            self.i += 1; // 空前缀 ":local"
            return self.pname_local("", prefixes);
        }
        let mut j = start;
        while j < bytes.len() {
            let b = bytes[j];
            if b < 0x80 {
                if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                    j += 1;
                } else {
                    break;
                }
            } else if let Some(c) = self.s[j..].chars().next() {
                if c.is_alphanumeric() {
                    j += c.len_utf8();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        self.i = j;
        let w = &self.s[start..j];
        let next_b = bytes.get(j).copied();
        match (w, next_b) {
            ("true", _) => Ok(Tok::Bool(true)),
            ("false", _) => Ok(Tok::Bool(false)),
            // SPARQL 风格关键字大小写两式（仅当后不跟 ':' 才作关键字，否则为前缀名）
            ("PREFIX", _) | ("prefix", _) if next_b != Some(b':') => Ok(Tok::PrefixKw),
            ("BASE", _) | ("base", _) if next_b != Some(b':') => Ok(Tok::BaseKw),
            ("GRAPH", _) | ("graph", _) if next_b != Some(b':') => Ok(Tok::GraphKw),
            // RDF 1.2 VERSION 指令（批 P）：VERSION/version 两式（后不跟 ':' 防吞前缀名）
            ("VERSION", _) | ("version", _) if next_b != Some(b':') => Ok(Tok::VersionKw),
            // `_:label` 优先于名为 `_` 的前缀（W3C BLANK_NODE_LABEL）
            ("_", Some(b':')) => {
                self.i += 1;
                match self.pname_local("", None)? {
                    Tok::PNameNs(_) => Ok(Tok::PNameNs("_".into())),
                    Tok::PNameLn(_, local) => Ok(Tok::BNode(format!("_:{local}"))),
                    _ => unreachable!(),
                }
            }
            (_, Some(b':')) => {
                self.i += 1;
                self.pname_local(w, prefixes)
            }
            _ => Err(self.err(format!("bare word: {w}"))),
        }
    }

    /// PN_LOCAL 简化字符集（含 / 与 % 编码；严格 PN_CHARS 偏差走套件豁免台账）。
    /// 支持 PN_LOCAL_ESC 转义（`\:name` 类）；结尾未转义 '.' 归语句结束符不消费。
    fn pname_local(
        &mut self,
        prefix: &str,
        prefixes: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<Tok, RdfError> {
        let bytes = self.s.as_bytes();
        let start = self.i;
        let mut j = start;
        while j < bytes.len() {
            let b = bytes[j];
            if b < 0x80 {
                if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/' | b'%') {
                    j += 1;
                    continue;
                }
                if b == b'.' {
                    if let Some(&n) = bytes.get(j + 1) {
                        if n < 0x80 {
                            if n.is_ascii_alphanumeric() || matches!(n, b'_' | b'-' | b'/' | b'%') {
                                j += 1;
                                continue;
                            } else if n == b'\\' {
                                break; // drop to slow loop
                            }
                        } else {
                            break; // drop to slow loop
                        }
                    }
                }
                if b == b'\\' {
                    break; // drop to slow loop
                }
                // 正常 ASCII 终止符：直接切片构造；前缀命中时直展为 ExpandedIri 零临时分配
                let local_slice = &self.s[start..j];
                self.i = j;
                if let Some(base) = prefixes.and_then(|m| m.get(prefix)) {
                    let mut full = String::with_capacity(base.len() + local_slice.len());
                    full.push_str(base);
                    full.push_str(local_slice);
                    return Ok(Tok::ExpandedIri(full));
                }
                return if local_slice.is_empty() {
                    Ok(Tok::PNameNs(prefix.to_string()))
                } else {
                    Ok(Tok::PNameLn(prefix.to_string(), local_slice.to_string()))
                };
            } else {
                break; // 非 ASCII：回落字符游标循环
            }
        }
        if j == bytes.len() {
            let local_slice = &self.s[start..j];
            self.i = j;
            if let Some(base) = prefixes.and_then(|m| m.get(prefix)) {
                let mut full = String::with_capacity(base.len() + local_slice.len());
                full.push_str(base);
                full.push_str(local_slice);
                return Ok(Tok::ExpandedIri(full));
            }
            return if local_slice.is_empty() {
                Ok(Tok::PNameNs(prefix.to_string()))
            } else {
                Ok(Tok::PNameLn(prefix.to_string(), local_slice.to_string()))
            };
        }
        let mut local = self.s[start..j].to_string();
        self.i = j;
        loop {
            match self.peek() {
                Some('\\') => {
                    self.bump();
                    let e = self.bump().ok_or_else(|| self.err("bad local escape"))?;
                    // W3C PN_LOCAL_ESC 字符集 + ':'（主流实现 Jena/rdflib 均接受 \:，套件豁免台账登记）
                    if !matches!(
                        e,
                        '_' | '~'
                            | '.'
                            | '-'
                            | '!'
                            | '$'
                            | '&'
                            | '\''
                            | '('
                            | ')'
                            | '*'
                            | '+'
                            | ','
                            | ';'
                            | '='
                            | '/'
                            | '?'
                            | '#'
                            | '@'
                            | '%'
                            | ':'
                    ) {
                        return Err(self.err(format!("illegal local escape \\{e}")));
                    }
                    local.push(e);
                }
                Some(c) if c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '%') => {
                    local.push(c);
                    self.bump();
                }
                // '.' 仅在后续仍是 local 字符时属于 PN_LOCAL，否则归语句结束符
                Some('.')
                    if self.peek2().is_some_and(|n| {
                        n.is_alphanumeric() || matches!(n, '_' | '-' | '/' | '%' | '\\')
                    }) =>
                {
                    local.push('.');
                    self.bump();
                }
                _ => break,
            }
        }
        if let Some(base) = prefixes.and_then(|m| m.get(prefix)) {
            let mut full = String::with_capacity(base.len() + local.len());
            full.push_str(base);
            full.push_str(&local);
            return Ok(Tok::ExpandedIri(full));
        }
        if local.is_empty() {
            Ok(Tok::PNameNs(prefix.to_string()))
        } else {
            Ok(Tok::PNameLn(prefix.to_string(), local))
        }
    }
}
