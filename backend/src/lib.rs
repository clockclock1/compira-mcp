mod ai;
pub mod api;
mod auth;
mod config;
pub mod db;
mod fetcher;
mod git;
mod indexer;
pub mod mcp;
pub mod parser;
mod state;
pub mod storage;
pub mod tasks;
mod tools_exec;

pub use auth::hash_password;
pub use config::Config;
pub use db::{generate_api_key, Database, SyncTask};
pub use mcp::create_mcp_service;
pub use state::{AppState, AuthUser};
pub use tasks::TaskManager;
pub use tools_exec::{execute_tool, list_tool_names, tool_schemas};

pub fn test_only_connection(db: &Database) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    db.test_connection()
}
