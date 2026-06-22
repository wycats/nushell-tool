#[tokio::main]
async fn main() -> anyhow::Result<()> {
    nushell_mcp_tool::mcp::serve_stdio().await
}
