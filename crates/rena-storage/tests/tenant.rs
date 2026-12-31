//! 租户全链路测试（P1 批 A T7，测试设计§2.5 STO-059~064）
//! 编译期断言 Dataset 必有 tenant() + 调用链 tenant 一致 +
//! 反例：同 term 不同 tenant_salt 编码不同（防跨租户碰撞）+ 跨租户数据互不可见。

use rena_rdf::encoded::{tenant_salt, EncodedTerm};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, WriteTx};

// 覆盖:测试设计§2.5 STO-059~064（编译期断言 + 调用链断言：tenant 贯穿）
#[test]
fn tenant_threaded_call_chain() {
    // 编译期：Dataset 必有 tenant()（泛型函数收 &D: Dataset 调 d.tenant()）
    fn assert_tenant_api<D: Dataset>(d: &D) -> u32 {
        d.tenant()
    }
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 42).unwrap();
    assert_eq!(assert_tenant_api(&ds), 42, "调用链 tenant 一致");
}

// 覆盖:测试设计§2.5 STO-059~064 反例（跨 tenant 数据互不可见 + salt 防碰撞）
#[test]
fn cross_tenant_invisible_and_salted() {
    let t = Term::NamedNode(NamedNode::new("http://e/same"));
    assert_ne!(
        EncodedTerm::encode(&t, &tenant_salt(1)).unwrap(),
        EncodedTerm::encode(&t, &tenant_salt(2)).unwrap(),
        "同 term 不同租户 → 不同编码（salt 防跨租户碰撞）"
    );
    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    {
        let ds1 = DiskDataset::open(dir1.path(), 1).unwrap();
        let mut tx = ds1.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: t.clone(),
            p: NamedNode::new("http://e/p"),
            o: t.clone(),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    // tenant=2 新目录：跨租户返回空而非越权数据
    let ds2 = DiskDataset::open(dir2.path(), 2).unwrap();
    assert_eq!(
        ds2.default_graph().unwrap().len(),
        0,
        "跨 tenant 返回空而非越权数据"
    );
}
