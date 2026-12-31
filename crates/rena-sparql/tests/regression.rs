//! 批 D 全量回归门禁：确认批 D 所有模块导出齐全 + P0 兼容 + 简化点①清偿
use rena_sparql::{algebra, exec, optimize, parser, results};

// 覆盖:批 D 出口门禁（模块导出齐全）
#[test]
fn regression_module_exports() {
    let _ = parser::parse_query("SELECT ?s WHERE { ?s ?p ?o }").unwrap();
    let _ = algebra::translate;
    let _ = exec::execute_algebra::<rena_storage::MemoryDataset>;
    let _ = results::to_json;
    let _ = optimize::Optimizer { estimator: None };
}

// 覆盖:批 D 出口门禁（P0 兼容入口仍可用；P0 冻结路径仅支持 IRI 谓语，见债务台账 Debt #8）
#[test]
fn regression_p0_compat_parse_select() {
    let q = parser::parse_select("SELECT ?s WHERE { ?s <http://ex.org/p> ?o }").unwrap();
    assert!(!q.projection.is_empty());
}

// 覆盖:批 D 出口门禁（简化点①清偿：Bindings=HashMap<String,Term>）
#[test]
fn regression_simplification_point_1_cleared() {
    use rena_rdf::term::Term;
    let row: exec::Bindings = std::collections::HashMap::new();
    let _: Option<&Term> = row.get("x");
}

// 覆盖:批 E 出口（Update 模块导出齐全 + P0 冻结路径守卫，ADR-E9）
// 注：全限定路径书写，无需改动 regression.rs 头部 use 行
#[test]
fn regression_update_module_exports() {
    let u = parser::parse_update("INSERT DATA { <http://e/s> <http://e/p> <http://e/o> }")
        .expect("parse_update");
    assert_eq!(u.operations.len(), 1);
    let _: fn(
        &rena_storage::MemoryDataset,
        &rena_sparql::ast::Update,
    ) -> Result<(), rena_sparql::error::QueryError> = rena_sparql::update::execute_update;
    let ds = rena_storage::MemoryDataset::new(1);
    rena_sparql::update::execute_update(&ds, &u).expect("execute_update");
}

// 覆盖:批 E 决策 ADR-E9（P0 兼容：parse_select 冻结路径对 Update 仍硬拒，Debt #8 留批 H）
#[test]
fn regression_p0_parse_select_still_rejects_update() {
    for upd_text in [
        "INSERT DATA { <http://e/s> <http://e/p> <http://e/o> }",
        "DELETE WHERE { ?s ?p ?o }",
        "CLEAR ALL",
    ] {
        assert!(
            parser::parse_select(upd_text).is_err(),
            "P0 冻结路径须拒绝 Update: {upd_text}"
        );
    }
}
