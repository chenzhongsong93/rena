//! SRL-041~070（批 S2 T2/T3，ADR-S2-1~3）：SRL 求值器核心锁
//!
//! 覆盖:§2.2 SRL-041~080 行——evalRuleSet 层序/GI 差分/evalRuleElements 四元素/
//! 双图口径/头 bnode 每解新鲜/体 bnode 变量化/表达式控制形式三值 + 桥调度/
//! reification·集合·路径展开/守卫。逐测试以套件 eval-43 族镜像为锚（T5 runner
//! 转计分的单元级预锚）。
//!
//! 编号分配（段内顺序）：
//! - SRL-041~044 基本连接/体 bnode/头 bnode（basic/bnodes 族）
//! - SRL-045~049 DATA 差分/双图口径/纯 NOT 体/分层否定（data/negation 族）
//! - SRL-050~053 SET/FILTER/错误剔除/类型转换（assign/filter 族）
//! - SRL-054~058 三值逻辑/RDFS 递归/reification 注解/裸块（link/rdfs 族）
//! - SRL-059~062 守卫双件/FOR·IMPORTS fail-closed
//! - SRL-063~067 集合·路径·tt·属性列表·头注解展开
//! - SRL-068~070 NOW 钉值/确定性/无桥 fail-closed

use rena_owl::engine::MaterializeLimits;
use rena_owl::error::ReasonerError;
use rena_owl::srl::{
    check_wellformed, eval_ruleset, eval_ruleset_with_proofs, parse_ruleset, stratify_ruleset,
    SrlFnEvaluator, SrlGraph, SrlProofLimits, SrlRuleSet, SrlTriple,
};
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::{Dataset, MemoryDataset};

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 测试桥（ADR-S2-2 双桥之 tests 桥）：eval_srl_fn 单源直达
struct SparqlBridge(rena_storage::memory::MemoryGraph);

impl SparqlBridge {
    fn new() -> Self {
        Self(
            MemoryDataset::new(1)
                .default_graph()
                .expect("default_graph"),
        )
    }
}

impl SrlFnEvaluator for SparqlBridge {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        rena_sparql::exec::eval_srl_fn(&self.0, name, args)
            .map_err(|e| ReasonerError::Unsupported(format!("委托层静态错穿透：{e}")))
    }
}

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn int(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn plain(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// Turtle 文本 → 基图（g=None 断言；装载面 = 批 P star 解析器族）
fn graph_of(ttl: &str) -> SrlGraph {
    let it = TurtleStarParser.parse(ttl.as_bytes());
    let mut g = SrlGraph::default();
    for q in it {
        let q = q.expect("夹具 Turtle 解析");
        assert!(q.g.is_none(), "夹具仅默认图");
        g.insert((q.s, q.p, q.o));
    }
    g
}

/// 全链：解析 → 良构 → 分层 → 求值（返回 GI）
fn run(srl: &str, base: &SrlGraph) -> Result<SrlGraph, ReasonerError> {
    run_with(
        srl,
        base,
        &SparqlBridge::new(),
        &MaterializeLimits::default(),
    )
}

fn run_with(
    srl: &str,
    base: &SrlGraph,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
) -> Result<SrlGraph, ReasonerError> {
    let rs = parse_ruleset(srl)?;
    check_wellformed(&rs)?;
    let strata = stratify_ruleset(&rs)?;
    eval_ruleset(&rs, &strata, base, fne, limits)
}

/// GI 与期望三元组集逐项等比对（bnode 自由——bnode 用例以结构断言另写）
fn assert_gi(gi: &SrlGraph, expected: &[SrlTriple]) {
    let mut missing = Vec::new();
    for t in expected {
        if !gi.contains(t) {
            missing.push(format!("{t:?}"));
        }
    }
    assert!(
        missing.is_empty(),
        "GI 缺期望三元组：{missing:?}\nGI 全量：{:?}",
        gi.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        gi.len(),
        expected.len(),
        "GI 规模须与期望恰等（多出：{:?}）",
        gi.iter()
            .filter(|t| !expected.contains(t))
            .collect::<Vec<_>>()
    );
}

const EX: &str = "http://example/";
fn ex(l: &str) -> String {
    format!("{EX}{l}")
}

const PFX: &str = "PREFIX : <http://example/>\n";

// ---------------------------------------------------------------------------
// SRL-041~044：基本连接 / 体 bnode / 头 bnode
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-041——单模式基本规则（eval-basic-01 镜像）
#[test]
fn srl041_basic_single_pattern() {
    let base = graph_of("PREFIX : <http://example/> :s :p :o . :s :p :o2 .");
    let srl = format!("{PFX}RULE {{ :x :q ?o }} WHERE {{ :s :p ?o }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(
        &gi,
        &[
            (iri(&ex("x")), nn(&ex("q")), iri(&ex("o"))),
            (iri(&ex("x")), nn(&ex("q")), iri(&ex("o2"))),
        ],
    );
}

/// 覆盖:§2.2 SRL-042——双模式 join（eval-basic-02 镜像；兼容合并共享变量）
#[test]
fn srl042_two_pattern_join() {
    let base = graph_of("PREFIX : <http://example/> :s :p :z . :z :q :o . :z2 :q :no .");
    let srl = format!("{PFX}RULE {{ :x :q ?o }} WHERE {{ :s :p ?z . ?z :q ?o }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("q")), iri(&ex("o")))]);
}

/// 覆盖:§2.2 SRL-043——体 bnode 变量化：`[]` 通配 + `_:b ?p _:b` 同标签同变量
/// （eval-basic-bnodes-pattern-1/3 镜像——主宾同标签 = 自环匹配锚）
#[test]
fn srl043_body_bnode_as_var() {
    // [] :p ?o ——匿名主语通配
    let base = graph_of("PREFIX : <http://example/> :a :p :o .");
    let srl = format!("{PFX}RULE {{ :x :q ?o }} WHERE {{ [] :p ?o }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("q")), iri(&ex("o")))]);

    // _:b ?p _:b ——同标签同变量：仅自环三元组匹配（:s1 :p :s1 中，:s2 :q :s3 否）
    let base = graph_of("PREFIX : <http://example/> :s1 :p :s1 . :s2 :q :s3 .");
    let srl = format!("{PFX}RULE {{ :x ?p \"match\" }} WHERE {{ _:b ?p _:b }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("p")), plain("match"))]);

    // _:b 跨模式共享（eval-basic-bnodes-pattern-4 镜像）：?s :p1 _:b . _:b :p2 ?o
    let base = graph_of("PREFIX : <http://example/> :s :p1 :m . :m :p2 :o . :m2 :p2 :no .");
    let srl = format!("{PFX}RULE {{ ?s :q ?o }} WHERE {{ ?s :p1 _:b . _:b :p2 ?o }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("s")), nn(&ex("q")), iri(&ex("o")))]);
}

/// 覆盖:§2.2 SRL-044——头 bnode 每（规则 × 解）新鲜（eval-bnodes-02/03 镜像：
/// 两规则 × 两解 = 四互异 bnode）
#[test]
fn srl044_head_bnode_fresh_per_solution() {
    let base = graph_of("PREFIX : <http://example/> :s :p :o1 . :s :p :o2 .");
    let srl = format!(
        "{PFX}RULE {{ [] :q \"Rule\" }} WHERE {{ ?s :p ?o }}\nRULE {{ [] :q \"Rule\" }} WHERE {{ ?s :p ?o }}"
    );
    let gi = run(&srl, &base).expect("求值");
    assert_eq!(gi.len(), 4, "两规则 × 两解 = 4 条（bnode 互异不去重）");
    let mut subjects: Vec<&Term> = gi.iter().map(|t| &t.0).collect();
    subjects.sort();
    subjects.dedup();
    assert_eq!(subjects.len(), 4, "四个 bnode 主语互异（每解新鲜锚）");
    assert!(
        subjects.iter().all(|t| matches!(t, Term::BlankNode(_))),
        "主语全为 bnode"
    );
}

// ---------------------------------------------------------------------------
// SRL-045~049：DATA 差分 / 双图口径 / 纯 NOT 体 / 分层否定
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-045——GI = D ∖ G0 差分（eval-data-01 扩展锚：DATA 三元组已在
/// 基图 → 不入 GI；不在 → 入 GI）
#[test]
fn srl045_data_diff_gi() {
    // 基图不含 :a :b :c → GI = {(:a,:b,:c)}
    let base = SrlGraph::default();
    let srl = format!("{PFX}DATA {{ :a :b :c }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("a")), nn(&ex("b")), iri(&ex("c")))]);

    // 基图已含 → GI 空（差分逐字）
    let base = graph_of("PREFIX : <http://example/> :a :b :c .");
    let gi = run(&srl, &base).expect("求值");
    assert!(gi.is_empty(), "DATA 三元组已在基图 → GI 差分为空");
}

/// 覆盖:§2.2 SRL-046——NOT GROUND 仅匹 G0（eval-neg-ground-01/02/03 三形态镜像）
#[test]
fn srl046_not_ground_matches_g0_only() {
    let rule = "RULE { :x :msg \"inferred\" } WHERE { :s :p ?o . NOT GROUND { :s :p ?o } }";
    // 01：基图含 :s :p :o → NOT GROUND 匹 G0 命中 → 剔解 → GI 空
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let gi = run(&format!("{PFX}{rule}"), &base).expect("求值");
    assert!(gi.is_empty(), "01：G0 命中 NOT GROUND → 不产 msg");

    // 02：:s :p :o 由前规则**派生**（GE 可见、G0 不可见）→ NOT GROUND 不命中 → 产 msg
    let base = SrlGraph::default();
    let srl = format!("{PFX}RULE {{ :s :p :o }} WHERE {{ }}\n{rule}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(
        &gi,
        &[
            (iri(&ex("s")), nn(&ex("p")), iri(&ex("o"))),
            (iri(&ex("x")), nn(&ex("msg")), plain("inferred")),
        ],
    );

    // 03：DATA 块三元组 = 派生侧（GD 可见、G0 不可见）→ 同样产 msg
    let base = SrlGraph::default();
    let srl = format!("{PFX}DATA {{ :s :p :o }}\n{rule}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(
        &gi,
        &[
            (iri(&ex("s")), nn(&ex("p")), iri(&ex("o"))),
            (iri(&ex("x")), nn(&ex("msg")), plain("inferred")),
        ],
    );
}

/// 覆盖:§2.2 SRL-047——WHERE GROUND 体仅匹 G0（eval-where-ground-01/02/03 镜像；
/// 内层裸 NOT 在 GROUND 规则下同匹 G0）
#[test]
fn srl047_where_ground_body_g0_only() {
    // 01：基图含 :s:p:o，体匹 G0 命中；内层裸 NOT（GROUND 规则下 G=G0）同命中 → 剔
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let srl = format!(
        "{PFX}RULE {{ :x :msg \"inferred\" }} WHERE GROUND {{ :s :p ?o . NOT {{ :s :p ?o }} }}"
    );
    let gi = run(&srl, &base).expect("求值");
    assert!(gi.is_empty(), "01：G0 命中 → 裸 NOT 剔解");

    // 02：:s:p:o 派生 → WHERE GROUND 体匹 G0 不可见 → 体无解 → GI 仅派生三元组
    let base = SrlGraph::default();
    let srl = format!(
        "{PFX}RULE {{ :s :p :o }} WHERE {{ }}\nRULE {{ :x :msg \"inferred\" }} WHERE GROUND {{ :s :p ?o . NOT {{ :s :p ?o }} }}"
    );
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("s")), nn(&ex("p")), iri(&ex("o")))]);

    // 03：DATA 块入 GD 不入 G0 → WHERE GROUND 体仍不可见 → GI 仅 DATA 三元组
    let base = SrlGraph::default();
    let srl = format!(
        "{PFX}DATA {{ :s :p :o }}\nRULE {{ :x :msg \"inferred\" }} WHERE GROUND {{ :s :p ?o . NOT {{ :s :p ?o }} }}"
    );
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("s")), nn(&ex("p")), iri(&ex("o")))]);
}

/// 覆盖:§2.2 SRL-048——纯 NOT 体（零正原子合法；eval-negation-01 镜像：
/// SEQ0={μ0} 播种，NEG 空则 μ0 留存）
#[test]
fn srl048_not_only_body() {
    let srl = format!("{PFX}RULE {{ :x :p \"absent\" }} WHERE {{ NOT {{ ?s :q ?o }} }}");
    // 空基图 → NOT 空 → μ0 留存 → 头产一条
    let gi = run(&srl, &SrlGraph::default()).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("p")), plain("absent"))]);
    // 基图含 :a :q :b → NEG 非空 → 无产出
    let base = graph_of("PREFIX : <http://example/> :a :q :b .");
    let gi = run(&srl, &base).expect("求值");
    assert!(gi.is_empty());
}

/// 覆盖:§2.2 SRL-049——分层否定（eval-negation-02a/b 镜像：规则文档序置换
/// 同产出——分层序而非文档序决定 NAF 口径）
#[test]
fn srl049_stratified_negation_order_independent() {
    let l0 = "RULE { :x :level0 123 } WHERE { :x1 :data 123 }\nRULE { :x :level0 2 } WHERE { :x1 :data 2 }";
    let l1 = "RULE { :x :q 123 } WHERE { NOT { ?a :level0 123 } }\nRULE { :x :q 999 } WHERE { NOT { ?a :level0 999 } }";
    let l2 = "RULE { :X :p \"AAA\" } WHERE { NOT { ?x :q 123 } }";
    let base = graph_of("PREFIX : <http://example/> :x1 :data 123 . :x1 :data 2 .");
    let expected = &[
        (iri(&ex("x")), nn(&ex("level0")), int(123)),
        (iri(&ex("x")), nn(&ex("level0")), int(2)),
        // level0 999 不存在 → :x :q 999 派生；level0 123 存在 → :x :q 123 不派生
        (iri(&ex("x")), nn(&ex("q")), int(999)),
        // :q 123 不派生 → L2 产 AAA
        (iri(&ex("X")), nn(&ex("p")), plain("AAA")),
    ];
    let gi_a = run(&format!("{PFX}{l0}\n{l1}\n{l2}"), &base).expect("a 序求值");
    assert_gi(&gi_a, expected);
    let gi_b = run(&format!("{PFX}{l2}\n{l1}\n{l0}"), &base).expect("b 序求值");
    assert_gi(&gi_b, expected);
}

// ---------------------------------------------------------------------------
// SRL-050~053：SET / FILTER / 错误剔除 / 类型转换
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-050——SET 空体播种（eval-assign-01 镜像：SEQ={μ0} 经 SET
/// 产一解）+ SET 常量表达式不经图
#[test]
fn srl050_set_empty_body() {
    let srl = format!("{PFX}RULE {{ :s :p ?v }} WHERE {{ SET( ?v := 1 ) }}");
    let gi = run(&srl, &SrlGraph::default()).expect("求值");
    assert_gi(&gi, &[(iri(&ex("s")), nn(&ex("p")), int(1))]);
}

/// 覆盖:§2.2 SRL-051——SET 算术 + join 链（eval-assign-02 镜像）+ 赋值错误
/// 剔解（eval-assign-03/error-1 镜像：1/0 → 解整体剔除，:in 臂同消）
#[test]
fn srl051_set_arith_and_error_drop() {
    // assign-02：?v + 1
    let base = graph_of("PREFIX : <http://example/> :x :xv 41 .");
    let srl = format!("{PFX}RULE {{ :s :p ?v1 }} WHERE {{ :x :xv ?v . SET( ?v1 := ?v + 1 ) }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("s")), nn(&ex("p")), int(42))]);

    // assign-03：SET(?x := 1/0) 先剔唯一解 → 后位模式永不匹 → GI 空
    let base = graph_of("PREFIX : <http://example/> :s :p 1 .");
    let srl = format!("{PFX}RULE {{ :Z ?p :z }} WHERE {{ SET(?x := 1/0) . :s ?p ?x }}");
    let gi = run(&srl, &base).expect("求值");
    assert!(gi.is_empty(), "SET 错误剔解 → 后位模式无解");

    // assign-error-1 扩展：?o=0 解剔除（:in 臂同消），?o=2 解留存
    let base = graph_of("PREFIX : <http://example/> :a :data 0 . :b :data 2 .");
    let srl =
        format!("{PFX}RULE {{ ?x :in ?o ; :out ?z }} WHERE {{ ?x :data ?o . SET ( ?z := 1/?o ) }}");
    let gi = run(&srl, &base).expect("求值");
    let dec_half = Term::Literal(Literal {
        lexical: "0.5".to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#decimal")),
        lang: None,
        dir: None,
    });
    assert_gi(
        &gi,
        &[
            (iri(&ex("b")), nn(&ex("in")), int(2)),
            (iri(&ex("b")), nn(&ex("out")), dec_half),
        ],
    );
}

/// 覆盖:§2.2 SRL-052——FILTER EBV 留存 + 求值错误剔解（eval-filter-01/
/// filter-error-1 镜像）
#[test]
fn srl052_filter_ebv_and_error() {
    // filter-01：?v > 1 留存
    let base = graph_of("PREFIX : <http://example/> :s :p 0 . :s :p 2 .");
    let srl = format!("{PFX}RULE {{ :x :q ?v }} WHERE {{ :s ?p ?v . FILTER( ?v > 1 ) }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("q")), int(2))]);

    // filter-error-1：FILTER(1/?o)——?o=0 错误剔解；?o=2 → 0.5 EBV true 留存
    let base = graph_of("PREFIX : <http://example/> :a :data 0 . :b :data 2 .");
    let srl = format!("{PFX}RULE {{ ?x :out ?o }} WHERE {{ ?x :data ?o . FILTER( 1/?o ) }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("b")), nn(&ex("out")), int(2))]);
}

/// 覆盖:§2.2 SRL-053——xsd:integer 向零截断 + NOT GROUND 默认值模式
/// （eval-dft-value-neg-01 镜像：基图已有值不覆写）
#[test]
fn srl053_cast_truncation_default_value() {
    let base = graph_of(
        "PREFIX : <http://example/> :A :distanceMiles 5 . :A :distanceKm 8 . :B :distanceMiles 10 .",
    );
    let srl = format!(
        "{PFX}PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\n\
         RULE {{ ?x :distanceKm ?km }} WHERE {{ ?x :distanceMiles ?m . \
         NOT GROUND {{ ?x :distanceKm ?k }} . \
         SET ( ?km := xsd:integer(?m * 1.60934) ) }}"
    );
    let gi = run(&srl, &base).expect("求值");
    // 10 英里 → 16.0934 截断 16；:A 基图已有 :distanceKm → NOT GROUND 剔解
    assert_gi(&gi, &[(iri(&ex("B")), nn(&ex("distanceKm")), int(16))]);
}

// ---------------------------------------------------------------------------
// SRL-054~058：三值逻辑 / RDFS 递归 / reification 注解 / 裸块
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-054——表达式控制形式原生三值（§17.2 真值表 + IF 惰性 + IN）：
/// 全经 SET/FILTER 产出锚
#[test]
fn srl054_three_value_and_if_in() {
    // F && E = F（短路不求右）；E || T = T；IF 恰求一分支（错误分支不求值）
    let base = graph_of("PREFIX : <http://example/> :s :v 1 .");
    let srl = format!(
        "{PFX}RULE {{ :r :a ?a ; :b ?b ; :c ?c ; :d ?d ; :e ?e }} WHERE {{ :s :v ?x . \
         SET( ?a := false && (1/0 > 0) ) . \
         SET( ?b := (1/0 > 0) || true ) . \
         SET( ?c := IF(?x = 1, \"one\", 1/0) ) . \
         SET( ?d := !(?x = 2) ) . \
         SET( ?e := ?x IN (1, 2) ) }}"
    );
    let gi = run(&srl, &base).expect("求值");
    let b = |v: bool| {
        Term::Literal(Literal {
            lexical: if v { "true" } else { "false" }.to_string(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None,
        })
    };
    assert_gi(
        &gi,
        &[
            (iri(&ex("r")), nn(&ex("a")), b(false)),
            (iri(&ex("r")), nn(&ex("b")), b(true)),
            (iri(&ex("r")), nn(&ex("c")), plain("one")),
            (iri(&ex("r")), nn(&ex("d")), b(true)),
            (iri(&ex("r")), nn(&ex("e")), b(true)),
        ],
    );

    // IF 错误分支命中 = 解剔除（对照臂：?x=2 走 1/0 分支）
    let base = graph_of("PREFIX : <http://example/> :s :v 2 .");
    let srl = format!(
        "{PFX}RULE {{ :r :c ?c }} WHERE {{ :s :v ?x . SET( ?c := IF(?x = 1, \"one\", 1/0) ) }}"
    );
    let gi = run(&srl, &base).expect("求值");
    assert!(gi.is_empty(), "IF 选中错误分支 → SET 剔解");

    // NOT IN + IN 错误容忍（成员比较全否且无错 → false/true）
    let base = graph_of("PREFIX : <http://example/> :s :v 3 .");
    let srl = format!("{PFX}RULE {{ :r :x ?x }} WHERE {{ :s :v ?x . FILTER( ?x NOT IN (1, 2) ) }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("r")), nn(&ex("x")), int(3))]);
}

/// 覆盖:§2.2 SRL-055——RDFS 规则组（rdfs.srl 镜像）：传递闭包 do-while 定点 +
/// 变量谓语规则（subProperty 面）+ domain/range
#[test]
fn srl055_rdfs_recursion_var_predicate() {
    let srl = format!(
        "{PFX}PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n\
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n\
         RULE {{ ?a rdfs:subClassOf ?c }} WHERE {{ ?a rdfs:subClassOf ?b . ?b rdfs:subClassOf ?c }}\n\
         RULE {{ ?a rdf:type ?y }} WHERE {{ ?a rdf:type ?x . ?x rdfs:subClassOf ?y }}\n\
         RULE {{ ?a rdfs:subPropertyOf ?c }} WHERE {{ ?a rdfs:subPropertyOf ?b . ?b rdfs:subPropertyOf ?c }}\n\
         RULE {{ ?a ?prop ?o }} WHERE {{ ?a ?subProp ?o . ?subProp rdfs:subPropertyOf ?prop }}\n\
         RULE {{ ?a rdf:type ?y }} WHERE {{ ?a ?p ?o . ?p rdfs:domain ?y }}"
    );
    let base = graph_of(
        "PREFIX : <http://example/> PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         :C1 rdfs:subClassOf :C2 . :C2 rdfs:subClassOf :C3 . \
         :i rdf:type :C1 . \
         :sub1 rdfs:subPropertyOf :sup1 . :i :sub1 :j . \
         :hasX rdfs:domain :Dom . :k :hasX :v .",
    );
    let gi = run(&srl, &base).expect("求值");
    let rdfs = "http://www.w3.org/2000/01/rdf-schema#";
    let rdf_type = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    // 传递闭包（C1→C2→C3）+ type 传播 + subProperty 变量谓语 + domain
    assert_gi(
        &gi,
        &[
            (
                iri(&ex("C1")),
                nn(&format!("{rdfs}subClassOf")),
                iri(&ex("C3")),
            ),
            (iri(&ex("i")), nn(rdf_type), iri(&ex("C2"))),
            (iri(&ex("i")), nn(rdf_type), iri(&ex("C3"))),
            (iri(&ex("i")), nn(&ex("sup1")), iri(&ex("j"))),
            (iri(&ex("k")), nn(rdf_type), iri(&ex("Dom"))),
        ],
    );
}

/// 覆盖:§2.2 SRL-056——reification 注解模式（link-1-path 镜像：`~?link`
/// reifier 变量 + `{| :weight ?w |}` 块 + FILTER 权重门 + 递归闭包）
#[test]
fn srl056_link_reifier_annotation() {
    let srl = format!(
        "{PFX}RULE {{ ?x :connected ?z }} WHERE {{ ?x :link ?z ~?link {{| :weight ?w |}} . FILTER(?w > 5) }}\n\
         RULE {{ ?x :connected ?y }} WHERE {{ ?x :connected ?z . ?z :connected ?y }}"
    );
    let base = graph_of(
        "PREFIX : <http://example/> \
         :x1 :link :x2 ~:linkB {| :weight 9 |} . \
         :x2 :link :x3 ~:linkC {| :weight 1 |} . \
         :x3 :link :x4 ~:linkD {| :weight 8 |} .",
    );
    let gi = run(&srl, &base).expect("求值");
    // 弱链 x2→x3（weight 1）不连；x1→x2、x3→x4 单跳；递归无新增（x1→x3 经弱链断）
    assert_gi(
        &gi,
        &[
            (iri(&ex("x1")), nn(&ex("connected")), iri(&ex("x2"))),
            (iri(&ex("x3")), nn(&ex("connected")), iri(&ex("x4"))),
        ],
    );
}

/// 覆盖:§2.2 SRL-057——裸注解块（link-2-path 镜像：无 `~` 前缀 = fresh reifier
/// 变量 + 隐含 reifies 模式——批 P Turtle 1.2 口径）
#[test]
fn srl057_bare_annotation_block() {
    let srl = format!(
        "{PFX}RULE {{ ?x :connected ?z }} WHERE {{ ?x :link ?z {{| :weight ?w |}} . FILTER(?w > 5) }}"
    );
    let base = graph_of(
        "PREFIX : <http://example/> \
         :x1 :link :x2 ~:linkB {| :weight 9 |} . \
         :x2 :link :x3 ~:linkC {| :weight 1 |} .",
    );
    let gi = run(&srl, &base).expect("求值");
    assert_gi(
        &gi,
        &[(iri(&ex("x1")), nn(&ex("connected")), iri(&ex("x2")))],
    );
}

/// 覆盖:§2.2 SRL-058——头注解实例化（`~:r {| :w 1 |}`：主三元组 + reifies +
/// 块三元组三件产出）
#[test]
fn srl058_head_annotation_instantiation() {
    let base = graph_of("PREFIX : <http://example/> :a :b :c .");
    let srl = format!("{PFX}RULE {{ :s :p :o ~:r {{| :w 1 |}} }} WHERE {{ :a :b ?c }}");
    let gi = run(&srl, &base).expect("求值");
    let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let tt = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
        iri(&ex("s")),
        nn(&ex("p")),
        iri(&ex("o")),
    )));
    assert_gi(
        &gi,
        &[
            (iri(&ex("s")), nn(&ex("p")), iri(&ex("o"))),
            (iri(&ex("r")), nn(&format!("{rdf}reifies")), tt),
            (iri(&ex("r")), nn(&ex("w")), int(1)),
        ],
    );
}

// ---------------------------------------------------------------------------
// SRL-059~062：守卫 / FOR / IMPORTS fail-closed
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-059——do-while 轮数守卫（递归规则需 3 轮定点，max_rounds=2
/// → QuotaExceeded）
#[test]
fn srl059_guard_max_rounds() {
    let srl = format!(
        "{PFX}RULE {{ ?x :connected ?z }} WHERE {{ ?x :link ?z }}\n\
         RULE {{ ?x :connected ?y }} WHERE {{ ?x :connected ?z . ?z :connected ?y }}"
    );
    let base = graph_of("PREFIX : <http://example/> :a :link :b . :b :link :c . :c :link :d .");
    let limits = MaterializeLimits {
        max_derived_triples: 1_000_000,
        max_rounds: 2,
        max_derivation_records: 1_000_000,
    };
    let rs = parse_ruleset(&srl).expect("解析");
    check_wellformed(&rs).expect("良构");
    let strata = stratify_ruleset(&rs).expect("分层");
    match eval_ruleset(&rs, &strata, &base, &SparqlBridge::new(), &limits) {
        Err(ReasonerError::QuotaExceeded { what, max, .. }) => {
            assert_eq!(what, "SRL do-while 迭代轮数");
            assert_eq!(max, 2);
        }
        other => panic!("须轮数 QuotaExceeded，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-060——派生规模守卫（GE 超 max_derived_triples → QuotaExceeded；
/// 口径含基图——limit=基图规模则任一派生触发）
#[test]
fn srl060_guard_max_triples() {
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let srl = format!("{PFX}RULE {{ :x :q ?o }} WHERE {{ :s :p ?o }}");
    let limits = MaterializeLimits {
        max_derived_triples: 1, // 基图已 1 条 → 派生即超
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    };
    let rs = parse_ruleset(&srl).expect("解析");
    check_wellformed(&rs).expect("良构");
    let strata = stratify_ruleset(&rs).expect("分层");
    match eval_ruleset(&rs, &strata, &base, &SparqlBridge::new(), &limits) {
        Err(ReasonerError::QuotaExceeded { what, .. }) => {
            assert_eq!(what, "SRL 求值图三元组");
        }
        other => panic!("须三元组 QuotaExceeded，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-061——SPARQL 1.2 RL 已移除 FOR 子句（空 AST 规则可正常求值，解析拒绝 FOR）
#[test]
fn srl061_for_clause_removed() {
    let mut rs = SrlRuleSet::default();
    rs.blocks
        .push(rena_owl::srl::SrlBlock::Rule(rena_owl::srl::SrlRule {
            id: None,
            body_ground_only: false,
            head: vec![],
            body: vec![],
        }));
    let strata = stratify_ruleset(&rs).expect("分层");
    let gi = eval_ruleset(
        &rs,
        &strata,
        &SrlGraph::default(),
        &SparqlBridge::new(),
        &MaterializeLimits::default(),
    )
    .expect("空头体规则可求值");
    assert!(gi.is_empty());
    assert!(
        parse_ruleset("PREFIX : <http://example/>\nRULE {} FOR ?this IN :Shape WHERE { }").is_err(),
        "SPARQL 1.2 RL 解析须拒绝已移除的 FOR 子句"
    );
}

/// 覆盖:§2.2 SRL-062——IMPORTS 未解析残留 fail-closed（resolver 面归 T4；
/// 求值入口见非空 imports 即 Unsupported）
#[test]
fn srl062_imports_unresolved_fail_closed() {
    let mut rs = SrlRuleSet::default();
    rs.imports.push(ex("lib.srl"));
    let strata = stratify_ruleset(&rs).expect("分层");
    match eval_ruleset(
        &rs,
        &strata,
        &SrlGraph::default(),
        &SparqlBridge::new(),
        &MaterializeLimits::default(),
    ) {
        Err(ReasonerError::Unsupported(m)) => assert!(m.contains("IMPORTS")),
        other => panic!("IMPORTS 未解析须 Unsupported，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// SRL-063~067：集合 / 路径 / triple term / 属性列表 / 展开器面
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-063——集合模式（`( ?a ?b )` 体位 → first/rest 链 join）
#[test]
fn srl063_collection_pattern() {
    let base = graph_of("PREFIX : <http://example/> :s :list ( 1 2 ) . :s :list ( 9 ) .");
    let srl = format!("{PFX}RULE {{ :x :first ?a }} WHERE {{ :s :list ( ?a ?b ) }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("first")), int(1))]);
}

/// 覆盖:§2.2 SRL-064——集合模板（头 `( 1 2 )` → 胞元 bnode 两件 + first/rest
/// 四件 + 根一件 = 5 条，rdf:nil 收束）
#[test]
fn srl064_collection_template() {
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let srl = format!("{PFX}RULE {{ :s :list ( 1 2 ) }} WHERE {{ :s :p ?o }}");
    let gi = run(&srl, &base).expect("求值");
    assert_eq!(gi.len(), 5, "根 + 2×(first+rest) = 5");
    let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let nil = iri(&format!("{rdf}nil"));
    let root = gi
        .iter()
        .find(|t| t.0 == iri(&ex("s")) && t.1 .0 == ex("list"))
        .map(|t| t.2.clone())
        .expect("根三元组");
    let Term::BlankNode(_) = root else {
        panic!("集合根须 bnode，实 {root:?}")
    };
    // rest 链末端 = rdf:nil
    assert!(
        gi.iter()
            .any(|t| t.1 .0 == format!("{rdf}rest") && t.2 == nil),
        "rest 链收束 rdf:nil"
    );
}

/// 覆盖:§2.2 SRL-065——路径模式（序列 + 逆：`?x :p/^:q ?y` = (x p f).(y q f)）
#[test]
fn srl065_path_seq_inverse() {
    let base = graph_of("PREFIX : <http://example/> :a :p :b . :c :q :b .");
    let srl = format!("{PFX}RULE {{ :x :reach ?y }} WHERE {{ ?x :p/^:q ?y }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("reach")), iri(&ex("c")))]);
}

/// 覆盖:§2.2 SRL-066——triple term 结构模式（`<<( ?s :p ?o )>>` 宾语位，
/// 变量成员逐位绑定）
#[test]
fn srl066_triple_term_pattern() {
    let base = graph_of(
        "PREFIX : <http://example/> PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
         :r rdf:reifies <<( :s :p :o )>> .",
    );
    let srl = format!(
        "{PFX}PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n\
         RULE {{ :x :subj ?s }} WHERE {{ :r rdf:reifies <<( ?s :p ?o )>> }}"
    );
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("subj")), iri(&ex("s")))]);
}

/// 覆盖:§2.2 SRL-067——空白节点属性列表模式（`[ :p ?v ] :q ?o` = fresh 变量
/// 节点两谓宾 join）
#[test]
fn srl067_bnode_plist_pattern() {
    let base = graph_of("PREFIX : <http://example/> :n :p 1 . :n :q 2 . :m :p 1 .");
    let srl = format!("{PFX}RULE {{ :x :r ?o }} WHERE {{ [ :p ?v ] :q ?o }}");
    let gi = run(&srl, &base).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("r")), int(2))]);
}

// ---------------------------------------------------------------------------
// SRL-068~070：NOW 钉值 / 确定性 / 无桥 fail-closed
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-068——NOW() 求值期钉值（同次 eval_ruleset 内两 SET 同值）
#[test]
fn srl068_now_pinned_per_evaluation() {
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let srl = format!(
        "{PFX}RULE {{ :s :t1 ?a ; :t2 ?b }} WHERE {{ :s :p ?o . SET(?a := NOW()) . SET(?b := NOW()) }}"
    );
    let gi = run(&srl, &base).expect("求值");
    let t1 = gi
        .iter()
        .find(|t| t.1 .0 == ex("t1"))
        .map(|t| t.2.clone())
        .expect("t1");
    let t2 = gi
        .iter()
        .find(|t| t.1 .0 == ex("t2"))
        .map(|t| t.2.clone())
        .expect("t2");
    assert_eq!(t1, t2, "NOW 同次求值钉同值");
    let Term::Literal(l) = t1 else {
        panic!("NOW 须字面量")
    };
    assert_eq!(
        l.datatype.unwrap().0,
        "http://www.w3.org/2001/XMLSchema#dateTime"
    );
}

/// 覆盖:§2.2 SRL-069——bnode 产生确定性（同输入两次求值 → GI 逐项全等，
/// `_srl:h{n}` 计数器命名空间）
#[test]
fn srl069_bnode_generation_deterministic() {
    let base = graph_of("PREFIX : <http://example/> :s :p :o1 . :s :p :o2 .");
    let srl = format!("{PFX}RULE {{ [] :q \"Rule\" }} WHERE {{ ?s :p ?o }}");
    let g1 = run(&srl, &base).expect("求值 1");
    let g2 = run(&srl, &base).expect("求值 2");
    let mut v1: Vec<_> = g1.iter().cloned().collect();
    let mut v2: Vec<_> = g2.iter().cloned().collect();
    v1.sort();
    v2.sort();
    assert_eq!(v1, v2, "同输入同产出（bnode 确定性锚）");
    assert!(
        v1.iter()
            .all(|t| matches!(&t.0, Term::BlankNode(l) if l.starts_with("_srl:h"))),
        "头 bnode 命名空间 _srl:h"
    );
}

/// 覆盖:§2.2 SRL-070——无桥装配 fail-closed（SrlFnEvaluator 默认 Unsupported
/// 穿透；纯模式规则无函数调用仍正常求值——委托仅表达式面触及）
#[test]
fn srl070_no_bridge_fail_closed() {
    struct NoBridge;
    impl SrlFnEvaluator for NoBridge {} // 全默认 = Unsupported

    // 无表达式规则：不触委托 → 正常
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let srl = format!("{PFX}RULE {{ :x :q ?o }} WHERE {{ :s :p ?o }}");
    let gi = run_with(&srl, &base, &NoBridge, &MaterializeLimits::default()).expect("求值");
    assert_gi(&gi, &[(iri(&ex("x")), nn(&ex("q")), iri(&ex("o")))]);

    // 含算术 SET：触委托 → Unsupported 穿透
    let srl = format!("{PFX}RULE {{ :s :p ?v }} WHERE {{ :x :xv ?v0 . SET( ?v := ?v0 + 1 ) }}");
    let base = graph_of("PREFIX : <http://example/> :x :xv 1 .");
    match run_with(&srl, &base, &NoBridge, &MaterializeLimits::default()) {
        Err(ReasonerError::Unsupported(m)) => assert!(m.contains("plus")),
        other => panic!("无桥须 Unsupported 穿透，实 {other:?}"),
    }
}

/// 覆盖：SPARQL 1.2 RL `GROUP` 聚合与 W3C #1377 空组语义
#[test]
fn sparql12_rl_group_aggregates_and_empty_group_1377() {
    // 1. 有 BY 分组求值：COUNT / COUNT(DISTINCT) / SUM / MIN / MAX
    let base = graph_of(
        "PREFIX : <http://example/> \
         :g1 :item :a, :b . :a :val 10 . :b :val 10 . :b :tag \"x\" . \
         :g2 :item :c . :c :val 5 .",
    );
    let srl = format!(
        "{PFX}RULE {{ ?g :cnt ?c ; :dist ?dc ; :sum ?s ; :min ?mn ; :max ?mx }} \
         WHERE {{ GROUP BY ?g {{ ?g :item ?it . ?it :val ?v }} [ ?c := COUNT(?v), ?dc := COUNT(DISTINCT ?v), ?s := SUM(?v), ?mn := MIN(?v), ?mx := MAX(?v) ] }}"
    );
    let gi = run(&srl, &base).expect("GROUP BY 求值");
    assert_gi(
        &gi,
        &[
            (iri(&ex("g1")), nn(&ex("cnt")), int(2)),
            (iri(&ex("g1")), nn(&ex("dist")), int(1)),
            (iri(&ex("g1")), nn(&ex("sum")), int(20)),
            (iri(&ex("g1")), nn(&ex("min")), int(10)),
            (iri(&ex("g1")), nn(&ex("max")), int(10)),
            (iri(&ex("g2")), nn(&ex("cnt")), int(1)),
            (iri(&ex("g2")), nn(&ex("dist")), int(1)),
            (iri(&ex("g2")), nn(&ex("sum")), int(5)),
            (iri(&ex("g2")), nn(&ex("min")), int(5)),
            (iri(&ex("g2")), nn(&ex("max")), int(5)),
        ],
    );

    // 2. W3C #1377：无 BY 且 P 无匹配 → 形成 1 个空组，COUNT(*)=0, SUM(?v)=0；有 BY 则不出解
    let empty_base = SrlGraph::default();
    let srl_no_by = format!(
        "{PFX}RULE {{ :r :count ?c ; :sum ?s }} \
         WHERE {{ GROUP {{ ?x :p ?v }} [ ?c := COUNT(*), ?s := SUM(?v) ] }}"
    );
    let gi_no_by = run(&srl_no_by, &empty_base).expect("无 BY 空组求值");
    assert_gi(
        &gi_no_by,
        &[
            (iri(&ex("r")), nn(&ex("count")), int(0)),
            (iri(&ex("r")), nn(&ex("sum")), int(0)),
        ],
    );

    let srl_with_by = format!(
        "{PFX}RULE {{ ?x :count ?c }} WHERE {{ GROUP BY ?x {{ ?x :p ?v }} [ ?c := COUNT(*) ] }}"
    );
    let gi_with_by = run(&srl_with_by, &empty_base).expect("有 BY 空组求值");
    assert!(gi_with_by.is_empty(), "有 BY 无匹配时不产生空组");

    // 3. W3C #1377：无 BY 空组若含 MIN/MAX → 聚合出错导致整组丢弃（连带 COUNT(*) 也不出）
    let srl_empty_min = format!(
        "{PFX}RULE {{ :r :count ?c ; :min ?m }} \
         WHERE {{ GROUP {{ ?x :p ?v }} [ ?c := COUNT(*), ?m := MIN(?v) ] }}"
    );
    let gi_empty_min = run(&srl_empty_min, &empty_base).expect("空组含 MIN 求值");
    assert!(gi_empty_min.is_empty(), "空组遇 MIN/MAX 必须整组丢弃");

    // 4. 非空组内 SUM 遇非数值 → 整组丢弃（含同组 COUNT(*)）
    let bad_sum_base = graph_of("PREFIX : <http://example/> :g1 :v \"bad\" .");
    let srl_bad_sum = format!(
        "{PFX}RULE {{ ?g :c ?c ; :s ?s }} \
         WHERE {{ GROUP BY ?g {{ ?g :v ?v }} [ ?c := COUNT(*), ?s := SUM(?v) ] }}"
    );
    let gi_bad_sum = run(&srl_bad_sum, &bad_sum_base).expect("非数值 SUM 整组丢弃");
    assert!(gi_bad_sum.is_empty(), "单聚合失败须丢弃整组");
}

/// Issue #139：500 实体 / 2,533 三元组按慢声明序求值（含 includeProofs=true 推导轨迹）
/// 验证：① 慢声明序与手动最优序输出及推导严格同构；② 取消按声明序嵌套笛卡尔乘积，耗时远低于 250ms 门槛。
#[test]
fn issue139_srl_slow_declared_order_with_proofs_500_entities() {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    let mut ttl = String::from("@prefix : <http://example/> .\n@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n");
    // 500 entities × 5 triples = 2,500 triples + 33 cohort/tension metadata triples = 2,533 triples.
    for i in 0..500usize {
        let c = i % 25;
        ttl.push_str(&format!(
            ":e{i} a :Entity ; :inCohort :c{c} ; :score {} ; :status :Active ; :region :North .\n",
            (i % 100) + 1
        ));
    }
    // 25 cohorts + 8 metadata triples = 33 triples (only 2 cohorts tagged :SmallCohort).
    for c in 0..25usize {
        ttl.push_str(&format!(":c{c} a :Cohort .\n"));
    }
    ttl.push_str(":c0 :size :SmallCohort ; :tensionTrigger true .\n");
    ttl.push_str(":c1 :size :SmallCohort ; :tensionTrigger true .\n");
    ttl.push_str(":c0 :pairWith :c2 .\n");
    ttl.push_str(":c1 :pairWith :c3 .\n");
    ttl.push_str(":c2 :partnerTag :Peer .\n");
    ttl.push_str(":c3 :partnerTag :Peer .\n");

    let base = graph_of(&ttl);
    assert_eq!(base.len(), 2533);

    // Slow declaration order: broad 500-entity patterns declared first and disconnected
    // before the selective :SmallCohort / :pairWith join anchors appear.
    let srl_slow = r#"
        PREFIX : <http://example/>
        RULE {
            ?e1 :smallCohortTension ?e2 .
        } WHERE {
            ?e1 :score ?s1 ; :status :Active ; :inCohort ?c1 .
            ?e2 :score ?s2 ; :region :North ; :inCohort ?c2 .
            ?c1 :pairWith ?c2 .
            ?c1 :size :SmallCohort ; :tensionTrigger true .
        }
    "#;
    let srl_reordered = r#"
        PREFIX : <http://example/>
        RULE {
            ?e1 :smallCohortTension ?e2 .
        } WHERE {
            ?c1 :size :SmallCohort ; :tensionTrigger true ; :pairWith ?c2 .
            ?e1 :inCohort ?c1 ; :score ?s1 ; :status :Active .
            ?e2 :inCohort ?c2 ; :score ?s2 ; :region :North .
        }
    "#;

    let rs_slow = parse_ruleset(srl_slow).expect("parse slow");
    check_wellformed(&rs_slow).expect("wf slow");
    let strata_slow = stratify_ruleset(&rs_slow).expect("strata slow");

    let rs_fast = parse_ruleset(srl_reordered).expect("parse fast");
    check_wellformed(&rs_fast).expect("wf fast");
    let strata_fast = stratify_ruleset(&rs_fast).expect("strata fast");

    let bridge = SparqlBridge::new();
    let limits = MaterializeLimits::default();

    let t0 = Instant::now();
    let plain_slow =
        eval_ruleset(&rs_slow, &strata_slow, &base, &bridge, &limits).expect("plain slow");
    let plain_elapsed = t0.elapsed();

    let t1 = Instant::now();
    let traced_slow = eval_ruleset_with_proofs(
        &rs_slow,
        &strata_slow,
        &base,
        &bridge,
        &limits,
        &SrlProofLimits::default(),
    )
    .expect("traced slow");
    let traced_elapsed = t1.elapsed();

    let plain_fast =
        eval_ruleset(&rs_fast, &strata_fast, &base, &bridge, &limits).expect("plain fast");

    let slow_set: HashSet<SrlTriple> = plain_slow.iter().cloned().collect();
    let fast_set: HashSet<SrlTriple> = plain_fast.iter().cloned().collect();
    let traced_set: HashSet<SrlTriple> = traced_slow.derived.iter().cloned().collect();
    assert_eq!(slow_set.len(), 800, "2 cohorts * 20 e1 * 20 e2 = 800");
    assert_eq!(slow_set, fast_set);
    assert_eq!(slow_set, traced_set);

    // Even in unoptimized debug builds, join reordering + secondary indexes finish well under 500ms.
    assert!(
        plain_elapsed < Duration::from_millis(500) && traced_elapsed < Duration::from_millis(500),
        "slow-ordered 500-entity evaluation too slow: plain={plain_elapsed:?}, traced={traced_elapsed:?}"
    );
}

#[test]
fn issue139_srl_linear_chain_no_selective_anchor_avoids_cartesian_product() {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    let mut ttl = String::from("@prefix : <http://example/> .\n");
    for i in 0..500usize {
        ttl.push_str(&format!(
            ":a{i} :p1 :b{i} . :b{i} :p2 :c{i} . :c{i} :p3 :d{i} . :d{i} :p4 :e{i} .\n"
        ));
    }
    let base = graph_of(&ttl);

    // Disconnected chain ends listed before connecting edges (500 rows per predicate).
    let srl = r#"
        PREFIX : <http://example/>
        RULE {
            ?a :reachEnd ?e .
        } WHERE {
            ?a :p1 ?b .
            ?c :p3 ?d .
            ?d :p4 ?e .
            ?b :p2 ?c .
        }
    "#;
    let rs = parse_ruleset(srl).expect("parse");
    check_wellformed(&rs).expect("wf");
    let strata = stratify_ruleset(&rs).expect("strata");

    let t0 = Instant::now();
    let traced = eval_ruleset_with_proofs(
        &rs,
        &strata,
        &base,
        &SparqlBridge::new(),
        &MaterializeLimits::default(),
        &SrlProofLimits::default(),
    )
    .expect("traced");
    let elapsed = t0.elapsed();

    let derived: HashSet<SrlTriple> = traced.derived.iter().cloned().collect();
    assert_eq!(derived.len(), 500);
    assert!(
        elapsed < Duration::from_millis(500),
        "500-entity reversed chain too slow: {elapsed:?}"
    );
}

#[test]
fn srl_i152_termid_canonical_same_term_vs_filter_eq_set_alias_triple_term_and_spill() {
    use rena_owl::srl::{
        analyze_ruleset_static, eval_ruleset_on_native_snapshot, NativeSrlGraphScope,
        SrlNativeEvalOptions,
    };
    use rena_rdf::term::Quad;
    use rena_storage::{DiskDataset, WriteTx};
    use std::io::{Read, Seek, SeekFrom, Write};

    struct LocalTempDir(std::path::PathBuf);
    impl Drop for LocalTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir_path = std::env::temp_dir().join(format!(
        "rena_i152_srl_eval_{}_{}",
        std::process::id(),
        uniq
    ));
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = LocalTempDir(dir_path.clone());
    let ds = DiskDataset::open(&dir.0, 1).unwrap();
    let ex = "http://example.org/i152/";
    let xsd_int = NamedNode::new("http://www.w3.org/2001/XMLSchema#integer");
    let lit_01 = Term::Literal(Literal {
        lexical: "01".to_string(),
        datatype: Some(xsd_int.clone()),
        lang: None,
        dir: None,
    });
    let lit_1 = Term::Literal(Literal {
        lexical: "1".to_string(),
        datatype: Some(xsd_int),
        lang: None,
        dir: None,
    });
    let nested_tt = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
        Term::NamedNode(NamedNode::new(format!("{ex}s1"))),
        NamedNode::new(format!("{ex}rel")),
        Term::NamedNode(NamedNode::new(format!("{ex}t1"))),
    )));
    {
        let mut tx = ds.begin_write().unwrap();
        // 非规范 "01" 与规范 "1" 同时存在；另有 SET 别名目标 IRI 与 TripleTerm + 12 元宽规则事实
        for q in [
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}item01"))),
                p: NamedNode::new(format!("{ex}val")),
                o: lit_01,
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}item1"))),
                p: NamedNode::new(format!("{ex}val")),
                o: lit_1,
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}targetNode"))),
                p: NamedNode::new(format!("{ex}flag")),
                o: plain("ok"),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}seed"))),
                p: NamedNode::new(format!("{ex}suffix")),
                o: plain("targetNode"),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}claim1"))),
                p: NamedNode::new(format!("{ex}asserts")),
                o: nested_tt,
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k1")),
                o: int(1),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k2")),
                o: int(2),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k3")),
                o: int(3),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k4")),
                o: int(4),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k5")),
                o: int(5),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k6")),
                o: int(6),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k7")),
                o: int(7),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k8")),
                o: int(8),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k9")),
                o: int(9),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}row"))),
                p: NamedNode::new(format!("{ex}k10")),
                o: int(10),
            },
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new(format!("{ex}item01"))),
                p: NamedNode::new(format!("{ex}longNote")),
                o: plain(&format!("long-cold-payload-{}", "x".repeat(512))),
            },
        ] {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }

    let srl = format!(
        r#"
        PREFIX ex: <{ex}>
        RULE {{ ?x ex:patEq1 true }} WHERE {{ ?x ex:val 1 }}
        RULE {{ ?x ex:valEq1 true }} WHERE {{ ?x ex:val ?v . FILTER(?v = 1) }}
        RULE {{ ?alias ex:aliasedHit true }} WHERE {{
            ?s ex:suffix ?suf .
            SET(?alias := IRI(CONCAT("{ex}", ?suf))) .
            ?alias ex:flag "ok" .
        }}
        RULE {{ ?a ex:ttRel ?b }} WHERE {{ ?c ex:asserts <<( ?a ex:rel ?b )>> }}
        RULE {{ ?x ex:hasLongNote true }} WHERE {{
            ?x ex:longNote ?note .
            FILTER(STRLEN(?note) > 10)
        }}
        RULE {{ ?r ex:wideOk ?v10 }} WHERE {{
            ?r ex:k1 ?v1 . ?r ex:k2 ?v2 . ?r ex:k3 ?v3 . ?r ex:k4 ?v4 .
            ?r ex:k5 ?v5 . ?r ex:k6 ?v6 . ?r ex:k7 ?v7 . ?r ex:k8 ?v8 .
            ?r ex:k9 ?v9 . ?r ex:k10 ?v10 .
            FILTER(?v10 = 10)
        }}
        "#
    );
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let meta = analyze_ruleset_static(&rs);
    assert!(!meta.uses_ec_fn);
    assert!(!meta.has_wildcard_pred);

    let g = ds.default_graph().unwrap();
    let bridge = SparqlBridge::new();
    let limits = MaterializeLimits::default();
    let proof_limits = SrlProofLimits::default();
    let mut res = eval_ruleset_on_native_snapshot(
        &rs,
        &strata,
        &g,
        &bridge,
        &limits,
        &proof_limits,
        &SrlNativeEvalOptions {
            scope: NativeSrlGraphScope::Default,
            pred_filter: Some(&meta.referenced_predicates),
            collect_proofs: true,
            targets: &[],
        },
    )
    .unwrap();
    let derived_map = res.materialize_graph(&g).unwrap();
    // 模式匹配区别 "01" 与 "1"，FILTER = 同时命中两者
    assert!(derived_map.contains(&(
        iri(&format!("{ex}item1")),
        nn(&format!("{ex}patEq1")),
        Term::Literal(Literal {
            lexical: "true".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None
        })
    )));
    assert!(!derived_map.contains(&(
        iri(&format!("{ex}item01")),
        nn(&format!("{ex}patEq1")),
        Term::Literal(Literal {
            lexical: "true".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None
        })
    )));
    assert!(derived_map.contains(&(
        iri(&format!("{ex}item01")),
        nn(&format!("{ex}valEq1")),
        Term::Literal(Literal {
            lexical: "true".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None
        })
    )));
    assert!(derived_map.contains(&(
        iri(&format!("{ex}item1")),
        nn(&format!("{ex}valEq1")),
        Term::Literal(Literal {
            lexical: "true".into(),
            datatype: Some(nn("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None
        })
    )));
    assert!(derived_map
        .iter()
        .any(|(_, p, _)| p.0 == format!("{ex}aliasedHit")));
    assert!(derived_map.contains(&(
        iri(&format!("{ex}s1")),
        nn(&format!("{ex}ttRel")),
        iri(&format!("{ex}t1"))
    )));
    assert!(derived_map.contains(&(
        iri(&format!("{ex}row")),
        nn(&format!("{ex}wideOk")),
        int(10)
    )));

    // H5 故障注入：损坏 str_store.dat + 清缓存后 eval_ruleset_on_native_snapshot 必 fail-closed 返回 StorageError
    drop(res);
    drop(derived_map);
    drop(g);
    let ds_corrupt = rena_storage::DiskDataset::open_with_options(
        &dir.0,
        1,
        rena_storage::DiskOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
            enable_ifa: false,
            ..rena_storage::DiskOptions::default()
        },
    )
    .unwrap();
    ds_corrupt.checkpoint().unwrap();
    ds_corrupt.debug_nodes().debug_clear_caches().unwrap();
    let str_path = dir.0.join("str_store.dat");
    let len = std::fs::metadata(&str_path).unwrap().len();
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&str_path)
        .unwrap();
    f.seek(SeekFrom::Start(len - 8)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0xFF;
    f.seek(SeekFrom::Start(len - 8)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();
    let g_bad = ds_corrupt.default_graph().unwrap();
    let err = eval_ruleset_on_native_snapshot(
        &rs,
        &strata,
        &g_bad,
        &bridge,
        &limits,
        &proof_limits,
        &SrlNativeEvalOptions {
            scope: NativeSrlGraphScope::Default,
            pred_filter: None,
            collect_proofs: true,
            targets: &[],
        },
    );
    assert!(
        matches!(err, Err(ReasonerError::Storage(_))),
        "H5 corrupt disk read must return Err(ReasonerError::Storage), got {err:?}"
    );
}

#[test]
fn srl_i152_gauss_seidel_intra_round_chain_mixed_strata_and_quota() {
    use rena_owl::srl::eval_ruleset_full;

    // 1. Gauss-Seidel 层内传播：Rule 0 输出在同一 round 被 Rule 1 立即消费
    let srl_gs = r#"
        PREFIX ex: <http://ex.org/gs/>
        RULE { ?x ex:step1 ?y } WHERE { ?x ex:in ?y }
        RULE { ?x ex:step2 ?y } WHERE { ?x ex:step1 ?y }
    "#;
    let base_gs = graph_of("@prefix ex: <http://ex.org/gs/> . ex:a ex:in ex:b .");
    let rs_gs = parse_ruleset(srl_gs).unwrap();
    check_wellformed(&rs_gs).unwrap();
    let strata_gs = stratify_ruleset(&rs_gs).unwrap();
    let bridge = SparqlBridge::new();
    let limits = MaterializeLimits::default();
    let (derived_gs, stats_gs) =
        eval_ruleset_full(&rs_gs, &strata_gs, &base_gs, &bridge, &limits).unwrap();
    assert_eq!(
        stats_gs.rounds, 2,
        "Gauss-Seidel 应仅用 1 产轮 + 1 空验证轮 = 2 rounds"
    );
    assert!(derived_gs.contains(&(
        iri("http://ex.org/gs/a"),
        nn("http://ex.org/gs/step2"),
        iri("http://ex.org/gs/b")
    )));

    // 2. 50 跳递推链 + QuotaExceeded 边界
    let mut ttl_50 = String::from("@prefix ex: <http://ex.org/chain/> .\n");
    for i in 0..50usize {
        ttl_50.push_str(&format!("ex:n{i} ex:e ex:n{} .\n", i + 1));
    }
    let base_50 = graph_of(&ttl_50);
    let srl_50 = r#"
        PREFIX ex: <http://ex.org/chain/>
        RULE { ?x ex:reach ?y } WHERE { ?x ex:e ?y }
        RULE { ?x ex:reach ?z } WHERE { ?x ex:reach ?y . ?y ex:e ?z }
    "#;
    let rs_50 = parse_ruleset(srl_50).unwrap();
    let strata_50 = stratify_ruleset(&rs_50).unwrap();
    let (derived_50, stats_50) =
        eval_ruleset_full(&rs_50, &strata_50, &base_50, &bridge, &limits).unwrap();
    assert_eq!(derived_50.len(), 50 * 51 / 2);
    assert!(stats_50.rounds <= 52);

    let tight_limits = MaterializeLimits {
        max_rounds: 10,
        ..Default::default()
    };
    assert!(matches!(
        eval_ruleset_full(&rs_50, &strata_50, &base_50, &bridge, &tight_limits),
        Err(ReasonerError::QuotaExceeded { .. })
    ));

    // 3. st.once (SET) + st.general (WHERE GROUND + 递推) 混合分层
    let srl_mix = r#"
        PREFIX ex: <http://ex.org/mix/>
        RULE { ?x ex:g ?x } WHERE GROUND { ?x ex:seed ?y }
        RULE { ?x ex:tagged ?tag } WHERE { ?x ex:g ?x . SET(?tag := "ok") }
        RULE { ?x ex:closure ?y } WHERE { ?x ex:e ?y }
        RULE { ?x ex:closure ?z } WHERE { ?x ex:closure ?y . ?y ex:e ?z }
    "#;
    let base_mix = graph_of(
        "@prefix ex: <http://ex.org/mix/> . ex:a ex:seed ex:b . ex:a ex:e ex:b . ex:b ex:e ex:c .",
    );
    let rs_mix = parse_ruleset(srl_mix).unwrap();
    let strata_mix = stratify_ruleset(&rs_mix).unwrap();
    let traced_mix = eval_ruleset_with_proofs(
        &rs_mix,
        &strata_mix,
        &base_mix,
        &bridge,
        &limits,
        &SrlProofLimits::default(),
    )
    .unwrap();
    assert!(traced_mix.derived.contains(&(
        iri("http://ex.org/mix/a"),
        nn("http://ex.org/mix/tagged"),
        plain("ok")
    )));
    assert!(traced_mix.derived.contains(&(
        iri("http://ex.org/mix/a"),
        nn("http://ex.org/mix/closure"),
        iri("http://ex.org/mix/c")
    )));
}
