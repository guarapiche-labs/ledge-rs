//! The ledge HTTP service. See `docs/design/0002-service.md`.
//!
//! Stateless: every request is served from object storage through
//! `ledge-rs-core`, so replicas are interchangeable.

#![forbid(unsafe_code)]

pub mod access;
pub mod api;
pub mod audit;
pub mod compaction;
pub mod direct_reads;
pub mod error;
pub mod identity;
pub mod integrity;
pub mod limits;
pub mod observability;
pub mod oidc;
pub mod openapi;
pub mod principals;
pub mod routing;
pub mod ui;

pub use api::{
    AppState, router, router_with_audit, router_with_compaction, router_with_direct_reads,
    router_with_limits, router_with_routing,
};
pub use ledge_rs_core::Catalog;
