//! The type system of distri: plain data, serde, and schema derives. No runtime, no provider SDK, no web framework.
pub mod tool_result_store;
pub mod blueprint;
pub mod wire;
pub mod channels;
pub mod agent_contract;
pub mod coding_tools;
pub mod workflow_ops;
pub mod client_config;
pub mod workflow_triggers;
pub mod agent_ref;
pub mod http_request;
pub mod resolve;
pub mod mock_tool;
pub mod thinking;
pub mod tenant_context;
pub mod browser;
pub mod dynamic_tool;
pub mod filesystem;
pub mod errors;
pub mod core;
pub mod decision;
pub mod a2a_converters;
pub use core::*;
pub use errors::*;
pub use filesystem::*;
pub mod models;
pub use models::*;
pub mod agent;
pub use agent::*;
pub mod a2a {
    pub use distri_a2a::*;
}
pub mod auth;
pub use auth::*;
pub mod mcp;
pub use mcp::*;
pub mod connections;
