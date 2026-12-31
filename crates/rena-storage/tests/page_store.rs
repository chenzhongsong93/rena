//! PageStore 页层测试（P1 批 A T2）

use rena_storage::page::{PageStore, PAGE_HEADER_SIZE, PAGE_SIZE};
use rena_storage::StorageError;

// 覆盖:测试设计§2.5 STO-001~015 边界基础（页头 16B + checksum + 稀疏页 + 页计数）
#[test]
fn page_roundtrip_and_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let ps = PageStore::create_or_open(&dir.path().join("t.dat")).unwrap();
    let body = vec![0xABu8; PAGE_SIZE - PAGE_HEADER_SIZE];
    ps.write_page(0, &body).unwrap();
    ps.write_page(2, &[0xCDu8; 100]).unwrap(); // 稀疏页
    let p0 = ps.read_page(0).unwrap();
    assert_eq!(&p0[PAGE_HEADER_SIZE..], &body[..]);
    assert_eq!(ps.page_count().unwrap(), 3);
}

// 覆盖:测试设计§2.5 STO-051~058 前置（页校验失败 → Corruption，不静默）
#[test]
fn page_corruption_detected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.dat");
    let ps = PageStore::create_or_open(&path).unwrap();
    ps.write_page(0, &[1u8; 32]).unwrap();
    ps.sync().unwrap();
    drop(ps);
    // 篡改数据区一个字节（offset 20 落在页体内）
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.seek(SeekFrom::Start(20)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(20)).unwrap();
    f.write_all(&[b[0] ^ 0xFF]).unwrap();
    drop(f);
    let ps = PageStore::create_or_open(&path).unwrap();
    assert!(matches!(ps.read_page(0), Err(StorageError::Corruption(_))));
}
