//! Mimir's memory boundary.
//!
//! Hindsight is the memory: it stores facts, extracts and consolidates
//! observations, and answers `recall` / `reflect` / `mental-model` queries.
//! This crate is the only place in Mimir that knows that: everything else
//! depends on the small [`Memory`] trait and on the document/tag conventions
//! in [`conventions`], so the backend stays swappable and its wire types never
//! leak into the agency layer.
//!
//! Three implementations ship here:
//!
//! * [`HindsightMemory`] — the real HTTP adapter (Hindsight 1.2 REST API).
//! * [`FakeMemory`] — an in-memory double for deterministic tests.
//!
//! The conventions module carries the two rules that keep a shared bank
//! clean: every retained document has a stable `mimir:<source>:<stable-id>`
//! identity so re-syncs replace instead of duplicating, and every tag is
//! namespaced (`src:`, `dom:`, `kind:`, `ent:`, `outcome:`, `rule:`).

#![deny(unsafe_code)]

pub mod admin;
pub mod conventions;
pub mod fake;
pub mod hindsight;
pub mod memory;
pub mod types;

pub use admin::{HindsightAdmin, WebhookRegistration};
pub use fake::FakeMemory;
pub use hindsight::{HindsightConfig, HindsightMemory};
pub use memory::Memory;
pub use types::{
    Budget, Evidence, FactType, MemoryError, MentalModel, RecallQuery, ReflectQuery, Reflection,
    RetainDoc, RetainItem, RetainReceipt, TagMatch,
};
