//! Application features. Each module holds everything one feature owns, such as its
//! data and business rules, for the pages in `app` to use.

pub mod access_log;
pub mod app_files;
pub mod app_email;
pub mod app_mcp;
pub mod archive;
pub mod caddy;
pub mod databases;
pub mod deploy;
pub mod deployment;
pub mod docker;
pub mod domain;
pub mod email;
pub mod environment;
pub mod github;
pub mod inbox;
pub mod machine;
pub mod mail_server;
pub mod mcp;
pub mod monitoring;
pub mod organization;
pub mod permission;
pub mod oxploy_toml;
pub mod project;
pub mod runtime;
pub mod service;
pub mod session;
pub mod setup_code;
pub mod storage;
pub mod suppression;
pub mod telemetry;
pub mod time_zone;
pub mod update;
pub mod usage;
pub mod user;
