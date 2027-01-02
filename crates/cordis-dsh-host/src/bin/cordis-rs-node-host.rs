//! Rust-owned JavaScript Host with Deno's official Node-API export contract.

#[path = "support/node_host.rs"]
mod node_host_support;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    node_host_support::run().await
}
