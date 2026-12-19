//! MCP (Model Context Protocol) server for Thoth.
//!
//! Exposes Thoth's file-loading, SQL query, and data-inspection capabilities
//! as MCP tools over a stdio JSON-RPC transport. This enables AI assistants
//! (Claude, Copilot, Rovo, etc.) to open and query JSON/NDJSON files.

mod server;
mod state;
#[cfg(test)]
mod tests;
mod tools;

pub use server::run_mcp_server;

/// Entry point called from `main()` when the user runs `thoth mcp serve`.
pub fn run_mcp_command(args: &[String]) -> anyhow::Result<()> {
    let subcommand = args.first().map(|s| s.as_str());

    match subcommand {
        Some("serve") => {
            // Build a tokio runtime for the MCP server.
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_mcp_server())?;
            Ok(())
        }
        Some("list-tools") => {
            eprintln!("Available MCP tools:");
            for tool in tools::ThothMcpServer::tool_router().list_all() {
                eprintln!(
                    "  {} - {}",
                    tool.name,
                    tool.description.as_deref().unwrap_or_default()
                );
            }
            Ok(())
        }
        _ => Err(anyhow::anyhow!(
            "Usage: thoth mcp <serve|list-tools>\n\n\
             Subcommands:\n  \
             serve       Start the MCP server (stdio transport)\n  \
             list-tools  List available tools"
        )),
    }
}
