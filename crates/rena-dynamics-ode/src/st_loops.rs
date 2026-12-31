use crate::st_derive::{max_delay, DerivedInfluenceEdge, DerivedLoop, DerivedLoopKind};
use rena_world_spi::Polarity;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_TARJAN_CYCLE_LEN: usize = 12;
pub const MAX_TARJAN_CYCLES: usize = 256;

struct TarjanState<'a> {
    index: usize,
    indices: Vec<Option<usize>>,
    lowlink: Vec<usize>,
    on_stack: Vec<bool>,
    stack: Vec<usize>,
    sccs: Vec<Vec<usize>>,
    adj: &'a [Vec<(usize, usize)>],
}

fn strongconnect(v: usize, st: &mut TarjanState<'_>) {
    st.indices[v] = Some(st.index);
    st.lowlink[v] = st.index;
    st.index += 1;
    st.stack.push(v);
    st.on_stack[v] = true;
    for &(w, _) in &st.adj[v] {
        if st.indices[w].is_none() {
            strongconnect(w, st);
            st.lowlink[v] = st.lowlink[v].min(st.lowlink[w]);
        } else if st.on_stack[w] {
            st.lowlink[v] = st.lowlink[v].min(st.indices[w].unwrap());
        }
    }
    if Some(st.lowlink[v]) == st.indices[v] {
        let mut comp = Vec::new();
        while let Some(w) = st.stack.pop() {
            st.on_stack[w] = false;
            comp.push(w);
            if w == v {
                break;
            }
        }
        comp.sort_unstable();
        st.sccs.push(comp);
    }
}

struct CycleSearch<'a> {
    adj: &'a [Vec<(usize, usize)>],
    edges: &'a [DerivedInfluenceEdge],
    nodes: &'a [String],
    seen_cycles: BTreeSet<Vec<usize>>,
    loops: Vec<DerivedLoop>,
    truncated: bool,
}

impl<'a> CycleSearch<'a> {
    fn dfs(
        &mut self,
        start: usize,
        cur: usize,
        comp_set: &BTreeSet<usize>,
        path_nodes: &mut Vec<usize>,
        path_edges: &mut Vec<usize>,
        visited: &mut BTreeSet<usize>,
    ) {
        if self.loops.len() >= MAX_TARJAN_CYCLES {
            self.truncated = true;
            return;
        }
        for &(next, edge_idx) in &self.adj[cur] {
            if !comp_set.contains(&next) {
                continue;
            }
            if next == start {
                path_edges.push(edge_idx);
                let mut norm = path_edges.clone();
                if let Some((min_pos, _)) = path_nodes.iter().enumerate().min_by_key(|&(_, v)| v) {
                    norm.rotate_left(min_pos);
                }
                if self.seen_cycles.insert(norm) {
                    let members: Vec<String> =
                        path_nodes.iter().map(|&i| self.nodes[i].clone()).collect();
                    let mut edge_iris = Vec::with_capacity(path_edges.len());
                    let (mut neg_count, mut any_nm, mut any_delay, mut dom_delay) =
                        (0usize, false, false, None);
                    for &ei in path_edges.iter() {
                        let e = &self.edges[ei];
                        edge_iris.push(e.edge_iri.clone());
                        neg_count += usize::from(e.polarity == Polarity::Neg);
                        any_nm |= e.non_monotonic;
                        any_delay |= e.has_delay;
                        dom_delay = max_delay(dom_delay, e.delay_magnitude);
                    }
                    let kind = if any_nm {
                        DerivedLoopKind::Mixed
                    } else if neg_count % 2 == 1 {
                        DerivedLoopKind::Balancing
                    } else {
                        DerivedLoopKind::Reinforcing
                    };
                    self.loops.push(DerivedLoop {
                        loop_iri: String::new(),
                        kind,
                        members,
                        edge_iris,
                        has_delay: any_delay,
                        dominant_delay: dom_delay,
                    });
                }
                path_edges.pop();
                continue;
            }
            if next < start || visited.contains(&next) {
                continue;
            }
            if path_nodes.len() >= MAX_TARJAN_CYCLE_LEN {
                self.truncated = true;
                continue;
            }
            visited.insert(next);
            path_nodes.push(next);
            path_edges.push(edge_idx);
            self.dfs(start, next, comp_set, path_nodes, path_edges, visited);
            path_edges.pop();
            path_nodes.pop();
            visited.remove(&next);
        }
    }
}

/// Finds bounded simple feedback loops per Tarjan SCC using deterministic BTree iteration.
pub(crate) fn find_bounded_tarjan_loops(
    edges: &[DerivedInfluenceEdge],
) -> (Vec<DerivedLoop>, bool) {
    let mut nodes_set = BTreeSet::new();
    for e in edges {
        nodes_set.insert(e.from.clone());
        nodes_set.insert(e.to.clone());
    }
    let nodes: Vec<String> = nodes_set.into_iter().collect();
    let idx_map: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let n = nodes.len();
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (ei, e) in edges.iter().enumerate() {
        adj[idx_map[e.from.as_str()]].push((idx_map[e.to.as_str()], ei));
    }

    let mut ts = TarjanState {
        index: 0,
        indices: vec![None; n],
        lowlink: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        sccs: Vec::new(),
        adj: &adj,
    };
    for v in 0..n {
        if ts.indices[v].is_none() {
            strongconnect(v, &mut ts);
        }
    }

    let mut search = CycleSearch {
        adj: &adj,
        edges,
        nodes: &nodes,
        seen_cycles: BTreeSet::new(),
        loops: Vec::new(),
        truncated: false,
    };
    for comp in ts.sccs {
        let comp_set: BTreeSet<usize> = comp.iter().copied().collect();
        for &start in &comp {
            if search.loops.len() >= MAX_TARJAN_CYCLES {
                search.truncated = true;
                break;
            }
            let mut path_nodes = vec![start];
            let mut path_edges = Vec::new();
            let mut visited = BTreeSet::from([start]);
            search.dfs(
                start,
                start,
                &comp_set,
                &mut path_nodes,
                &mut path_edges,
                &mut visited,
            );
        }
    }

    for (idx, lp) in search.loops.iter_mut().enumerate() {
        lp.loop_iri = format!("urn:rena:st:loop:{idx}");
    }
    (search.loops, search.truncated)
}
