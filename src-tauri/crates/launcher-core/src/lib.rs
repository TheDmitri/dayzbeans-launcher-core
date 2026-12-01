//! Ports of the Electron main-process logic into plain Rust.
//!
//! Nothing here links against Tauri, webkit or a GUI: every module is testable
//! headless (`cargo test -p launcher-core`). The `src-tauri` app crate wraps
//! these in `#[tauri::command]`s that mirror the Electron IPC channels.

pub mod a2s;
pub mod a2s_client;
pub mod dayz;
pub mod deepsleep;
pub mod discord_presence;
pub mod dzsa;
pub mod identity;
pub mod limits;
pub mod linux_install;
pub mod localservers;
pub mod mods;
pub mod pe_version;
pub mod platform;
pub mod process;
pub mod protocol;
pub mod reminders;
pub mod snapshot;
pub mod store;
pub mod tracker;
pub mod updater;
pub mod vdf;
pub mod workshop;
pub mod external_url;
