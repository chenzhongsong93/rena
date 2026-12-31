//! N-Triples/N-Quads 行式严格解析层（RDF 1.1 全规格：转义、IRI 字符集、bnode label、lang tag）
//!
//! 单游标严格解析，绝不 split 空格糊弄。

use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Term};

/// 行内单游标（绝不回退、绝不 split 糊弄）
pub struct Cursor<'a> {
    pub s: &'a str,
    pub i: usize,
    pub line: usize,
    /// 批 T ADR-T5（Debt #65）：文档级 bnode 会话序号（由 parse() 循环统一
    /// 赋予——Cursor 按行构造，会话必须文档级否则跨行同标签断裂）
    pub bnode_session: u64,
    /// 批 T ADR-T6（Debt #68）：文档级 VERSION "1.2-basic" profile（true 时拒 tripleTerm 构造）
    pub version_basic: bool,
}

/// IRI 是否含 scheme（绝对 IRI）：':' 出现在首个 '/' 之前。
/// `http://...`、`urn:...`、`mailto:x` → true；`p`、`dt`、`a/b` → false。
fn has_scheme(iri: &str) -> bool {
    match iri.find(':') {
        Some(colon) => !iri[..colon].contains('/'),
        None => false,
    }
}

impl<'a> Cursor<'a> {
    pub fn new(s: &'a str, line: usize) -> Self {
        Self {
            s,
            i: 0,
            line,
            bnode_session: 0,
            version_basic: false,
        }
    }

    fn err(&self, kind: impl Into<String>) -> RdfError {
        RdfError::Parse {
            line: self.line,
            col: self.i,
            kind: kind.into(),
        }
    }

    pub fn skip_ws(&mut self) {
        while self.s[self.i..].starts_with([' ', '\t']) {
            self.i += 1;
        }
    }

    /// pub(crate) 跳空白别名（NT-star 解析器复用）
    pub(crate) fn skip_ws_pub(&mut self) {
        self.skip_ws();
    }

    /// pub(crate) 前缀匹配（NT-star `<<`/`>>` 探测）
    pub(crate) fn rest_starts_with(&self, prefix: &str) -> bool {
        self.s[self.i..].starts_with(prefix)
    }

    /// pub(crate) 消费定长前缀（NT-star `<<`/`>>` 消费）
    pub(crate) fn consume(&mut self, prefix: &str) {
        self.i += prefix.len();
    }

    /// pub(crate) 剩余串（批 P NT 1.2 通路用）
    pub(crate) fn rest(&self) -> &str {
        &self.s[self.i..]
    }

    /// pub(crate) 首字符（批 P NT 1.2 通路用）
    pub(crate) fn peek_char(&self) -> Option<char> {
        self.peek()
    }

    /// pub(crate) 消费一字符（批 P VERSION 指令串用）
    pub(crate) fn bump_pub(&mut self) -> Option<char> {
        self.bump()
    }

    /// pub(crate) 回退一字符（\\u/\\U 转义重入 unicode_escape 前的游标复位）
    pub(crate) fn back_one(&mut self) {
        self.i -= 1;
    }

    /// pub(crate) \\u/\\U 解码外借（批 P VERSION 指令串用）
    pub(crate) fn unicode_escape_pub(&mut self) -> Result<char, RdfError> {
        self.unicode_escape()
    }

    /// pub(crate) 错误构造外借（批 P NT 1.2 行解析共用同一 Parse 形态）
    pub(crate) fn err_pub(&self, kind: impl Into<String>) -> RdfError {
        self.err(kind)
    }

    fn expect_ws(&mut self) -> Result<(), RdfError> {
        if self.s[self.i..].starts_with([' ', '\t']) {
            self.skip_ws();
            Ok(())
        } else {
            Err(self.err("expected whitespace"))
        }
    }

    pub fn at_end(&self) -> bool {
        self.i >= self.s.len()
    }

    fn peek(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    pub fn peek_is(&self, c: char) -> bool {
        self.peek() == Some(c)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.i += c.len_utf8();
        Some(c)
    }

    /// `<iri>`，含 \u/\U 转义解码；拒绝 RDF 1.1 禁用的控制字符与空间类字符。
    /// N-Triples/N-Quads 调 `iri()`（require_absolute=true）：相对 IRI（无 scheme）报错，
    /// W3C NT/NQ 不允许相对 IRI（nt-syntax-bad-uri-07/09 等）。
    pub fn iri(&mut self) -> Result<NamedNode, RdfError> {
        self.iri_with(true)
    }

    /// Turtle/TriG 复用：允许相对 IRI（由 @base 解析）。
    #[allow(dead_code)]
    pub(crate) fn iri_relative(&mut self) -> Result<NamedNode, RdfError> {
        self.iri_with(false)
    }

    fn iri_with(&mut self, require_absolute: bool) -> Result<NamedNode, RdfError> {
        if self.bump() != Some('<') {
            return Err(self.err("expected <iri>"));
        }
        let mut out = String::new();
        loop {
            let c = self.bump().ok_or_else(|| self.err("unclosed iri"))?;
            match c {
                '>' => {
                    // N-Triples/N-Quads：绝对 IRI 须含 scheme（':' 在首个 '/' 前）。
                    // 相对 IRI（如 <p>、<dt>）拒绝——W3C NT/NQ 禁止相对 IRI。
                    if require_absolute && !has_scheme(&out) {
                        return Err(self.err(format!("relative IRI not allowed: <{out}>")));
                    }
                    return Ok(NamedNode(out));
                }
                '\\' => out.push(self.unicode_escape()?),
                c if c <= '\u{20}' || matches!(c, '<' | '"' | '{' | '}' | '|' | '^' | '`') => {
                    return Err(self.err(format!("illegal iri char: {c:?}")));
                }
                c => out.push(c),
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<char, RdfError> {
        let kind = self.bump().ok_or_else(|| self.err("bad escape"))?;
        let n = match kind {
            'u' => 4,
            'U' => 8,
            _ => return Err(self.err("expected \\u or \\U")),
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

    /// `_:label`（W3C [141s] BLANK_NODE_LABEL：首字符 PN_CHARS_U | [0-9]，内部允许 '.' 但不得以 '.' 结尾）
    pub fn bnode(&mut self) -> Result<Term, RdfError> {
        if !self.s[self.i..].starts_with("_:") {
            return Err(self.err("expected _:"));
        }
        self.i += 2;
        let start = self.i;
        let first = self.bump().ok_or_else(|| self.err("empty bnode label"))?;
        // 首字符：PN_CHARS_U（字母/_）或 [0-9]；注意 PN_CHARS_U 不含数字，故数字单列
        if !(first.is_alphabetic() || first == '_' || first.is_ascii_digit()) {
            return Err(self.err("bnode label must start with PN_CHARS_U or digit"));
        }
        // PN_LOCAL：字母数字/_/-，内部允许 '.' 但不得以 '.' 结尾
        loop {
            while self
                .peek()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            {
                self.bump();
            }
            if self.peek() == Some('.')
                && self.s[self.i..]
                    .chars()
                    .nth(1)
                    .is_some_and(|n| n.is_alphanumeric() || matches!(n, '_' | '-'))
            {
                self.bump();
            } else {
                break;
            }
        }
        Ok(Term::BlankNode(super::scope_bnode_label(
            self.bnode_session,
            &self.s[start..self.i],
        )))
    }

    /// 字符串字面量（含 \" \\ \n \r \t \b \f 与 \u/\U），可选 @lang / ^^dt
    pub fn literal(&mut self) -> Result<Term, RdfError> {
        if self.bump() != Some('"') {
            return Err(self.err("expected string"));
        }
        let mut lex = String::new();
        loop {
            let c = self.bump().ok_or_else(|| self.err("unclosed string"))?;
            match c {
                '"' => break,
                '\\' => {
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
                            self.i -= 1;
                            self.unicode_escape()?
                        }
                        _ => return Err(self.err(format!("illegal escape: \\{e}"))),
                    });
                }
                c if c == '\n' || c == '\r' => return Err(self.err("raw newline in string")),
                c => lex.push(c),
            }
        }
        let mut lang = None;
        let mut datatype = None;
        if self.peek() == Some('@') {
            self.bump();
            let start = self.i;
            while self
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                self.bump();
            }
            let tag = &self.s[start..self.i];
            let valid = !tag.is_empty()
                && tag
                    .split('-')
                    .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric()))
                && tag.chars().next().unwrap().is_ascii_alphabetic();
            if !valid {
                return Err(self.err("bad lang tag"));
            }
            lang = Some(tag.to_string());
        } else if self.s[self.i..].starts_with("^^") {
            self.i += 2;
            // W3C：'^'^ IRIREF 中间不允许空白，"x"^^ <dt> 必须拒绝
            datatype = Some(self.iri()?);
        }
        Ok(Term::Literal(Literal {
            lexical: lex,
            // #债36：xsd:string 摄入归一为 simple literal（RDF 1.1 §3.3 plain ≡ xsd:string）
            datatype: crate::term::normalize_datatype(datatype),
            lang,

            dir: None,
        }))
    }

    /// RDF 1.2 字面量臂（批 P / ADR-P1/P2）：字符串词法与 literal() 同，
    /// 差异在 `@lang`/`^^dt` 尾段的 1.2 规则——
    /// - `@tag` 经 split_lang_dir 归一（`--ltr/--rtl` 小写唯一，其余 `--` 形态拒）+
    ///   基语言 BCP47 良构（子标签 1~8 字符——langdir-bad-4 语义锚）；
    /// - `^^rdf:langString` / `^^rdf:dirLangString` 显式书写拒收（langdir-bad-3/5
    ///   语义锚——RDF 1.2 良构性规则：两 datatype 只能经 lang 标签形态产出）。
    ///
    /// 1.1 字面量（literal()）逐字不动。
    pub(crate) fn literal_12(&mut self) -> Result<Term, RdfError> {
        if self.bump() != Some('"') {
            return Err(self.err("expected string"));
        }
        let mut lex = String::new();
        loop {
            let c = self.bump().ok_or_else(|| self.err("unclosed string"))?;
            match c {
                '"' => break,
                '\\' => {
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
                            self.i -= 1;
                            self.unicode_escape()?
                        }
                        _ => return Err(self.err(format!("illegal escape: \\{e}"))),
                    });
                }
                c if c == '\n' || c == '\r' => return Err(self.err("raw newline in string")),
                c => lex.push(c),
            }
        }
        let mut lang = None;
        let mut dir = None;
        let mut datatype = None;
        // 批 U2（ADR-U2-1，c14n extra_whitespace-03/04 语义锚）：RDF 1.2 词法松弛——
        // 字符串闭引号与 @lang/^^dt 尾段间允许空白（1.2 文法 token 间 WS 自由）；
        // 1.1 literal() 严格口径逐字不动（"x"^^ <dt> 拒绝面零漂移）。
        // 安全论证：NT/NQ 1.2 行式下字面量之后合法续位仅 '.'/图名 IRI/行尾——
        // 无 '@'/'^' 起首的合法后续 token，跳空白不引入歧义。
        self.skip_ws();
        if self.peek() == Some('@') {
            self.bump();
            let start = self.i;
            while self
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                self.bump();
            }
            let tag = &self.s[start..self.i];
            if tag.is_empty() || !tag.chars().next().unwrap().is_ascii_alphabetic() {
                return Err(self.err("bad lang tag"));
            }
            let (base, d) = crate::term::split_lang_dir(tag).map_err(|e| self.err(e))?;
            if base.split('-').any(|seg| {
                seg.is_empty() || seg.len() > 8 || !seg.chars().all(|c| c.is_ascii_alphanumeric())
            }) {
                return Err(self.err(format!("bad lang tag (BCP47 well-formedness): @{tag}")));
            }
            lang = Some(base);
            dir = d;
        } else if self.s[self.i..].starts_with("^^") {
            self.i += 2;
            // 批 U2（ADR-U2-1，c14n extra_whitespace-04 语义锚）：`^^` 与 dt IRI 间
            // 亦允许空白（同 1.2 token 间 WS 自由口径——token 定界符 '^' 已消费，
            // 跳空白后仅 '<' 合法，无歧义面）
            self.skip_ws();
            let dt = self.iri()?;
            // RDF 1.2 良构性：rdf:langString/rdf:dirLangString 不得显式书写
            if dt.0 == crate::term::RDF_LANG_STRING || dt.0 == crate::term::RDF_DIR_LANG_STRING {
                return Err(self.err(format!(
                    "explicit datatype {} not allowed in RDF 1.2 (use @lang/--dir form)",
                    dt.0
                )));
            }
            datatype = Some(dt);
        }
        Ok(Term::Literal(Literal {
            lexical: lex,
            datatype: crate::term::normalize_datatype(datatype),
            lang,
            dir,
        }))
    }

    pub fn object_term(&mut self) -> Result<Term, RdfError> {
        self.skip_ws();
        match self.peek() {
            Some('<') => Ok(Term::NamedNode(self.iri()?)),
            Some('"') => self.literal(),
            Some('_') => self.bnode(),
            _ => Err(self.err("bad object term")),
        }
    }

    pub fn subject_term(&mut self) -> Result<Term, RdfError> {
        self.skip_ws();
        match self.peek() {
            Some('<') => Ok(Term::NamedNode(self.iri()?)),
            Some('_') => self.bnode(),
            _ => Err(self.err("bad subject term")),
        }
    }

    pub fn predicate(&mut self) -> Result<NamedNode, RdfError> {
        self.skip_ws();
        self.iri()
    }

    /// 结尾 `.` + 可选行内注释（W3C 允许 `. # comment`）；其余尾部垃圾拒绝
    pub fn expect_dot(&mut self) -> Result<(), RdfError> {
        self.skip_ws();
        if self.bump() != Some('.') {
            return Err(self.err("missing trailing ."));
        }
        self.skip_ws();
        // '.' 后遇 '#' 起视为行内注释，截断合法
        if self.at_end() || self.peek_is('#') {
            Ok(())
        } else {
            Err(self.err("trailing garbage after ."))
        }
    }

    /// term 间强制空白分隔
    pub fn require_sep(&mut self) -> Result<(), RdfError> {
        self.expect_ws()
    }
}
