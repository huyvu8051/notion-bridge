//! Keeps a CalDAV calendar and a Notion database saying the same thing.
//!
//! The modules live behind a library target rather than inside the binary so
//! that the integration tests can reach them: a `tests/` binary links the
//! crate's lib, and `src/main.rs` alone exposes nothing to link against. The
//! binary is now a thin `main` over this.

pub mod bridge;
pub mod caldav;
pub mod caldav_admin;
pub mod google;
pub mod link;
pub mod mapping;
pub mod metrics;
pub mod notion;
pub mod ports;
pub mod store;
pub mod sync;
pub mod synclog;
pub mod telemetry;
pub mod types;
