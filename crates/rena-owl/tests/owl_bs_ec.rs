//! 批 BS（Event Calculus 区间物化引擎，ADR-BS1~BS6；P2 路线图 #14）行为锁：
//! 区间配对（半开区间/terminates 优先/initially 虚拟事件/开区间）+ 双输入形态
//! 以及 fail-closed 校验 + to_quads 物化/roundtrip + 数值时间轴 + iron-city 重放
//! 验收（深查 04 v2 验收锚——内联构造语料，iron-city 命名致敬）。
//!
//! OWL-095~104；spec：specs/2026-09-02-batchbs-p2-closure-design/spec.md §2.4。

use rena_owl::ec::engine::{EventCalculus, FluentKey, TimeKey, TIME_MIN};
use rena_owl::ec::vocab::{
    EC_FLUENT_OF, EC_HAPPENS_AT, EC_HOLDS_FROM, EC_HOLDS_TO, EC_INITIALLY, EC_INITIATES, EC_PROP,
    EC_TERMINATES, EC_VALUE, XSD_DATETIME, XSD_INTEGER,
};
use rena_owl::error::ReasonerError;
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn t_nn(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn t_bnode(label: &str) -> Term {
    Term::BlankNode(label.to_string())
}

/// xsd:dateTime 字面量
fn dt(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: Some(NamedNode::new(XSD_DATETIME)),
        lang: None,
        dir: None,
    })
}

/// xsd:integer 字面量
fn int(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

fn q(s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s,
        p: NamedNode::new(p),
        o,
    }
}

/// dateTime 词法 → TimeKey（epoch micros）
fn tk(lex: &str) -> TimeKey {
    DateTime::parse(lex).unwrap().to_epoch_micros() as TimeKey
}

/// fluent 三谓语声明（引用节点形态）
fn decl(f: &Term, s: &str, p: &str, v: &str) -> Vec<Quad> {
    vec![
        q(f.clone(), EC_FLUENT_OF, t_nn(s)),
        q(f.clone(), EC_PROP, t_nn(p)),
        q(f.clone(), EC_VALUE, t_nn(v)),
    ]
}

fn key(s: &str, p: &str, v: &str) -> FluentKey {
    (t_nn(s), t_nn(p), t_nn(v))
}

// ---------------------------------------------------------------------------
// OWL-095：基本区间——单 initiates/terminates 对，半开 [start, end)
// ---------------------------------------------------------------------------
#[test]
fn owl095_basic_interval_half_open() {
    let quads = vec![
        // 事件
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-01T00:00:00Z")),
        q(t_nn("e2"), EC_HAPPENS_AT, dt("2026-01-02T00:00:00Z")),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
        q(t_nn("e2"), EC_TERMINATES, t_nn("f1")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "alice", "at", "loc1"))
    .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let k = key("alice", "at", "loc1");
    // 区间内成立
    assert!(ec.holds_at(&k, tk("2026-01-01T12:00:00Z")));
    // 区间外不成立（前）
    assert!(!ec.holds_at(&k, tk("2025-12-31T23:59:59Z")));
    // 端点半开：start 含（成立）、end 不含（不成立）
    assert!(ec.holds_at(&k, tk("2026-01-01T00:00:00Z")), "start 含");
    assert!(!ec.holds_at(&k, tk("2026-01-02T00:00:00Z")), "end 不含");
    // 区间外（后）
    assert!(!ec.holds_at(&k, tk("2026-01-03T00:00:00Z")));
    // 区间列表单条闭区间
    assert_eq!(
        ec.holds_for(&k),
        &[(tk("2026-01-01T00:00:00Z"), Some(tk("2026-01-02T00:00:00Z")))]
    );
    // 未声明 fluent = 恒不成立（false 非错误）
    assert!(!ec.holds_at(&key("bob", "at", "loc1"), tk("2026-01-01T00:00:00Z")));
    assert!(ec.holds_for(&key("bob", "at", "loc1")).is_empty());
}

// ---------------------------------------------------------------------------
// OWL-096：initially——无事件 fluent 初始成立；遇 terminates 关闭
// ---------------------------------------------------------------------------
#[test]
fn owl096_initially() {
    // ① 纯 initially：从 T_MIN 恒成立（开区间 +∞）
    let quads = vec![q(
        t_nn("f1"),
        EC_INITIALLY,
        Term::Literal(Literal {
            lexical: "true".to_string(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None,
        }),
    )]
    .into_iter()
    .chain(decl(&t_nn("f1"), "lamp", "power", "on"))
    .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let k = key("lamp", "power", "on");
    assert!(ec.holds_at(&k, tk("1970-01-01T00:00:00Z")));
    assert!(ec.holds_at(&k, tk("9999-12-31T23:59:59Z")));
    assert_eq!(ec.holds_for(&k), &[(TIME_MIN, None)]);

    // ② initially + terminates：初始区间关闭
    let quads = vec![
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-05T00:00:00Z")),
        q(t_nn("e1"), EC_TERMINATES, t_nn("f1")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "lamp", "power", "on"))
    .chain(std::iter::once(q(
        t_nn("f1"),
        EC_INITIALLY,
        dt("2026-01-05T00:00:00Z"), // 宾语任意——initially 语义在主语位
    )))
    .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    assert_eq!(
        ec.holds_for(&k),
        &[(TIME_MIN, Some(tk("2026-01-05T00:00:00Z")))]
    );
    assert!(ec.holds_at(&k, tk("2026-01-04T23:59:59Z")));
    assert!(
        !ec.holds_at(&k, tk("2026-01-05T00:00:00Z")),
        "terminates 关闭瞬时"
    );
}

// ---------------------------------------------------------------------------
// OWL-097：多区间——init→term→init→term 交替，互不粘连
// ---------------------------------------------------------------------------
#[test]
fn owl097_multiple_intervals() {
    let times = [
        "2026-01-01T01:00:00Z",
        "2026-01-01T02:00:00Z",
        "2026-01-01T03:00:00Z",
        "2026-01-01T04:00:00Z",
    ];
    let mut quads: Vec<Quad> = Vec::new();
    for (i, t) in times.iter().enumerate() {
        quads.push(q(t_nn(&format!("e{}", i + 1)), EC_HAPPENS_AT, dt(t)));
    }
    quads.push(q(t_nn("e1"), EC_INITIATES, t_nn("f1")));
    quads.push(q(t_nn("e2"), EC_TERMINATES, t_nn("f1")));
    quads.push(q(t_nn("e3"), EC_INITIATES, t_nn("f1")));
    quads.push(q(t_nn("e4"), EC_TERMINATES, t_nn("f1")));
    quads.extend(decl(&t_nn("f1"), "dev", "state", "run"));
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let k = key("dev", "state", "run");
    assert_eq!(
        ec.holds_for(&k),
        &[
            (tk(times[0]), Some(tk(times[1]))),
            (tk(times[2]), Some(tk(times[3]))),
        ]
    );
    // 互不粘连：间隙 2:00~3:00 不成立（含端点语义）
    assert!(!ec.holds_at(&k, tk("2026-01-01T02:00:00Z")));
    assert!(!ec.holds_at(&k, tk("2026-01-01T02:30:00Z")));
    assert!(ec.holds_at(&k, tk("2026-01-01T03:00:00Z")));
    assert!(ec.holds_at(&k, tk("2026-01-01T03:59:59Z")));
    assert!(!ec.holds_at(&k, tk("2026-01-01T04:00:00Z")));
}

// ---------------------------------------------------------------------------
// OWL-098：同刻边界——同刻 init+term 同 fluent terminates 优先（该瞬时
// 不成立）；同刻多事件输入序无关（字典序确定性——聚合实现更强保证）
// ---------------------------------------------------------------------------
#[test]
fn owl098_same_instant_boundaries() {
    let t0 = "2026-01-01T00:00:00Z";
    let tt = "2026-01-01T06:00:00Z";
    // ① 已 active + 同刻 init+term → 关 [t0, tt)、该瞬时不开新区间
    let mut quads = vec![
        q(t_nn("e0"), EC_HAPPENS_AT, dt(t0)),
        q(t_nn("e0"), EC_INITIATES, t_nn("f1")),
        q(t_nn("e1"), EC_HAPPENS_AT, dt(tt)),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
        q(t_nn("e2"), EC_HAPPENS_AT, dt(tt)),
        q(t_nn("e2"), EC_TERMINATES, t_nn("f1")),
    ];
    quads.extend(decl(&t_nn("f1"), "s", "p", "v"));
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let k = key("s", "p", "v");
    assert!(
        !ec.holds_at(&k, tk(tt)),
        "同刻 init+term：terminates 优先该瞬时不成立"
    );
    assert_eq!(ec.holds_for(&k), &[(tk(t0), Some(tk(tt)))]);
    // active 重复 initiates（e1）no-op：无 [tt,·) 新区间

    // ② inactive + 同刻 init+term → 无任何区间（init 被淹没）
    let quads2 = vec![
        q(t_nn("e1"), EC_HAPPENS_AT, dt(tt)),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
        q(t_nn("e2"), EC_HAPPENS_AT, dt(tt)),
        q(t_nn("e2"), EC_TERMINATES, t_nn("f1")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "s", "p", "v"))
    .collect::<Vec<_>>();
    let ec2 = EventCalculus::from_quads(&quads2).expect("构建");
    assert!(
        ec2.holds_for(&k).is_empty(),
        "inactive 同刻 init+term = 无区间"
    );
    assert!(!ec2.holds_at(&k, tk(tt)));

    // ③ 同刻多事件输入序无关（字典序确定性的聚合实现——乱序输入结果逐字一致）
    let mut shuffled = quads.clone();
    shuffled.reverse();
    let ec3 = EventCalculus::from_quads(&shuffled).expect("构建");
    assert_eq!(ec3.holds_for(&k), ec.holds_for(&k));

    // ④ 同刻不同 fluent 事件互不干扰（e1 init F_a / e2 term F_b 同刻）
    let quads4 = vec![
        q(t_nn("x1"), EC_HAPPENS_AT, dt(tt)),
        q(t_nn("x1"), EC_INITIATES, t_nn("fa")),
        q(t_nn("x2"), EC_HAPPENS_AT, dt(tt)),
        q(t_nn("x2"), EC_TERMINATES, t_nn("fb")),
    ]
    .into_iter()
    .chain(decl(&t_nn("fa"), "sa", "pa", "va"))
    .chain(decl(&t_nn("fb"), "sb", "pb", "vb"))
    .collect::<Vec<_>>();
    let ec4 = EventCalculus::from_quads(&quads4).expect("构建");
    assert_eq!(ec4.holds_for(&key("sa", "pa", "va")), &[(tk(tt), None)]);
    assert!(ec4.holds_for(&key("sb", "pb", "vb")).is_empty());
}

// ---------------------------------------------------------------------------
// OWL-099：开区间——最后一个 initiates 无 terminates → end=None 恒成立
// ---------------------------------------------------------------------------
#[test]
fn owl099_open_interval() {
    let quads = vec![
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-01T00:00:00Z")),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "s", "p", "v"))
    .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let k = key("s", "p", "v");
    assert_eq!(ec.holds_for(&k), &[(tk("2026-01-01T00:00:00Z"), None)]);
    // 任意大 t 成立
    assert!(ec.holds_at(&k, tk("9999-12-31T23:59:59Z")));
    // 事件时刻表可用（happenedBefore 支撑）
    assert_eq!(ec.event_time(&t_nn("e1")), Some(tk("2026-01-01T00:00:00Z")));
    assert_eq!(ec.event_time(&t_nn("eX")), None);
}

// ---------------------------------------------------------------------------
// OWL-100：fail-closed——事件缺 happensAt / fluent 缺谓语 / 时间类型不支持
// ---------------------------------------------------------------------------
#[test]
fn owl100_fail_closed() {
    // ① 事件缺 happensAt
    let quads = vec![q(t_nn("e1"), EC_INITIATES, t_nn("f1"))]
        .into_iter()
        .chain(decl(&t_nn("f1"), "s", "p", "v"))
        .collect::<Vec<_>>();
    let err = EventCalculus::from_quads(&quads).unwrap_err();
    assert!(
        matches!(&err, ReasonerError::EcBuild(m) if m.contains("happensAt")),
        "缺 happensAt 指认：{err}"
    );

    // ② fluent 缺谓语（fluentOf/prop/value 任一缺席——被引用的 fluent 须齐全）
    for missing in [EC_FLUENT_OF, EC_PROP, EC_VALUE] {
        let full = decl(&t_nn("f1"), "s", "p", "v");
        let partial: Vec<Quad> = full
            .into_iter()
            .filter(|q| q.p.0 != missing)
            .chain(std::iter::once(q(
                t_nn("e1"),
                EC_HAPPENS_AT,
                dt("2026-01-01T00:00:00Z"),
            )))
            .chain(std::iter::once(q(t_nn("e1"), EC_INITIATES, t_nn("f1"))))
            .collect();
        let err = EventCalculus::from_quads(&partial).unwrap_err();
        assert!(
            matches!(&err, ReasonerError::EcBuild(m) if m.contains("声明")),
            "缺谓语（{missing}）指认：{err}"
        );
    }

    // ③ 时间类型不支持（自定义叙事时间类型——ADR-BS2 诚实边界）
    let quads = vec![
        q(
            t_nn("e1"),
            EC_HAPPENS_AT,
            Term::Literal(Literal {
                lexical: "ch24-t003".to_string(),
                datatype: Some(NamedNode::new("https://rena.dev/ec#StoryTime")),
                lang: None,
                dir: None,
            }),
        ),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "s", "p", "v"))
    .collect::<Vec<_>>();
    let err = EventCalculus::from_quads(&quads).unwrap_err();
    assert!(
        matches!(&err, ReasonerError::EcBuild(m) if m.contains("不支持的时间 datatype")),
        "时间类型指认：{err}"
    );

    // ④ 同事件多个不同 happensAt（歧义 fail-closed）
    let quads = vec![
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-01T00:00:00Z")),
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-02T00:00:00Z")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "s", "p", "v"))
    .collect::<Vec<_>>();
    let err = EventCalculus::from_quads(&quads).unwrap_err();
    assert!(
        matches!(&err, ReasonerError::EcBuild(m) if m.contains("happensAt")),
        "多 happensAt 歧义指认：{err}"
    );

    // ⑤ 事件声明与区间实体混合输入 → Err（双形态互斥）
    let quads = vec![
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-01T00:00:00Z")),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
        q(t_bnode("iv0"), EC_HOLDS_FROM, dt("2026-01-01T00:00:00Z")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "s", "p", "v"))
    .chain(decl(&t_bnode("iv0"), "s", "p", "v"))
    .collect::<Vec<_>>();
    let err = EventCalculus::from_quads(&quads).unwrap_err();
    assert!(
        matches!(&err, ReasonerError::EcBuild(m) if m.contains("混合")),
        "形态混合指认：{err}"
    );
}

// ---------------------------------------------------------------------------
// OWL-101：to_quads 物化——区间实体五谓语 + 开区间省 holdsTo + roundtrip
// ---------------------------------------------------------------------------
#[test]
fn owl101_to_quads_and_roundtrip() {
    // 三 fluent：闭区间 / 开区间（省 holdsTo）/ initially 无限（省两时间谓语）
    let quads = vec![
        // f1：闭区间
        q(t_nn("e1"), EC_HAPPENS_AT, dt("2026-01-01T00:00:00Z")),
        q(t_nn("e2"), EC_HAPPENS_AT, dt("2026-01-02T00:00:00Z")),
        q(t_nn("e1"), EC_INITIATES, t_nn("f1")),
        q(t_nn("e2"), EC_TERMINATES, t_nn("f1")),
        // f2：开区间（无 terminates）
        q(t_nn("e3"), EC_HAPPENS_AT, dt("2026-01-03T00:00:00Z")),
        q(t_nn("e3"), EC_INITIATES, t_nn("f2")),
        // f3：initially 无限
        q(t_nn("f3"), EC_INITIALLY, dt("2026-01-01T00:00:00Z")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "s1", "p1", "v1"))
    .chain(decl(&t_nn("f2"), "s2", "p2", "v2"))
    .chain(decl(&t_nn("f3"), "s3", "p3", "v3"))
    .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let out = ec.to_quads(None);

    // 实体按命题主体定位（fluent 首见序由 initially/initiates 处理序决定，
    // 不硬编码 _:eciv 索引——索引确定性由命名连续性另锁）
    let entity_of = |s: &str| -> Term {
        out.iter()
            .find(|q| {
                q.p.0 == EC_FLUENT_OF
                    && matches!(&q.o, Term::NamedNode(n) if n.0 == format!("{EX}{s}"))
            })
            .expect("实体存在")
            .s
            .clone()
    };
    let has = |b: &Term, p: &str| out.iter().any(|q| &q.s == b && q.p.0 == p);
    // 闭区间实体（f1）——五谓语齐全
    let b0 = entity_of("s1");
    for p in [EC_FLUENT_OF, EC_PROP, EC_VALUE, EC_HOLDS_FROM, EC_HOLDS_TO] {
        assert!(has(&b0, p), "闭区间实体应有谓语 {p}");
    }
    // 开区间实体（f2）省 holdsTo
    let b1 = entity_of("s2");
    assert!(has(&b1, EC_HOLDS_FROM));
    assert!(!has(&b1, EC_HOLDS_TO), "开区间省 ec:holdsTo");
    // initially 无限实体（f3）省两时间谓语（-∞/+∞ 对称省略）
    let b2 = entity_of("s3");
    assert!(!has(&b2, EC_HOLDS_FROM));
    assert!(!has(&b2, EC_HOLDS_TO));
    // 实体命名连续确定性（_:eciv{n} 索引序 = fluent 索引 × 区间序）
    let bnodes: Vec<&str> = out
        .iter()
        .filter_map(|q| match &q.s {
            Term::BlankNode(b) if b.starts_with("eciv") => Some(&b[..]),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        bnodes,
        vec!["eciv0", "eciv1", "eciv2"],
        "fresh bnode 确定性命名 _:eciv{{n}}"
    );
    // 图位透传
    let g_quads = ec.to_quads(Some(nn("g")));
    assert!(g_quads.iter().all(|q| q.g == Some(nn("g"))));

    // roundtrip：to_quads 输出 → 再构建（区间实体模式）→ 区间逐字一致
    let rt = EventCalculus::from_quads(&out).expect("roundtrip 构建");
    for k in [
        key("s1", "p1", "v1"),
        key("s2", "p2", "v2"),
        key("s3", "p3", "v3"),
    ] {
        assert_eq!(
            rt.holds_for(&k),
            ec.holds_for(&k),
            "roundtrip 区间一致 {k:?}"
        );
    }
    // 二次 roundtrip 稳定（幂等）
    let rt2 = EventCalculus::from_quads(&rt.to_quads(None)).expect("roundtrip²");
    for k in [
        key("s1", "p1", "v1"),
        key("s2", "p2", "v2"),
        key("s3", "p3", "v3"),
    ] {
        assert_eq!(rt2.holds_for(&k), ec.holds_for(&k));
    }
}

// ---------------------------------------------------------------------------
// OWL-102：数值时间轴——integer 叙事时间 + dateTime 事件（各自 fluent）排序正确
// ---------------------------------------------------------------------------
#[test]
fn owl102_numeric_time_axis() {
    // f1：integer 叙事时间（章节时点 1/2/10——字典序陷阱：字符串 "10"<"2"）
    // f2：dateTime 墙钟（同一 from_quads 输入，各自 fluent 独立配对）
    let quads = vec![
        q(t_nn("n1"), EC_HAPPENS_AT, int(1)),
        q(t_nn("n2"), EC_HAPPENS_AT, int(2)),
        q(t_nn("n10"), EC_HAPPENS_AT, int(10)),
        q(t_nn("n1"), EC_INITIATES, t_nn("f1")),
        q(t_nn("n2"), EC_TERMINATES, t_nn("f1")),
        q(t_nn("n10"), EC_INITIATES, t_nn("f1")),
        q(t_nn("w1"), EC_HAPPENS_AT, dt("2026-01-01T00:00:00Z")),
        q(t_nn("w2"), EC_HAPPENS_AT, dt("2026-01-01T05:00:00Z")),
        q(t_nn("w1"), EC_INITIATES, t_nn("f2")),
        q(t_nn("w2"), EC_TERMINATES, t_nn("f2")),
    ]
    .into_iter()
    .chain(decl(&t_nn("f1"), "story", "arc", "open"))
    .chain(decl(&t_nn("f2"), "wall", "run", "yes"))
    .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    let k1 = key("story", "arc", "open");
    // 数值序正确：[1,2) + [10,+∞)（字符串序会把 10 排在 2 前——区间断裂错形）
    assert_eq!(ec.holds_for(&k1), &[(1, Some(2)), (10, None)]);
    assert!(ec.holds_at(&k1, 1));
    assert!(!ec.holds_at(&k1, 2));
    assert!(!ec.holds_at(&k1, 9));
    assert!(ec.holds_at(&k1, 10));
    assert!(ec.holds_at(&k1, 1_000_000));
    // dateTime fluent 独立正确
    let k2 = key("wall", "run", "yes");
    assert_eq!(
        ec.holds_for(&k2),
        &[(tk("2026-01-01T00:00:00Z"), Some(tk("2026-01-01T05:00:00Z")))]
    );
    // 数值 fluent 的 to_quads roundtrip（integer 词法通道）
    let rt = EventCalculus::from_quads(&ec.to_quads(None)).expect("rt");
    assert_eq!(rt.holds_for(&k1), ec.holds_for(&k1));
    assert_eq!(rt.holds_for(&k2), ec.holds_for(&k2));
}

// ---------------------------------------------------------------------------
// OWL-103：iron-city 重放验收（深查 04 v2 验收锚）——典型叙事建模形态语料
// ≥3 fluent、≥10 事件、含 initially/terminates/重启；holdsFor 与人工标注
// 预期逐区间一致；fluent 两形态归一（引用节点 + 内联 bnode 快照共享）
// ---------------------------------------------------------------------------
#[test]
fn owl103_iron_city_replay() {
    // 时间轴：t1..t10 = 2026-01-01T01:00 ~ 10:00（小时递增）
    let t = |h: u8| format!("2026-01-01T{h:02}:00:00Z");
    // F1 = (裴澈, location, 客栈二楼)——内联 bnode 快照形态（e4/e6 共享 _:f1snap = 同 fluent）
    let f1snap = t_bnode("f1snap");
    // F2 = (城灯, power, on)——引用节点形态 + initially + 断电/重启/再断电
    let f2 = t_nn("f2");
    // F3 = (封印, sealState, 加护)——引用节点形态 + 加护/破碎/重加护（开区间收尾）
    let f3 = t_nn("f3");

    let mut quads: Vec<Quad> = Vec::new();
    // F2 initially（虚拟事件 T_MIN）
    quads.push(q(f2.clone(), EC_INITIALLY, dt(&t(0))));
    // F1 快照声明（内联形态：三谓语在 bnode 上）
    quads.extend(decl(&f1snap, "裴澈", "location", "客栈二楼"));
    // F2/F3 声明
    quads.extend(decl(&f2, "城灯", "power", "on"));
    quads.extend(decl(&f3, "封印", "sealState", "加护"));

    // 事件 helper（宏——闭包可变借用与后续 push 冲突）
    macro_rules! ev {
        ($name:expr, $hour:expr) => {
            quads.push(q(t_nn($name), EC_HAPPENS_AT, dt(&t($hour))));
        };
    }
    // 10 事件
    ev!("e01", 1); // 断电（term F2）
    quads.push(q(t_nn("e01"), EC_TERMINATES, f2.clone()));
    ev!("e02", 2); // 重启（init F2——重启场景）
    quads.push(q(t_nn("e02"), EC_INITIATES, f2.clone()));
    ev!("e03", 3); // 再断电
    quads.push(q(t_nn("e03"), EC_TERMINATES, f2.clone()));
    ev!("e04", 4); // 裴澈上二楼（init F1 快照共享）
    quads.push(q(t_nn("e04"), EC_INITIATES, f1snap.clone()));
    ev!("e05", 5); // 下二楼
    quads.push(q(t_nn("e05"), EC_TERMINATES, f1snap.clone()));
    ev!("e06", 6); // 再上二楼（同一 _:f1snap = 同一 fluent）
    quads.push(q(t_nn("e06"), EC_INITIATES, f1snap.clone()));
    ev!("e07", 7); // 封印加护
    quads.push(q(t_nn("e07"), EC_INITIATES, f3.clone()));
    ev!("e08", 8); // 封印破碎
    quads.push(q(t_nn("e08"), EC_TERMINATES, f3.clone()));
    ev!("e09", 9); // 重新加护（开区间收尾）
    quads.push(q(t_nn("e09"), EC_INITIATES, f3.clone()));
    ev!("e10", 10); // 裴澈离开二楼（F1 收闭区间）
    quads.push(q(t_nn("e10"), EC_TERMINATES, f1snap.clone()));

    let ec = EventCalculus::from_quads(&quads).expect("iron-city 构建");
    // 人工标注预期（逐区间一致）
    let k1 = key("裴澈", "location", "客栈二楼");
    let k2 = key("城灯", "power", "on");
    let k3 = key("封印", "sealState", "加护");
    assert_eq!(
        ec.holds_for(&k1),
        &[(tk(&t(4)), Some(tk(&t(5)))), (tk(&t(6)), Some(tk(&t(10))))]
    );
    assert_eq!(
        ec.holds_for(&k2),
        &[(TIME_MIN, Some(tk(&t(1)))), (tk(&t(2)), Some(tk(&t(3))))]
    );
    assert_eq!(
        ec.holds_for(&k3),
        &[(tk(&t(7)), Some(tk(&t(8)))), (tk(&t(9)), None)]
    );
    // 采样断言（事件流重放语义）
    assert!(ec.holds_at(&k2, tk(&t(0))), "initially 期灯亮");
    assert!(!ec.holds_at(&k2, tk(&t(1))), "断电瞬时灯灭（半开）");
    assert!(ec.holds_at(&k2, tk(&t(2))), "重启瞬时灯亮");
    assert!(!ec.holds_at(&k2, tk(&t(3))), "再断电");
    assert!(!ec.holds_at(&k1, tk(&t(3))), "上楼前不在二楼");
    assert!(ec.holds_at(&k1, tk(&t(4))));
    assert!(!ec.holds_at(&k1, tk(&t(5))), "下楼");
    assert!(ec.holds_at(&k1, tk(&t(6))), "再上楼");
    assert!(ec.holds_at(&k3, tk(&t(8)) - 1), "破碎前一瞬仍加护");
    assert!(ec.holds_at(&k3, tk(&t(7))), "加护期");
    assert!(!ec.holds_at(&k3, tk(&t(8))), "破碎瞬时失去加护");
    assert!(ec.holds_at(&k3, tk(&t(9))), "重加护");
    assert!(ec.holds_at(&k3, tk("9999-12-31T00:00:00Z")), "开区间恒成立");
    // happenedBefore 支撑面（事件时序）
    assert_eq!(ec.event_time(&t_nn("e01")), Some(tk(&t(1))));
    assert_eq!(ec.event_time(&t_nn("e10")), Some(tk(&t(10))));
    // to_quads roundtrip（iron-city 全语料）
    let rt = EventCalculus::from_quads(&ec.to_quads(None)).expect("iron-city roundtrip");
    assert_eq!(rt.holds_for(&k1), ec.holds_for(&k1));
    assert_eq!(rt.holds_for(&k2), ec.holds_for(&k2));
    assert_eq!(rt.holds_for(&k3), ec.holds_for(&k3));
}

// ---------------------------------------------------------------------------
// OWL-104：empty 流——零事件仅 initially 决定；全空 → 空 fluent 集；
// 无引用的三谓语声明不激活
// ---------------------------------------------------------------------------
#[test]
fn owl104_empty_streams() {
    // ① 全空 → 空 fluent 集
    let ec = EventCalculus::from_quads(&[]).expect("空构建");
    assert!(ec.fluents().is_empty());
    assert!(!ec.holds_at(&key("s", "p", "v"), 0));

    // ② 零事件 + initially → 恒成立（同 OWL-096① 但独立锁 empty 流口径）
    let quads = vec![q(t_nn("f1"), EC_INITIALLY, dt("2026-01-01T00:00:00Z"))]
        .into_iter()
        .chain(decl(&t_nn("f1"), "s", "p", "v"))
        .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    assert_eq!(ec.fluents().len(), 1);
    assert_eq!(ec.holds_for(&key("s", "p", "v")), &[(TIME_MIN, None)]);

    // ③ 事件模式下的无引用声明 → 不激活（「无引用的 fluent 节点不需要
    // 声明」的镜像：声明不被任何 initiates/terminates/initially 引用不产生
    // fluent——事件声明在场即事件模式，orphan 声明静默）
    let quads = decl(&t_nn("orphan"), "s", "p", "v")
        .into_iter()
        .chain(std::iter::once(q(
            t_nn("e1"),
            EC_HAPPENS_AT,
            dt("2026-01-01T00:00:00Z"),
        )))
        .chain(std::iter::once(q(t_nn("e1"), EC_INITIATES, t_nn("f1"))))
        .chain(decl(&t_nn("f1"), "s2", "p2", "v2"))
        .collect::<Vec<_>>();
    let ec = EventCalculus::from_quads(&quads).expect("构建");
    assert_eq!(ec.fluents().len(), 1, "仅被引用的 f1 激活");
    assert_eq!(
        ec.holds_for(&key("s2", "p2", "v2")),
        &[(tk("2026-01-01T00:00:00Z"), None)]
    );
    assert!(
        ec.holds_for(&key("s", "p", "v")).is_empty(),
        "orphan 声明不激活"
    );

    // ④ 区间实体模式的最小输入：全无限区间实体（三谓语 + 无时间谓语）
    let quads = decl(&t_bnode("iv0"), "s", "p", "v");
    let ec = EventCalculus::from_quads(&quads).expect("区间实体模式");
    assert_eq!(ec.holds_for(&key("s", "p", "v")), &[(TIME_MIN, None)]);

    // ⑤ 区间实体重叠 → Err（fail-closed——重叠破坏二分正确性）
    let quads: Vec<Quad> = decl(&t_bnode("iv0"), "s", "p", "v")
        .into_iter()
        .chain(std::iter::once(q(
            t_bnode("iv0"),
            EC_HOLDS_FROM,
            dt("2026-01-01T00:00:00Z"),
        )))
        .chain(std::iter::once(q(
            t_bnode("iv0"),
            EC_HOLDS_TO,
            dt("2026-01-05T00:00:00Z"),
        )))
        .chain(decl(&t_bnode("iv1"), "s", "p", "v"))
        .chain(std::iter::once(q(
            t_bnode("iv1"),
            EC_HOLDS_FROM,
            dt("2026-01-03T00:00:00Z"),
        )))
        .collect();
    let err = EventCalculus::from_quads(&quads).unwrap_err();
    assert!(
        matches!(&err, ReasonerError::EcBuild(m) if m.contains("重叠")),
        "重叠指认：{err}"
    );
}
