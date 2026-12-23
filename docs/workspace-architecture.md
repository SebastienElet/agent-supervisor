# Cargo workspace architecture

The root `agent-supervisor` package composes the CLI, operator console,
runtime, adapters and persistence. It depends on the domain and planning libraries.

The domain library owns validated identifiers and timestamps, normalized
adapter results and entities, event identities, and the Herdr and scheduling
value types referenced by those contracts. Its only runtime dependency is
Serde. The root package re-exports existing types from `state`, `herdr` and
`plan` to preserve their import paths.

Herdr snapshot collection and transport, GitHub and Linear metadata extraction,
and filesystem persistence stay in the application.

The `agent-supervisor-planning` library owns queue ordering, readiness, eligibility,
capacity, wake-up gating and budget calculations. It depends on the domain
library and Serde. Planning receives resolved policy, observations and time
explicitly. Resolved profile values pass through the planner as opaque payloads.
The application provides a view of the relevant policy and persisted state,
records inspection inputs, and translates planning errors into run errors.
Configuration resolution, execution and incident records, quota probes and
state I/O remain application responsibilities.

Further extractions can establish separate crates for routing policy, external
source adapters (including Herdr), persistence, runtime orchestration and
operator interfaces. Each should depend on domain contracts
where needed. The domain crate must remain independent of those components,
and orchestration should compose them at the application boundary.
