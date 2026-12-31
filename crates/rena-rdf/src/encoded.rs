//! EncodedTerm 40B 定长编码（系统架构§5.2 rena-rdf；实体模型.md）
//!
//! 数据兼容性说明：P1 批 A T1 将 StrHash 由 DefaultHasher 近似换为真 SipHash-2-4-128，
//! P0 产生的所有 hash 值随之失效——P0 无落盘数据（纯内存引擎），无需迁移。

use crate::error::RdfError;
use crate::term::{normalize_datatype, BaseDir, Literal, NamedNode, Term};
use crate::triple_term::TripleTerm;
use siphasher::sip128::{Hasher128, SipHasher24};
use std::hash::Hasher;

/// 判别式：高 8 bit 类别 + 低 32 bit 预留
pub const TAG_NAMED_NODE: u8 = 0x00;
pub const TAG_BLANK_NODE: u8 = 0x01;
pub const TAG_LITERAL_INLINE: u8 = 0x02;
pub const TAG_LITERAL_HASH: u8 = 0x03;
/// 批 Q1 起启用（ADR-Q1 结构内容哈希，判等键语义；disk 写入口由 NodeStore 拒绝）：
/// v2 才启用真编码；解码路径遇 0x04 维持 unreachable（v1 数据不可能出现）
pub const TAG_TRIPLE_TERM: u8 = 0x04;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EncodedTerm {
    tag: u8,
    _reserved: [u8; 7],
    payload: [u8; 32],
}

const _: [(); 40] = [(); std::mem::size_of::<EncodedTerm>()]; // 编译期 40B 断言

/// 租户 salt（实体模型.md Tenant.salt，16B）；混入 StrHash 输入防跨租户碰撞
pub type TenantSalt = [u8; 16];

/// v1 确定性派生（v2 由 rena-server 租户注册表生成随机 salt 下发）
pub fn tenant_salt(tenant: u32) -> TenantSalt {
    let mut s = [0u8; 16];
    let t = tenant.to_le_bytes();
    for i in 0..4 {
        s[i * 4..i * 4 + 4].copy_from_slice(&t);
        s[i * 4] ^= 0xA5; // 域分隔，避免 tenant=0 全零 salt
    }
    s
}

/// 真 SipHash-2-4-128（清除 P0 简化②：DefaultHasher 近似）
pub(crate) fn str_hash(s: &str, salt: &TenantSalt) -> u128 {
    hash_bytes(s.as_bytes(), salt)
}

/// 帧文本哈希公开桥（批 CE Wave 2a，P3 #15：rena-storage tt 成员槽
/// 用——字面量成员一律帧文本哈希，不经 inline 臂；hash 输入不变量同源）
pub fn hash_frame_text(text: &str, salt: &TenantSalt) -> u128 {
    str_hash(text, salt)
}

/// 字节串哈希（批 Q1：Triple 结构 canonical 编码用）
pub(crate) fn hash_bytes(b: &[u8], salt: &TenantSalt) -> u128 {
    let mut h = SipHasher24::new_with_keys(
        u64::from_le_bytes(salt[..8].try_into().unwrap()),
        u64::from_le_bytes(salt[8..].try_into().unwrap()),
    );
    h.write(b);
    h.finish128().as_u128()
}

fn str_hash_bytes(b: &[u8], salt: &TenantSalt) -> u128 {
    hash_bytes(b, salt)
}

impl From<&Term> for EncodedTerm {
    fn from(term: &Term) -> Self {
        Self::encode(term, &tenant_salt(0)).expect("non-triple terms always encode")
    }
}

impl EncodedTerm {
    /// 零克隆直接对 NamedNode IRI 编码（与 `encode(&Term::NamedNode(..))` 逐字节一致）
    pub fn encode_named_node(iri: &str, salt: &TenantSalt) -> Self {
        let mut payload = [0u8; 32];
        payload[..16].copy_from_slice(&str_hash(iri, salt).to_le_bytes());
        Self {
            tag: TAG_NAMED_NODE,
            _reserved: [0; 7],
            payload,
        }
    }

    /// 零克隆直接对 BlankNode 标签编码（与 `encode(&Term::BlankNode(..))` 逐字节一致）
    pub fn encode_blank_node(label: &str, salt: &TenantSalt) -> Self {
        let mut payload = [0u8; 32];
        payload[..16].copy_from_slice(&str_hash(label, salt).to_le_bytes());
        Self {
            tag: TAG_BLANK_NODE,
            _reserved: [0; 7],
            payload,
        }
    }

    /// 零克隆直接对借用字面量字段编码（与 `encode_for_format(&Term::Literal(..), salt, v7)` 逐字节一致）
    pub fn encode_literal_borrowed(
        lex: &str,
        dt: Option<&str>,
        lang: Option<&str>,
        dir: Option<BaseDir>,
        salt: &TenantSalt,
        v7: bool,
        scratch: &mut String,
    ) -> Result<Self, RdfError> {
        let mut payload = [0u8; 32];
        let dt_norm = match dt {
            Some(d) if d == crate::term::XSD_STRING => None,
            other => other,
        };
        let simple = dt_norm.is_none() && lang.is_none() && dir.is_none();
        let b = lex.as_bytes();
        let tag = if simple && b.len() <= 22 && (!v7 || !b.contains(&0)) {
            payload[..b.len()].copy_from_slice(b);
            TAG_LITERAL_INLINE
        } else {
            write_literal_frame_text_into(scratch, lex, dt_norm, lang, dir);
            payload[..16].copy_from_slice(&str_hash(scratch, salt).to_le_bytes());
            TAG_LITERAL_HASH
        };
        Ok(Self {
            tag,
            _reserved: [0; 7],
            payload,
        })
    }

    /// tenant_salt 混入（防跨租户碰撞，深查 02 §4.2.2）。
    /// 批 Q1 起 Triple 可编码（结构内容哈希）；批 Q2 起携带 dt/lang/dir 的字面量
    /// 帧化哈希（Debt #66 保真）。
    pub fn encode(term: &Term, salt: &TenantSalt) -> Result<Self, RdfError> {
        Self::encode_for_format(term, salt, false)
    }

    /// 按存储格式代次编码 Term：
    /// - `v7 == false`（`v4..v6` 只读/迁移兼容）：保留 `<= 22B` simple literal 与 `51B`（`tag + payload[..16]`）TT 哈希；
    /// - `v7 == true`（`v7` 格式，`#151`）：
    ///   - 规则 B：`TAG_LITERAL_INLINE` 严禁 `\u0000` 字节，含 `\u0000` 的简单字面量强制走 `TAG_LITERAL_HASH` + `frame_text` 入典；
    ///   - `TripleTerm` 按成员 `[tag(1) + payload(32)] * 3 = 99B` 全载荷递归哈希，彻底消除 `17..=22B` 截断别名。
    pub fn encode_for_format(term: &Term, salt: &TenantSalt, v7: bool) -> Result<Self, RdfError> {
        let mut payload = [0u8; 32];
        let tag = match term {
            Term::NamedNode(nn) => {
                payload[..16].copy_from_slice(&str_hash(&nn.0, salt).to_le_bytes());
                TAG_NAMED_NODE
            }
            Term::BlankNode(b) => {
                payload[..16].copy_from_slice(&str_hash(b, salt).to_le_bytes());
                TAG_BLANK_NODE
            }
            Term::Literal(l) => {
                // 批 Q2 / ADR-Q2-1（Debt #66）：inline 槽仅收 simple literal（无
                // dt/lang/dir——xsd:string 经 normalize 视同 None）；携带任一属性的
                // 字面量一律走 hash 路径，hash 输入 = 描述子帧文本（frame_text），
                // strings 表落同帧——判等键 = 帧文本哈希，dt/lang/dir 全程保真。
                // `#151 v7` 补充：含 `\u0000` 的 simple literal 严禁走 zero-padded inline，
                // 必须经 TAG_LITERAL_HASH + frame_text 无损入典。
                let dt = normalize_datatype(l.datatype.clone());
                let simple = dt.is_none() && l.lang.is_none() && l.dir.is_none();
                let b = l.lexical.as_bytes();
                if simple && b.len() <= 22 && (!v7 || !b.contains(&0)) {
                    payload[..b.len()].copy_from_slice(b);
                    TAG_LITERAL_INLINE
                } else {
                    payload[..16].copy_from_slice(&str_hash(&frame_text(term), salt).to_le_bytes());
                    TAG_LITERAL_HASH
                }
            }
            // 批 Q1 / ADR-Q1：结构内容哈希——三员各自 canonical（v4..v6: 51B; v7: 99B）
            // 再 SipHash（tenant salt 同拌）。嵌套 triple 递归同法。
            Term::Triple(tt) => {
                let cap = if v7 { 99 } else { 51 };
                let payload_prefix = if v7 { 32 } else { 16 };
                let mut canon = Vec::with_capacity(cap);
                let p_term = Term::NamedNode(NamedNode(tt.p.0.clone()));
                for member in [&tt.s, &p_term, &tt.o] {
                    let m = Self::encode_for_format(member, salt, v7)?;
                    canon.push(m.tag);
                    canon.extend_from_slice(&m.payload[..payload_prefix]);
                }
                payload[..16].copy_from_slice(&str_hash_bytes(&canon, salt).to_le_bytes());
                TAG_TRIPLE_TERM
            }
        };
        Ok(Self {
            tag,
            _reserved: [0; 7],
            payload,
        })
    }

    /// v2 启用地标：判别式预留位存在性断言（RDF-031 编译期层面）
    pub const RESERVED_TAG_TRIPLE_TERM: u8 = TAG_TRIPLE_TERM;

    /// payload 前 16B 转 u128（供字典 StrLookup 反查 / 测试比对）。
    /// 仅 hash 类变体（NamedNode/BlankNode/hash 字面量）有 StrHash 语义；
    /// TAG_LITERAL_INLINE 变体的前 16B 是 lexical 原文字节，**不可**作 StrLookup 键。
    pub fn payload_hash(&self) -> u128 {
        u128::from_le_bytes(self.payload[..16].try_into().unwrap())
    }

    /// 编码判别式（TermId type 位来源：63..61 = tag & 0x7）
    pub fn tag(&self) -> u8 {
        self.tag
    }

    /// StrLookup 键：hash 类变体返回 Some(hash)；inline 字面量自带原文返回 None。
    /// 批 Q2 / ADR-Q2-1：TAG_TRIPLE_TERM 的结构哈希同时作 StrLookup 键——strings
    /// 表落 T 帧（frame_text），disk 解码经帧解析还原（disk 写入口已启用）。
    pub fn str_key(&self) -> Option<u128> {
        match self.tag {
            TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH | TAG_TRIPLE_TERM => {
                Some(self.payload_hash())
            }
            _ => None,
        }
    }

    /// 序列化为 40B 定长字节（落盘槽位/WAL DictEntry 用；布局 = tag | reserved | payload）
    pub fn to_bytes(&self) -> [u8; 40] {
        let mut out = [0u8; 40];
        out[0] = self.tag;
        out[1..8].copy_from_slice(&self._reserved);
        out[8..].copy_from_slice(&self.payload);
        out
    }

    /// 从 40B 字节还原（配合 to_bytes；未知 tag 由 to_term 解码路径兜底）
    pub fn from_bytes(b: &[u8; 40]) -> Self {
        Self {
            tag: b[0],
            _reserved: b[1..8].try_into().unwrap(),
            payload: b[8..].try_into().unwrap(),
        }
    }

    /// 还原为逻辑 Term；hash 变体需经 lookup 反查帧文本（批 Q2：strings 表对
    /// LITERAL_HASH/TRIPLE 存 frame_text 帧——帧非法 = 数据损坏，本便捷路径 expect；
    /// 存储侧不 panic 解码走 rena-storage decode_encoded 的帧校验臂）
    pub fn to_term(&self, lookup: impl Fn(u128) -> Option<String>) -> Term {
        let hash = self.payload_hash();
        match self.tag {
            TAG_NAMED_NODE => Term::NamedNode(NamedNode(
                lookup(hash).expect("named node hash must resolve"),
            )),
            TAG_BLANK_NODE => Term::BlankNode(lookup(hash).expect("bnode hash must resolve")),
            TAG_LITERAL_INLINE => {
                let end = self.payload.iter().position(|&b| b == 0).unwrap_or(32);
                Term::Literal(Literal {
                    lexical: String::from_utf8_lossy(&self.payload[..end]).into_owned(),
                    datatype: None,
                    lang: None,

                    dir: None,
                })
            }
            TAG_LITERAL_HASH => {
                let text = lookup(hash).expect("literal hash must resolve");
                parse_frame_text(&text).expect("strings table stores framed literal text")
            }
            // 批 Q2：T 帧递归还原（disk 全链启用后可达）
            TAG_TRIPLE_TERM => {
                let text = lookup(hash).expect("triple term hash must resolve");
                parse_frame_text(&text).expect("strings table stores framed triple text")
            }
            _ => unreachable!("unknown tag"),
        }
    }

    /// 生产存储统一使用的可失败严格解码入口（`v7 = true` 校 `<= 22B` 与全零尾填充）：
    /// 严禁 `from_utf8_lossy`、`expect` 与 `unreachable!` panic，损坏统一返回 `RdfError::{Decode, DictMiss}`
    pub fn try_to_term<E: std::fmt::Display>(
        &self,
        lookup: impl FnMut(u128) -> Result<Option<String>, E>,
    ) -> Result<Term, RdfError> {
        self.try_to_term_for_format(true, lookup)
    }

    /// 按指定格式代次执行严格可失败解码（`v7 == true` 校验 `TAG_LITERAL_INLINE` `end <= 22` 与零尾填充）
    pub fn try_to_term_for_format<E: std::fmt::Display>(
        &self,
        v7: bool,
        mut lookup: impl FnMut(u128) -> Result<Option<String>, E>,
    ) -> Result<Term, RdfError> {
        let hash = self.payload_hash();
        match self.tag {
            TAG_NAMED_NODE => {
                let text = lookup(hash)
                    .map_err(|e| RdfError::Decode(e.to_string()))?
                    .ok_or(RdfError::DictMiss(hash))?;
                Ok(Term::NamedNode(NamedNode(text)))
            }
            TAG_BLANK_NODE => {
                let text = lookup(hash)
                    .map_err(|e| RdfError::Decode(e.to_string()))?
                    .ok_or(RdfError::DictMiss(hash))?;
                Ok(Term::BlankNode(text))
            }
            TAG_LITERAL_INLINE => {
                let end = self.payload.iter().position(|&b| b == 0).unwrap_or(32);
                if v7 && (end > 22 || !self.payload[end..].iter().all(|&b| b == 0)) {
                    return Err(RdfError::Decode(
                        "corrupt v7 inline literal length or non-zero tail padding".into(),
                    ));
                }
                let lexical = std::str::from_utf8(&self.payload[..end])
                    .map_err(|e| RdfError::Decode(format!("invalid UTF-8 inline literal: {e}")))?
                    .to_owned();
                Ok(Term::Literal(Literal {
                    lexical,
                    datatype: None,
                    lang: None,
                    dir: None,
                }))
            }
            TAG_LITERAL_HASH => {
                let text = lookup(hash)
                    .map_err(|e| RdfError::Decode(e.to_string()))?
                    .ok_or(RdfError::DictMiss(hash))?;
                let term = parse_frame_text(&text)
                    .ok_or_else(|| RdfError::Decode("invalid framed literal text".into()))?;
                if !matches!(term, Term::Literal(_)) {
                    return Err(RdfError::Decode(
                        "framed literal payload decoded to non-literal".into(),
                    ));
                }
                Ok(term)
            }
            TAG_TRIPLE_TERM => {
                let text = lookup(hash)
                    .map_err(|e| RdfError::Decode(e.to_string()))?
                    .ok_or(RdfError::DictMiss(hash))?;
                let term = parse_frame_text(&text)
                    .ok_or_else(|| RdfError::Decode("invalid framed triple term text".into()))?;
                if !matches!(term, Term::Triple(_)) {
                    return Err(RdfError::Decode(
                        "framed triple payload decoded to non-triple".into(),
                    ));
                }
                Ok(term)
            }
            other => Err(RdfError::Decode(format!(
                "unknown encoded term tag: {other}"
            ))),
        }
    }
}

/// 将借用字面量描述子帧文本写入可复用缓冲（与 `frame_text(&Term::Literal(..))` 逐字节一致）
pub fn write_literal_frame_text_into(
    out: &mut String,
    lex: &str,
    dt: Option<&str>,
    lang: Option<&str>,
    dir: Option<BaseDir>,
) {
    use std::fmt::Write as _;
    out.clear();
    let dt_s = match dt {
        Some(d) if d == crate::term::XSD_STRING => "",
        Some(d) => d,
        None => "",
    };
    let lang_s = lang.unwrap_or("");
    let dir_s = dir.map(|d| d.as_str()).unwrap_or("");
    let _ = write!(
        out,
        "L{}:{}:{}:{}:{}{}{}{}",
        dt_s.len(),
        lang_s.len(),
        dir_s.len(),
        lex.len(),
        dt_s,
        lang_s,
        dir_s,
        lex
    );
}

/// 描述子帧文本（批 Q2 / ADR-Q2-1，Debt #66）。**不变量：strings 表存储文本 ==
/// hash 输入**——N/B 两侧均为裸文本（str_hash(iri/label)，不进帧）；LITERAL_HASH/
/// TRIPLE 两侧均为本帧文本。本函数对 N/B 亦产帧形态，仅供 T 帧成员递归内嵌用
/// （顶层存储文本对 N/B 不取帧——decode 的 N/B 臂直还原裸文本）。
///
/// 文法（长度前缀为字节数 ASCII 十进制，零转义歧义——lexical/IRI/标签可含任意字符）：
/// - NamedNode：`N<len>:<iri>`
/// - BlankNode：`B<len>:<label>`
/// - Literal：`L<dt_len>:<lang_len>:<dir_len>:<lex_len>:<dt><lang><dir><lexical>`
///   （None 段 = 空串；lexical 亦带长前缀——T 帧内嵌时不可吃余部；dt 经
///   normalize_datatype 归一——xsd:string 视同 simple；lang 标签原样——Term 派生
///   Eq 大小写敏感，存储判等键与之同口径）
/// - Triple：`T` + s 帧 + p 帧（必为 N 帧）+ o 帧（成员递归）
pub fn frame_text(t: &Term) -> String {
    match t {
        Term::NamedNode(nn) => format!("N{}:{}", nn.0.len(), nn.0),
        Term::BlankNode(b) => format!("B{}:{}", b.len(), b),
        Term::Literal(l) => {
            let dt = normalize_datatype(l.datatype.clone());
            let dt_s = dt.as_ref().map(|d| d.0.as_str()).unwrap_or("");
            let lang_s = l.lang.as_deref().unwrap_or("");
            let dir_s = l.dir.map(|d| d.as_str()).unwrap_or("");
            format!(
                "L{}:{}:{}:{}:{}{}{}{}",
                dt_s.len(),
                lang_s.len(),
                dir_s.len(),
                l.lexical.len(),
                dt_s,
                lang_s,
                dir_s,
                l.lexical
            )
        }
        Term::Triple(tt) => {
            let s = frame_text(tt.s());
            let p = frame_text(&Term::NamedNode(tt.p.clone()));
            let o = frame_text(tt.o());
            format!("T{s}{p}{o}")
        }
    }
}

/// 帧文本还原（frame_text 逆变换）；非法帧 → None（调用侧映射 Corruption，不 panic）
pub fn parse_frame_text(s: &str) -> Option<Term> {
    let b = s.as_bytes();
    let mut pos = 0usize;
    let t = parse_frame_at(b, &mut pos)?;
    if pos != b.len() {
        return None; // 尾部多余字节 = 帧损坏
    }
    Some(t)
}

/// 读 `<len>:` 长度前缀并推进游标
fn read_frame_len(b: &[u8], pos: &mut usize) -> Option<usize> {
    let start = *pos;
    while *pos < b.len() && b[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == start || *pos >= b.len() || b[*pos] != b':' {
        return None;
    }
    let len: usize = std::str::from_utf8(&b[start..*pos]).ok()?.parse().ok()?;
    *pos += 1; // 冒号
    Some(len)
}

/// 取 len 字节字段并推进游标
fn take_frame_field<'a>(b: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    if *pos + len > b.len() {
        return None;
    }
    let field = &b[*pos..*pos + len];
    *pos += len;
    Some(field)
}

/// 读 `<len>:<bytes>` 单字段（N/B 帧用）
fn read_frame_field<'a>(b: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = read_frame_len(b, pos)?;
    take_frame_field(b, pos, len)
}

fn parse_frame_at(b: &[u8], pos: &mut usize) -> Option<Term> {
    match *b.get(*pos)? {
        b'N' => {
            *pos += 1;
            let f = read_frame_field(b, pos)?;
            Some(Term::NamedNode(NamedNode(
                String::from_utf8(f.to_vec()).ok()?,
            )))
        }
        b'B' => {
            *pos += 1;
            let f = read_frame_field(b, pos)?;
            Some(Term::BlankNode(String::from_utf8(f.to_vec()).ok()?))
        }
        b'L' => {
            // 头部四长度先行，载荷随后顺序排列（与 frame_text 写出布局镜像）
            *pos += 1;
            let dl = read_frame_len(b, pos)?;
            let ll = read_frame_len(b, pos)?;
            let rl = read_frame_len(b, pos)?;
            let xl = read_frame_len(b, pos)?;
            let dt = take_frame_field(b, pos, dl)?;
            let lang = take_frame_field(b, pos, ll)?;
            let dir = take_frame_field(b, pos, rl)?;
            let lex = take_frame_field(b, pos, xl)?;
            let lexical = String::from_utf8(lex.to_vec()).ok()?;
            let datatype = if dt.is_empty() {
                None
            } else {
                Some(NamedNode(String::from_utf8(dt.to_vec()).ok()?))
            };
            let lang = if lang.is_empty() {
                None
            } else {
                Some(String::from_utf8(lang.to_vec()).ok()?)
            };
            let dir = match dir {
                b"" => None,
                b"ltr" => Some(BaseDir::Ltr),
                b"rtl" => Some(BaseDir::Rtl),
                _ => return None, // 非法方向值 = 帧损坏
            };
            Some(Term::Literal(Literal {
                lexical,
                datatype,
                lang,
                dir,
            }))
        }
        b'T' => {
            *pos += 1;
            let s = parse_frame_at(b, pos)?;
            let p = parse_frame_at(b, pos)?;
            let o = parse_frame_at(b, pos)?;
            let Term::NamedNode(p) = p else {
                return None; // 谓语员非 NamedNode = 帧损坏
            };
            Some(Term::Triple(std::sync::Arc::new(TripleTerm::new(s, p, o))))
        }
        _ => None,
    }
}
