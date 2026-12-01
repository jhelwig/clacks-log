//! Durable relational storage for one local account workspace.

pub mod directory;
pub mod discovery;
pub mod enrollment;
pub mod error;
pub mod identity;
pub mod logbooks;
pub mod operating;
pub mod protected;
pub mod read;
pub mod retention;
pub mod save;
pub mod settings;
pub mod store;
pub mod synchronization;
pub mod transfer;

mod local_state;
mod metadata;
mod migration;
mod payload;
mod rows;

#[cfg(test)]
#[path = "../tests/incoming.rs"]
mod incoming;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub mod ws_suite;
