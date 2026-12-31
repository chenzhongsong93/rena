//! 变异模糊 + 大种子差分（批 G T5；轮·之十一登记：RDFMutate 方法论移植——
//! 随机变异数据图跑物化，断言不 panic + 单调不动点 + 半朴素 vs 朴素差分，ADR-G7）。
//! `#[ignore]`：CI 经 `--ignored` 门禁运行（批 C/D/F 硬门禁先例；T6 回刷 CI门禁规则）。

use rena_owl::engine::{compute_closure, compute_closure_naive, quad_cmp, MaterializeLimits};
use rena_owl::error::ReasonerError;
use rena_owl::owl_rl::owl_rl_rules;
use rena_owl::rule::{vocab, RlConfig};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

/// xorshift64（手写不引新依赖，ADR-G7）
struct Xor(u64);
impl Xor {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn iri(rng: &mut Xor) -> Term {
    Term::NamedNode(NamedNode::new(format!("http://ex.org/n{}", rng.below(12))))
}

/// 随机变异数据图：rdf/rdfs/owl 词汇 + 随机 IRI/bnode/字面量，TBox 模式按比例注入
///（评审修复轮 M6：增 subPropertyOf/inverseOf/FunctionalProperty 三注入分支，
///  覆盖 prp-spo1/scm-spo/prp-inv1/prp-inv2/prp-fp 规则触发面；
///  批 G 终审 M-1 补盲：增 equivalentProperty 注入分支，
///  覆盖 scm-eqp1 双头/scm-eqp2 合成/prp-eqp1/prp-eqp2 触发面）
fn gen_graph(rng: &mut Xor, size: usize) -> Vec<Quad> {
    let mut out = Vec::new();
    for _ in 0..size {
        match rng.below(14) {
            0 => out.push(Quad::triple(
                iri(rng),
                NamedNode::new(vocab::RDFS_SUBCLASSOF),
                iri(rng),
            )),
            1 => out.push(Quad::triple(
                iri(rng),
                NamedNode::new(vocab::RDF_TYPE),
                iri(rng),
            )),
            2 => out.push(Quad::triple(
                iri(rng),
                NamedNode::new(vocab::OWL_SAMEAS),
                iri(rng),
            )),
            3 => out.push(Quad::triple(
                iri(rng),
                NamedNode::new(vocab::OWL_DISJOINTWITH),
                iri(rng),
            )),
            4 => {
                // transitive 声明 + 随机链（prp-trp 触发面）
                out.push(Quad::triple(
                    iri(rng),
                    NamedNode::new(vocab::RDF_TYPE),
                    Term::NamedNode(NamedNode::new(vocab::OWL_TRANSITIVEPROPERTY)),
                ));
                let pred = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                out.push(Quad::triple(iri(rng), pred.clone(), iri(rng)));
                out.push(Quad::triple(iri(rng), pred, iri(rng)));
            }
            5 => {
                // intersectionOf 列表（链长 2，cls-int1/int2 触发面）
                let l = Term::BlankNode(format!("bl{}", rng.below(3)));
                let l2 = Term::BlankNode(format!("bl{}t", rng.below(3)));
                out.push(Quad::triple(
                    iri(rng),
                    NamedNode::new(vocab::OWL_INTERSECTIONOF),
                    l.clone(),
                ));
                out.push(Quad::triple(
                    l.clone(),
                    NamedNode::new(vocab::RDF_FIRST),
                    iri(rng),
                ));
                out.push(Quad::triple(l, NamedNode::new(vocab::RDF_REST), l2.clone()));
                out.push(Quad::triple(
                    l2.clone(),
                    NamedNode::new(vocab::RDF_FIRST),
                    iri(rng),
                ));
                out.push(Quad::triple(
                    l2,
                    NamedNode::new(vocab::RDF_REST),
                    Term::NamedNode(NamedNode::new(vocab::RDF_NIL)),
                ));
            }
            6 => {
                // 字面量：良型/病型/跨 datatype 同值混合（dt 族触发面）
                let lit = match rng.below(4) {
                    0 => Literal {
                        lexical: format!("{}", rng.below(100)),
                        datatype: Some(NamedNode::new(vocab::XSD_INTEGER)),
                        lang: None,
                        dir: None,
                    },
                    1 => Literal {
                        lexical: "abc".into(),
                        datatype: Some(NamedNode::new(vocab::XSD_INTEGER)),
                        lang: None,

                        dir: None,
                    },
                    2 => Literal {
                        lexical: format!("{}.5", rng.below(100)),
                        datatype: Some(NamedNode::new(vocab::XSD_DECIMAL)),
                        lang: None,
                        dir: None,
                    },
                    _ => Literal {
                        lexical: "true".into(),
                        datatype: Some(NamedNode::new(vocab::XSD_BOOLEAN)),
                        lang: None,

                        dir: None,
                    },
                };
                out.push(Quad::triple(
                    iri(rng),
                    NamedNode::new(format!("http://ex.org/v{}", rng.below(3))),
                    Term::Literal(lit),
                ));
            }
            7 => out.push(Quad::triple(
                iri(rng),
                NamedNode::new(vocab::RDFS_DOMAIN),
                iri(rng),
            )),
            8 => out.push(Quad::triple(
                Term::BlankNode(format!("b{}", rng.below(6))),
                NamedNode::new(vocab::RDF_TYPE),
                iri(rng),
            )),
            10 => {
                // subPropertyOf 声明 + 实例对（prp-spo1 / scm-spo 触发面）
                let p1 = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                out.push(Quad::triple(
                    Term::NamedNode(p1.clone()),
                    NamedNode::new(vocab::RDFS_SUBPROPERTYOF),
                    iri(rng),
                ));
                out.push(Quad::triple(iri(rng), p1, iri(rng)));
            }
            11 => {
                // inverseOf 声明 + 双向实例（prp-inv1 / prp-inv2 触发面）
                let p1 = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                let p2 = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                out.push(Quad::triple(
                    Term::NamedNode(p1.clone()),
                    NamedNode::new(vocab::OWL_INVERSEOF),
                    Term::NamedNode(p2.clone()),
                ));
                out.push(Quad::triple(iri(rng), p1, iri(rng)));
                out.push(Quad::triple(iri(rng), p2, iri(rng)));
            }
            12 => {
                // FunctionalProperty 声明 + 双值（prp-fp sameAs 派生面）
                let p = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                out.push(Quad::triple(
                    Term::NamedNode(p.clone()),
                    NamedNode::new(vocab::RDF_TYPE),
                    Term::NamedNode(NamedNode::new(vocab::OWL_FUNCTIONALPROPERTY)),
                ));
                let x = iri(rng);
                out.push(Quad::triple(x.clone(), p.clone(), iri(rng)));
                out.push(Quad::triple(x, p, iri(rng)));
            }
            13 => {
                // equivalentProperty 声明 + 实例三元组（批 G 终审 M-1 补盲：
                // scm-eqp1 双头/scm-eqp2 合成/prp-eqp1/prp-eqp2 触发面）
                let p1 = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                let p2 = NamedNode::new(format!("http://ex.org/p{}", rng.below(4)));
                out.push(Quad::triple(
                    Term::NamedNode(p1.clone()),
                    NamedNode::new(vocab::OWL_EQUIVALENTPROPERTY),
                    Term::NamedNode(p2),
                ));
                out.push(Quad::triple(iri(rng), p1, iri(rng)));
            }
            _ => out.push(Quad::triple(
                iri(rng),
                NamedNode::new(format!("http://ex.org/p{}", rng.below(4))),
                iri(rng),
            )),
        }
    }
    out.sort_by(quad_cmp);
    out.dedup();
    out
}

/// 三不变量（ADR-G7）：①不 panic（Err 仅允许 QuotaExceeded）；②半朴素=朴素（差分）；
/// ③不动点（base ∪ derived 二次物化零新增——闭包单调含前提集）
#[test]
#[ignore]
fn fuzz_mutation_invariants() {
    let rules = owl_rl_rules(&RlConfig::default());
    for seed in 1..=32u64 {
        let mut rng = Xor(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let size = 20 + rng.below(60) as usize;
        let base = gen_graph(&mut rng, size);
        let limits = MaterializeLimits {
            max_derived_triples: 50_000,
            max_rounds: 100_000,
            max_derivation_records: 1_000_000,
        };
        let res = match compute_closure(&base, rules.clone(), &limits) {
            Ok(r) => r,
            Err(ReasonerError::QuotaExceeded { .. }) => continue, // 熔断场景由 breaker 测试覆盖
            Err(e) => panic!("seed {seed}: 非熔断错误（不变量 8 违反）{e}"),
        };
        if base.len() <= 40 {
            let naive = compute_closure_naive(&base, rules.clone(), &limits).expect("朴素");
            assert_eq!(
                res.derived, naive.derived,
                "seed {seed} 差分不一致（半朴素 ≠ 朴素）"
            );
        }
        let mut base2 = base.clone();
        base2.extend(res.derived.clone());
        base2.sort_by(quad_cmp);
        base2.dedup();
        let second = compute_closure(&base2, rules.clone(), &limits).expect("二次物化");
        assert_eq!(
            second.stats.derived_new, 0,
            "seed {seed} 不动点违反（幂等性）"
        );
    }
}

/// 熔断路径不变量：eq-ref/eq-sym 全开 + 低 limits——只许 Ok(≤max) 或 QuotaExceeded，不许 panic
#[test]
#[ignore]
fn fuzz_mutation_breaker_never_panics() {
    let rules = owl_rl_rules(&RlConfig {
        eq_reflexive: true,
        eq_symmetric: true,
        fail_on_conflict: false,
    });
    for seed in 100..=116u64 {
        let mut rng = Xor(seed);
        let base = gen_graph(&mut rng, 60);
        let limits = MaterializeLimits {
            max_derived_triples: 200,
            max_rounds: 1_000,
            max_derivation_records: 1_000_000,
        };
        match compute_closure(&base, rules.clone(), &limits) {
            Ok(r) => assert!(
                (r.derived.len() as u64) <= limits.max_derived_triples,
                "seed {seed}: Ok 路径派生越限（熔断漏检）"
            ),
            Err(ReasonerError::QuotaExceeded { .. }) => {}
            Err(e) => panic!("seed {seed}: 非熔断错误 {e}"),
        }
    }
}
