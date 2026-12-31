use crate::model::{
    L0ExtractionSummary, PrivateCorpusMount, ProgressiveLevel, VerifiedChapterText,
    VerifiedPrivateMount,
};
use rena_world_spi::{SpiError, SpiResult};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Verifies a `rena-private-corpus-mount/1` manifest and loads chapters with path-traversal
/// and lowercase 64-hex SHA-256 enforcement.
pub fn load_and_verify_private_mount(
    manifest_json: &str,
    corpus_root: &Path,
) -> SpiResult<VerifiedPrivateMount> {
    let manifest: PrivateCorpusMount = serde_json::from_str(manifest_json)
        .map_err(|e| SpiError::ParseError(format!("invalid corpus mount manifest: {e}")))?;

    if manifest.contract != "rena-private-corpus-mount/1" {
        return Err(SpiError::InvalidDimension(format!(
            "unsupported mount contract '{}'",
            manifest.contract
        )));
    }
    if manifest.mount_env_var != "RENA_PRIVATE_BENCHMARK_CORPUS_DIR" {
        return Err(SpiError::AdmissionDenied(format!(
            "unexpected mount_env_var '{}'",
            manifest.mount_env_var
        )));
    }
    if manifest.work_id.trim().is_empty() || manifest.chapters.is_empty() {
        return Err(SpiError::ParseError(
            "corpus mount requires non-empty work_id and chapters".into(),
        ));
    }

    let root_canon = fs::canonicalize(corpus_root).map_err(|e| {
        SpiError::NotFound(format!(
            "corpus_root '{}' unreachable: {e}",
            corpus_root.display()
        ))
    })?;

    let mut verified_chapters = Vec::with_capacity(manifest.chapters.len());
    for chapter in &manifest.chapters {
        validate_hex_sha256(&chapter.sha256, &chapter.id)?;
        let resolved = resolve_safe_relative(&root_canon, &chapter.relative_txt_path)?;
        let bytes = fs::read(&resolved).map_err(|e| {
            SpiError::NotFound(format!(
                "failed reading chapter '{}' at '{}': {e}",
                chapter.id,
                resolved.display()
            ))
        })?;
        let actual_hex = sha256_hex(&bytes);
        if actual_hex != chapter.sha256 {
            return Err(SpiError::AdmissionDenied(format!(
                "chapter '{}' SHA-256 mismatch: expected {}, got {actual_hex}",
                chapter.id, chapter.sha256
            )));
        }
        let text = String::from_utf8(bytes).map_err(|e| {
            SpiError::ParseError(format!("chapter '{}' is not valid UTF-8: {e}", chapter.id))
        })?;
        verified_chapters.push(VerifiedChapterText {
            id: chapter.id.clone(),
            title: chapter.title.clone(),
            sha256: actual_hex,
            byte_len: text.len(),
            text,
        });
    }

    Ok(VerifiedPrivateMount {
        work_id: manifest.work_id,
        expected_entities: manifest.expected_entities,
        expected_claims: manifest.expected_claims,
        chapters: verified_chapters,
    })
}

/// Computes deterministic offline L0 entity mention counts without exposing raw private prose.
pub fn extract_l0_outline(mount: &VerifiedPrivateMount) -> L0ExtractionSummary {
    let mut entity_mentions = BTreeMap::new();
    let mut covered_entities = Vec::new();
    let mut missing_entities = Vec::new();
    let total_bytes: usize = mount.chapters.iter().map(|c| c.byte_len).sum();

    for entity in &mount.expected_entities {
        let needles = entity_search_tokens(entity);
        let mut hits = 0usize;
        for ch in &mount.chapters {
            for needle in &needles {
                hits += ch.text.matches(needle.as_str()).count();
            }
        }
        entity_mentions.insert(entity.clone(), hits);
        if hits > 0 {
            covered_entities.push(entity.clone());
        } else {
            missing_entities.push(entity.clone());
        }
    }

    L0ExtractionSummary {
        level: ProgressiveLevel::L0TextDraft,
        work_id: mount.work_id.clone(),
        chapter_count: mount.chapters.len(),
        total_bytes,
        entity_mentions,
        covered_entities,
        missing_entities,
        registered_claims: mount.expected_claims.len(),
    }
}

fn validate_hex_sha256(digest: &str, id: &str) -> SpiResult<()> {
    let valid = digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        return Err(SpiError::ParseError(format!(
            "chapter '{id}' sha256 must be 64 lowercase hex digits"
        )));
    }
    Ok(())
}

fn resolve_safe_relative(root_canon: &Path, rel: &str) -> SpiResult<PathBuf> {
    if rel.trim().is_empty() || rel.contains('\0') {
        return Err(SpiError::AdmissionDenied(
            "empty or NUL path in corpus mount".into(),
        ));
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(SpiError::AdmissionDenied(format!(
            "absolute chapter path '{rel}' rejected"
        )));
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SpiError::AdmissionDenied(format!(
                    "path traversal component in '{rel}' rejected"
                )));
            }
        }
    }
    let joined = root_canon.join(rel_path);
    let canon = fs::canonicalize(&joined).map_err(|e| {
        SpiError::NotFound(format!(
            "cannot resolve chapter path '{}': {e}",
            joined.display()
        ))
    })?;
    if !canon.starts_with(root_canon) {
        return Err(SpiError::AdmissionDenied(format!(
            "canonical chapter path '{rel}' escapes corpus root"
        )));
    }
    Ok(canon)
}

fn entity_search_tokens(entity: &str) -> Vec<String> {
    let mut tokens = vec![entity.to_string()];
    let norm = entity.replace('_', " ");
    if norm != entity {
        tokens.push(norm);
    }
    tokens
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}
