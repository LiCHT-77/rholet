use std::collections::{BTreeMap, BTreeSet};

const COMPLEXITY: usize = 15;
const FAN_OUT: usize = 15;
const PROPAGATION_COST: f64 = 0.15;

pub struct Measured {
    pub complexity: BTreeMap<String, usize>,
    pub fan_out: BTreeMap<String, usize>,
    pub cycles: BTreeSet<BTreeSet<String>>,
    pub propagation_cost: f64,
}

impl Measured {
    pub fn violations(&self) -> Vec<String> {
        let mut found = exceeding("complexity", &self.complexity, COMPLEXITY);
        found.extend(exceeding("fan-out", &self.fan_out, FAN_OUT));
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

fn exceeding(metric: &str, values: &BTreeMap<String, usize>, limit: usize) -> Vec<String> {
    values
        .iter()
        .filter(|(_, value)| **value > limit)
        .map(|(name, value)| format!("{name}: {metric} {value} exceeds {limit}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured(value: usize, cycles: &[&[&str]], propagation_cost: f64) -> Measured {
        let cycle = |modules: &&[&str]| modules.iter().map(|m| (*m).to_owned()).collect();
        Measured {
            complexity: BTreeMap::from([("f".to_owned(), value)]),
            fan_out: BTreeMap::from([("m".to_owned(), value)]),
            cycles: cycles.iter().map(cycle).collect(),
            propagation_cost,
        }
    }

    #[test]
    fn code_at_the_limits_passes() {
        assert_eq!(measured(15, &[], 0.15).violations(), [""; 0]);
    }

    #[test]
    fn everything_above_a_limit_is_reported() {
        let expected = [
            "f: complexity 16 exceeds 15",
            "m: fan-out 16 exceeds 15",
            "dependency cycle: a, b",
            "propagation cost 0.1501 exceeds 0.15",
        ];
        assert_eq!(measured(16, &[&["a", "b"]], 0.1501).violations(), expected);
    }
}
