use super::narrative_model::NarrativeWorldDraft;
use rena_world_spi::{ActionParamSpec, ActionSchema, GraphEffect, SpiError, SpiResult};
use std::collections::BTreeSet;

pub(crate) fn assemble_action_schemas(
    draft: &NarrativeWorldDraft,
    p: &str,
) -> SpiResult<Vec<ActionSchema>> {
    let mut custom_ids = BTreeSet::new();
    for a in &draft.actions {
        if a.id.trim().is_empty() || !custom_ids.insert(a.id.clone()) {
            return Err(SpiError::ParseError(format!(
                "duplicate or blank action schema id '{}'",
                a.id
            )));
        }
    }
    let mut out = draft.actions.clone();
    if !draft.include_standard_actions {
        return Ok(out);
    }
    let all_sets = ["movement", "inventory", "locks", "epistemic"];
    let wanted: BTreeSet<&str> = if draft.standard_action_sets.is_empty() {
        all_sets.into_iter().collect()
    } else {
        let mut s = BTreeSet::new();
        for name in &draft.standard_action_sets {
            let trimmed = name.trim();
            if !all_sets.contains(&trimmed) {
                return Err(SpiError::ParseError(format!(
                    "unknown standard_action_set '{trimmed}'"
                )));
            }
            s.insert(trimmed);
        }
        s
    };
    for std_act in build_standard_narrative_actions(p, &wanted) {
        if !custom_ids.contains(&std_act.id) {
            out.push(std_act);
        }
    }
    Ok(out)
}

fn build_standard_narrative_actions(p: &str, wanted: &BTreeSet<&str>) -> Vec<ActionSchema> {
    let mut acts = Vec::new();
    if wanted.contains("movement") {
        acts.push(ActionSchema {
            id: "MoveThroughDoor".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("door", format!("{p}:Door")),
            ],
            preconditions: vec![
                "actor.atLocation == door.fromLocation".into(),
                format!("door.lockState == {p}:Unlocked"),
            ],
            effects: vec![GraphEffect::SetProperty {
                target: "actor".into(),
                predicate: format!("{p}:atLocation"),
                value: "door.toLocation".into(),
            }],
            ..ActionSchema::default()
        });
        acts.push(ActionSchema {
            id: "MoveBackThroughDoor".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("door", format!("{p}:Door")),
            ],
            preconditions: vec![
                "actor.atLocation == door.toLocation".into(),
                format!("door.bidirectional == {p}:True"),
                format!("door.lockState == {p}:Unlocked"),
            ],
            effects: vec![GraphEffect::SetProperty {
                target: "actor".into(),
                predicate: format!("{p}:atLocation"),
                value: "door.fromLocation".into(),
            }],
            ..ActionSchema::default()
        });
    }
    if wanted.contains("inventory") {
        acts.push(ActionSchema {
            id: "PickUpItem".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("item", format!("{p}:Item")),
            ],
            preconditions: vec![
                "item.atLocation == actor.atLocation".into(),
                format!("item.owner == {p}:NoOwner"),
            ],
            effects: vec![
                GraphEffect::SetProperty {
                    target: "item".into(),
                    predicate: format!("{p}:owner"),
                    value: "actor".into(),
                },
                GraphEffect::SetProperty {
                    target: "item".into(),
                    predicate: format!("{p}:atLocation"),
                    value: format!("{p}:Carried"),
                },
            ],
            ..ActionSchema::default()
        });
        acts.push(ActionSchema {
            id: "CombineItems".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("item_a", format!("{p}:Item")),
                ActionParamSpec::new("item_b", format!("{p}:Item")),
                ActionParamSpec::new("result", format!("{p}:Item")),
            ],
            preconditions: vec![
                "item_a.owner == actor".into(),
                "item_b.owner == actor".into(),
                "item_a.combinesWith == item_b".into(),
                "item_a.combinesInto == result".into(),
                format!("result.owner == {p}:NoOwner"),
            ],
            effects: vec![
                GraphEffect::SetProperty {
                    target: "result".into(),
                    predicate: format!("{p}:owner"),
                    value: "actor".into(),
                },
                GraphEffect::SetProperty {
                    target: "result".into(),
                    predicate: format!("{p}:atLocation"),
                    value: format!("{p}:Carried"),
                },
                GraphEffect::SetProperty {
                    target: "item_a".into(),
                    predicate: format!("{p}:owner"),
                    value: format!("{p}:Consumed"),
                },
                GraphEffect::SetProperty {
                    target: "item_b".into(),
                    predicate: format!("{p}:owner"),
                    value: format!("{p}:Consumed"),
                },
            ],
            ..ActionSchema::default()
        });
    }
    if wanted.contains("locks") {
        acts.push(ActionSchema {
            id: "UnlockDoorWithItem".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("door", format!("{p}:Door")),
                ActionParamSpec::new("item", format!("{p}:Item")),
            ],
            preconditions: vec![
                "actor.atLocation == door.fromLocation".into(),
                format!("door.lockState == {p}:Locked"),
                "door.requiredKey == item".into(),
                "item.owner == actor".into(),
            ],
            effects: vec![GraphEffect::SetProperty {
                target: "door".into(),
                predicate: format!("{p}:lockState"),
                value: format!("{p}:Unlocked"),
            }],
            ..ActionSchema::default()
        });
        acts.push(ActionSchema {
            id: "UnlockDoorWithClaim".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("door", format!("{p}:Door")),
                ActionParamSpec::new("claim", "cog:Claim"),
            ],
            preconditions: vec![
                "actor.atLocation == door.fromLocation".into(),
                format!("door.lockState == {p}:Locked"),
                "door.requiredClaim == claim".into(),
                "actor_holds_claim(actor, claim) == T".into(),
            ],
            effects: vec![GraphEffect::SetProperty {
                target: "door".into(),
                predicate: format!("{p}:lockState"),
                value: format!("{p}:Unlocked"),
            }],
            ..ActionSchema::default()
        });
    }
    if wanted.contains("epistemic") {
        acts.push(ActionSchema {
            id: "InspectClue".into(),
            parameters: vec![
                ActionParamSpec::new("actor", format!("{p}:Actor")),
                ActionParamSpec::new("clue", format!("{p}:Clue")),
            ],
            preconditions: vec![
                "clue.atLocation == actor.atLocation".into(),
                "actor_holds_claim(actor, clue) != C".into(),
            ],
            effects: vec![GraphEffect::RecordReport {
                holder: "actor".into(),
                claim: "clue".into(),
                truth: "clue.discoverableTruth".into(),
                source: "clue".into(),
            }],
            ..ActionSchema::default()
        });
        acts.push(ActionSchema {
            id: "ShareClaim".into(),
            parameters: vec![
                ActionParamSpec::new("sender", format!("{p}:Actor")),
                ActionParamSpec::new("recipient", format!("{p}:Actor")),
                ActionParamSpec::new("claim", "cog:Claim"),
                ActionParamSpec::new("truth", "Truth4"),
            ],
            preconditions: vec![
                "sender != recipient".into(),
                "actor_holds_claim(sender, claim) == truth".into(),
            ],
            effects: vec![GraphEffect::RecordReport {
                holder: "recipient".into(),
                claim: "claim".into(),
                truth: "truth".into(),
                source: "sender".into(),
            }],
            ..ActionSchema::default()
        });
    }
    acts
}
