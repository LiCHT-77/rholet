use crate::graph;
use crate::rust;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

const FAN_OUT: usize = 14;
const PROPAGATION_COST: f64 = 0.21;

pub struct Measured {
    fan_out: BTreeMap<String, usize>,
    cycles: BTreeSet<BTreeSet<String>>,
    propagation_cost: f64,
}

impl Measured {
    pub fn new(crates: &[rust::Crate], plugins: &graph::Edges) -> Self {
        let mut edges = plugins.clone();
        for member in crates {
            edges.extend(member.imports.clone());
        }
        let fan_out = edges
            .iter()
            .map(|(module, to)| (module.clone(), to.len()))
            .collect();
        for member in crates {
            let modules = member.imports.keys();
            let all = modules.chain(&member.dependencies).cloned().collect();
            edges.insert(member.name.clone(), all);
        }
        let shipped = crates.iter().filter(|member| member.shipped);
        let shipped = shipped
            .flat_map(|member| member.imports.keys().cloned())
            .collect();
        Self {
            fan_out,
            cycles: graph::cycles(&edges),
            propagation_cost: graph::propagation_cost(&edges, &shipped),
        }
    }

    pub fn violations(&self) -> Vec<String> {
        let over = self.fan_out.iter().filter(|(_, count)| **count > FAN_OUT);
        let mut found: Vec<_> = over
            .map(|(module, count)| format!("{module}: fan-out {count} exceeds {FAN_OUT}"))
            .collect();
        for cycle in &self.cycles {
            let modules: Vec<_> = cycle.iter().map(String::as_str).collect();
            found.push(format!("dependency cycle: {}", modules.join(", ")));
        }
        if self.propagation_cost > PROPAGATION_COST {
            let cost = self.propagation_cost;
            found.push(format!("propagation cost {cost:.4} exceeds {PROPAGATION_COST}"));
        }
        found
    }
}

impl fmt::Display for Measured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fan_out = self.fan_out.values().max().unwrap_or(&0);
        let cost = self.propagation_cost;
        write!(
            f,
            "{} modules, highest fan-out {fan_out}, propagation cost {cost:.4}",
            self.fan_out.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{FAN_OUT, Measured, PROPAGATION_COST};
    use crate::rust;
    use std::collections::BTreeMap;

    fn measured(fan_out: usize, cycle: &[&str], propagation_cost: f64) -> Measured {
        let cycle: Vec<_> = cycle.iter().map(|module| (*module).to_owned()).collect();
        Measured {
            fan_out: BTreeMap::from([("m".to_owned(), fan_out)]),
            cycles: cycle
                .chunks(2)
                .map(|cycle| cycle.iter().cloned().collect())
                .collect(),
            propagation_cost,
        }
    }

    #[test]
    fn modules_at_the_limits_pass() {
        assert_eq!(measured(FAN_OUT, &[], PROPAGATION_COST).violations(), [""; 0]);
    }

    #[test]
    fn everything_above_a_limit_is_reported() {
        let expected = [
            format!("m: fan-out 99 exceeds {FAN_OUT}"),
            "dependency cycle: a, b".to_owned(),
            format!("propagation cost 0.9900 exceeds {PROPAGATION_COST}"),
        ];
        assert_eq!(measured(99, &["a", "b"], 0.99).violations(), expected);
    }

    #[test]
    fn importing_a_crate_reaches_all_its_modules() {
        let member = |name: &str, dependencies: &[&str], modules: &[(&str, &[&str])]| {
            let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
            rust::Crate {
                name: name.to_owned(),
                shipped: true,
                dependencies: owned(dependencies),
                imports: modules
                    .iter()
                    .map(|(from, to)| ((*from).to_owned(), owned(to)))
                    .collect(),
            }
        };
        let crates = [
            member("app", &["base"], &[("app/a", &["base", "app/b"]), ("app/b", &[])]),
            member("base", &[], &[("base/c", &[]), ("base/d", &[])]),
        ];
        let measured = Measured::new(&crates, &BTreeMap::new());
        assert_eq!(measured.fan_out["app/a"], 2);
        assert_eq!(measured.propagation_cost, 7.0 / 16.0);
    }
}
