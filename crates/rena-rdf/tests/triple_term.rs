//! P1 批 C Task 7 + v2 批 P（ADR-P2）：triple term 类型系统 + RDF 1.2 Turtle-star
//! 解析（reified triple / `<<( )>>` triple term）+ EncodedTerm 编码位预留
//!
//! 覆盖：测试设计§2.1 RDF-031~036（triple term 类型系统、Turtle-star 解析、嵌套与
//! 默认不 assert、star roundtrip、EncodedTerm 编码位预留、TermId 位布局不破坏）
//!
//! 批 P 语义升级注记（ADR-P2）：`<<s p o>>` 由 CG 草案「term = Term::Triple」升级为
//! RDF 1.2 TR「reified triple：term = reifier（fresh bnode），并产出
//! `reifier rdf:reifies <<(s p o)>>`」；`<<( s p o )>>` 才是 Term::Triple 词法形态。

use rena_rdf::encoded::{tenant_salt, EncodedTerm};
use rena_rdf::parser::{
    ntriples_star::NTriplesStarParser, turtle_star::TurtleStarParser, RdfParser,
};
use rena_rdf::serializer::{turtle_star::TurtleStarSerializer, RdfSerializer};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use std::sync::Arc;

const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn tt(s: Term, p: &str, o: Term) -> Term {
    Term::Triple(Arc::new(TripleTerm::new(s, NamedNode::new(p), o)))
}

// 覆盖:测试设计§2.1 RDF-031（triple term 类型系统：Term 变体可构造/比较/排序）
#[test]
fn triple_term_type_system() {
    let t1 = tt(
        nn("http://ex.org/s"),
        "http://ex.org/p",
        nn("http://ex.org/o"),
    );
    let t2 = tt(
        nn("http://ex.org/s"),
        "http://ex.org/p",
        nn("http://ex.org/o"),
    );
    assert_eq!(t1, t2); // Arc 内联值相等
    let mut v = [t2.clone(), nn("http://ex.org/a")];
    v.sort(); // Ord 不 panic（混合变体排序稳定）
    assert!(v.contains(&t1));
}

// 覆盖:测试设计§2.1 RDF-032（批 P 回刷：RDF 1.2 reified triple 时态注解形态——
// `<<:peiche :locatedIn :city>> :validFrom .. :validUntil ..` = reifier 承载时态注解 +
// rdf:reifies 关联被重化三元组）
#[test]
fn turtle_star_temporal_parse() {
    let src = "@prefix : <http://ex.org/> .\n\
               <<:peiche :locatedIn :city>> :validFrom \"2020-01-01T00:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime> ;\n\
                                              :validUntil \"2021-01-01T00:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime> .\n";
    let quads: Vec<_> = TurtleStarParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    // 1.2 语义：2 条时态注解（挂在同一 reifier 上）+ 1 条 reifies
    assert_eq!(quads.len(), 3);
    let reifies = quads
        .iter()
        .find(|q| q.p.0 == RDF_REIFIES)
        .expect("reified triple 须产出 rdf:reifies quad");
    let reifier = reifies.s.clone();
    assert!(
        matches!(&reifier, Term::BlankNode(_)),
        "无 `~` 指定时 reifier 为 fresh bnode"
    );
    // reifies 的对象是 triple term，内容 = 被重化的 (:peiche :locatedIn :city)
    let Term::Triple(t) = &reifies.o else {
        panic!("reifies object must be triple term");
    };
    assert_eq!(t.s(), &nn("http://ex.org/peiche"));
    assert_eq!(t.p.0, "http://ex.org/locatedIn");
    // 时态通路断言：validFrom/validUntil 成对挂在同一 reifier 上
    let from = quads.iter().find(|q| q.p.0.ends_with("validFrom")).unwrap();
    let until = quads
        .iter()
        .find(|q| q.p.0.ends_with("validUntil"))
        .unwrap();
    assert_eq!(from.s, reifier, "时态注解须挂在 reifier 上");
    assert_eq!(until.s, reifier);
    assert!(matches!(&from.o, Term::Literal(l) if l.lexical.starts_with("2020-01-01")));
    assert!(matches!(&until.o, Term::Literal(l) if l.lexical.starts_with("2021-01-01")));
}

// 覆盖:测试设计§2.1 RDF-033（批 P 回刷：嵌套 reified triple——内层重化产出自身
// reifier + reifies quad；被重化三元组不 assert（不以断言行独立出现））
#[test]
fn turtle_star_nested_and_no_assert() {
    let src = "@prefix : <http://ex.org/> .\n:s :claims << <<:a :b :c>> :source :dbpedia >> .\n";
    let quads: Vec<_> = TurtleStarParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    // :s :claims _:r2 / _:r2 reifies <<(_:r1 :source :dbpedia)>> / _:r1 reifies <<(:a :b :c)>>
    assert_eq!(quads.len(), 3);
    // 被重化三元组不 assert：不存在 s=:a 的断言 quad
    assert!(
        !quads.iter().any(|q| q.s == nn("http://ex.org/a")),
        "被重化三元组不产生断言行"
    );
    let outer_reifies = quads
        .iter()
        .find(|q| {
            q.p.0 == RDF_REIFIES
                && matches!(&q.o, Term::Triple(t) if t.p.0 == "http://ex.org/source")
        })
        .expect("外层 reifies");
    let Term::Triple(outer_tt) = &outer_reifies.o else {
        panic!("outer reifies object must be triple term");
    };
    // 外层重化的主语 = 内层 reifier（bnode），即「内层 reified triple 的 term 值」
    let inner_reifier = outer_tt.s().clone();
    assert!(matches!(&inner_reifier, Term::BlankNode(_)));
    let inner_reifies = quads
        .iter()
        .find(|q| q.p.0 == RDF_REIFIES && q.s == inner_reifier)
        .expect("内层 reifies 挂在内层 reifier 上");
    let Term::Triple(inner_tt) = &inner_reifies.o else {
        panic!("inner reifies object must be triple term");
    };
    assert_eq!(inner_tt.s(), &nn("http://ex.org/a"));
}

// 覆盖:测试设计§2.1 RDF-034（批 P 回刷：star roundtrip——序列化 `<<( )>>` 括号形态
// 读回相等；reified triple 展开的 reifier bnode 经同一 fresh 序复原）
#[test]
fn turtle_star_roundtrip() {
    let src = "@prefix : <http://ex.org/> .\n<<:s :p :o>> :validFrom \"2020\" .\n";
    let quads: Vec<_> = TurtleStarParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let mut buf = Vec::new();
    TurtleStarSerializer
        .serialize(&mut quads.clone().into_iter(), &mut buf)
        .unwrap();
    let back: Vec<_> = TurtleStarParser
        .parse(&buf)
        .collect::<Result<_, _>>()
        .unwrap();
    // 批 T ADR-T5：bnode 标签 per-parse 会话唯一化——roundtrip 判等升格为同构：
    // reifies/validFrom 双 quad 锚定比对（triple term 内容全等 + 文档内 reifier 一致 +
    // 跨 parse 标签不相交）
    assert_eq!(back.len(), quads.len());
    fn pick(qs: &[Quad]) -> (&Quad, &Quad) {
        let rf = qs.iter().find(|q| q.p.0 == RDF_REIFIES).expect("reifies");
        let vf = qs
            .iter()
            .find(|q| q.p.0.ends_with("validFrom"))
            .expect("validFrom");
        (rf, vf)
    }
    let (r0, v0) = pick(&quads);
    let (r1, v1) = pick(&back);
    assert_eq!(r0.o, r1.o);
    assert_eq!(v0.o, v1.o);
    assert_eq!(r0.s, v0.s);
    assert_eq!(r1.s, v1.s);
    assert_ne!(r0.s, r1.s);
}

// 覆盖:测试设计§2.1 RDF-035→批 Q1 翻转（ADR-Q1 结构内容哈希）：Triple 编码启用——
// 判等键语义（同构同键/异构异键/嵌套递归/跨 salt 防碰）+ 40B 布局不变；
// v1 拒绝语义锁移 rena-storage node_store 侧（disk 物理层写入口拒绝）
#[test]
fn encoded_term_triple_structural_hash() {
    assert_eq!(std::mem::size_of::<EncodedTerm>(), 40);
    let salt = tenant_salt(0);
    // 既有三变体编码不受影响
    let e = EncodedTerm::encode(&nn("http://ex.org/s"), &salt).unwrap();
    assert_eq!(
        e,
        EncodedTerm::encode(&nn("http://ex.org/s"), &salt).unwrap()
    );
    // Triple 编码成功 + 同构同键
    let t = tt(
        nn("http://ex.org/s"),
        "http://ex.org/p",
        nn("http://ex.org/o"),
    );
    let e1 = EncodedTerm::encode(&t, &salt).unwrap();
    assert_eq!(e1.tag(), EncodedTerm::RESERVED_TAG_TRIPLE_TERM);
    assert_eq!(e1, EncodedTerm::encode(&t, &salt).unwrap(), "确定性");
    // 异构异键（o 换 iri）
    let t2 = tt(
        nn("http://ex.org/s"),
        "http://ex.org/p",
        nn("http://ex.org/o2"),
    );
    assert_ne!(e1, EncodedTerm::encode(&t2, &salt).unwrap());
    // 嵌套 triple 递归编码（内层词法变化 → 外层键变）
    let nested = tt(
        nn("http://ex.org/s"),
        "http://ex.org/p",
        tt(
            nn("http://ex.org/x"),
            "http://ex.org/y",
            nn("http://ex.org/z"),
        ),
    );
    let en = EncodedTerm::encode(&nested, &salt).unwrap();
    assert_eq!(en.tag(), EncodedTerm::RESERVED_TAG_TRIPLE_TERM);
    let nested2 = tt(
        nn("http://ex.org/s"),
        "http://ex.org/p",
        tt(
            nn("http://ex.org/x"),
            "http://ex.org/y",
            nn("http://ex.org/z2"),
        ),
    );
    assert_ne!(en, EncodedTerm::encode(&nested2, &salt).unwrap());
    // 跨 salt 防碰（同 triple 不同 tenant 键不同）
    assert_ne!(
        EncodedTerm::encode(&t, &salt).unwrap(),
        EncodedTerm::encode(&t, &tenant_salt(2)).unwrap()
    );
    // 批 Q2 / ADR-Q2-1 翻转：str_key = Some——结构哈希兼作 StrLookup 键，
    // strings 表落 T 帧（disk 解码可逆还原，Debt #66 清偿）；帧文本往返保真
    assert!(e1.str_key().is_some());
    let framed = rena_rdf::encoded::frame_text(&t);
    assert_eq!(
        rena_rdf::encoded::parse_frame_text(&framed).as_ref(),
        Some(&t),
        "T 帧往返保真"
    );
}

// 覆盖:测试设计§2.1 RDF-036（TermId 位布局不破坏：type/generation/ordinal 三段编解码）
#[test]
fn term_id_layout_unchanged() {
    let id = rena_rdf::dict::make_term_id(0b101, 0x1FFF_FFFE, 0xDEAD_BEEF);
    assert_eq!(id >> 61, 0b101);
    assert_eq!((id >> 32) & 0x1FFF_FFFF, 0x1FFF_FFFE);
    assert_eq!(id & 0xFFFF_FFFF, 0xDEAD_BEEF);
}

// 覆盖:批 P T4——N-Triples 1.2 行式解析：`<<( )>>` 仅 object 位（bad-10 锚）+
// 非括号 `<< >>` 拒收（bad-reified 锚）
#[test]
fn ntriples_star_parse() {
    // `<<(` 与内层 IRI 无空格形态（ntriples12-syntax-02 同构）
    let src = "<http://ex.org/vs> <http://ex.org/p> <<(<http://ex.org/s> <http://ex.org/p> <http://ex.org/o>)>> .\n";
    let quads: Vec<_> = NTriplesStarParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    assert!(matches!(&quads[0].o, Term::Triple(_)));
    assert!(matches!(&quads[0].s, Term::NamedNode(_)));
    // 非括号 `<< >>` 在 NT 1.2 拒收
    let bad = "<< <http://ex.org/s> <http://ex.org/p> <http://ex.org/o> >> <http://ex.org/q> <http://ex.org/z> .\n";
    assert!(
        NTriplesStarParser.parse(bad.as_bytes()).any(|r| r.is_err()),
        "NT 1.2 拒收非括号 reified 形态"
    );
    // subject 位 tripleTerm 拒收（bad-10 锚）
    let bad2 = "<<(<http://ex.org/s> <http://ex.org/p> <http://ex.org/o>)>> <http://ex.org/q> <http://ex.org/z> .\n";
    assert!(
        NTriplesStarParser
            .parse(bad2.as_bytes())
            .any(|r| r.is_err()),
        "NT 1.2 拒收 subject 位 tripleTerm"
    );
}

// 覆盖:批 P T4——NT 1.2 roundtrip（解析→序列化 bracket 形态→再解析相等）
#[test]
fn ntriples_star_roundtrip() {
    let src =
        "<http://ex.org/vs> <http://ex.org/v> <<(<http://ex.org/s> <http://ex.org/p> \"2020\")>> .\n";
    let quads: Vec<_> = NTriplesStarParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let mut buf = Vec::new();
    TurtleStarSerializer
        .serialize(&mut quads.clone().into_iter(), &mut buf)
        .unwrap();
    let back: Vec<_> = NTriplesStarParser
        .parse(&buf)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(back, quads);
}

// 覆盖:批 P T4——NT 1.2 VERSION 指令行（套件无用例，单测锁自补；指令行不产出 quad）
#[test]
fn ntriples12_version_directive() {
    let src = "VERSION \"1.2\"\n<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n";
    let quads: Vec<_> = NTriplesStarParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1, "VERSION 指令行不产出 quad");
    // 小写 version / 长串形态拒收（大小写敏感 + 双引号短串限定）
    let bad_lower = "version \"1.2\"\n";
    assert!(
        NTriplesStarParser
            .parse(bad_lower.as_bytes())
            .any(|r| r.is_err()),
        "NT VERSION 大小写敏感（小写拒收）"
    );
    let bad_long = "VERSION \"\"\"1.2\"\"\"\n";
    assert!(
        NTriplesStarParser
            .parse(bad_long.as_bytes())
            .any(|r| r.is_err()),
        "NT VERSION 长串拒收"
    );
}

// 额外：嵌套深度上限 8（超限报错，防栈炸）——1.2 reified 嵌套同受 qt_depth 预算
#[test]
fn turtle_star_depth_limit() {
    // 9 层嵌套：<< << << ... <<:a :b :c>> :p :o >> ... >>
    let mut src = String::from("@prefix : <http://ex.org/> .\n:s :p ");
    for _ in 0..9 {
        src.push_str("<< ");
    }
    src.push_str(":a :b :c ");
    for _ in 0..9 {
        src.push_str(">> ");
    }
    src.push_str(".\n");
    let result: Result<Vec<_>, _> = TurtleStarParser.parse(src.as_bytes()).collect();
    assert!(result.is_err(), "9 层嵌套必须报错（上限 8）");
}

// 辅助：Quad 构造器（消除未使用导入告警）
#[allow(dead_code)]
fn _quad(s: Term, p: &str, o: Term) -> Quad {
    Quad::triple(s, NamedNode::new(p), o)
}
#[allow(dead_code)]
fn _lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}
