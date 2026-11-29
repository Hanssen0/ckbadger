mod catalog;
pub use catalog::{Arguments, Exposure, Operation};

macro_rules! exposure {
    (get, $handler:ident) => {
        $crate::routes::Exposure::Read($crate::routes::catalog::arguments($handler))
    };
    (post, $handler:ident, read_only $reason:literal) => {
        $crate::routes::Exposure::Read($crate::routes::catalog::arguments($handler))
    };
    ($method:ident, $handler:ident, large_read $reason:literal) => {
        $crate::routes::Exposure::LargeRead($crate::routes::catalog::arguments($handler))
    };
    (get, $handler:ident, legacy $name:literal) => {
        $crate::routes::Exposure::Legacy($name, $crate::routes::catalog::arguments($handler))
    };
    (get, $handler:ident, legacy_projection $name:literal) => {
        $crate::routes::Exposure::LegacyProjection(
            $name,
            $crate::routes::catalog::arguments($handler),
        )
    };
    ($method:ident, $handler:ident, calculation $description:literal) => {
        $crate::routes::Exposure::Calculation(
            $description,
            $crate::routes::catalog::arguments($handler),
        )
    };
    ($method:ident, $handler:ident, rest_only $reason:literal) => {
        $crate::routes::Exposure::RestOnly($reason)
    };
}

/// GET routes are read-only MCP tools by default. Routes with side effects
/// declare them explicitly; REST-only routes are not exported.
macro_rules! rest_routes {
    ($($method:ident $path:literal => $handler:ident $(; $policy:ident $detail:literal)?,)+) => {
        pub fn routes() -> axum::Router<std::sync::Arc<$crate::AppState>> {
            axum::Router::new()
                $(.route($path, axum::routing::$method($handler)))+
        }

        pub(super) fn operations(out: &mut Vec<$crate::routes::Operation>) {
            $(out.push($crate::routes::Operation {
                method: stringify!($method),
                path: $path,
                handler: stringify!($handler),
                module: module_path!(),
                policy: $crate::routes::exposure!($method, $handler $(, $policy $detail)?),
            });)+
        }
    };
}
use {exposure, rest_routes};

pub(crate) mod activities;
pub(crate) mod address_pool;
pub(crate) mod address_presence;
pub mod assets;
mod blocks;
pub(crate) mod cells;
mod dao;
mod fiber;
mod forks;
mod graph;
pub(crate) mod hardforks;
mod identities;
mod mempool;
mod network;
mod proposal_window;
mod scripts;
mod search;
mod spore;
pub(crate) mod statistics;
mod tokens;
mod transactions;
pub(crate) mod tx_lookup;
/// Public so the verifier's own wire types can be kept in step with the
/// endpoint's, and so the export's shape is part of the crate's API surface.
pub mod verify;

use axum::Router;
use std::sync::Arc;

use crate::AppState;

// One module list feeds both the HTTP router and the operation catalog.
macro_rules! route_modules {
    ($($module:ident),+ $(,)?) => {
        pub fn api_routes() -> Router<Arc<AppState>> {
            Router::new()$(.merge($module::routes()))+
        }

        pub fn operations() -> Vec<Operation> {
            let mut out = Vec::new();
            $($module::operations(&mut out);)+
            out
        }
    };
}

route_modules!(
    activities,
    assets,
    identities,
    blocks,
    transactions,
    cells,
    statistics,
    graph,
    hardforks,
    search,
    tokens,
    dao,
    fiber,
    spore,
    mempool,
    network,
    scripts,
    forks,
    verify,
);
