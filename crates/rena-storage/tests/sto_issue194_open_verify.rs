//! Issue `#194` Stage 2 TDD：`VerifyOnOpenMode::{Fast, Full}`、
//! `DiskDataset::verify_integrity()`、`v8_storage_stats()` 与防篡改 Fail-Closed 实测。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::cold::ColdReadMode;
use rena_storage::node::dict_cold::format::DictSectionKind;
use rena_storage::node::dict_cold::reader::FrozenDictRun;
use rena_storage::v8::manifest::V8Manifest;
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, StorageError, VerifyOnOpenMode, WriteTx,
};
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

fn copy_dir_files(src: &Path, dst: &Path) {
    for ent in std::fs::read_dir(src).unwrap().flatten() {
        let p = ent.path();
        if p.is_file() {
            std::fs::copy(&p, dst.join(ent.file_name())).unwrap();
        }
    }
}

fn list_files_with(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
        })
        .collect();
    out.sort();
    out
}

fn patch_page_with_valid_crc(path: &Path, page_id: u64, mut edit: impl FnMut(&mut [u8; 4096])) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut buf = [0u8; 4096];
    f.seek(SeekFrom::Start(page_id * 4096)).unwrap();
    f.read_exact(&mut buf).unwrap();
    edit(&mut buf);
    let crc = crc32fast::hash(&buf[16..]);
    buf[8..12].copy_from_slice(&crc.to_le_bytes());
    f.seek(SeekFrom::Start(page_id * 4096)).unwrap();
    f.write_all(&buf).unwrap();
    f.sync_all().unwrap();
}

fn flip_file_byte(path: &Path, off: u64, mask: u8) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&[b[0] ^ mask]).unwrap();
    f.sync_all().unwrap();
}

fn active_superblock_slot(sb_path: &Path) -> u64 {
    let bytes = std::fs::read(sb_path).unwrap();
    let mut best: Option<(u64, u64)> = None;
    for pid in 0..((bytes.len() / 4096).min(2) as u64) {
        let base = pid as usize * 4096 + 16;
        let gen = u64::from_le_bytes(bytes[base + 8..base + 16].try_into().unwrap());
        if best.is_none_or(|(_, g)| gen > g) {
            best = Some((pid, gen));
        }
    }
    best.unwrap().0
}

fn build_fixture_dir() -> (tempfile::TempDir, HashSet<Quad>) {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        enable_ifa: true,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();
    let mut expected = HashSet::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..600u32 {
            let q = triple(
                &format!("http://verify.example.org/entities/subject/{i:05}"),
                "http://verify.example.org/pred/relation",
                &format!("http://verify.example.org/objects/value/{i:05}"),
            );
            expected.insert(q.clone());
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);
    (dir, expected)
}

#[test]
fn v8_fast_full_verify_integrity_and_stats_parity() {
    let (dir, expected) = build_fixture_dir();
    let opts_fast = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Fast,
        ..DiskOptions::default()
    };
    let ds_fast = DiskDataset::open_with_options(dir.path(), 194, opts_fast).unwrap();
    ds_fast.verify_integrity().unwrap();
    let st = ds_fast.v8_storage_stats().unwrap();
    assert_eq!(st.storage_format, 8);
    assert_eq!(st.nodes_version, 2);
    assert_eq!(st.nodes_record_bytes, 27);
    assert!(st.manifest_gen >= 1);
    assert!(st.manifest_seq >= 1);
    assert!(st.covered_str_len > 16);
    assert!(st.prefix_count >= 1);
    assert_eq!(st.cold_ix_default_runs, 1);
    assert_eq!(st.cold_dict_runs, 1);
    let got: HashSet<Quad> = ds_fast
        .default_graph()
        .unwrap()
        .physical_quads(usize::MAX)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(got, expected);
    drop(ds_fast);

    let opts_full = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Full,
        ..DiskOptions::default()
    };
    let ds_full = DiskDataset::open_with_options(dir.path(), 194, opts_full).unwrap();
    ds_full.verify_integrity().unwrap();
}

#[test]
fn v8_fast_open_rejects_superblock_manifest_graphs_str_and_path_traversal() {
    let (base, _) = build_fixture_dir();
    let opts_fast = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Fast,
        ..DiskOptions::default()
    };

    // 1. Corrupt active superblock.manifest_crc32 (with valid page CRC) -> rejected
    let d_sb = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_sb.path());
    let sb_path = d_sb.path().join("superblock.dat");
    let pid = active_superblock_slot(&sb_path);
    patch_page_with_valid_crc(&sb_path, pid, |page| page[16 + 88] ^= 0xFF);
    assert!(matches!(
        DiskDataset::open_with_options(d_sb.path(), 194, opts_fast),
        Err(StorageError::Corruption(_))
    ));

    // 2. Corrupt manifest_c*.bin payload byte -> rejected
    let d_mf = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_mf.path());
    let mf_path = list_files_with(d_mf.path(), "manifest_c", ".rmf")[0].clone();
    flip_file_byte(&mf_path, 140, 0x01);
    assert!(matches!(
        DiskDataset::open_with_options(d_mf.path(), 194, opts_fast),
        Err(StorageError::Corruption(_))
    ));

    // 3. Inject "../" path traversal inside manifest_c*.bin while updating BOTH RMNF CRC and superblock manifest_crc32
    let d_trav = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_trav.path());
    let mf_trav = list_files_with(d_trav.path(), "manifest_c", ".rmf")[0].clone();
    let mut raw_mf = std::fs::read(&mf_trav).unwrap();
    let decoded_mf = V8Manifest::decode(&raw_mf).unwrap();
    let orig_name = decoded_mf.entries[0].file_name.clone();
    assert!(orig_name.starts_with("cold_ix_c"));
    let forged_name = orig_name.replacen("cold_ix_c", "../evil_c", 1);
    assert_eq!(orig_name.len(), forged_name.len());
    let pos = raw_mf
        .windows(orig_name.len())
        .position(|w| w == orig_name.as_bytes())
        .unwrap();
    raw_mf[pos..pos + orig_name.len()].copy_from_slice(forged_name.as_bytes());
    let body_end = raw_mf.len() - 12;
    let new_mf_crc = crc32fast::hash(&raw_mf[..body_end]);
    raw_mf[body_end..body_end + 4].copy_from_slice(&new_mf_crc.to_le_bytes());
    std::fs::write(&mf_trav, &raw_mf).unwrap();
    let sb_trav = d_trav.path().join("superblock.dat");
    let pid_trav = active_superblock_slot(&sb_trav);
    patch_page_with_valid_crc(&sb_trav, pid_trav, |page| {
        page[16 + 88..16 + 92].copy_from_slice(&new_mf_crc.to_le_bytes());
    });
    assert!(matches!(
        DiskDataset::open_with_options(d_trav.path(), 194, opts_fast),
        Err(StorageError::Corruption(_))
    ));

    // 4. Corrupt graphs_c*.dat (keeping page CRC valid, breaking whole-file CRC in RMNF) -> rejected
    let d_gr = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_gr.path());
    let gr_path = list_files_with(d_gr.path(), "graphs_c", ".dat")[0].clone();
    patch_page_with_valid_crc(&gr_path, 0, |page| page[128] ^= 0x33);
    assert!(matches!(
        DiskDataset::open_with_options(d_gr.path(), 194, opts_fast),
        Err(StorageError::Corruption(_))
    ));

    // 5. Corrupt str_store.dat head byte -> Fast open head/tail 64 KiB CRC rejects
    let d_str = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_str.path());
    flip_file_byte(&d_str.path().join("str_store.dat"), 20, 0x42);
    assert!(matches!(
        DiskDataset::open_with_options(d_str.path(), 194, opts_fast),
        Err(StorageError::Corruption(_))
    ));
}

#[test]
fn v8_full_mode_and_verify_integrity_catch_mid_block_and_nodes_trailer() {
    let (base, _) = build_fixture_dir();
    let opts_fast = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Fast,
        ..DiskOptions::default()
    };
    let opts_full = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Full,
        ..DiskOptions::default()
    };

    // 1. Mid-file FwdData block corruption in .rdi (strictly inside [128 .. file_len - 128])
    let d_mid = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_mid.path());
    let rdi_path = list_files_with(d_mid.path(), "cold_dict_c", ".rdi")[0].clone();
    let rdi_len = std::fs::metadata(&rdi_path).unwrap().len();
    let fwd_off = {
        let run = FrozenDictRun::open_file(
            &rdi_path,
            ColdReadMode::InMemory,
            0,
            true,
            1,
            1,
            false,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();
        run.sections[DictSectionKind::FwdData as usize].offset
    };
    let corrupt_off = fwd_off + 16;
    assert!(corrupt_off >= 128 && corrupt_off + 128 < rdi_len);
    flip_file_byte(&rdi_path, corrupt_off, 0x11);

    // Fast passes header/footer digest, while verify_integrity() and Full catch mid-block CRC mismatch
    let ds_fast = DiskDataset::open_with_options(d_mid.path(), 194, opts_fast).unwrap();
    assert!(matches!(
        ds_fast.verify_integrity(),
        Err(StorageError::Corruption(_))
    ));
    drop(ds_fast);
    assert!(matches!(
        DiskDataset::open_with_options(d_mid.path(), 194, opts_full),
        Err(StorageError::Corruption(_))
    ));

    // 2. Non-zero [4093..4096] trailer in nodes.dat page 1 (valid page CRC) -> Fast passes, Full/verify_integrity fail
    let d_tr = tempfile::tempdir().unwrap();
    copy_dir_files(base.path(), d_tr.path());
    patch_page_with_valid_crc(&d_tr.path().join("nodes.dat"), 1, |page| page[4095] = 0x7E);
    let ds_tr = DiskDataset::open_with_options(d_tr.path(), 194, opts_fast).unwrap();
    assert!(matches!(
        ds_tr.verify_integrity(),
        Err(StorageError::Corruption(_))
    ));
    drop(ds_tr);
    assert!(matches!(
        DiskDataset::open_with_options(d_tr.path(), 194, opts_full),
        Err(StorageError::Corruption(_))
    ));
}
