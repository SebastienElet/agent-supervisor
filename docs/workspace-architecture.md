# Cargo workspace architecture

The root `agent-supervisor` package composes the CLI, operator console,
runtime and adapters. It depends on the domain, planning and store libraries.

The domain library owns validated identifiers and timestamps, normalized
adapter results and entities, event identities, degraded observation scopes, and the Herdr and scheduling
value types referenced by those contracts. Its only runtime dependency is
Serde. The root package re-exports existing types from `state`, `herdr` and
`plan` to preserve their import paths.

Herdr snapshot collection and transport, and GitHub and Linear metadata extraction
stay in the application.

The `agent-supervisor-planning` library owns queue ordering, readiness, eligibility,
capacity, wake-up gating and budget calculations. It depends on the domain
library and Serde. Planning receives resolved policy, observations and time
explicitly. Resolved profile values pass through the planner as opaque payloads.
The application provides a view of the relevant policy and persisted state,
records inspection inputs, and translates planning errors into run errors.
Configuration resolution and quota probes remain application responsibilities.

The `agent-supervisor-store` library owns filesystem paths, run locks, atomic
state and handled-record writes, claim leases and decision recovery. It also
owns durable planning, execution, cleanup and incident records and their
validation. It depends on domain, planning, Serde and Serde JSON. The
application supplies external trace probes and retains execution, cleanup,
incident collection and publication. Existing application imports continue
to resolve through re-exports.

Further extractions can establish separate crates for routing policy, external
source adapters (including Herdr), runtime orchestration and
operator interfaces. Each should depend on domain contracts
where needed. The domain crate must remain independent of those components,
and orchestration should compose them at the application boundary.
