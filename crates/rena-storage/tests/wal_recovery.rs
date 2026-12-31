//! WAL + 崩溃恢复 + DiskDataset 骨架测试（P1 批 A T5）
//!
//! 构造器按现状适配：模块为 rena_rdf::term（非 model），NamedNode::new 非 Result。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::disk::DiskDataset;
use rena_storage::StorageError;

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: None, // 默认图
        s: nn(s),
        p: NamedNode::new(p),
        o: nn(o),
    }
}

/// 命名图 quad（g != None）
fn named_quad(g: &str, s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: Some(NamedNode::new(g)),
        s: nn(s),
        p: NamedNode::new(p),
        o: nn(o),
    }
}

/// 简单字面量（无 datatype/lang）
fn lit(lexical: &str) -> Term {
    Term::Literal(Literal {
        lexical: lexical.to_string(),
        datatype: None,
        lang: None,

        dir: None,
    })
}

/// 批量造默认图 quad：s = http://e/s{i}, p = http://e/p, o = http://e/o{i}
fn quad_range(from: u32, to: u32) -> Vec<Quad> {
    (from..to)
        .map(|i| {
            quad(
                &format!("http://e/s{i}"),
                "http://e/p",
                &format!("http://e/o{i}"),
            )
        })
        .collect()
}

/// 翻转弯指定偏移的一个字节（制造 crc 校验失败 / 内容损坏）
fn flip_byte(path: &std::path::Path, off: u64) {
    let mut b = std::fs::read(path).unwrap();
    b[off as usize] ^= 0xFF;
    std::fs::write(path, &b).unwrap();
}

// 覆盖:测试设计§2.5 STO-051~058（已提交事务崩溃后不丢；重启恢复 == 崩溃前已提交状态）
#[test]
fn committed_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[
            quad("http://e/s1", "http://e/p", "http://e/o1"),
            quad("http://e/s2", "http://e/p", "http://e/o2"),
        ])
        .unwrap();
        // 不 checkpoint、不优雅关闭，直接 drop（模拟崩溃：只有 WAL 落盘）
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let got = ds.debug_scan_default(None, None, None);
        assert_eq!(got.len(), 2, "WAL 回放恢复已提交数据");
    }
}

// 覆盖:测试设计§2.5 STO-051~058（未提交事务不生效）
#[test]
fn uncommitted_dropped_on_recovery() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
        ds.debug_write_uncommitted(&[quad("http://e/x", "http://e/p", "http://e/y")])
            .unwrap();
        // 写 WAL InsertBatch 但无 Commit 记录 → 崩溃
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let got = ds.debug_scan_default(None, None, None);
        assert_eq!(got.len(), 1, "无 Commit 尾部事务丢弃");
        assert_eq!(got[0].s, nn("http://e/a"));
    }
}

// 覆盖:测试设计§2.5 STO-051~058 边界（WAL 写一半 torn write：crc 截断，尾部忽略）
#[test]
fn torn_write_truncated_at_crc() {
    let dir = tempfile::tempdir().unwrap();
    let wal_path = dir.path().join("wal.log");
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
    }
    // 向 WAL 尾部追加半条记录（模拟崩溃中途写）
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&wal_path)
        .unwrap();
    f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap(); // 不因坏尾部失败
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 1);
        // 恢复后可继续写（截断点后续写）
        ds.debug_write_committed(&[quad("http://e/c", "http://e/p", "http://e/d")])
            .unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.debug_scan_default(None, None, None).len(), 2);
}

// 覆盖:测试设计§2.5 STO-051~058（检查点后 WAL 截断；重开由页状态恢复，不依赖旧 WAL）
#[test]
fn checkpoint_truncates_wal_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let wal_path = dir.path().join("wal.log");
    let wal_len_before;
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/s1", "http://e/p", "http://e/o1")])
            .unwrap();
        wal_len_before = std::fs::metadata(&wal_path).unwrap().len();
        ds.checkpoint().unwrap();
        let wal_len_after = std::fs::metadata(&wal_path).unwrap().len();
        assert!(wal_len_after < wal_len_before, "checkpoint 后 WAL 截断");
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(
            ds.debug_scan_default(None, None, None).len(),
            1,
            "checkpoint 页状态恢复"
        );
        ds.debug_write_committed(&[quad("http://e/s2", "http://e/p", "http://e/o2")])
            .unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(
        ds.debug_scan_default(None, None, None).len(),
        2,
        "checkpoint + 增量 WAL 混合恢复"
    );
}

// 覆盖:测试设计§2.5 STO-051~058（回放幂等：DictEntry/索引插入重复 apply 结果不变，§3.5.10）
#[test]
fn replay_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
    }
    // 连续两次 open：状态必须一致（同一 WAL 重复回放幂等）
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let first = ds.debug_scan_default(None, None, None);
    drop(ds);
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(first, ds.debug_scan_default(None, None, None));
}

// 覆盖:测试设计§2.5 STO-059~064 前置（superblock 租户护栏：tenant 不匹配拒绝打开）
#[test]
fn tenant_mismatch_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    drop(ds);
    assert!(matches!(
        DiskDataset::open(dir.path(), 2),
        Err(StorageError::Corruption(_))
    ));
}

// ===== 批 A T5 审查修复回归（C1/C2/I3/I4/I5/M6）=====

// I3：空原文 DictEntry 编码歧义。空 IRI 是 hash 变体且原文为空串——
// 旧编码把 Some("") 与 None（inline 字面量无原文）都写成 text_len=0，
// 回放时 hash 变体缺原文 → Corruption 拒绝打开
#[test]
fn empty_text_dict_entry_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[
            // 空 IRI：hash 变体 + 空原文（I3 核心用例）
            Quad {
                g: None,
                s: nn("http://e/s"),
                p: NamedNode::new("http://e/p"),
                o: nn(""),
            },
            // 空串 inline 字面量（lexical ≤ 22B 走 inline，无原文登记）
            Quad {
                g: None,
                s: nn("http://e/s"),
                p: NamedNode::new("http://e/p"),
                o: lit(""),
            },
            // hash 变体字面量（lexical > 22B 走 hash + 原文，非空原文对照组）
            Quad {
                g: None,
                s: nn("http://e/s"),
                p: NamedNode::new("http://e/p"),
                o: lit("abcdefghijklmnopqrstuvwxyz0123456789"),
            },
        ])
        .unwrap();
        // 不 checkpoint 直接 drop（模拟崩溃：只有 WAL 落盘）
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap(); // I3 修复前：空 IRI 回放 Corruption
        let got = ds.debug_scan_default(None, None, None);
        assert_eq!(got.len(), 3, "空原文 term 崩溃恢复后可解码");
        assert!(got.iter().any(|q| q.o == nn("")), "空 IRI 还原");
        assert!(got.iter().any(|q| q.o == lit("")), "空串字面量还原");
    }
}

// C1：checkpoint 二次执行崩溃窗口。模拟"五索引 rename 完成、superblock 新槽未写"的崩溃态：
// 正式索引文件 = 新一代完整快照，superblock 仍是上一代 counts。
// dir1 制造 superblock（旧 counts）+ WAL（增量 B）；dir2 用同编码序造出 A∪B 的索引页字节，
// 覆盖到 dir1 即得崩溃窗口状态。open 必须按文件实际长度加载 + WAL delta 幂等补齐，
// 修复前按旧 counts 读新文件 → 静默读到排序前缀（错数据）或越界
#[test]
fn checkpoint_crash_window_counts_mismatch_recovers() {
    let dir1 = tempfile::tempdir().unwrap();
    let qa = quad_range(0, 100);
    let qb = quad_range(100, 200);
    {
        let ds = DiskDataset::open(dir1.path(), 1).unwrap();
        ds.debug_write_committed(&qa).unwrap();
        ds.checkpoint().unwrap(); // gen1，WAL 截断
        ds.debug_write_committed(&qb).unwrap(); // 增量 B 只进 WAL
                                                // Stage-1 写盘 gen2 新文件后、切换 superblock 槽并截断 WAL 前注入崩溃
        ds.debug_fail_checkpoint_after_intent_renames(1);
        assert!(matches!(ds.checkpoint(), Err(StorageError::Corruption(_))));
    }
    {
        let ds = DiskDataset::open(dir1.path(), 1).unwrap();
        assert_eq!(
            ds.debug_scan_default(None, None, None).len(),
            200,
            "Stage-1 已写新代文件但 superblock 未切槽：按旧代 + WAL delta 恢复全量"
        );
    }
}

// C2：superblock 双槽代际。损坏最新代槽位（crc 失败）→ open 跳过坏槽取旧代 + WAL delta 恢复全量
#[test]
fn superblock_torn_slot_falls_back_to_older_generation() {
    let dir = tempfile::tempdir().unwrap();
    let mut gen1_saved: Vec<(String, Vec<u8>)> = Vec::new();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&quad_range(0, 100)).unwrap();
        ds.checkpoint().unwrap(); // gen1 → 槽1
        ds.debug_write_committed(&quad_range(100, 200)).unwrap();
        for ent in std::fs::read_dir(dir.path()).unwrap() {
            let ent = ent.unwrap();
            let name = ent.file_name().to_string_lossy().into_owned();
            if name != "superblock.dat" && ent.path().is_file() {
                gen1_saved.push((name, std::fs::read(ent.path()).unwrap()));
            }
        }
        ds.checkpoint().unwrap(); // gen2 → 槽0（最新代）
    }
    // 还原 WAL 与 gen1 文件并用 torn 字节破坏槽0（模拟槽0写半途崩溃、WAL 未截断且 gen1 段未删）
    for (name, bytes) in gen1_saved {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    flip_byte(&dir.path().join("superblock.dat"), 40);
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(
            ds.debug_scan_default(None, None, None).len(),
            200,
            "坏槽跳过取旧代 gen1 + WAL delta 恢复全量"
        );
    }
}

// C2：Node 表头页 torn 弹性恢复。头页 crc 失败不直接拒绝，
// 扫描槽位重建头（next_ordinal=槽位 max+1、generation=槽位 max gen）；槽位也坏才 Corruption
#[test]
fn node_header_torn_rebuilds_from_slots() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&quad_range(0, 3)).unwrap();
        ds.checkpoint().unwrap(); // flush：槽位 + 头页落盘
    }
    // torn 头页：翻转 nodes.dat 页0 页体一字节 → 头页 crc 失败
    flip_byte(&dir.path().join("nodes.dat"), 40);
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap(); // 修复前：头页 magic/crc 硬失败
        assert_eq!(
            ds.debug_scan_default(None, None, None).len(),
            3,
            "槽位完好可重建头"
        );
        // 重建后 ordinal 不复用：继续写入 → 重开数据完整
        ds.debug_write_committed(&quad_range(3, 4)).unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.debug_scan_default(None, None, None).len(), 4);
}

// I4：RemoveBatch 链路。insert→remove→insert 同键回放序正确（回放按 Commit 到达序幂等 apply）
#[test]
fn remove_batch_replay_order() {
    let dir = tempfile::tempdir().unwrap();
    let q = quad("http://e/s", "http://e/p", "http://e/o");
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(std::slice::from_ref(&q)).unwrap();
        ds.debug_remove_committed(std::slice::from_ref(&q)).unwrap();
        ds.debug_write_committed(std::slice::from_ref(&q)).unwrap();
        // 不 checkpoint 直接 drop：三条已提交流全靠 WAL 回放
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let got = ds.debug_scan_default(None, None, None);
    assert_eq!(got.len(), 1, "insert→remove→insert 回放序正确，最终存在");
    assert_eq!(got[0], q);
}

// I4：remove 回放后 scan 为空
#[test]
fn remove_replay_leaves_empty_index() {
    let dir = tempfile::tempdir().unwrap();
    let q = quad("http://e/s", "http://e/p", "http://e/o");
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(std::slice::from_ref(&q)).unwrap();
        ds.debug_remove_committed(std::slice::from_ref(&q)).unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert!(
        ds.debug_scan_default(None, None, None).is_empty(),
        "remove 回放后索引为空"
    );
}

// I4：checkpoint 后 remove 的 WAL 增量恢复（页状态含插入、WAL 含删除 → 回放后为空）
#[test]
fn remove_after_checkpoint_recovers_from_wal_delta() {
    let dir = tempfile::tempdir().unwrap();
    let q = quad("http://e/s", "http://e/p", "http://e/o");
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(std::slice::from_ref(&q)).unwrap();
        ds.checkpoint().unwrap(); // 插入落入页状态，WAL 截断
        ds.debug_remove_committed(std::slice::from_ref(&q)).unwrap(); // 删除只进 WAL
                                                                      // 崩溃
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert!(
        ds.debug_scan_default(None, None, None).is_empty(),
        "checkpoint 页状态 + WAL 增量 remove → 空"
    );
}

// I5：WAL 中部 crc 不匹配（非截断尾部）→ 该点即截断点，已提交前段不丢，后段整体丢弃
#[test]
fn wal_crc_mismatch_mid_file_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let wal_path = dir.path().join("wal.log");
    let len_a;
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
        len_a = std::fs::metadata(&wal_path).unwrap().len();
        ds.debug_write_committed(&[quad("http://e/c", "http://e/p", "http://e/d")])
            .unwrap();
    }
    // 翻转第二笔事务首条记录（起始偏移 = len_a）的 payload 一字节 → 该记录 crc 失败
    flip_byte(&wal_path, len_a + 20);
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let got = ds.debug_scan_default(None, None, None);
        assert_eq!(got.len(), 1, "crc 坏记录及其后段丢弃，前段已提交数据不丢");
        assert_eq!(got[0].s, nn("http://e/a"));
        // 物理截断点 = 坏记录起点
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), len_a);
        // 截断点后续写正常
        ds.debug_write_committed(&[quad("http://e/e", "http://e/p", "http://e/f")])
            .unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.debug_scan_default(None, None, None).len(), 2);
}

/// 手工构造一条 WAL 记录（合法 crc）并 append 到 wal.log
fn append_raw_wal(dir: &std::path::Path, txid: u64, code: u8, count: u16, payload: &[u8]) {
    use std::io::Write;
    let mut rec = Vec::new();
    rec.extend_from_slice(&txid.to_le_bytes());
    rec.push(code);
    rec.extend_from_slice(&count.to_le_bytes());
    rec.extend_from_slice(payload);
    let crc = crc32fast::hash(&rec); // crc 覆盖 txid..payload 全字节（与 wal/mod.rs 同规则）
    rec.extend_from_slice(&crc.to_le_bytes());
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("wal.log"))
        .unwrap();
    f.write_all(&rec).unwrap();
    f.sync_all().unwrap();
}

// I5：未知 op code（crc 合法）→ 视为坏尾部起点截断，已提交前段不丢
#[test]
fn wal_unknown_opcode_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let len_a;
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
        len_a = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();
    }
    append_raw_wal(dir.path(), 99, 0x7E, 0, &[]); // 未知 op，crc 合法
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 1);
        assert_eq!(
            std::fs::metadata(dir.path().join("wal.log")).unwrap().len(),
            len_a,
            "未知 op 记录被物理截断"
        );
    }
}

// I5：DictEntry UTF-8 损坏（crc 合法、text 字节非 UTF-8）→ 截断点，已提交前段不丢
#[test]
fn wal_dict_entry_bad_utf8_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let len_a;
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
        len_a = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();
    }
    // DictEntry payload：id u64 | encoded 40B | text_len u16=2 | 0xFF 0xFE（非法 UTF-8）
    let mut payload = Vec::new();
    payload.extend_from_slice(&42u64.to_le_bytes());
    payload.extend_from_slice(&[0u8; 40]);
    payload.extend_from_slice(&2u16.to_le_bytes());
    payload.extend_from_slice(&[0xFF, 0xFE]);
    append_raw_wal(dir.path(), 99, 4, 1, &payload); // op=4 (OP_DICT_ENTRY)
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 1);
        assert_eq!(
            std::fs::metadata(dir.path().join("wal.log")).unwrap().len(),
            len_a,
            "UTF-8 损坏记录被物理截断"
        );
    }
}

// I5：命名图 quad 崩溃恢复（WAL 回放路径 + checkpoint 页状态路径）
#[test]
fn named_graph_quad_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let g = NamedNode::new("http://e/g");
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[named_quad(
            "http://e/g",
            "http://e/s",
            "http://e/p",
            "http://e/o",
        )])
        .unwrap();
        // 崩溃：只有 WAL
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let got = ds.debug_scan_named(&g, None, None, None);
        assert_eq!(got.len(), 1, "命名图 WAL 回放恢复");
        assert!(ds.debug_scan_default(None, None, None).is_empty());
        ds.checkpoint().unwrap(); // 换页状态路径再验证一轮
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.debug_scan_named(&g, None, None, None).len(), 1);
}

// I5 混合场景："checkpoint 完整成功（WAL 已 truncate）→ 崩溃 → 再写 → 再崩"多轮循环
// + 连续两次 checkpoint（C1 影子写协议的二次执行回归）
#[test]
fn checkpoint_crash_mixed_cycles() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&quad_range(0, 2)).unwrap();
        ds.checkpoint().unwrap(); // WAL 截断
                                  // 崩溃
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 2);
        ds.debug_write_committed(&quad_range(2, 4)).unwrap();
        // 崩溃：增量只在 WAL
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 4);
        ds.checkpoint().unwrap();
        ds.debug_write_committed(&quad_range(4, 5)).unwrap();
        // 崩溃
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 5);
        ds.checkpoint().unwrap();
        ds.checkpoint().unwrap(); // 连续两次 checkpoint（无增量空跑一代）
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.debug_scan_default(None, None, None).len(), 5);
}

// C1：二次 checkpoint（跨页边界，触发第二代影子写+改名+新槽）后数据完整
#[test]
fn double_checkpoint_shadow_write_consistent() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&quad_range(0, 200)).unwrap(); // spo 2 页
        ds.checkpoint().unwrap();
        ds.debug_write_committed(&quad_range(200, 250)).unwrap();
        ds.checkpoint().unwrap(); // 第二代：rename 覆盖 + superblock 写对侧槽
        assert_eq!(ds.debug_superblock_state().0, 2, "代际推进");
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(ds.debug_scan_default(None, None, None).len(), 250);
}

// C1：.tmp 影子残留无害——open 时清理，不影响恢复
#[test]
fn stale_tmp_shadow_cleaned_on_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
    }
    let tmp = dir.path().join("spo.dat.tmp");
    std::fs::write(&tmp, b"junk").unwrap(); // 模拟 rename 前崩溃的残留
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        assert_eq!(ds.debug_scan_default(None, None, None).len(), 1);
        assert!(!tmp.exists(), "open 清理 .tmp 残留");
    }
}

// 0.3.1：双槽均坏时格式/租户/历史完整性无法证明，拒开并保全文件，
// 不可把未知目录按新 v6 空库重标。单坏槽恢复仍由既有独立用例覆盖。
#[test]
fn superblock_both_slots_torn_fail_closed_without_reinitializing() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
        ds.checkpoint().unwrap();
    }
    flip_byte(&dir.path().join("superblock.dat"), 40); // 槽0
    flip_byte(&dir.path().join("superblock.dat"), 4096 + 40); // 槽1
    let snapshot_files = || -> std::collections::BTreeMap<_, _> {
        std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (
                    path.file_name().unwrap().to_os_string(),
                    std::fs::read(&path).unwrap(),
                )
            })
            .collect()
    };
    let before = snapshot_files();
    assert!(
        matches!(DiskDataset::open(dir.path(), 1), Err(StorageError::Corruption(message)) if message == "no valid superblock slot")
    );
    assert_eq!(
        snapshot_files(),
        before,
        "rejected recovery must not overwrite any source file"
    );
}

// C2：crc 通过但 magic 不匹配 = 真损坏（非 torn 写），仍硬拒绝
#[test]
fn superblock_magic_mismatch_rejected() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap();
        ds.checkpoint().unwrap();
    }
    // 覆写两槽 magic 并重算 crc（构造"crc 合法的坏槽"）
    let path = dir.path().join("superblock.dat");
    let mut b = std::fs::read(&path).unwrap();
    for slot in 0..2usize {
        let base = slot * 4096;
        b[base + 16..base + 20].copy_from_slice(b"XXXX");
        let crc = crc32fast::hash(&b[base + 16..base + 4096]);
        b[base + 8..base + 12].copy_from_slice(&crc.to_le_bytes());
    }
    std::fs::write(&path, &b).unwrap();
    assert!(matches!(
        DiskDataset::open(dir.path(), 1),
        Err(StorageError::Corruption(_))
    ));
}

// M6：checkpoint 只推进到已提交最大 txid，未提交 txid 不被 Checkpoint 记录吞并
#[test]
fn checkpoint_advances_only_to_committed() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://e/a", "http://e/p", "http://e/b")])
            .unwrap(); // txid 1（已提交）
        ds.debug_write_uncommitted(&[quad("http://e/x", "http://e/p", "http://e/y")])
            .unwrap(); // txid 2（未提交）
        ds.checkpoint().unwrap();
        assert_eq!(
            ds.debug_superblock_state(),
            (1, 1),
            "gen 推进到 1；last_ckpt=1 而非 2（未提交 txid 不被吞并）"
        );
        ds.debug_write_committed(&[quad("http://e/c", "http://e/p", "http://e/d")])
            .unwrap(); // txid 3（已提交）
        ds.checkpoint().unwrap();
        assert_eq!(ds.debug_superblock_state(), (2, 3));
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let got = ds.debug_scan_default(None, None, None);
        assert_eq!(got.len(), 2, "已提交 A/C 恢复，未提交 X 丢弃");
        assert!(got.iter().all(|q| q.s != nn("http://e/x")));
    }
}
