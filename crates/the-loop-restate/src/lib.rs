//! the-loop-restate: durable execution via Restate (phase-03 plan,
//! agent-loop-spec §7–§9). The ONLY crate allowed to depend on `restate-sdk`.
//!
//! - [`Session`] Virtual Object: `submit`, `resume`, shared `status`/`events`.
//! - [`RestateRuntime`]: the `AgentRuntime` implementation that journals every
//!   side effect (`ctx.run`), keeps per-turn `msg:{turn:06}` state keys and a
//!   small `loop_state` header, and segments long runs via a one-way `resume`
//!   self-send (never an awaited self-call — VO deadlock).
//! - [`AppState`]: providers, sandbox backend, model registry, retry policies
//!   — built once at worker startup.
//!
//! The agent loop itself is the ONE `QueryLoop::drive` from the harness crate
//! (spec §7); nothing here reimplements it.

pub mod app;
pub mod error;
pub mod judge;
pub mod orchestrate;
pub mod planner;
pub mod runtime;
pub mod session;
pub mod store;
pub mod worker;

pub use app::AppState;
pub use error::harness_to_handler;
pub use judge::Judge;
pub use planner::Planner;
pub use runtime::RestateRuntime;
pub use session::{Session, SessionImpl, restate_identity_public_key, serve};
pub use store::{StateKv, checkpoint_state, load_state};
pub use worker::{Worker, WorkerRuntime};
