use std::collections::{BTreeMap, BTreeSet};

/// The nodes that each node depends on.
pub type Edges = BTreeMap<String, BTreeSet<String>>;

/// Groups of nodes that all reach each other.
pub fn cycles(edges: &Edges) -> BTreeSet<BTreeSet<String>> {
    let reach: BTreeMap<_, _> = edges
        .keys()
        .map(|node| (node.as_str(), reach(edges, node)))
        .collect();
    reach
        .iter()
        .map(|(node, reached)| {
            let mutual = reached.iter().filter(|other| reach[*other].contains(node));
            mutual.map(|other| (*other).to_owned()).collect::<BTreeSet<_>>()
        })
        .filter(|cycle| cycle.len() > 1)
        .collect()
}

/// The share of `nodes` that one of them reaches on average, itself included.
pub fn propagation_cost(edges: &Edges, nodes: &BTreeSet<String>) -> f64 {
    let reached = |node: &String| {
        reach(edges, node)
            .into_iter()
            .filter(|other| nodes.contains(*other))
            .count()
    };
    let total: usize = nodes.iter().map(reached).sum();
    total as f64 / nodes.len().pow(2).max(1) as f64
}

fn reach<'a>(edges: &'a Edges, from: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::from([from]);
    let mut pending = vec![from];
    while let Some(node) = pending.pop() {
        for next in &edges[node] {
            if seen.insert(next) {
                pending.push(next);
            }
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::{Edges, cycles, propagation_cost};
    use std::collections::BTreeSet;

    fn graph(edges: &[(&str, &[&str])]) -> Edges {
        let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        edges
            .iter()
            .map(|(from, to)| ((*from).to_owned(), owned(to)))
            .collect()
    }

    #[test]
    fn a_chain_has_no_cycle_and_reaches_forward_only() {
        let graph = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &[])]);
        assert!(cycles(&graph).is_empty());
        assert_eq!(
            propagation_cost(&graph, &graph.keys().cloned().collect()),
            6.0 / 9.0
        );
    }

    #[test]
    fn only_the_given_nodes_count_but_the_others_pass_on() {
        let graph = graph(&[("a", &["crate"]), ("crate", &["b"]), ("b", &[])]);
        let nodes = ["a", "b"].map(str::to_owned).into();
        assert_eq!(propagation_cost(&graph, &nodes), 3.0 / 4.0);
    }

    #[test]
    fn nodes_that_reach_each_other_form_one_cycle() {
        let graph = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &["a", "d"]), ("d", &[])]);
        let cycle = ["a", "b", "c"].map(str::to_owned).into();
        assert_eq!(cycles(&graph), BTreeSet::from([cycle]));
    }
}
