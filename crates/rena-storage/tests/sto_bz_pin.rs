//! 批 BZ（ADR-BZ1）行为锁：快照钉扎注册表——pin/read_pinned/release 全链、
//! 上限 fail-closed、MVCC 冻结（钉扎读旧版一致）、MemoryDataset 降级、版本单调。
//! STO-137~141。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::disk::MAX_PINNED_SNAPSHOTS;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, StorageError, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn disk_ds() -> (tempfile::TempDir, DiskDataset) {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("disk open");
    (dir, ds)
}

/// 默认图写一单三元组并提交（每次调用 = 一次 commit——版本推进锚）
fn write_one(ds: &DiskDataset, s: &str) {
    let mut tx = ds.begin_write().expect("tx");
    tx.insert(&Quad {
        g: None,
        s: Term::NamedNode(nn(s)),
        p: nn("http://ex/p"),
        o: Term::NamedNode(nn("http://ex/o")),
    })
    .expect("insert");
    tx.commit().expect("commit");
}

// 覆盖：测试设计批 BZ 段 STO-137——pin→read_pinned→release 全链：pin 后
// 票版本=钉扎时刻已提交版本、钉扎读内容一致；release 后再读/双重释放 →
// PinnedTicketNotFound（HTTP 410 语义根——不幂等防双重释放/错票误用）
#[test]
fn sto137_pin_read_release_full_chain() {
    let (_dir, ds) = disk_ds();
    write_one(&ds, "http://ex/a");
    let v0 = ds.committed_version().expect("version");
    let t = ds.pin_snapshot().expect("pin");
    assert_eq!(t.version, Some(v0), "票版本 = 被钉扎快照自身版本");
    assert!(t.id > 0, "票 id 从 1 起（0 永不颁发）");
    assert_eq!(ds.pinned_count(), 1);
    let g = ds.read_pinned(t.id).expect("read_pinned");
    assert_eq!(g.len(), 1);
    assert_eq!(
        g.quads(Some(&Term::NamedNode(nn("http://ex/a"))), None, None)
            .count(),
        1,
        "钉扎读内容一致"
    );
    ds.release_pinned(t.id).expect("release");
    assert_eq!(ds.pinned_count(), 0);
    match ds.read_pinned(t.id) {
        Err(StorageError::PinnedTicketNotFound(id)) => assert_eq!(id, t.id),
        Ok(_) => panic!("release 后读期望 PinnedTicketNotFound，实得 Ok"),
        Err(e) => panic!("期望 PinnedTicketNotFound，实得 {e}"),
    }
    assert!(
        matches!(
            ds.release_pinned(t.id),
            Err(StorageError::PinnedTicketNotFound(_))
        ),
        "双重释放 fail-closed"
    );
}

// 覆盖：测试设计批 BZ 段 STO-138——上限：128 个 pin 成功、第 129 个
// fail-closed PinLimitExceeded；release 一个后可再 pin（票 id 单调不复用）
#[test]
fn sto138_pin_limit_fail_closed() {
    let (_dir, ds) = disk_ds();
    write_one(&ds, "http://ex/a");
    let mut ids = Vec::new();
    for _ in 0..MAX_PINNED_SNAPSHOTS {
        ids.push(ds.pin_snapshot().expect("pin").id);
    }
    assert_eq!(ds.pinned_count(), MAX_PINNED_SNAPSHOTS);
    match ds.pin_snapshot() {
        Err(StorageError::PinLimitExceeded(cap)) => {
            assert_eq!(cap, MAX_PINNED_SNAPSHOTS, "上限值钉版")
        }
        other => panic!("第 129 个 pin 期望 PinLimitExceeded，实得 {other:?}"),
    }
    ds.release_pinned(ids[0]).expect("release one");
    assert_eq!(ds.pinned_count(), MAX_PINNED_SNAPSHOTS - 1);
    let t = ds.pin_snapshot().expect("release 后可再 pin");
    assert_eq!(ds.pinned_count(), MAX_PINNED_SNAPSHOTS);
    assert!(
        t.id == MAX_PINNED_SNAPSHOTS as u64 + 1,
        "票 id 进程内单调不复用（悬垂不复用先例），实得 {}",
        t.id
    );
}

// 覆盖：测试设计批 BZ 段 STO-139——MVCC 冻结（核心断言）：pin vN → 新写入
// commit → read_pinned 读 vN 时刻内容（新数据不可见、旧数据一致），当前
// 视图两见对照
#[test]
fn sto139_pinned_mvcc_frozen() {
    let (_dir, ds) = disk_ds();
    write_one(&ds, "http://ex/old");
    let t = ds.pin_snapshot().expect("pin");
    write_one(&ds, "http://ex/new");
    let pinned = ds.read_pinned(t.id).expect("read_pinned");
    let old = Term::NamedNode(nn("http://ex/old"));
    let new_s = Term::NamedNode(nn("http://ex/new"));
    assert_eq!(
        pinned.quads(Some(&old), None, None).count(),
        1,
        "旧数据一致"
    );
    assert_eq!(
        pinned.quads(Some(&new_s), None, None).count(),
        0,
        "钉扎快照不见新提交（冻结）"
    );
    assert_eq!(pinned.len(), 1);
    // 当前视图对照：两见
    let cur = ds.default_graph().expect("graph");
    assert_eq!(cur.len(), 2);
    assert_eq!(cur.quads(Some(&new_s), None, None).count(), 1);
    // 票版本 = 旧版 < 当前版本
    assert!(
        t.version.expect("version") < ds.committed_version().expect("version"),
        "钉扎票留住旧版本"
    );
}

// 覆盖：测试设计批 BZ 段 STO-140——MemoryDataset 降级：三方法均
// Unsupported + pinned_count 恒 0（钉扎语义 disk 原生，与批 BW 会话钉扎
// memory 降级口径一致）
#[test]
fn sto140_memory_unsupported() {
    let ds = MemoryDataset::new(0);
    assert!(matches!(ds.pin_snapshot(), Err(StorageError::Unsupported)));
    assert!(matches!(ds.read_pinned(1), Err(StorageError::Unsupported)));
    assert!(matches!(
        ds.release_pinned(1),
        Err(StorageError::Unsupported)
    ));
    assert_eq!(ds.pinned_count(), 0);
}

// 覆盖：测试设计批 BZ 段 STO-141——版本单调：两次 pin 间隔一次写 →
// 第二票 version > 第一票；票 id 同向单调
#[test]
fn sto141_version_monotonic() {
    let (_dir, ds) = disk_ds();
    write_one(&ds, "http://ex/a");
    let t1 = ds.pin_snapshot().expect("pin1");
    write_one(&ds, "http://ex/b");
    let t2 = ds.pin_snapshot().expect("pin2");
    assert!(t2.id > t1.id, "票 id 单调");
    assert!(
        t2.version.expect("v2") > t1.version.expect("v1"),
        "票版本随提交单调"
    );
}
