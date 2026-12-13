#![forbid(unsafe_code)]

pub mod api;
pub mod checks;
/// The command-line entry point, shared by the `foremerge` and `fmg` binaries.
///
/// This is an implementation detail of those binaries, not part of the library
/// API. It is public only because both binary targets must reach it, and it
/// carries no stability promise: the CLI is free to change shape without that
/// counting as a breaking change to the library.
#[doc(hidden)]
pub mod cli;
pub mod cloud;
mod cloud_auth;
pub mod cloud_watch;
pub mod conflict;
pub mod db;
mod demo;
pub mod engine;
pub mod exclusions;
pub mod export;
mod flow;
pub mod git;
pub mod hooks;
pub mod integrations;
pub mod ledger;
pub mod mcp;
pub mod model;
pub mod protocol;
#[cfg(test)]
mod schemas;
pub mod service;
mod updates;
pub mod upgrade;
mod watch;

pub use db::Store;
pub use service::Foremerge;
