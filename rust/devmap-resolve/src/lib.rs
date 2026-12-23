pub mod builtins;
pub mod importpath;
pub mod interned;
pub mod lsp;
pub mod model;
pub mod resolver;
pub mod scip;

pub use interned::*;
pub use model::*;
pub use resolver::Resolver;

/// Environment variable gating experimental impact receiver inference,
/// ranked namesake promotion, and extended walk depth ceiling.
pub const EXP_IMPACT_RESOLVER_ENV: &str = "DEVMAP_EXP_IMPACT_RESOLVER";

/// Returns whether `DEVMAP_EXP_IMPACT_RESOLVER=1` is enabled in the process
/// environment.
pub fn exp_impact_resolver_enabled() -> bool {
    std::env::var(EXP_IMPACT_RESOLVER_ENV).is_ok_and(|value| value == "1")
}
