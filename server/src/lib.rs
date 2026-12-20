//! A login helper for GWShell. It lets the computers of one person find each
//! other after a WeChat sign-in. It never decides who may join a group: the
//! computers check each other end to end, so this server can refuse service
//! and nothing worse.

pub mod config;
mod limit;
mod pages;
pub mod store;
pub mod util;
mod web;
mod wechat;

pub use config::Config;
pub use web::{router, App};
