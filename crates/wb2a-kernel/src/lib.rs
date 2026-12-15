//! Async runtime kernel for WorkBuddy2API reverse proxy sidecar.

#![forbid(unsafe_code)]

pub mod auth;
pub mod billing;
pub mod checkin;
pub mod classifier;
pub mod media;
pub mod middleware;
pub mod models;
pub mod pacer;
pub mod rotator;
pub mod routes_api;
pub mod server;
pub mod storage;
pub mod stream_sink;
pub mod turing;
pub mod upstream_collect;
pub mod upstream_prep;
pub mod upstream_retry;
pub mod upstream_safe;
pub mod upstream_stream;
