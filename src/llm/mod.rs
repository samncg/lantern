//! llama-server process management and the chat client.

pub mod client;
pub mod manager;
#[cfg(test)]
pub mod mock;
pub mod process;

pub use client::LlmClient;
pub use manager::{Manager, Work};
pub use process::ServerSupervisor;
