use super::narrative_emit::{emit_props_and_stocks, record_type};
use super::narrative_model::{NarrativeRelationshipSpec, NarrativeWorldDraft};
use super::{fmt_double, validate_local_ident};
use rena_world_spi::{AnchorSpec, SpiError, SpiResult};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub(crate) fn validate_relationships_and_anchors(
    draft: &NarrativeWorldDraft,
    base_entities: &BTreeSet<String>,
) -> SpiResult<BTreeSet<String>> {
    let mut all = base_entities.clone();
    let mut rel_ids = BTreeSet::new();
    for rel in &draft.relationships {
        validate_local_ident(&rel.id, "relationship")?;
        if base_entities.contains(&rel.id) || !rel_ids.insert(rel.id.clone()) {
            return Err(SpiError::ParseError(format!(
                "duplicate or colliding relationship id '{}' in narrative draft",
                rel.id
            )));
        }
        validate_local_ident(&rel.from, "relationship from")?;
        if !base_entities.contains(&rel.from) {
            return Err(SpiError::UnknownEntity(format!(
                "unknown entity '{}' in relationship from",
                rel.from
            )));
        }
        validate_local_ident(&rel.to, "relationship to")?;
        if !base_entities.contains(&rel.to) {
            return Err(SpiError::UnknownEntity(format!(
                "unknown entity '{}' in relationship to",
                rel.to
            )));
        }
    }
    all.extend(rel_ids);

    let mut anchor_ids = BTreeSet::new();
    for anchor in &draft.anchors {
        anchor.validate()?;
        validate_local_ident(&anchor.id, "anchor")?;
        if all.contains(&anchor.id) || !anchor_ids.insert(anchor.id.clone()) {
            return Err(SpiError::ParseError(format!(
                "duplicate or colliding anchor id '{}' in narrative draft",
                anchor.id
            )));
        }
        for target in &anchor.focus_entities {
            validate_local_ident(target, "anchor focus_entity")?;
            if !all.contains(target) {
                return Err(SpiError::UnknownEntity(format!(
                    "unknown entity '{target}' in anchor '{}' focus_entities",
                    anchor.id
                )));
            }
        }
    }
    Ok(all)
}

pub(crate) fn emit_relationships(
    ttl: &mut String,
    p: &str,
    items: &[NarrativeRelationshipSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    for rel in items {
        validate_local_ident(&rel.id, "relationship")?;
        validate_local_ident(&rel.from, "relationship from")?;
        validate_local_ident(&rel.to, "relationship to")?;
        let mut types = vec![format!("{p}:Relationship")];
        record_type(by_type, "Relationship", &rel.id);
        if let Some(kind) = &rel.kind {
            validate_local_ident(kind, "relationship kind")?;
            types.push(format!("{p}:{kind}"));
            record_type(by_type, kind, &rel.id);
        }
        write!(
            ttl,
            "{p}:{} a {} ;\n    {p}:relFrom {p}:{} ;\n    {p}:relTo {p}:{}",
            rel.id,
            types.join(", "),
            rel.from,
            rel.to
        )
        .unwrap();
        emit_props_and_stocks(ttl, p, &rel.properties, &rel.stocks, prop_units, dims)?;
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_anchors(
    ttl: &mut String,
    p: &str,
    items: &[AnchorSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
) -> SpiResult<()> {
    for a in items {
        a.validate()?;
        validate_local_ident(&a.id, "anchor")?;
        let cls = match a.kind.as_str() {
            "question" => "QuestionAnchor",
            "attractor" => "AttractorSpec",
            "dormant_seed" => "DormantSeed",
            other => other,
        };
        record_type(by_type, "Anchor", &a.id);
        record_type(by_type, cls, &a.id);
        write!(
            ttl,
            "{p}:{} a {p}:Anchor, {p}:{cls} ;\n    {p}:anchorKind \"{}\"",
            a.id, a.kind
        )
        .unwrap();
        if !a.summary.is_empty() {
            write!(
                ttl,
                " ;\n    {p}:anchorSummary \"{}\"",
                escape_ttl_str(&a.summary)
            )
            .unwrap();
        }
        for fe in &a.focus_entities {
            validate_local_ident(fe, "anchor focus_entity")?;
            write!(ttl, " ;\n    {p}:focusEntity {p}:{fe}").unwrap();
        }
        if let Some(stock) = &a.target_stock {
            write!(ttl, " ;\n    {p}:targetStock \"{}\"", escape_ttl_str(stock)).unwrap();
        }
        if let Some(cond) = &a.activation_condition {
            write!(
                ttl,
                " ;\n    {p}:activationCondition \"{}\"",
                escape_ttl_str(cond)
            )
            .unwrap();
        }
        if let Some(w) = a.weight {
            write!(
                ttl,
                " ;\n    {p}:anchorWeight \"{}\"^^xsd:double",
                fmt_double(w)
            )
            .unwrap();
        }
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

fn escape_ttl_str(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}
