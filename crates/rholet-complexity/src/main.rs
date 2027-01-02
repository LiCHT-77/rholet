//! Checks the dependencies that modules declare. `ARCHITECTURE.md` defines the rules and the metrics.

mod check;
mod graph;
mod limits;
mod rust;
mod sources;
mod typescript;

fn main() -> anyhow::Result<()> {
    check::run()
}
