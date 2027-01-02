use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Baseline {
    pub limits: Limits,
    /// Functions that may exceed the limit for good, with the reason.
    pub exempt: BTreeMap<String, String>,
    /// What exceeds a limit today. Entries may only shrink.
    pub complexity: BTreeMap<String, usize>,
    pub fan_out: BTreeMap<String, usize>,
    pub cycles: BTreeSet<BTreeSet<String>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub complexity: usize,
    pub fan_out: usize,
    pub propagation_cost: f64,
}

pub struct Measured {
    pub complexity: BTreeMap<String, usize>,
    pub fan_out: BTreeMap<String, usize>,
    pub cycles: BTreeSet<BTreeSet<String>>,
    pub propagation_cost: f64,
}

impl Baseline {
    pub fn regressions(&self, measured: &Measured) -> Vec<String> {
        let Limits {
            complexity,
            fan_out,
            propagation_cost,
        } = self.limits;
        let functions = measured
            .complexity
            .iter()
            .filter(|(name, _)| !self.exempt.contains_key(*name));
        let mut found = exceeding("complexity", functions, &self.complexity, complexity);
        found.extend(exceeding(
            "fan-out",
            measured.fan_out.iter(),
            &self.fan_out,
            fan_out,
        ));
        let known = |cycle: &BTreeSet<String>| self.cycles.iter().any(|old| cycle.is_subset(old));
        for cycle in measured.cycles.iter().filter(|cycle| !known(cycle)) {
            let modules: Vec<_> = cycle.iter().map(String::as_str).collect();
            found.push(format!("new or larger dependency cycle: {}", modules.join(", ")));
        }
        if measured.propagation_cost > propagation_cost {
            let cost = measured.propagation_cost;
            found.push(format!("propagation cost {cost:.4} exceeds {propagation_cost}"));
        }
        found
    }

    pub fn tightened(&self, measured: &Measured) -> Self {
        let over = |values: &BTreeMap<String, usize>, limit| -> BTreeMap<String, usize> {
            values
                .iter()
                .filter(|(_, value)| **value > limit)
                .map(|(k, v)| (k.clone(), *v))
                .collect()
        };
        let mut complexity = over(&measured.complexity, self.limits.complexity);
        let mut exempt = self.exempt.clone();
        exempt.retain(|name, _| complexity.remove(name).is_some());
        Self {
            limits: self.limits.clone(),
            exempt,
            complexity,
            fan_out: over(&measured.fan_out, self.limits.fan_out),
            cycles: measured.cycles.clone(),
        }
    }
}

fn exceeding<'a>(
    metric: &str,
    values: impl Iterator<Item = (&'a String, &'a usize)>,
    recorded: &BTreeMap<String, usize>,
    limit: usize,
) -> Vec<String> {
    let allowed = |name: &str| recorded.get(name).copied().unwrap_or(0).max(limit);
    values
        .filter(|(name, value)| **value > allowed(name))
        .map(|(name, value)| format!("{name}: {metric} {value} exceeds {}", allowed(name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cycle(modules: &[&str]) -> BTreeSet<String> {
        modules.iter().map(|m| (*m).to_owned()).collect()
    }

    fn values(values: &[(&str, usize)]) -> BTreeMap<String, usize> {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect()
    }

    fn baseline() -> Baseline {
        Baseline {
            limits: Limits {
                complexity: 15,
                fan_out: 15,
                propagation_cost: 0.2,
            },
            exempt: BTreeMap::from([("flat".to_owned(), "one arm per variant".to_owned())]),
            complexity: values(&[("old", 30)]),
            fan_out: values(&[("hub", 19)]),
            cycles: BTreeSet::from([cycle(&["a", "b", "c"])]),
        }
    }

    fn measured() -> Measured {
        Measured {
            complexity: values(&[("flat", 28), ("old", 30), ("small", 15)]),
            fan_out: values(&[("hub", 19), ("leaf", 0)]),
            cycles: BTreeSet::from([cycle(&["a", "b", "c"])]),
            propagation_cost: 0.2,
        }
    }

    #[test]
    fn what_was_recorded_passes() {
        assert_eq!(baseline().regressions(&measured()), [""; 0]);
    }

    #[test]
    fn anything_worse_is_reported() {
        let worse = Measured {
            complexity: values(&[("flat", 99), ("old", 31), ("new", 16)]),
            fan_out: values(&[("hub", 20), ("other", 16)]),
            cycles: BTreeSet::from([cycle(&["a", "b", "d"])]),
            propagation_cost: 0.21,
        };
        let expected = [
            "new: complexity 16 exceeds 15",
            "old: complexity 31 exceeds 30",
            "hub: fan-out 20 exceeds 19",
            "other: fan-out 16 exceeds 15",
            "new or larger dependency cycle: a, b, d",
            "propagation cost 0.2100 exceeds 0.2",
        ];
        assert_eq!(baseline().regressions(&worse), expected);
    }

    #[test]
    fn tightening_keeps_only_what_is_still_needed() {
        let better = Measured {
            complexity: values(&[("flat", 10), ("old", 20)]),
            fan_out: values(&[("hub", 15)]),
            cycles: BTreeSet::from([cycle(&["a", "b"])]),
            propagation_cost: 0.1,
        };
        assert_eq!(baseline().regressions(&better), [""; 0]);
        let tightened = baseline().tightened(&better);
        assert!(tightened.exempt.is_empty());
        assert_eq!(tightened.complexity, values(&[("old", 20)]));
        assert!(tightened.fan_out.is_empty());
        assert_eq!(tightened.cycles, BTreeSet::from([cycle(&["a", "b"])]));
    }
}
