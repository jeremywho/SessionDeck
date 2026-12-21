//! Pure-Rust SessionDeck daemon, Win32 session scanners, PR board, usage/upkeep services,
//! and dual-listener loopback + mobile gateway server.
//!
//! Zero UI or graphics dependencies.

pub mod atomic_file;
pub mod paths;
pub mod settings_io;
pub mod types;

// Wave 3B-1 (p3b-scanners)
pub mod agy_scanner;
pub mod claude_profiles;
pub mod codex_attribution;
pub mod codex_scanner;
pub mod file_holders;
pub mod fresh_env;
pub mod host_manager;
pub mod host_pairing;
pub mod native;
pub mod session_launcher;
pub mod session_pipeline;
pub mod session_scanner;
pub mod session_starter;
pub mod subagent_counter;

// Wave 3B-2 (p3b-services)
pub mod account_scanner;
pub mod auto_restart_ledger;
pub mod codex_updater;
pub mod cpa_usage_api;
pub mod credentials_watcher;
pub mod gh_cli;
pub mod installed_versions;
pub mod machine_load;
pub mod outside_link;
pub mod pr_attribution;
pub mod pr_board;
pub mod pr_board_service;
pub mod pr_source;
pub mod upkeep_service;
pub mod usage_api;
pub mod usage_service;
pub mod window_activator;
pub mod worktree_index;

// Wave 3B-3 (p3b-state-stores)
pub mod desktop_actions;
pub mod desktop_state;
pub mod device_store;
pub mod orphan_restore;
pub mod phone_end_store;
pub mod phone_page;
pub mod phone_read_store;
pub mod read_ledger;
pub mod session_catalog;
pub mod session_group;
pub mod session_registry;
pub mod session_row;
pub mod shutdown_freeze;

// Wave 3B-4 (p3b-gateway-cli)
pub mod attach_relay;
pub mod desktop_handlers;
pub mod gateway_server;
pub mod mini_http;
pub mod relay_tunnel;
pub mod wwwroot;

// Wave 3B-5 (p3b-integration)
pub mod daemon_backend;
pub mod gateway_process;
