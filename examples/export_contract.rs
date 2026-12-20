//! Export the same request schemas advertised to operators and MCP clients.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let contract = serde_json::json!({
        "version": 1,
        "actions": cloud_plugin_billing::schemas(),
    });
    println!("{}", serde_json::to_string_pretty(&contract)?);
    Ok(())
}
