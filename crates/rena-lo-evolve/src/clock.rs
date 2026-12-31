//! Super-Dense 混合时钟 `<urn:rena:lo:clock>` 与可取消事件队列 RDF 编解码及同刻决胜序（`0 HashMap`）。

use crate::branch_store::replaces_predicate_slot_quad;
use rena_lo_ops::{int_lit, parse_str_term, parse_u64_term, str_lit};
use rena_lo_spi::{
    lo_bad_req, HybridTieBreakPolicy, HybridTime, LoResult, LoSnapshotView, ScheduledActionPayload,
    UnifiedScheduledEvent, LO_CLOCK_SUBJECT, LO_SYS_CANCELLED, LO_SYS_DUE_SIM_TIME,
    LO_SYS_DUE_TICK, LO_SYS_EVENT_ID, LO_SYS_EVENT_PAYLOAD_JSON, LO_SYS_PRIORITY,
    LO_SYS_SCHEDULED_EVENT, LO_SYS_SIM_TIME, LO_SYS_TICK, LO_SYS_TIME_UNIT,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::BTreeMap;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_BOOL: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

pub fn double_lit(v: f64) -> Term {
    let norm = if v == 0.0 { 0.0_f64.copysign(1.0) } else { v };
    Term::Literal(Literal {
        lexical: format!("{norm}"),
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    })
}

pub fn bool_lit_plain(v: bool) -> Term {
    Term::Literal(Literal {
        lexical: if v { "true" } else { "false" }.to_string(),
        datatype: Some(NamedNode::new(XSD_BOOL)),
        lang: None,
        dir: None,
    })
}

pub fn parse_f64_term(term: &Term) -> Option<f64> {
    match term {
        Term::Literal(l) => l.lexical.parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

pub fn read_hybrid_clock(view: &dyn LoSnapshotView, default_unit: &str) -> HybridTime {
    let subj = Term::NamedNode(NamedNode::new(LO_CLOCK_SUBJECT));
    let mut tick = 0u64;
    let mut sim_time = 0.0f64;
    let mut unit = default_unit.to_string();
    view.visit_merged_quads(Some(&subj), None, None, false, &mut |q| {
        match q.p.0.as_str() {
            LO_SYS_TICK => {
                if let Some(v) = parse_u64_term(&q.o) {
                    tick = v;
                }
            }
            LO_SYS_SIM_TIME => {
                if let Some(v) = parse_f64_term(&q.o) {
                    sim_time = if v == 0.0 { 0.0_f64.copysign(1.0) } else { v };
                }
            }
            LO_SYS_TIME_UNIT => {
                if let Some(u) = parse_str_term(&q.o) {
                    if !u.trim().is_empty() {
                        unit = u;
                    }
                }
            }
            _ => {}
        }
        true
    });
    HybridTime {
        tick,
        sim_time,
        time_unit: unit,
    }
}

/// 生成 `<urn:rena:lo:clock>` 槽位遮蔽更新三元组（确保单值唯一、不产生双时钟）。
pub fn clock_update_quads(clock: &HybridTime) -> Vec<Quad> {
    let subj = Term::NamedNode(NamedNode::new(LO_CLOCK_SUBJECT));
    let mut out = Vec::with_capacity(6);
    for pred in [LO_SYS_TICK, LO_SYS_SIM_TIME, LO_SYS_TIME_UNIT] {
        out.push(replaces_predicate_slot_quad(
            subj.clone(),
            NamedNode::new(pred),
        ));
    }
    out.push(Quad::triple(
        subj.clone(),
        NamedNode::new(LO_SYS_TICK),
        int_lit(clock.tick),
    ));
    out.push(Quad::triple(
        subj.clone(),
        NamedNode::new(LO_SYS_SIM_TIME),
        double_lit(clock.sim_time),
    ));
    out.push(Quad::triple(
        subj,
        NamedNode::new(LO_SYS_TIME_UNIT),
        str_lit(&clock.time_unit),
    ));
    out
}

pub fn scheduled_event_iri(event_id: &str) -> String {
    format!("urn:rena:lo:sched:{event_id}")
}

/// 从合併视图读取所有已持久化定时事件。
pub fn read_scheduled_events(view: &dyn LoSnapshotView) -> BTreeMap<String, UnifiedScheduledEvent> {
    let mut by_subj: BTreeMap<String, UnifiedScheduledEvent> = BTreeMap::new();
    let mut payload_raw: BTreeMap<String, String> = BTreeMap::new();
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let mut due_sim: BTreeMap<String, f64> = BTreeMap::new();
    let mut due_tick: BTreeMap<String, u64> = BTreeMap::new();
    let mut prio: BTreeMap<String, i32> = BTreeMap::new();
    let mut cancelled: BTreeMap<String, bool> = BTreeMap::new();
    let mut typed_nodes = std::collections::BTreeSet::new();

    view.visit_merged_quads(None, None, None, false, &mut |q| {
        let Term::NamedNode(sn) = &q.s else {
            return true;
        };
        match q.p.0.as_str() {
            RDF_TYPE => {
                if matches!(&q.o, Term::NamedNode(on) if on.0 == LO_SYS_SCHEDULED_EVENT) {
                    typed_nodes.insert(sn.0.clone());
                }
            }
            LO_SYS_EVENT_ID => {
                if let Some(s) = parse_str_term(&q.o) {
                    ids.insert(sn.0.clone(), s);
                }
            }
            LO_SYS_DUE_SIM_TIME => {
                if let Some(v) = parse_f64_term(&q.o) {
                    due_sim.insert(sn.0.clone(), v);
                }
            }
            LO_SYS_DUE_TICK => {
                if let Some(v) = parse_u64_term(&q.o) {
                    due_tick.insert(sn.0.clone(), v);
                }
            }
            LO_SYS_PRIORITY => {
                if let Term::Literal(l) = &q.o {
                    if let Ok(v) = l.lexical.parse::<i32>() {
                        prio.insert(sn.0.clone(), v);
                    }
                }
            }
            LO_SYS_CANCELLED => {
                if let Term::Literal(l) = &q.o {
                    cancelled.insert(sn.0.clone(), l.lexical == "true");
                }
            }
            LO_SYS_EVENT_PAYLOAD_JSON => {
                if let Some(s) = parse_str_term(&q.o) {
                    payload_raw.insert(sn.0.clone(), s);
                }
            }
            _ => {}
        }
        true
    });

    for s in typed_nodes {
        let Some(id) = ids.remove(&s) else { continue };
        let Some(raw) = payload_raw.remove(&s) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<ScheduledActionPayload>(&raw) else {
            continue;
        };
        by_subj.insert(
            id.clone(),
            UnifiedScheduledEvent {
                event_id: id,
                due_sim_time: due_sim.remove(&s),
                due_tick: due_tick.remove(&s),
                priority: prio.remove(&s).unwrap_or(0),
                payload,
                cancelled: cancelled.remove(&s).unwrap_or(false),
            },
        );
    }
    by_subj
}

pub fn scheduled_event_quads(ev: &UnifiedScheduledEvent) -> LoResult<Vec<Quad>> {
    let iri = scheduled_event_iri(&ev.event_id);
    let subj = Term::NamedNode(NamedNode::new(iri));
    let payload_json = serde_json::to_string(&ev.payload).map_err(|e| {
        lo_bad_req(
            "/schedule_events",
            "invalid_event_payload",
            e.to_string(),
            "JSON",
        )
    })?;
    let mut out = vec![
        replaces_predicate_slot_quad(subj.clone(), NamedNode::new(LO_SYS_CANCELLED)),
        Quad::triple(
            subj.clone(),
            NamedNode::new(RDF_TYPE),
            Term::NamedNode(NamedNode::new(LO_SYS_SCHEDULED_EVENT)),
        ),
        Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_EVENT_ID),
            str_lit(&ev.event_id),
        ),
        Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_PRIORITY),
            Term::Literal(Literal {
                lexical: ev.priority.to_string(),
                datatype: Some(NamedNode::new(XSD_INT)),
                lang: None,
                dir: None,
            }),
        ),
        Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_CANCELLED),
            bool_lit_plain(ev.cancelled),
        ),
        Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_EVENT_PAYLOAD_JSON),
            str_lit(&payload_json),
        ),
    ];
    if let Some(t) = ev.due_sim_time {
        out.push(Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_DUE_SIM_TIME),
            double_lit(t),
        ));
    }
    if let Some(tk) = ev.due_tick {
        out.push(Quad::triple(
            subj,
            NamedNode::new(LO_SYS_DUE_TICK),
            int_lit(tk),
        ));
    }
    Ok(out)
}

fn phase_rank(payload: &ScheduledActionPayload, policy: HybridTieBreakPolicy) -> u8 {
    match payload {
        // Cancel always executes first so cancelled arrivals never apply.
        ScheduledActionPayload::CancelScheduledEvent { .. } => 0,
        ScheduledActionPayload::AdjustScalarStock { delta, .. } => match policy {
            HybridTieBreakPolicy::ReplenishFirst => {
                if *delta >= 0.0 {
                    1
                } else {
                    2
                }
            }
            HybridTieBreakPolicy::DeductFirst => {
                if *delta < 0.0 {
                    1
                } else {
                    2
                }
            }
            _ => 1,
        },
        ScheduledActionPayload::SetProperty { .. } => 2,
        ScheduledActionPayload::InvokeActionSchema { .. } => 3,
    }
}

/// 确定性同刻决胜排序：`(priority DESC, phase_rank ASC, event_id ASC)`。
pub fn sort_due_events(events: &mut [UnifiedScheduledEvent], policy: HybridTieBreakPolicy) {
    events.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| phase_rank(&a.payload, policy).cmp(&phase_rank(&b.payload, policy)))
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
}

/// 判断同一时刻事件集合是否存在同优先级非交换 `AdjustScalarStock`（异号）或同键 `SetProperty` 碰撞。
pub fn has_ambiguous_simultaneous(events: &[UnifiedScheduledEvent]) -> bool {
    let mut active_by_stock: BTreeMap<(i32, String, String), (bool, bool)> = BTreeMap::new();
    let mut active_sets: BTreeMap<(i32, String, String), usize> = BTreeMap::new();
    for ev in events {
        if ev.cancelled {
            continue;
        }
        match &ev.payload {
            ScheduledActionPayload::AdjustScalarStock {
                entity_iri,
                property_iri,
                delta,
                ..
            } => {
                let entry = active_by_stock
                    .entry((ev.priority, entity_iri.clone(), property_iri.clone()))
                    .or_insert((false, false));
                if *delta > 0.0 {
                    entry.0 = true;
                } else if *delta < 0.0 {
                    entry.1 = true;
                }
                if entry.0 && entry.1 {
                    return true;
                }
            }
            ScheduledActionPayload::SetProperty {
                entity_iri,
                property_iri,
                ..
            } => {
                let c = active_sets
                    .entry((ev.priority, entity_iri.clone(), property_iri.clone()))
                    .or_insert(0);
                *c += 1;
                if *c >= 2 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}
