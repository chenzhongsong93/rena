//! SRL 词法器（批 S T2，ADR-S2）——钉版 shapes-rule-language.bnf @terminals（[122-156]）
//!
//! 终结符要点：最长匹配（`<<(`/`>>` 族、`:=`、`&&`/`||`/`!=`/`<=`/`>=` 先两字符臂）；
//! 关键字大小写不敏感（`a` 大小写敏感——文法 Notes 明文）；数字符号粘附
//! （`+/-` 后紧跟数字/`.`数字 → 有符号数字 token，否则运算符——[99][100] 与
//! AdditiveExpression 第三臂承接）；`.`/`_:label` 尾点规则（decimals 与 bnode 标签
//! 不以 `.` 结尾——syntax-data-bad-09/10/11、syntax-rule-terms-bad-02/03 锚）。

/// SRL token
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// `<...>`（已解码 \u/\U 转义；相对 IRI 保留原文，解析期经 BASE 归一）
    IriRef(String),
    /// `prefix:`（空前缀 `:` 记空串）
    PNameNs(String),
    /// `prefix:local`（本地名已解码 PN_LOCAL_ESC）
    PNameLn(String, String),
    /// `?x` / `$x`（VARNAME，不含符首）
    Var(String),
    /// `_:label`
    BNode(String),
    /// 字符串四形态（长短）
    Str {
        lex: String,
        lang: Option<String>,
        dt: Option<Box<Tok>>,
        long: bool,
    },
    /// 数字三态（符号已并入文本——粘附形态）
    Int(String),
    Dec(String),
    Dbl(String),
    Bool(bool),
    /// `a`（大小写敏感唯一关键字）
    A,
    // 关键字（大小写不敏感，规范化大写形态）
    RuleKw,
    IfKw,
    ThenKw,
    InKw,
    WhereKw,
    DataKw,
    GroundKw,
    NotKw,
    FilterKw,
    SetKw,
    GroupKw,
    ByKw,
    CountKw,
    MinKw,
    MaxKw,
    SumKw,
    DistinctKw,
    ImportsKw,
    PrefixKw,
    BaseKw,
    VersionKw,
    /// 未命中关键字的裸词（内建函数名候选——[121] BuiltInCall 名大小写不敏感，
    /// 归 parser 表达式位裁决；其余位置收到 Word = 语法错误）
    Word(String),
    // 标点与运算符
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    /// `{|` / `|}`
    AnnStart,
    AnnEnd,
    /// `<<` / `>>`
    LtLt,
    GtGt,
    /// `<<(` / `)>>`（三元组项括号对，最长匹配单 token）
    LtLtParen,
    RParenGtGt,
    /// `~`
    Tilde,
    Dot,
    Semicolon,
    Comma,
    /// `^`（逆路径）/ `^^`（datatype）
    Caret,
    DCaret,
    /// `:=`
    Assign,
    /// `&&` / `||`
    And2,
    Or2,
    /// `!`
    Bang,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Eof,
}

/// 词法错误（行/列 + 描述）
#[derive(Debug, Clone, PartialEq)]
pub struct LexError {
    pub line: usize,
    pub col: usize,
    pub msg: String,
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

    fn err(&self, msg: impl Into<String>) -> LexError {
        LexError {
            line: self.line,
            col: self.i,
            msg: msg.into(),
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

    /// 空白与 `#` 行注释（文法 §White Space/§Comments）
    fn skip_ws_comments(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('#') => while self.bump().is_some_and(|c| c != '\n') {},
                _ => break,
            }
        }
    }

    pub fn next_tok(&mut self) -> Result<Tok, LexError> {
        self.skip_ws_comments();
        let c = match self.peek() {
            None => return Ok(Tok::Eof),
            Some(c) => c,
        };
        match c {
            // `<<(` > `<<` > `<iri>` / `<=` / `<`（最长匹配链）
            '<' if self.peek2() == Some('<') && self.peek3() == Some('(') => {
                self.bump();
                self.bump();
                self.bump();
                Ok(Tok::LtLtParen)
            }
            '<' if self.peek2() == Some('<') => {
                self.bump();
                self.bump();
                Ok(Tok::LtLt)
            }
            '<' if self.peek2() == Some('=') => {
                self.bump();
                self.bump();
                Ok(Tok::Le)
            }
            '<' => self.iri_or_lt(),
            // `)>>` > `)`
            ')' if self.peek2() == Some('>') && self.peek3() == Some('>') => {
                self.bump();
                self.bump();
                self.bump();
                Ok(Tok::RParenGtGt)
            }
            ')' => {
                self.bump();
                Ok(Tok::RParen)
            }
            '>' if self.peek2() == Some('>') => {
                self.bump();
                self.bump();
                Ok(Tok::GtGt)
            }
            '>' if self.peek2() == Some('=') => {
                self.bump();
                self.bump();
                Ok(Tok::Ge)
            }
            '>' => {
                self.bump();
                Ok(Tok::Gt)
            }
            '(' => {
                self.bump();
                Ok(Tok::LParen)
            }
            '[' => {
                self.bump();
                Ok(Tok::LBracket)
            }
            ']' => {
                self.bump();
                Ok(Tok::RBracket)
            }
            '{' if self.peek2() == Some('|') => {
                self.bump();
                self.bump();
                Ok(Tok::AnnStart)
            }
            '{' => {
                self.bump();
                Ok(Tok::LBrace)
            }
            '|' if self.peek2() == Some('}') => {
                self.bump();
                self.bump();
                Ok(Tok::AnnEnd)
            }
            '}' => {
                self.bump();
                Ok(Tok::RBrace)
            }
            '~' => {
                self.bump();
                Ok(Tok::Tilde)
            }
            ';' => {
                self.bump();
                Ok(Tok::Semicolon)
            }
            ',' => {
                self.bump();
                Ok(Tok::Comma)
            }
            '^' if self.peek2() == Some('^') => {
                self.bump();
                self.bump();
                Ok(Tok::DCaret)
            }
            '^' => {
                self.bump();
                Ok(Tok::Caret)
            }
            ':' if self.peek2() == Some('=') => {
                self.bump();
                self.bump();
                Ok(Tok::Assign)
            }
            '&' if self.peek2() == Some('&') => {
                self.bump();
                self.bump();
                Ok(Tok::And2)
            }
            '|' if self.peek2() == Some('|') => {
                self.bump();
                self.bump();
                Ok(Tok::Or2)
            }
            '!' if self.peek2() == Some('=') => {
                self.bump();
                self.bump();
                Ok(Tok::Ne)
            }
            '!' => {
                self.bump();
                Ok(Tok::Bang)
            }
            '=' => {
                self.bump();
                Ok(Tok::Eq)
            }
            '*' => {
                self.bump();
                Ok(Tok::Star)
            }
            '/' => {
                self.bump();
                Ok(Tok::Slash)
            }
            '?' | '$' => self.var(),
            '"' | '\'' => self.string(c),
            // 数字：无符号起首 / `.` 起首（DECIMAL 形态 [0-9]*'.'[0-9]+）
            '0'..='9' => self.number(),
            '.' if self.peek2().is_some_and(|n| n.is_ascii_digit()) => self.number(),
            '.' => {
                self.bump();
                Ok(Tok::Dot)
            }
            // 符号粘附数字 vs 运算符（最长匹配：后随数字/`.`数字 → 有符号数字）
            '+' | '-'
                if self.peek2().is_some_and(|n| n.is_ascii_digit())
                    || (self.peek2() == Some('.')
                        && self.peek3().is_some_and(|n| n.is_ascii_digit())) =>
            {
                self.number()
            }
            '+' => {
                self.bump();
                Ok(Tok::Plus)
            }
            '-' => {
                self.bump();
                Ok(Tok::Minus)
            }
            // `a` 仅 token 边界时作关键字（大小写敏感；否则落 word/pname——如 `a:b`）
            'a' if self.peek2().is_none_or(|n| {
                n.is_whitespace()
                    || matches!(n, ';' | ',' | '(' | ')' | '[' | ']' | '{' | '}' | '#' | '~')
            }) =>
            {
                self.bump();
                Ok(Tok::A)
            }
            c if c.is_alphabetic() || c == '_' || c == ':' => self.word_or_pname(),
            _ => Err(self.err(format!("unexpected char: {c:?}"))),
        }
    }

    /// `<` 分派：先试 IRIREF 扫描（禁字符表内即败退），失败回退 `<` 比较运算符。
    /// IRIREF 禁字符 = [^<>"{}|^`\]-[#x00-#x20]（[122]）——空格即败退，
    /// `<iri with space>` 在 iri_ref 内精确拒（syntax-pattern-bad-02 锚）。
    fn iri_or_lt(&mut self) -> Result<Tok, LexError> {
        // 预扫：到最近 `>` 为止无禁字符即 IRIREF；否则 Lt
        let mut j = self.i + 1;
        let mut is_iri = true;
        loop {
            match self.s[j..].chars().next() {
                None => {
                    is_iri = false;
                    break;
                }
                Some('>') => break,
                Some(c)
                    if c <= '\u{20}' || matches!(c, '<' | '"' | '{' | '}' | '|' | '^' | '`') =>
                {
                    is_iri = false;
                    break;
                }
                Some('\\') => {
                    // 转义对跳过次字符（语义校验归 iri_ref 本体）
                    j += 1;
                    if self.s[j..].chars().next().is_none() {
                        is_iri = false;
                        break;
                    }
                    j += self.s[j..].chars().next().unwrap().len_utf8();
                    continue;
                }
                Some(c) => j += c.len_utf8(),
            }
        }
        if !is_iri {
            self.bump();
            return Ok(Tok::Lt);
        }
        self.iri_ref()
    }

    /// `<iri>` 本体（含 \u/\U 解码；禁字符精确拒）
    fn iri_ref(&mut self) -> Result<Tok, LexError> {
        self.bump(); // <
        let mut out = String::new();
        loop {
            let c = self.bump().ok_or_else(|| self.err("unclosed iri"))?;
            match c {
                '>' => return Ok(Tok::IriRef(out)),
                '\\' => out.push(self.unicode_escape()?),
                c if c <= '\u{20}' || matches!(c, '<' | '"' | '{' | '}' | '|' | '^' | '`') => {
                    return Err(self.err("illegal iri char"));
                }
                c => out.push(c),
            }
        }
    }

    /// \uXXXX / \UXXXXXXXX（[143] UCHAR）
    fn unicode_escape(&mut self) -> Result<char, LexError> {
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

    /// 变量（[126][127] VAR1/VAR2；VARNAME [149]）
    fn var(&mut self) -> Result<Tok, LexError> {
        self.bump(); // ? / $
        let mut name = String::new();
        let first = self.peek().ok_or_else(|| self.err("empty var name"))?;
        if !(first.is_alphabetic() || first == '_' || first.is_ascii_digit()) {
            return Err(self.err(format!("bad var start: {first:?}")));
        }
        while let Some(c) = self.peek() {
            if c.is_alphanumeric()
                || c == '_'
                || c == '\u{B7}'
                || ('\u{0300}'..='\u{036F}').contains(&c)
                || ('\u{203F}'..='\u{2040}').contains(&c)
            {
                name.push(c);
                self.bump();
            } else {
                break;
            }
        }
        Ok(Tok::Var(name))
    }

    /// 字符串四形态（[138-141]；ECHAR [142]/UCHAR [143]；短串禁裸换行）+ 可选
    /// `@lang[--dir]` / `^^dt` 尾（[96] RDFLiteral）
    fn string(&mut self, quote: char) -> Result<Tok, LexError> {
        let long = self.peek2() == Some(quote) && self.peek3() == Some(quote);
        if long {
            self.bump();
            self.bump();
            self.bump();
        } else {
            self.bump();
        }
        let mut lex = String::new();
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
        let mut lang = None;
        let mut dt = None;
        if self.peek() == Some('@') {
            self.bump();
            let mut tag = String::new();
            while self
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                tag.push(self.bump().unwrap());
            }
            // 词法层只做非空/首字母校验；dir 拆分与 BCP47 ≤8 良构下放 parser
            // （rena-rdf split_lang_dir 摄入边界归一，批 P 同口径）
            if tag.is_empty() || !tag.chars().next().unwrap().is_ascii_alphabetic() {
                return Err(self.err("bad lang tag"));
            }
            lang = Some(tag);
        } else if self.peek() == Some('^') && self.peek2() == Some('^') {
            self.bump();
            self.bump();
            self.skip_ws_comments();
            dt = Some(Box::new(self.next_tok()?));
        }
        Ok(Tok::Str {
            lex,
            lang,
            dt,
            long,
        })
    }

    /// 数字三态 + 符号粘附（[129-137]；指数必须带数字；`.` 后必须有数字——
    /// 尾点归 DOT 语句符，syntax-data-bad-10 锚）
    fn number(&mut self) -> Result<Tok, LexError> {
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
                        || (self.peek2().is_some_and(|n| matches!(n, 'e' | 'E'))
                            && self.peek3().is_some_and(|n| {
                                n.is_ascii_digit() || matches!(n, '+' | '-')
                            }))) =>
                {
                    seen_dot = true;
                    self.bump();
                }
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

    /// 关键字 / 前缀名 / `_:label` 空白节点（关键字大小写不敏感、`a` 除外——
    /// 文法 Notes 明文；未命中关键字的裸词精确拒——无有效 SRL 形态承接）
    fn word_or_pname(&mut self) -> Result<Tok, LexError> {
        let start = self.i;
        if self.peek() == Some(':') {
            self.bump(); // 空前缀 ":local"
            return self.pname_local(String::new());
        }
        while self
            .peek()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            self.bump();
        }
        let w = &self.s[start..self.i];
        // 后不跟 ':' 才作关键字/布尔（防吞 `rule:x` 前缀名）
        if !matches!(self.peek(), Some(':')) {
            let upper = w.to_ascii_uppercase();
            match upper.as_str() {
                "RULE" => return Ok(Tok::RuleKw),
                "IF" => return Ok(Tok::IfKw),
                "THEN" => return Ok(Tok::ThenKw),
                "IN" => return Ok(Tok::InKw),
                "WHERE" => return Ok(Tok::WhereKw),
                "DATA" => return Ok(Tok::DataKw),
                "GROUND" => return Ok(Tok::GroundKw),
                "NOT" => return Ok(Tok::NotKw),
                "FILTER" => return Ok(Tok::FilterKw),
                "SET" => return Ok(Tok::SetKw),
                "GROUP" => return Ok(Tok::GroupKw),
                "BY" => return Ok(Tok::ByKw),
                "COUNT" => return Ok(Tok::CountKw),
                "MIN" => return Ok(Tok::MinKw),
                "MAX" => return Ok(Tok::MaxKw),
                "SUM" => return Ok(Tok::SumKw),
                "DISTINCT" => return Ok(Tok::DistinctKw),
                "IMPORTS" => return Ok(Tok::ImportsKw),
                "PREFIX" => return Ok(Tok::PrefixKw),
                "BASE" => return Ok(Tok::BaseKw),
                "VERSION" => return Ok(Tok::VersionKw),
                "TRUE" => return Ok(Tok::Bool(true)),
                "FALSE" => return Ok(Tok::Bool(false)),
                _ => {}
            }
        }
        match (w, self.peek()) {
            // `_:label` 优先于名为 `_` 的前缀（BLANK_NODE_LABEL [125]）
            ("_", Some(':')) => {
                self.bump();
                match self.pname_local(String::new())? {
                    Tok::PNameNs(_) => Ok(Tok::PNameNs("_".into())),
                    Tok::PNameLn(_, local) => Ok(Tok::BNode(format!("_:{local}"))),
                    _ => unreachable!(),
                }
            }
            (_, Some(':')) => {
                self.bump();
                self.pname_local(w.to_string())
            }
            // 未命中关键字的裸词 → Word（内建函数名候选；其余位置 parser 拒）
            _ => Ok(Tok::Word(w.to_string())),
        }
    }

    /// PN_LOCAL（[152]，含 PLX 转义 [153-156]；结尾未转义 `.` 归语句结束符不消费——
    /// syntax-rule-terms-bad-02 锚）
    fn pname_local(&mut self, prefix: String) -> Result<Tok, LexError> {
        let mut local = String::new();
        loop {
            match self.peek() {
                Some('\\') => {
                    self.bump();
                    let e = self.bump().ok_or_else(|| self.err("bad local escape"))?;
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
                    ) {
                        return Err(self.err(format!("illegal local escape \\{e}")));
                    }
                    local.push(e);
                }
                Some(c) if c.is_alphanumeric() || matches!(c, '_' | '-' | '%') => {
                    local.push(c);
                    self.bump();
                }
                // '.' 仅在后续仍是 local 字符时属于 PN_LOCAL，否则归语句结束符
                Some('.')
                    if self.peek2().is_some_and(|n| {
                        n.is_alphanumeric() || matches!(n, '_' | '-' | '%' | '\\')
                    }) =>
                {
                    local.push('.');
                    self.bump();
                }
                _ => break,
            }
        }
        if local.is_empty() {
            Ok(Tok::PNameNs(prefix))
        } else {
            Ok(Tok::PNameLn(prefix, local))
        }
    }
}
