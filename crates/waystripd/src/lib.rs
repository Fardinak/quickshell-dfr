//! `waystripd`: the root service that switches the Touch Bar between the
//! firmware keys and display mode and hands the display to the session.
//! See `docs/architecture.md`.

pub mod daemon;
pub mod devices;
pub mod fnkey;
pub mod kernel;
pub mod logind;
pub mod machine;
pub mod notify;
pub mod uevent;

pub use daemon::{run, Config, Platform};
