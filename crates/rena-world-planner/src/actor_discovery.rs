use crate::goals::local_name;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{ActionArgValue, ActionSchema, PrefixMap, WorldView, RDF_TYPE};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const RDFS_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const COG_HOLDER: &str = "urn:rena:cognition:holder";
const COG_CLAIM: &str = "urn:rena:cognition:Claim";
const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema#";

/// Schema-driven actor discovery & allowed-actor slot resolution built once per `WorldView`.
pub(crate) struct ActorDiscoveryContext {
    subclasses_of: BTreeMap<String, BTreeSet<String>>,
    typed_subjects: BTreeMap<String, BTreeSet<String>>,
    actor_classes: BTreeSet<String>,
    explicit_actors: BTreeSet<String>,
}

impl ActorDiscoveryContext {
    pub(crate) fn from_view(view: &dyn WorldView) -> Self {
        let mut subclasses_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut typed_subjects: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut rdf_type_pairs: Vec<(String, String)> = Vec::new();
        let mut all_classes: BTreeSet<String> = BTreeSet::new();
        let mut explicit_actors: BTreeSet<String> = BTreeSet::new();

        let mut ingest = |q: &Quad| {
            if q.p.0 == RDFS_SUBCLASS_OF {
                if let (Term::NamedNode(sub_cls), Term::NamedNode(super_cls)) = (&q.s, &q.o) {
                    subclasses_of
                        .entry(super_cls.0.clone())
                        .or_default()
                        .insert(sub_cls.0.clone());
                    all_classes.insert(super_cls.0.clone());
                    all_classes.insert(sub_cls.0.clone());
                }
            } else if q.p.0 == RDF_TYPE {
                if let (Term::NamedNode(subj), Term::NamedNode(cls)) = (&q.s, &q.o) {
                    all_classes.insert(cls.0.clone());
                    typed_subjects
                        .entry(cls.0.clone())
                        .or_default()
                        .insert(subj.0.clone());
                    rdf_type_pairs.push((subj.0.clone(), cls.0.clone()));
                }
            } else if q.p.0 == COG_HOLDER {
                if let Term::NamedNode(holder) = &q.o {
                    explicit_actors.insert(holder.0.clone());
                }
            }
        };

        for q in &view.schema_quads() {
            ingest(q);
        }
        view.visit_state_quads(&mut ingest);

        let mut actor_classes = BTreeSet::new();
        let mut queue = VecDeque::new();
        for c in &all_classes {
            if local_name(c) == "Actor" && actor_classes.insert(c.clone()) {
                queue.push_back(c.clone());
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(children) = subclasses_of.get(&cur) {
                for ch in children {
                    if actor_classes.insert(ch.clone()) {
                        queue.push_back(ch.clone());
                    }
                }
            }
        }

        for (subj, cls) in rdf_type_pairs {
            if actor_classes.contains(&cls) || local_name(&cls) == "Actor" {
                explicit_actors.insert(subj);
            }
        }

        Self {
            subclasses_of,
            typed_subjects,
            actor_classes,
            explicit_actors,
        }
    }

    pub(crate) fn is_primitive_param_type(prefixes: &PrefixMap, param_type: &str) -> bool {
        let t = param_type.trim();
        if matches!(
            t,
            "double"
                | "xsd:double"
                | "Truth4"
                | "cog:Claim"
                | "string"
                | "xsd:string"
                | "integer"
                | "xsd:integer"
                | "boolean"
                | "xsd:boolean"
        ) {
            return true;
        }
        let exp = prefixes.expand(t);
        exp.starts_with(XSD_NS) || exp == COG_CLAIM
    }

    pub(crate) fn resolve_entities_for_type(
        &self,
        view: &dyn WorldView,
        param_type: &str,
    ) -> BTreeSet<String> {
        let px = view.prefixes();
        let t = param_type.trim();
        if t == "Actor" {
            return self
                .explicit_actors
                .iter()
                .map(|iri| px.compact(iri))
                .collect();
        }

        let mut out: BTreeSet<String> = BTreeSet::new();
        for e in view.entities_of_type(t) {
            out.insert(px.compact(&e));
        }

        let target = px.expand(t);
        let mut seen_cls = BTreeSet::new();
        let mut queue = VecDeque::new();
        if seen_cls.insert(target.clone()) {
            queue.push_back(target);
        }
        if seen_cls.insert(t.to_string()) {
            queue.push_back(t.to_string());
        }
        while let Some(cls) = queue.pop_front() {
            if let Some(subjs) = self.typed_subjects.get(&cls) {
                for s in subjs {
                    out.insert(px.compact(s));
                }
            }
            if let Some(children) = self.subclasses_of.get(&cls) {
                for ch in children {
                    if seen_cls.insert(ch.clone()) {
                        queue.push_back(ch.clone());
                    }
                }
            }
        }
        out
    }

    pub(crate) fn actor_slot_names(
        &self,
        view: &dyn WorldView,
        schema: &ActionSchema,
    ) -> Vec<String> {
        let explicit: Vec<String> = schema
            .parameters
            .iter()
            .filter(|p| p.is_actor)
            .map(|p| p.name.clone())
            .collect();
        if !explicit.is_empty() {
            return explicit;
        }

        let px = view.prefixes();
        for p in &schema.parameters {
            let t = p.param_type.trim();
            if Self::is_primitive_param_type(px, t) {
                continue;
            }
            let exp_t = px.expand(t);
            let mut is_actor_param = t == "Actor"
                || local_name(t) == "Actor"
                || self.actor_classes.contains(&exp_t)
                || self.actor_classes.contains(t);
            if !is_actor_param {
                let ents = self.resolve_entities_for_type(view, t);
                is_actor_param = ents
                    .iter()
                    .any(|e| self.explicit_actors.contains(&px.expand(e)));
            }
            if is_actor_param {
                return vec![p.name.clone()];
            }
        }

        for p in &schema.parameters {
            let t = p.param_type.trim();
            if !Self::is_primitive_param_type(px, t) {
                return vec![p.name.clone()];
            }
        }

        Vec::new()
    }

    pub(crate) fn discover_actors(
        &self,
        view: &dyn WorldView,
        schemas: &[ActionSchema],
    ) -> Vec<String> {
        let px = view.prefixes();
        let mut set = BTreeSet::new();
        for schema in schemas {
            let slots = self.actor_slot_names(view, schema);
            if slots.is_empty() {
                for iri in &self.explicit_actors {
                    set.insert(px.compact(iri));
                }
            } else {
                for slot_name in slots {
                    if let Some(p) = schema.parameters.iter().find(|p| p.name == slot_name) {
                        set.extend(self.resolve_entities_for_type(view, &p.param_type));
                    }
                }
            }
        }
        set.into_iter().collect()
    }

    pub(crate) fn arg_violates_allowed_actors(
        &self,
        view: &dyn WorldView,
        schema: &ActionSchema,
        args: &BTreeMap<String, ActionArgValue>,
        allowed: &BTreeSet<String>,
    ) -> bool {
        let px = view.prefixes();
        for slot in self.actor_slot_names(view, schema) {
            if let Some(sym) = args.get(&slot).and_then(ActionArgValue::as_symbol) {
                let exp = px.expand(sym);
                if !allowed.contains(sym) && !allowed.contains(&exp) {
                    return true;
                }
            }
        }
        false
    }
}
