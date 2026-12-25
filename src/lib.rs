// The cluster needs Linux. Elsewhere its shared types compile but go unused.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

pub mod assets;
pub mod cli;
#[cfg(target_os = "linux")]
pub mod cluster_cmd;
pub mod config;
mod db;
#[cfg(target_os = "linux")]
pub mod doctor;
pub mod mailbox;
pub mod output;
pub mod runner;
pub mod sandbox;
pub mod scheduler;
pub mod suggest;
#[cfg(target_os = "linux")]
mod terminal;
pub mod trust;
#[cfg(target_os = "linux")]
mod usage;
#[cfg(target_os = "linux")]
pub mod worker;
#[cfg(target_os = "linux")]
pub mod worker_cmd;
