//! 批 AO（ADR-AO2）：PPR 库级封装——应用层直调（不经 SPARQL 查询路径）。
//!
//! **分层裁决（ADR-AO2 台账落档）**：`rena:ppr` 查询面 = rena-sparql 内
//! PprScan 算子（批 AD/AH knn 先例同型——纯算法进查询引擎）；若 PPR 算法
//! 放本 crate 供算子消费，将引入 rena-sparql → rena-oag 依赖反向（行为层
//! 污染核心，红线 10 破坏）。故算法单源在 rena-sparql `exec::ppr`
//! （`ppr_over_graph_content`——批 AK `build_hnsw_over_graph_content` 同构
//! 导出先例），本模块只做薄封装——依赖方向 rena-oag → rena-sparql（AGENTS.md
//! 依赖表既有声明），两条路径同一算法零漂移。
//!
//! 深查 03 §2.3-4（HippoRAG）：PPR 在全图上跑、最终按需投影——库级直调面
//! 返回全量非零分节点（降序），调用方自取 top-k；查询面同理由外层
//! ORDER BY DESC(?score) LIMIT n 承担。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::GraphName;
use rena_sparql::exec::ppr::{ppr_over_graph_content, ppr_over_graph_content_masked};
use rena_storage::Dataset;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

/// damping 缺省 0.5（HippoRAG 基线——软 2 跳局部扩散）——rena-sparql 单源
/// 常量转出，应用层缺省语义与查询面 `?node rena:ppr "seed|..."`（省略
/// damping 段）逐字一致
pub use rena_sparql::exec::ppr::PPR_DEFAULT_DAMPING as DEFAULT_DAMPING;

/// PPR 库级直调：数据集**默认图**上跑 personalized PageRank。
///
/// - `seeds`：种子 IRI 串（等权——逐种子权重 = 深查 §2.3-2 collection 语法
///   形态，归后续批）；图中不存在的种子防御性跳过，全部不存在 → 空解
///   （非 error——SPARQL 算子零行语义同口径）；
/// - `damping`：∈ (0,1)；`DEFAULT_DAMPING`（0.5）为推荐缺省；非法值 →
///   空解 fail-closed（同查询面 `parse_ppr_arg` 口径）；
/// - 返回：非零分节点 (Term, 归一分) **降序**（Σ=1；同分按首见序——确定性）；
/// - 语义细节（与查询面逐字同源，ppr.rs 模块注释）：无向化 both / 自环
///   剔除 / 重边自然加权 / tol 1e-4 / itermax 100 / dangling 均匀回补。
///
/// - `preds`（批 BA ADR-BA1）：谓语白名单——Some 时邻接物化只吃谓语 ∈ 白名单
///   的边（批 AW F1 字面量稀释缓解）；None = 全谓语；
/// - 命名图目标/方向参数归后续批（深查 §10.2 件 2 的完整参数面——谓词过滤
///   本批兑现）。
pub fn personalized_pagerank<D: Dataset>(
    ds: &D,
    seeds: &[&str],
    damping: f64,
    preds: Option<&[&str]>,
) -> Result<Vec<(Term, f64)>, String> {
    let g = ds
        .default_graph()
        .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
    let seed_vec: Vec<String> = seeds.iter().map(|s| s.to_string()).collect();
    let preds_owned: Option<Vec<String>> =
        preds.map(|ps| ps.iter().map(|s| s.to_string()).collect());
    Ok(ppr_over_graph_content(
        &g,
        &GraphName::Default,
        &seed_vec,
        damping,
        preds_owned.as_deref(),
    ))
}

/// Mask-First PPR 库级直调（DEC-010 / RENA-SPQ-NEW-01）：
/// 在数据集**默认图**上复用 `ppr_over_graph_content_masked`，支持谓语白名单、
/// `allow_quad` / `allow_node` 前置掩码、`skip_literals` 阻断字面量短路以及
/// `cancel` 协作取消。
#[allow(clippy::too_many_arguments)]
pub fn personalized_pagerank_masked<D: Dataset>(
    ds: &D,
    seeds: &[Term],
    damping: f64,
    preds: Option<&HashSet<NamedNode>>,
    allow_quad: Option<&dyn Fn(&Quad) -> bool>,
    allow_node: Option<&dyn Fn(&Term) -> bool>,
    skip_literals: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(Term, f64)>, String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Ok(Vec::new());
    }
    let g = ds
        .default_graph()
        .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
    Ok(ppr_over_graph_content_masked(
        &g,
        &GraphName::Default,
        seeds,
        damping,
        preds,
        allow_quad,
        allow_node,
        skip_literals,
        cancel,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::term::Literal;
    use rena_storage::{MemoryDataset, WriteTx};
    use std::collections::BTreeMap;

    const EX: &str = "https://ex.dev/oag-ppr#";

    fn nn(local: &str) -> NamedNode {
        NamedNode::new(format!("{EX}{local}"))
    }

    fn iri(local: &str) -> Term {
        Term::NamedNode(nn(local))
    }

    fn lit(lexical: &str) -> Term {
        Term::Literal(Literal {
            lexical: lexical.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        })
    }

    fn seed_ds(quads: &[Quad]) -> MemoryDataset {
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().expect("begin_write");
        for q in quads {
            tx.insert(q).expect("insert");
        }
        tx.commit().expect("commit");
        ds
    }

    // 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（OAG 库级薄封装与零回归对拍）
    #[test]
    fn oag_masked_ppr_aligns_with_unmasked_and_enforces_masks() {
        let ds = seed_ds(&[
            Quad::triple(iri("alice"), nn("knows"), iri("bob")),
            Quad::triple(iri("bob"), nn("knows"), iri("carol")),
            Quad::triple(iri("alice"), nn("tag"), lit("shared")),
            Quad::triple(iri("secret"), nn("tag"), lit("shared")),
            Quad::triple(iri("alice"), nn("covert"), iri("secret")),
        ]);

        // 未掩码且不跳过字面量时与原 personalized_pagerank 数值对齐
        let base = personalized_pagerank(&ds, &[&format!("{EX}alice")], DEFAULT_DAMPING, None)
            .expect("base ppr");
        let unmasked = personalized_pagerank_masked(
            &ds,
            &[iri("alice")],
            DEFAULT_DAMPING,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("unmasked ppr");
        assert_eq!(base.len(), unmasked.len());
        let base_map: BTreeMap<Term, f64> = base.into_iter().collect();
        let unmasked_map: BTreeMap<Term, f64> = unmasked.into_iter().collect();
        for (term, score) in base_map {
            let got = unmasked_map.get(&term).copied().unwrap_or(0.0);
            assert!(
                (score - got).abs() < 1e-12,
                "term {term:?}: {score} vs {got}"
            );
        }

        // 启用 allow_node + skip_literals 后，secret 得分精确为 0.0
        let allow_node = |t: &Term| t != &iri("secret");
        let masked = personalized_pagerank_masked(
            &ds,
            &[iri("alice")],
            DEFAULT_DAMPING,
            None,
            None,
            Some(&allow_node),
            true,
            None,
        )
        .expect("masked ppr");
        assert!(!masked.iter().any(|(t, _)| t == &iri("secret")));
        assert!(!masked.iter().any(|(t, _)| matches!(t, Term::Literal(_))));

        // cancel = true 立即 fail-closed 返回空
        let cancel = AtomicBool::new(true);
        let cancelled = personalized_pagerank_masked(
            &ds,
            &[iri("alice")],
            DEFAULT_DAMPING,
            None,
            None,
            None,
            false,
            Some(&cancel),
        )
        .expect("cancelled");
        assert!(cancelled.is_empty());
    }
}
