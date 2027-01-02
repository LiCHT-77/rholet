use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub struct Graph(BTreeMap<String, BTreeSet<String>>);

impl Graph {
    pub fn add_module(&mut self, module: &str) {
        self.0.entry(module.to_owned()).or_default();
    }

    pub fn add_dependency(&mut self, from: &str, to: &str) {
        self.add_module(to);
        let dependencies = self.0.entry(from.to_owned()).or_default();
        if from != to {
            dependencies.insert(to.to_owned());
        }
    }

    pub fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    #[cfg(test)]
    pub fn dependencies(&self, module: &str) -> impl Iterator<Item = &str> {
        self.0[module].iter().map(String::as_str)
    }

    pub fn fan_out(&self) -> impl Iterator<Item = (&str, usize)> {
        self.0.iter().map(|(module, to)| (module.as_str(), to.len()))
    }

    pub fn propagation_cost(&self) -> f64 {
        let reached: usize = self.0.keys().map(|module| self.reach(module).len()).sum();
        reached as f64 / self.0.len().pow(2).max(1) as f64
    }

    pub fn cycles(&self) -> BTreeSet<BTreeSet<String>> {
        let reach: BTreeMap<_, _> = self.0.keys().map(|m| (m.as_str(), self.reach(m))).collect();
        reach
            .iter()
            .map(|(module, reached)| {
                let mutual = reached.iter().filter(|other| reach[*other].contains(module));
                mutual.map(|m| (*m).to_owned()).collect::<BTreeSet<_>>()
            })
            .filter(|cycle| cycle.len() > 1)
            .collect()
    }

    fn reach<'a>(&'a self, from: &'a str) -> BTreeSet<&'a str> {
        let mut seen = BTreeSet::from([from]);
        let mut pending = vec![from];
        while let Some(module) = pending.pop() {
            for next in &self.0[module] {
                if seen.insert(next) {
                    pending.push(next);
                }
            }
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &str)]) -> Graph {
        let mut graph = Graph::default();
        for (from, to) in edges {
            graph.add_dependency(from, to);
        }
        graph
    }

    #[test]
    fn a_chain_has_no_cycle_and_reaches_forward_only() {
        let graph = graph(&[("a", "b"), ("b", "c")]);
        assert!(graph.cycles().is_empty());
        assert_eq!(graph.propagation_cost(), 6.0 / 9.0);
        assert_eq!(
            graph.fan_out().collect::<Vec<_>>(),
            [("a", 1), ("b", 1), ("c", 0)]
        );
    }

    #[test]
    fn modules_that_reach_each_other_form_one_cycle() {
        let graph = graph(&[("a", "b"), ("b", "c"), ("c", "a"), ("c", "d"), ("d", "d")]);
        let cycle = ["a", "b", "c"].map(str::to_owned).into();
        assert_eq!(graph.cycles(), BTreeSet::from([cycle]));
    }
}
