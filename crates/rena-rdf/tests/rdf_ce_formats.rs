// 覆盖:§2.1 RDF-046~080（批 CE P3 #10 扩展格式导入四件：HDT/OBO/GraphML/GEXF）
#![cfg(all(
    feature = "format-hdt",
    feature = "format-obo",
    feature = "format-graphml",
    feature = "format-gexf"
))]

use rena_rdf::parser::gexf::GexfParser;
use rena_rdf::parser::graphml::GraphMlParser;
use rena_rdf::parser::hdt::HdtParser;
use rena_rdf::parser::obo::OboParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use std::collections::BTreeSet;
use std::sync::Arc;

// ---------- 通用小件 ----------

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn lit_dt(s: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

fn lit_lang(s: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: Some(lang.into()),
        dir: None,
    })
}

fn parse_all(p: &dyn RdfParser, bytes: &[u8]) -> Vec<Quad> {
    p.parse(bytes)
        .collect::<Result<Vec<_>, _>>()
        .expect("装载应成功")
}

fn parse_err(p: &dyn RdfParser, bytes: &[u8]) -> rena_rdf::RdfError {
    p.parse(bytes)
        .collect::<Result<Vec<_>, _>>()
        .expect_err("装载应 fail-closed")
}

fn by_pred<'a>(quads: &'a [Quad], pred: &str) -> Vec<&'a Quad> {
    quads.iter().filter(|q| q.p.0 == pred).collect()
}

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const OBOINOWL: &str = "http://www.geneontology.org/formats/oboInOwl#";
const GML: &str = "http://rena.dev/ns/graphml#";
const GEXF: &str = "http://rena.dev/ns/gexf#";
const PURL: &str = "http://purl.obolibrary.org/obo";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

// ============================================================
// HDT（RDF-046~057）
// ============================================================

/// 测试内最小 HDT v1 编码器（test-only helper——按 hdt-cpp/hdt-java
/// 实证字节级产出；与解码器共享零代码，官方样本 pyhdt-test.hdt 独立锚定）
mod enc {
    pub fn crc8(buf: &[u8]) -> u8 {
        let mut crc: u8 = 0;
        for &b in buf {
            crc ^= b;
            for _ in 0..8 {
                crc = if crc & 0x80 != 0 {
                    (crc << 1) ^ 0x07
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    pub fn crc16(buf: &[u8]) -> u16 {
        let mut crc: u16 = 0;
        for &b in buf {
            crc ^= b as u16;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xA001
                } else {
                    crc >> 1
                };
            }
        }
        crc
    }

    pub fn crc32c(buf: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in buf {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0x82F6_3B78
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xFFFF_FFFF
    }

    pub fn vbyte(out: &mut Vec<u8>, mut v: u64) {
        while v > 127 {
            out.push((v & 127) as u8);
            v >>= 7;
        }
        out.push((v as u8) | 0x80);
    }

    /// ControlInformation（corrupt=true 时 CRC16 写反值）
    pub fn ci(ctype: u8, format: &str, props: &str, corrupt: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"$HDT");
        out.push(ctype);
        out.extend_from_slice(format.as_bytes());
        out.push(0);
        out.extend_from_slice(props.as_bytes());
        out.push(0);
        let mut crc = crc16(&out);
        if corrupt {
            crc ^= 0xFFFF;
        }
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// LogSequence2：type + numbits + VByte(n) + CRC8 + LSB-first 位打包 + CRC32C
    pub fn logseq(vals: &[u64]) -> Vec<u8> {
        let max = vals.iter().copied().max().unwrap_or(0);
        let numbits = 64 - max.leading_zeros();
        let numbits = numbits as u8;
        let mut out = vec![1u8, numbits];
        vbyte(&mut out, vals.len() as u64);
        let c = crc8(&out);
        out.push(c);
        let nbytes = (numbits as usize * vals.len()).div_ceil(8);
        let mut data = vec![0u8; nbytes];
        for (i, &v) in vals.iter().enumerate() {
            for k in 0..numbits as usize {
                let bit = (v >> k) & 1;
                let bitpos = i * numbits as usize + k;
                data[bitpos / 8] |= (bit as u8) << (bitpos % 8);
            }
        }
        let c32 = crc32c(&data);
        out.extend_from_slice(&data);
        out.extend_from_slice(&c32.to_le_bytes());
        out
    }

    /// BitSequence375 plain
    pub fn bitmap(bits: &[bool]) -> Vec<u8> {
        let mut out = vec![1u8];
        vbyte(&mut out, bits.len() as u64);
        let c = crc8(&out);
        out.push(c);
        let mut data = vec![0u8; bits.len().div_ceil(8)];
        for (i, &b) in bits.iter().enumerate() {
            if b {
                data[i / 8] |= 1 << (i % 8);
            }
        }
        let c32 = crc32c(&data);
        out.extend_from_slice(&data);
        out.extend_from_slice(&c32.to_le_bytes());
        out
    }

    /// PFC 字典段（strings 须已排序；corrupt=true 时段头 CRC8 写反值）
    pub fn pfc(strings: &[String], blocksize: u64, corrupt: bool) -> Vec<u8> {
        let mut text: Vec<u8> = Vec::new();
        let mut ptrs: Vec<u64> = Vec::new();
        let mut prev = String::new();
        for (i, s) in strings.iter().enumerate() {
            if blocksize > 0 && (i as u64).is_multiple_of(blocksize) {
                ptrs.push(text.len() as u64);
                text.extend_from_slice(s.as_bytes());
                text.push(0);
            } else {
                let prefix = prev
                    .bytes()
                    .zip(s.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                vbyte(&mut text, prefix as u64);
                text.extend_from_slice(s.as_bytes()[prefix..].as_ref());
                text.push(0);
            }
            prev = s.clone();
        }
        ptrs.push(text.len() as u64);

        let mut out = vec![2u8];
        vbyte(&mut out, strings.len() as u64);
        vbyte(&mut out, text.len() as u64);
        vbyte(&mut out, blocksize);
        let mut c = crc8(&out);
        if corrupt {
            c ^= 0xFF;
        }
        out.push(c);
        out.extend_from_slice(&logseq(&ptrs));
        let c32 = crc32c(&text);
        out.extend_from_slice(&text);
        out.extend_from_slice(&c32.to_le_bytes());
        out
    }

    /// 整文档：triples = (s,p,o) 字典串形态（IRI 裸串 / "_:b" / "\"lit\"…"）
    pub fn build(triples: &[(&str, &str, &str)], order: &str, triples_fmt: &str) -> Vec<u8> {
        use std::collections::BTreeSet;
        let sset: BTreeSet<&str> = triples.iter().map(|t| t.0).collect();
        let oset: BTreeSet<&str> = triples.iter().map(|t| t.2).collect();
        let shared: Vec<String> = sset.intersection(&oset).map(|s| s.to_string()).collect();
        let subjects: Vec<String> = sset.difference(&oset).map(|s| s.to_string()).collect();
        let objects: Vec<String> = oset.difference(&sset).map(|s| s.to_string()).collect();
        let predicates: Vec<String> = {
            let p: BTreeSet<&str> = triples.iter().map(|t| t.1).collect();
            p.into_iter().map(str::to_string).collect()
        };
        let nshared = shared.len() as u64;
        let sid = |s: &str| -> u64 {
            if let Some(i) = shared.iter().position(|x| x == s) {
                i as u64 + 1
            } else {
                nshared + subjects.iter().position(|x| x == s).unwrap() as u64 + 1
            }
        };
        let oid = |o: &str| -> u64 {
            if let Some(i) = shared.iter().position(|x| x == o) {
                i as u64 + 1
            } else {
                nshared + objects.iter().position(|x| x == o).unwrap() as u64 + 1
            }
        };
        let pid = |p: &str| -> u64 { predicates.iter().position(|x| x == p).unwrap() as u64 + 1 };
        let mut ids: Vec<(u64, u64, u64)> = triples
            .iter()
            .map(|t| (sid(t.0), pid(t.1), oid(t.2)))
            .collect();
        ids.sort();
        ids.dedup();
        // BitmapTriples 结构：Y 流 = 每 (s,p) 组一项；Z 流 = 每三元组一项。
        // bitmapY[g]=1 ⟺ 第 g 个 (s,p) 组是该主语末组；bitmapZ[j]=1 ⟺ 第 j 个
        // 三元组是其 (s,p) 组末项。
        let mut arr_y = Vec::new();
        let mut arr_z = Vec::new();
        let mut bit_y = Vec::new();
        let mut bit_z = Vec::new();
        let mut i = 0;
        while i < ids.len() {
            let (s, p, _) = ids[i];
            let mut j = i;
            while j < ids.len() && ids[j].0 == s && ids[j].1 == p {
                j += 1;
            }
            // 组 [i, j)
            arr_y.push(p);
            bit_y.push(!(j < ids.len() && ids[j].0 == s));
            for (k, item) in ids.iter().enumerate().take(j).skip(i) {
                arr_z.push(item.2);
                bit_z.push(k + 1 == j);
            }
            i = j;
        }

        let mut out = Vec::new();
        out.extend_from_slice(&ci(1, "<http://purl.org/HDT/hdt#HDTv1>", "", false));
        out.extend_from_slice(&ci(2, "ntriples", "length=0;", false));
        out.extend_from_slice(&ci(
            3,
            "<http://purl.org/HDT/hdt#dictionaryFour>",
            "mapping=1;",
            false,
        ));
        for sec in [&shared, &subjects, &predicates, &objects] {
            out.extend_from_slice(&pfc(sec, 8, false));
        }
        out.extend_from_slice(&ci(4, triples_fmt, &format!("order={order};"), false));
        out.extend_from_slice(&bitmap(&bit_y));
        out.extend_from_slice(&bitmap(&bit_z));
        out.extend_from_slice(&logseq(&arr_y));
        out.extend_from_slice(&logseq(&arr_z));
        out
    }
}

// 覆盖:§2.1 RDF-046（四格式 RdfFormat 枚举/Content-Type/扩展名分派 + supports_graphs=false）
#[test]
fn ce_046_format_dispatch() {
    assert_eq!(
        RdfFormat::from_content_type("application/hdt"),
        Some(RdfFormat::Hdt)
    );
    assert_eq!(
        RdfFormat::from_content_type("text/obo"),
        Some(RdfFormat::Obo)
    );
    assert_eq!(
        RdfFormat::from_content_type("application/graphml+xml"),
        Some(RdfFormat::GraphMl)
    );
    assert_eq!(
        RdfFormat::from_content_type("application/gexf+xml"),
        Some(RdfFormat::Gexf)
    );
    assert_eq!(RdfFormat::from_extension("hdt"), Some(RdfFormat::Hdt));
    assert_eq!(RdfFormat::from_extension("obo"), Some(RdfFormat::Obo));
    assert_eq!(
        RdfFormat::from_extension("graphml"),
        Some(RdfFormat::GraphMl)
    );
    assert_eq!(RdfFormat::from_extension("gexf"), Some(RdfFormat::Gexf));
    assert_eq!(HdtParser.format(), RdfFormat::Hdt);
    assert_eq!(OboParser.format(), RdfFormat::Obo);
    assert_eq!(GraphMlParser.format(), RdfFormat::GraphMl);
    assert_eq!(GexfParser.format(), RdfFormat::Gexf);
    assert!(!HdtParser.supports_graphs());
    assert!(!OboParser.supports_graphs());
    assert!(!GraphMlParser.supports_graphs());
    assert!(!GexfParser.supports_graphs());
}

// 覆盖:§2.1 RDF-047（HDT 空库：四段空字典 + 空位图 → 0 quads）
#[test]
fn ce_047_hdt_empty() {
    let bytes = enc::build(&[], "1", "<http://purl.org/HDT/hdt#triplesBitmap>");
    let quads = parse_all(&HdtParser, &bytes);
    assert_eq!(quads.len(), 0);
}

// 覆盖:§2.1 RDF-048（HDT 小图：手卷夹具装载 → 三元组精确集合；默认图）
#[test]
fn ce_048_hdt_small_graph() {
    let bytes = enc::build(
        &[
            ("http://ex.org/a", "http://ex.org/p", "http://ex.org/b"),
            ("http://ex.org/a", "http://ex.org/q", "http://ex.org/c"),
            ("http://ex.org/b", "http://ex.org/p", "http://ex.org/a"),
        ],
        "1",
        "<http://purl.org/HDT/hdt#triplesBitmap>",
    );
    let quads = parse_all(&HdtParser, &bytes);
    let set: BTreeSet<(Term, Term, Term)> = quads
        .iter()
        .map(|q| (q.s.clone(), Term::NamedNode(q.p.clone()), q.o.clone()))
        .collect();
    let expect: BTreeSet<(Term, Term, Term)> = [
        (
            nn("http://ex.org/a"),
            nn("http://ex.org/p"),
            nn("http://ex.org/b"),
        ),
        (
            nn("http://ex.org/a"),
            nn("http://ex.org/q"),
            nn("http://ex.org/c"),
        ),
        (
            nn("http://ex.org/b"),
            nn("http://ex.org/p"),
            nn("http://ex.org/a"),
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(set, expect);
    assert!(quads.iter().all(|q| q.g.is_none()));
}

// 覆盖:§2.1 RDF-049（HDT 共享主宾语段解析：shared 段 id 直引 + 段间偏移）
#[test]
fn ce_049_hdt_shared_section() {
    let bytes = enc::build(
        &[
            (
                "http://ex.org/s1",
                "http://ex.org/p",
                "http://ex.org/shared1",
            ),
            (
                "http://ex.org/shared1",
                "http://ex.org/p",
                "http://ex.org/o1",
            ),
        ],
        "1",
        "<http://purl.org/HDT/hdt#triplesBitmap>",
    );
    let quads = parse_all(&HdtParser, &bytes);
    assert_eq!(quads.len(), 2);
    assert!(quads.contains(&Quad::triple(
        nn("http://ex.org/s1"),
        NamedNode::new("http://ex.org/p"),
        nn("http://ex.org/shared1"),
    )));
    assert!(quads.contains(&Quad::triple(
        nn("http://ex.org/shared1"),
        NamedNode::new("http://ex.org/p"),
        nn("http://ex.org/o1"),
    )));
}

// 覆盖:§2.1 RDF-050（HDT 字面量形态：plain/lang/datatype/xsd:string 归一 + bnode 会话重标签）
#[test]
fn ce_050_hdt_literal_forms() {
    let bytes = enc::build(
        &[
            ("http://ex.org/s", "http://ex.org/p", "\"plain\""),
            ("http://ex.org/s", "http://ex.org/p", "\"lang\"@en"),
            (
                "http://ex.org/s",
                "http://ex.org/p",
                "\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            ),
            (
                "http://ex.org/s",
                "http://ex.org/p",
                "\"canon\"^^<http://www.w3.org/2001/XMLSchema#string>",
            ),
            ("_:b0", "http://ex.org/p", "http://ex.org/x"),
        ],
        "1",
        "<http://purl.org/HDT/hdt#triplesBitmap>",
    );
    let quads = parse_all(&HdtParser, &bytes);
    assert_eq!(quads.len(), 5);
    let s = nn("http://ex.org/s");
    let p = NamedNode::new("http://ex.org/p");
    assert!(quads.contains(&Quad::triple(s.clone(), p.clone(), lit("plain"))));
    assert!(quads.contains(&Quad::triple(s.clone(), p.clone(), lit_lang("lang", "en"))));
    assert!(quads.contains(&Quad::triple(
        s.clone(),
        p.clone(),
        lit_dt("5", "http://www.w3.org/2001/XMLSchema#integer"),
    )));
    // xsd:string 归一：^^xsd:string 与 plain 同 term
    assert!(quads.contains(&Quad::triple(s.clone(), p.clone(), lit("canon"))));
    // bnode 会话重标签：标签含会话段且以 -b0 结尾
    let bnode_quad = quads
        .iter()
        .find(|q| matches!(&q.s, Term::BlankNode(_)))
        .expect("bnode 主语 quad");
    let Term::BlankNode(label) = &bnode_quad.s else {
        unreachable!()
    };
    assert!(label.ends_with("-b0"), "bnode 会话域化标签: {label}");
}

// 覆盖:§2.1 RDF-051（HDT 官方真实文件锁：pyHDT tests/test.hdt 132 三元组
// 全量锚——多块 PFC 前缀压缩/转义字面量/lang/datatype/裸 IRI 字典串）
#[test]
fn ce_051_hdt_official_sample() {
    let bytes = include_bytes!("corpus/hdt/pyhdt-test.hdt");
    let quads = parse_all(&HdtParser, bytes);
    assert_eq!(quads.len(), 132);
    let p1 = NamedNode::new("http://example.org/p1");
    let p3 = NamedNode::new("http://example.org/p3");
    let s1 = nn("http://example.org/s1");
    let s4 = nn("http://example.org/s4");
    assert!(quads.contains(&Quad::triple(
        s1.clone(),
        p1.clone(),
        nn("http://example.org/o001")
    )));
    assert!(quads.contains(&Quad::triple(
        s1.clone(),
        p1.clone(),
        nn("http://example.org/o100")
    )));
    // 字面量形态
    assert!(quads.contains(&Quad::triple(s4.clone(), p3.clone(), lit("a"))));
    assert!(quads.contains(&Quad::triple(s4.clone(), p3.clone(), lit_lang("a", "en"))));
    assert!(quads.contains(&Quad::triple(
        s4.clone(),
        p3.clone(),
        lit_dt("a", "http://example.org/literal"),
    )));
    // xsd:string 归一："a" 与 "a"^^xsd:string 两条同 term quad（集合去重后唯一）
    let canon_count = quads
        .iter()
        .filter(|q| q.s == s4 && q.p == p3 && q.o == lit("a"))
        .count();
    assert_eq!(canon_count, 2);
    // xsd:string 归一：三基元 plain/^^xsd:string 各一对同 term（132−3=129 唯一）
    let unique: std::collections::HashSet<_> = quads.iter().collect();
    assert_eq!(unique.len(), 129);
    // 病理字面量（裸 CR/LF + 未转义引号 + 尾转义反斜杠，lenient 臂）：
    // 字典串 `"a"b'c\<CR><LF>\\"` → 值 = a"b'c\<CR><LF>\
    let patho = lit("a\"b'c\\\r\n\\");
    assert!(quads.contains(&Quad::triple(s4.clone(), p3.clone(), patho)));
}

// 覆盖:§2.1 RDF-052 反例（HDT 截断 fail-closed）
#[test]
fn ce_052_hdt_truncated() {
    let bytes = enc::build(
        &[("http://ex.org/a", "http://ex.org/p", "http://ex.org/b")],
        "1",
        "<http://purl.org/HDT/hdt#triplesBitmap>",
    );
    let half = &bytes[..bytes.len() / 2];
    let e = parse_err(&HdtParser, half);
    assert!(
        e.to_string().contains("截断") || e.to_string().contains("越界"),
        "错误须示截断/越界: {e}"
    );
    // 空输入同样 fail-closed
    parse_err(&HdtParser, b"");
}

// 覆盖:§2.1 RDF-053 反例（HDT PFC 段头 CRC8 坏 → fail-closed）
#[test]
fn ce_053_hdt_bad_crc8() {
    let mut doc = Vec::new();
    doc.extend_from_slice(&enc::ci(1, "<http://purl.org/HDT/hdt#HDTv1>", "", false));
    doc.extend_from_slice(&enc::ci(2, "ntriples", "length=0;", false));
    doc.extend_from_slice(&enc::ci(
        3,
        "<http://purl.org/HDT/hdt#dictionaryFour>",
        "mapping=1;",
        false,
    ));
    doc.extend_from_slice(&enc::pfc(
        &["http://ex.org/a".to_string()],
        8,
        true, // 坏 CRC8
    ));
    let e = parse_err(&HdtParser, &doc);
    assert!(e.to_string().contains("CRC8"), "错误须示 CRC8: {e}");
}

// 覆盖:§2.1 RDF-054 反例（HDT ControlInformation CRC16 坏 → fail-closed）
#[test]
fn ce_054_hdt_bad_crc16() {
    let mut doc = Vec::new();
    doc.extend_from_slice(&enc::ci(1, "<http://purl.org/HDT/hdt#HDTv1>", "", true));
    let e = parse_err(&HdtParser, &doc);
    assert!(e.to_string().contains("CRC16"), "错误须示 CRC16: {e}");
}

// 覆盖:§2.1 RDF-055 反例（HDT 非主流变体 fail-closed：hdt-cpp 官方 literals.hdt
// 的 FM-Index 对象段〔CSD type=4〕——真实文件负例锁）
#[test]
fn ce_055_hdt_fmindex_variant_rejected() {
    let bytes = include_bytes!("corpus/hdt/literals.hdt");
    let e = parse_err(&HdtParser, bytes);
    assert!(e.to_string().contains("非 PFC"), "错误须示变体拒收: {e}");
}

// 覆盖:§2.1 RDF-056 反例（HDT 非 SPO 控件序 fail-closed——Y ordered 断言）
#[test]
fn ce_056_hdt_non_spo_order_rejected() {
    let bytes = enc::build(
        &[("http://ex.org/a", "http://ex.org/p", "http://ex.org/b")],
        "2", // SOP
        "<http://purl.org/HDT/hdt#triplesBitmap>",
    );
    let e = parse_err(&HdtParser, &bytes);
    assert!(e.to_string().contains("控件序"), "错误须示控件序: {e}");
}

// 覆盖:§2.1 RDF-057 反例（HDT 非 BitmapTriples 三元组格式 fail-closed）
#[test]
fn ce_057_hdt_tripleslist_rejected() {
    let bytes = enc::build(
        &[("http://ex.org/a", "http://ex.org/p", "http://ex.org/b")],
        "1",
        "<http://purl.org/HDT/hdt#triplesList>",
    );
    let e = parse_err(&HdtParser, &bytes);
    assert!(
        e.to_string().contains("BitmapTriples"),
        "错误须示格式拒收: {e}"
    );
}

// ============================================================
// OBO（RDF-058~067）
// ============================================================

const MINI_OBO: &str = include_str!("corpus/obo/mini.obo");

fn obo_quads() -> Vec<Quad> {
    parse_all(&OboParser, MINI_OBO.as_bytes())
}

fn test_iri(id: &str) -> Term {
    nn(&format!("{PURL}/{}", id.replace(':', "_")))
}

// 覆盖:§2.1 RDF-058（OBO Term 基本面：owl:Class + rdfs:label + IAO def + def 内嵌 xref）
#[test]
fn ce_058_obo_term_basics() {
    let quads = obo_quads();
    let t1 = test_iri("TEST:0001");
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{OWL}Class")),
    )));
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{RDFS}label")),
        lit("test term"),
    )));
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{PURL}/IAO_0000115")),
        lit("A test term."),
    )));
    // def 内嵌 [xrefs] → hasDbXref（v1 简化挂宿主）
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{OBOINOWL}hasDbXref")),
        lit("TEST:xref1"),
    )));
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{OBOINOWL}hasDbXref")),
        lit("PMID:999"),
    )));
}

// 覆盖:§2.1 RDF-059（OBO is_a → subClassOf；relationship → ObjectSomeValuesFrom
// restriction bnode 四件组）
#[test]
fn ce_059_obo_isa_relationship() {
    let quads = obo_quads();
    let t1 = test_iri("TEST:0001");
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{RDFS}subClassOf")),
        test_iri("TEST:0000"),
    )));
    // relationship: TEST:part_of TEST:0002 → restriction
    let sub = by_pred(&quads, &format!("{RDFS}subClassOf"));
    let restr = sub
        .iter()
        .find(|q| q.s == t1 && matches!(&q.o, Term::BlankNode(_)))
        .expect("restriction subClassOf");
    let b = restr.o.clone();
    assert!(quads.contains(&Quad::triple(
        b.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{OWL}Restriction")),
    )));
    assert!(quads.contains(&Quad::triple(
        b.clone(),
        NamedNode::new(format!("{OWL}onProperty")),
        test_iri("TEST:part_of"),
    )));
    assert!(quads.contains(&Quad::triple(
        b.clone(),
        NamedNode::new(format!("{OWL}someValuesFrom")),
        test_iri("TEST:0002"),
    )));
}

// 覆盖:§2.1 RDF-060（OBO intersection_of → equivalentClass + intersectionOf
// RDF 表；两词形态成员 = restriction）
#[test]
fn ce_060_obo_intersection() {
    let quads = obo_quads();
    let t2 = test_iri("TEST:0002");
    let eq = by_pred(&quads, &format!("{OWL}equivalentClass"))
        .into_iter()
        .find(|q| q.s == t2 && matches!(&q.o, Term::BlankNode(_)))
        .expect("equivalentClass bnode")
        .o
        .clone();
    let head = by_pred(&quads, &format!("{OWL}intersectionOf"))
        .into_iter()
        .find(|q| q.s == eq)
        .expect("intersectionOf")
        .o
        .clone();
    // 表链：两成员（类 TEST:0000 + restriction）
    let mut members = Vec::new();
    let mut cur = head;
    loop {
        let cell = by_pred(&quads, RDF_FIRST)
            .into_iter()
            .find(|q| q.s == cur)
            .expect("first");
        members.push(cell.o.clone());
        let rest = by_pred(&quads, RDF_REST)
            .into_iter()
            .find(|q| q.s == cur)
            .expect("rest")
            .o
            .clone();
        if rest == nn(RDF_NIL) {
            break;
        }
        cur = rest;
    }
    assert_eq!(members.len(), 2);
    assert_eq!(members[0], test_iri("TEST:0000"));
    // 第二成员 = restriction bnode（onProperty part_of / someValuesFrom 0001）
    let Term::BlankNode(_) = members[1] else {
        panic!("第二成员须为 restriction bnode")
    };
    assert!(quads.contains(&Quad::triple(
        members[1].clone(),
        NamedNode::new(format!("{OWL}onProperty")),
        test_iri("TEST:part_of"),
    )));
    assert!(quads.contains(&Quad::triple(
        members[1].clone(),
        NamedNode::new(format!("{OWL}someValuesFrom")),
        test_iri("TEST:0001"),
    )));
}

// 覆盖:§2.1 RDF-061（OBO union_of / equivalent_to / disjoint_from 同族）
#[test]
fn ce_061_obo_union_equiv_disjoint() {
    let quads = obo_quads();
    let t4 = test_iri("TEST:0004");
    // union_of 两成员
    let eq = by_pred(&quads, &format!("{OWL}equivalentClass"))
        .into_iter()
        .find(|q| q.s == t4)
        .expect("equivalentClass")
        .o
        .clone();
    let head = by_pred(&quads, &format!("{OWL}unionOf"))
        .into_iter()
        .find(|q| q.s == eq)
        .expect("unionOf")
        .o
        .clone();
    let first = by_pred(&quads, RDF_FIRST)
        .into_iter()
        .find(|q| q.s == head)
        .expect("first");
    assert_eq!(first.o, test_iri("TEST:0000"));
    let t2 = test_iri("TEST:0002");
    assert!(quads.contains(&Quad::triple(
        t2.clone(),
        NamedNode::new(format!("{OWL}equivalentClass")),
        test_iri("TEST:0099"),
    )));
    assert!(quads.contains(&Quad::triple(
        t2.clone(),
        NamedNode::new(format!("{OWL}disjointWith")),
        test_iri("TEST:0003"),
    )));
}

// 覆盖:§2.1 RDF-062（OBO synonym 四 scope + 无 scope 兜底 + xref + 废弃标记）
#[test]
fn ce_062_obo_synonym_xref_obsolete() {
    let quads = obo_quads();
    let t1 = test_iri("TEST:0001");
    for (pred, text) in [
        ("hasExactSynonym", "trial"),
        ("hasBroadSynonym", "wide"),
        ("hasNarrowSynonym", "narrow one"),
        ("hasRelatedSynonym", "loose"),
        ("hasSynonym", "no scope"),
    ] {
        assert!(
            quads.contains(&Quad::triple(
                t1.clone(),
                NamedNode::new(format!("{OBOINOWL}{pred}")),
                lit(text),
            )),
            "缺 {pred} {text}"
        );
    }
    // synonym 内嵌 xref
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{OBOINOWL}hasDbXref")),
        lit("X:1"),
    )));
    // 顶层 xref
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{OBOINOWL}hasDbXref")),
        lit("PMID:12345"),
    )));
    // is_obsolete: true → owl:deprecated typed；false（0001 未标）不产
    let t5 = test_iri("TEST:0005");
    assert!(quads.contains(&Quad::triple(
        t5.clone(),
        NamedNode::new(format!("{OWL}deprecated")),
        lit_dt("true", &format!("{XSD}boolean")),
    )));
    assert!(by_pred(&quads, &format!("{OWL}deprecated"))
        .iter()
        .all(|q| q.s == t5));
}

// 覆盖:§2.1 RDF-063（OBO namespace/subset/comment 词汇映射）
#[test]
fn ce_063_obo_misc_vocab() {
    let quads = obo_quads();
    let t1 = test_iri("TEST:0001");
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{OBOINOWL}hasOBONamespace")),
        lit("testing"),
    )));
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{OBOINOWL}inSubset")),
        lit("high"),
    )));
    assert!(quads.contains(&Quad::triple(
        t1.clone(),
        NamedNode::new(format!("{RDFS}comment")),
        lit("a comment"),
    )));
}

// 覆盖:§2.1 RDF-064（OBO Typedef：ObjectProperty + subPropertyOf + domain/range
// + inverseOf + transitive/symmetric）
#[test]
fn ce_064_obo_typedef() {
    let quads = obo_quads();
    let p = test_iri("TEST:part_of");
    assert!(quads.contains(&Quad::triple(
        p.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{OWL}ObjectProperty")),
    )));
    assert!(quads.contains(&Quad::triple(
        p.clone(),
        NamedNode::new(format!("{RDFS}subPropertyOf")),
        test_iri("TEST:related_to"),
    )));
    assert!(quads.contains(&Quad::triple(
        p.clone(),
        NamedNode::new(format!("{RDFS}domain")),
        test_iri("TEST:0000"),
    )));
    assert!(quads.contains(&Quad::triple(
        p.clone(),
        NamedNode::new(format!("{RDFS}range")),
        test_iri("TEST:0001"),
    )));
    assert!(quads.contains(&Quad::triple(
        p.clone(),
        NamedNode::new(format!("{OWL}inverseOf")),
        test_iri("TEST:has_part"),
    )));
    assert!(quads.contains(&Quad::triple(
        p.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{OWL}TransitiveProperty")),
    )));
    let r = test_iri("TEST:related_to");
    assert!(quads.contains(&Quad::triple(
        r.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{OWL}SymmetricProperty")),
    )));
}

// 覆盖:§2.1 RDF-065（OBO Instance：NamedIndividual + instance_of→rdf:type +
// property_value 双形态〔typed 字面量 / IRI〕）
#[test]
fn ce_065_obo_instance() {
    let quads = obo_quads();
    let i = test_iri("TEST:inst1");
    assert!(quads.contains(&Quad::triple(
        i.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{OWL}NamedIndividual")),
    )));
    assert!(quads.contains(&Quad::triple(
        i.clone(),
        NamedNode::new(RDF_TYPE),
        test_iri("TEST:0001"),
    )));
    assert!(quads.contains(&Quad::triple(
        i.clone(),
        NamedNode::new(format!("{PURL}/TEST_has_val")),
        lit_dt("42", &format!("{XSD}integer")),
    )));
    assert!(quads.contains(&Quad::triple(
        i.clone(),
        NamedNode::new(format!("{PURL}/TEST_linked")),
        test_iri("TEST:inst2"),
    )));
}

// 覆盖:§2.1 RDF-066（OBO 未知 tag 忽略 + 统计计数；头段忽略；精确 quad 总数锁）
#[test]
fn ce_066_obo_unknown_tag_stats() {
    let (quads, stats) = OboParser::parse_with_stats(MINI_OBO.as_bytes()).expect("装载");
    assert_eq!(stats.unknown_tags.get("unknown_tag_zzz"), Some(&1));
    assert_eq!(stats.terms, 6);
    assert_eq!(stats.typedefs, 2);
    assert_eq!(stats.instances, 1);
    // 全夹具精确总数锁（手工点算：2+19+14+2+8+3 Term 族 + 7+3 Typedef + 5 Instance）
    assert_eq!(quads.len(), 63, "总数锁漂移——检查映射面变化");
}

// 覆盖:§2.1 RDF-067 反例（OBO stanza 缺 id / 无冒号行 / 未知 stanza 头 fail-closed）
#[test]
fn ce_067_obo_fail_closed() {
    let e = parse_err(&OboParser, b"[Term]\nname: no id\n");
    assert!(e.to_string().contains("id"), "{e}");
    let e = parse_err(&OboParser, b"[Term]\nid: T:1\nbad_line_without_colon\n");
    assert!(e.to_string().contains("冒号"), "{e}");
    let e = parse_err(&OboParser, b"[Bogus]\nid: T:1\n");
    assert!(e.to_string().contains("stanza"), "{e}");
    // 引号未闭合
    let e = parse_err(&OboParser, b"[Term]\nid: T:1\ndef: \"unclosed [X:1]\n");
    assert!(e.to_string().contains("闭合"), "{e}");
}

// ============================================================
// GraphML（RDF-068~075）
// ============================================================

const MINI_GRAPHML: &str = include_str!("corpus/graphml/mini.graphml");

fn gml_quads() -> Vec<Quad> {
    parse_all(&GraphMlParser, MINI_GRAPHML.as_bytes())
}

// 覆盖:§2.1 RDF-068（GraphML 基本面：node 类型 + id 字面量；绝对 IRI 节点直用）
#[test]
fn ce_068_graphml_nodes() {
    let quads = gml_quads();
    let alice = nn("http://example.org/alice");
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{GML}node")),
    )));
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(format!("{GML}id")),
        lit("http://example.org/alice"),
    )));
    // bob 为 bnode：经 connects 宾语定位
    let e1 = by_pred(&quads, &format!("{GML}connects"))
        .into_iter()
        .find(|q| q.s == alice)
        .expect("alice 出边");
    let Term::BlankNode(_) = &e1.o else {
        panic!("bob 须为 bnode")
    };
    assert!(quads.contains(&Quad::triple(
        e1.o.clone(),
        NamedNode::new(format!("{GML}id")),
        lit("bob"),
    )));
}

// 覆盖:§2.1 RDF-069（GraphML typed data：int/boolean/double/string → xsd 字面量；
// attr.name 谓语命名；default 适用）
#[test]
fn ce_069_graphml_typed_data() {
    let quads = gml_quads();
    let alice = nn("http://example.org/alice");
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(format!("{GML}color")),
        lit("red"),
    )));
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(format!("{GML}size")),
        lit_dt("42", &format!("{XSD}integer")),
    )));
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(format!("{GML}active")),
        lit_dt("true", &format!("{XSD}boolean")),
    )));
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(format!("{GML}ratio")),
        lit_dt("0.5", &format!("{XSD}double")),
    )));
    // default 适用：alice/bob 均未写 tag → 补 "untagged"
    let bob = by_pred(&quads, &format!("{GML}id"))
        .into_iter()
        .find(|q| q.o == lit("bob"))
        .expect("bob id")
        .s
        .clone();
    assert!(quads.contains(&Quad::triple(
        alice.clone(),
        NamedNode::new(format!("{GML}tag")),
        lit("untagged"),
    )));
    assert!(quads.contains(&Quad::triple(
        bob.clone(),
        NamedNode::new(format!("{GML}tag")),
        lit("untagged"),
    )));
}

// 覆盖:§2.1 RDF-070（GraphML 边属性 RDF-star 注解：<<s p o>> weight/id——
// 批 Q1 triple term 通路展示位）
#[test]
fn ce_070_graphml_edge_rdfstar() {
    let quads = gml_quads();
    let alice = nn("http://example.org/alice");
    let e1 = by_pred(&quads, &format!("{GML}connects"))
        .into_iter()
        .find(|q| q.s == alice)
        .expect("connects")
        .clone();
    let ann = Term::Triple(Arc::new(TripleTerm::new(
        e1.s.clone(),
        e1.p.clone(),
        e1.o.clone(),
    )));
    // edge id 注解
    assert!(quads.contains(&Quad::triple(
        ann.clone(),
        NamedNode::new(format!("{GML}id")),
        lit("edge1"),
    )));
    // typed weight 注解
    assert!(quads.contains(&Quad::triple(
        ann.clone(),
        NamedNode::new(format!("{GML}weight")),
        lit_dt("1.5", &format!("{XSD}double")),
    )));
    // 注解主体 triple term 的内部结构精确断言
    let Term::Triple(tt) = &ann else {
        unreachable!()
    };
    assert_eq!(tt.s().clone(), alice);
    assert_eq!(tt.p.0, format!("{GML}connects"));
}

// 覆盖:§2.1 RDF-071（GraphML 指定 key 谓语映射：attr.name="predicate" 的 edge
// data → graphml:edge/{值} 谓语，该 data 消费不再注解）
#[test]
fn ce_071_graphml_predicate_key_mapping() {
    let quads = gml_quads();
    let alice = nn("http://example.org/alice");
    let bob = by_pred(&quads, &format!("{GML}id"))
        .into_iter()
        .find(|q| q.o == lit("bob"))
        .expect("bob")
        .s
        .clone();
    // 映射谓语结构三元组
    assert!(quads.contains(&Quad::triple(
        bob.clone(),
        NamedNode::new(format!("{GML}edge/knows")),
        alice.clone(),
    )));
    // 消费的 data 不再产注解
    let ann = Term::Triple(Arc::new(TripleTerm::new(
        bob.clone(),
        NamedNode::new(format!("{GML}edge/knows")),
        alice.clone(),
    )));
    assert!(!quads
        .iter()
        .any(|q| q.s == ann && q.p.0 == format!("{GML}predicate")));
    // weight 注解仍在
    assert!(quads.contains(&Quad::triple(
        ann.clone(),
        NamedNode::new(format!("{GML}weight")),
        lit_dt("2.0", &format!("{XSD}double")),
    )));
    // 全夹具总数锁（alice 7 + bob 4 + edge1 3 + edge2 2 = 16）
    assert_eq!(quads.len(), 16, "总数锁漂移——检查映射面变化");
}

// 覆盖:§2.1 RDF-072（GraphML node 嵌套 graph 展平 + 未知扩展元素子树忽略）
#[test]
fn ce_072_graphml_nested_and_extension() {
    let src = r#"<?xml version="1.0"?>
<graphml xmlns="http://graphml.graphdrawing.org/xmlns"
         xmlns:y="http://www.yworks.com/xml/graphml">
  <graph id="G" edgedefault="directed">
    <node id="outer">
      <y:ShapeNode><y:Geometry height="30"/></y:ShapeNode>
      <graph id="sub">
        <node id="inner"/>
      </graph>
    </node>
    <edge source="outer" target="inner"/>
  </graph>
</graphml>"#;
    let quads = parse_all(&GraphMlParser, src.as_bytes());
    // 两节点 + 一条 connects；yFiles 扩展零产出
    assert!(!quads
        .iter()
        .any(|q| q.p.0.contains("Geometry") || q.o == lit("30")));
    let connects = by_pred(&quads, &format!("{GML}connects"));
    assert_eq!(connects.len(), 1);
    let inner_id = quads
        .iter()
        .filter(|q| q.o == lit("inner") && q.p.0 == format!("{GML}id"))
        .count();
    assert_eq!(inner_id, 1);
}

// 覆盖:§2.1 RDF-073（GraphML 绝对 IRI node id → NamedNode；非 IRI → bnode）
#[test]
fn ce_073_graphml_id_policy() {
    let src = r#"<?xml version="1.0"?>
<graphml><graph edgedefault="directed">
  <node id="urn:example:n1"/>
  <node id="plainid"/>
</graph></graphml>"#;
    let quads = parse_all(&GraphMlParser, src.as_bytes());
    assert!(quads.iter().any(|q| q.s == nn("urn:example:n1")));
    let plain = quads
        .iter()
        .find(|q| q.o == lit("plainid") && q.p.0 == format!("{GML}id"))
        .expect("plainid");
    let Term::BlankNode(label) = &plain.s else {
        panic!("非 IRI id 须为 bnode")
    };
    assert!(label.ends_with("-n-plainid"), "{label}");
}

// 覆盖:§2.1 RDF-074 反例（GraphML edge 引用未声明 node / node id 重复 /
// data 引用未声明 key —— fail-closed）
#[test]
fn ce_074_graphml_referential_fail_closed() {
    let e = parse_err(
        &GraphMlParser,
        br#"<graphml><graph edgedefault="directed">
  <node id="a"/><edge source="a" target="ghost"/>
</graph></graphml>"#,
    );
    assert!(e.to_string().contains("未声明 node"), "{e}");
    let e = parse_err(
        &GraphMlParser,
        br#"<graphml><graph edgedefault="directed">
  <node id="a"/><node id="a"/>
</graph></graphml>"#,
    );
    assert!(e.to_string().contains("重复"), "{e}");
    let e = parse_err(
        &GraphMlParser,
        br#"<graphml><graph edgedefault="directed">
  <node id="a"><data key="undeclared">v</data></node>
</graph></graphml>"#,
    );
    assert!(e.to_string().contains("未声明"), "{e}");
}

// 覆盖:§2.1 RDF-075 反例（GraphML 坏 XML / 标签错配 / edge 缺 source fail-closed）
#[test]
fn ce_075_graphml_bad_xml() {
    parse_err(
        &GraphMlParser,
        br#"<graphml><graph><node id="a"></graphml>"#,
    );
    let e = parse_err(
        &GraphMlParser,
        br#"<graphml><graph><edge target="b"/></graph></graphml>"#,
    );
    assert!(e.to_string().contains("source/target"), "{e}");
    // 空文档
    parse_err(&GraphMlParser, b"");
}

// ============================================================
// GEXF（RDF-076~080）
// ============================================================

const MINI_GEXF: &str = include_str!("corpus/gexf/mini.gexf");

fn gexf_quads() -> Vec<Quad> {
    parse_all(&GexfParser, MINI_GEXF.as_bytes())
}

/// 经 label 定位 node 资源
fn gexf_node_by_label(quads: &[Quad], label: &str) -> Term {
    quads
        .iter()
        .find(|q| q.p.0 == format!("{RDFS}label") && q.o == lit(label))
        .unwrap_or_else(|| panic!("node label {label}"))
        .s
        .clone()
}

// 覆盖:§2.1 RDF-076（GEXF 基本面：node 类型/id/label + edge 结构三元组
// gexf:connects）
#[test]
fn ce_076_gexf_basics() {
    let quads = gexf_quads();
    let n1 = gexf_node_by_label(&quads, "Alice");
    let n2 = gexf_node_by_label(&quads, "Bob");
    assert!(quads.contains(&Quad::triple(
        n1.clone(),
        NamedNode::new(RDF_TYPE),
        nn(&format!("{GEXF}node")),
    )));
    assert!(quads.contains(&Quad::triple(
        n1.clone(),
        NamedNode::new(format!("{GEXF}id")),
        lit("n1"),
    )));
    assert!(quads.contains(&Quad::triple(
        n1.clone(),
        NamedNode::new(format!("{GEXF}connects")),
        n2.clone(),
    )));
}

// 覆盖:§2.1 RDF-077（GEXF attributes 声明：title 谓语命名 + typed attvalue
// 〔integer/double〕+ default 适用〔boolean〕）
#[test]
fn ce_077_gexf_attributes() {
    let quads = gexf_quads();
    let n1 = gexf_node_by_label(&quads, "Alice");
    let n2 = gexf_node_by_label(&quads, "Bob");
    assert!(quads.contains(&Quad::triple(
        n1.clone(),
        NamedNode::new(format!("{GEXF}age")),
        lit_dt("30", &format!("{XSD}integer")),
    )));
    assert!(quads.contains(&Quad::triple(
        n1.clone(),
        NamedNode::new(format!("{GEXF}score")),
        lit_dt("0.75", &format!("{XSD}double")),
    )));
    // default：n1/n2 均未写 active → 补 "true"^^boolean
    for n in [&n1, &n2] {
        assert!(quads.contains(&Quad::triple(
            n.clone(),
            NamedNode::new(format!("{GEXF}active")),
            lit_dt("true", &format!("{XSD}boolean")),
        )));
    }
}

// 覆盖:§2.1 RDF-078（GEXF 边属性 RDF-star 注解：id/label/type/weight +
// attvalue〔kind〕；总数锁 16）
#[test]
fn ce_078_gexf_edge_rdfstar() {
    let quads = gexf_quads();
    let n1 = gexf_node_by_label(&quads, "Alice");
    let n2 = gexf_node_by_label(&quads, "Bob");
    let ann = Term::Triple(Arc::new(TripleTerm::new(
        n1.clone(),
        NamedNode::new(format!("{GEXF}connects")),
        n2.clone(),
    )));
    for (pred, obj) in [
        (format!("{GEXF}id"), lit("0")),
        (format!("{RDFS}label"), lit("knows")),
        (format!("{GEXF}type"), lit("directed")),
        (
            format!("{GEXF}weight"),
            lit_dt("0.5", &format!("{XSD}double")),
        ),
        (format!("{GEXF}kind"), lit("friend")),
    ] {
        assert!(
            quads.contains(&Quad::triple(
                ann.clone(),
                NamedNode::new(pred.clone()),
                obj
            )),
            "缺注解 {pred}"
        );
    }
    assert_eq!(quads.len(), 16, "总数锁漂移——检查映射面变化");
}

// 覆盖:§2.1 RDF-079 反例（GEXF 动态面 fail-closed：mode="dynamic" / <spell> /
// node start-end——v1 裁明）
#[test]
fn ce_079_gexf_dynamic_rejected() {
    let e = parse_err(
        &GexfParser,
        br#"<gexf><graph mode="dynamic"><nodes><node id="n1"/></nodes></graph></gexf>"#,
    );
    assert!(e.to_string().contains("动态面"), "{e}");
    let e = parse_err(
        &GexfParser,
        br#"<gexf><graph><nodes><node id="n1"><spells><spell start="2009"/></spells></node></nodes></graph></gexf>"#,
    );
    assert!(e.to_string().contains("动态面"), "{e}");
    let e = parse_err(
        &GexfParser,
        br#"<gexf><graph><nodes><node id="n1" start="2009"/></nodes></graph></gexf>"#,
    );
    assert!(e.to_string().contains("动态面"), "{e}");
}

// 覆盖:§2.1 RDF-080 反例（GEXF 坏 XML / edge 引用未声明 node / attvalue
// 引用未声明 attribute fail-closed）
#[test]
fn ce_080_gexf_fail_closed() {
    parse_err(&GexfParser, br#"<gexf><graph><nodes></gexf>"#);
    let e = parse_err(
        &GexfParser,
        br#"<gexf><graph><nodes><node id="a"/></nodes><edges>
<edge id="0" source="a" target="ghost"/></edges></graph></gexf>"#,
    );
    assert!(e.to_string().contains("未声明 node"), "{e}");
    let e = parse_err(
        &GexfParser,
        br#"<gexf><graph><nodes><node id="a"><attvalues>
<attvalue for="99" value="v"/></attvalues></node></nodes></graph></gexf>"#,
    );
    assert!(e.to_string().contains("未声明 attribute"), "{e}");
}

#[test]
fn ce_quick_xml_general_ref_in_graphml_and_gexf() {
    let gml = br#"<graphml>
  <key id="k0" for="node" attr.name="note" attr.type="string"><default> a &amp; b </default></key>
  <key id="k1" for="node" attr.name="code" attr.type="string"/>
  <graph id="g" edgedefault="directed">
    <node id="http://example.org/n1"><data key="k1">foo&amp;bar&#x26;</data></node>
  </graph>
</graphml>"#;
    let gml_quads = parse_all(&GraphMlParser, gml);
    let n1 = nn("http://example.org/n1");
    assert!(gml_quads.contains(&Quad::triple(
        n1.clone(),
        NamedNode::new(format!("{GML}note")),
        lit("a & b"),
    )));
    assert!(gml_quads.contains(&Quad::triple(
        n1,
        NamedNode::new(format!("{GML}code")),
        lit("foo&bar&"),
    )));

    let gxf = br#"<gexf version="1.2">
  <graph defaultedgetype="directed">
    <attributes class="node"><attribute id="0" title="tag" type="string"><default> x &amp; y </default></attribute></attributes>
    <nodes><node id="http://example.org/n2"/></nodes>
  </graph>
</gexf>"#;
    let gxf_quads = parse_all(&GexfParser, gxf);
    assert!(gxf_quads.contains(&Quad::triple(
        nn("http://example.org/n2"),
        NamedNode::new(format!("{GEXF}tag")),
        lit("x & y"),
    )));
}
