//! CCMEM — local, project-scoped long-term memory for Claude Code (macOS).
// Style decisions (docs/DECISIONS.md): wide argument lists / tuple row types are used for SQLite row
// mapping and job records; splitting them into extra structs would add indirection without safety gain.
#![allow(clippy::type_complexity, clippy::too_many_arguments)]

mod aggregates;
mod analytics;
mod app;
mod assets;
mod budget;
mod candidate;
mod cli;
mod collector;
mod compare;
mod config;
mod context;
#[cfg(feature = "dashboard")]
mod dashboard;
mod dataset;
mod error;
mod evaluate;
mod export;
mod fixtures;
mod hooks;
mod index;
mod jobs;
mod lock;
mod memory;
mod ops;
mod provider;
mod registry;
mod replay;
mod report;
mod retrieval;
mod scheduler;
mod schema;
mod source;
mod store;
mod util;

fn main() {
    std::process::exit(cli::run());
}
