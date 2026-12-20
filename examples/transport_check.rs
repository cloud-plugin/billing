//! Local read-only integration probe for tests. The fixture injects the URL,
//! operator token and optionally a gateway token + installation through env.
use std::{env, time::Duration};

use anyhow::{Result, ensure};
use axum::http::{HeaderMap, HeaderValue, header};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cloud_plugin_billing::{
    auth,
    grpc::wire::{Request, billing_client::BillingClient},
    schemas,
};
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use reqwest::Client;
use serde_json::{Value, json};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tonic::{Code, metadata::MetadataMap};
use zeroize::Zeroizing;

fn credentials(variable: &str) -> Result<HeaderMap> {
    let token = Zeroizing::new(env::var(variable)?);
    ensure!(
        token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid test credential"
    );
    let mut value = HeaderValue::from_str(&format!("Bearer {}", token.as_str()))?;
    value.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, value);
    Ok(headers)
}

fn gateway() -> Result<HeaderMap> {
    let mut headers = credentials("BILLING_TEST_GATEWAY")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let mut request_id = [0; 16];
    getrandom::fill(&mut request_id).map_err(|_| anyhow::anyhow!("random unavailable"))?;
    let context = auth::InvocationContext {
        issuer: "https://identity.example.test".to_owned(),
        subject: "operator-fixture".to_owned(),
        installation_id: env::var("BILLING_TEST_INSTALLATION")?,
        action: "billing.describe".to_owned(),
        scope: Some(auth::installation()),
        request_id: hex::encode(request_id),
        expires_at_unix_seconds: now + 60,
        permissions: vec!["billing.describe".to_owned()],
        ..Default::default()
    };
    headers.insert(
        auth::HEADER,
        HeaderValue::from_str(&STANDARD.encode(context.encode_to_vec()))?,
    );
    Ok(headers)
}

async fn check(base: &str, headers: HeaderMap, restricted: bool) -> Result<()> {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let root = format!("{base}/v1/billing");
    let expected = client
        .post(format!("{root}/describe"))
        .headers(headers.clone())
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        expected["version"] == 1 && expected["actions"] == json!(schemas()),
        "REST discovery mismatch"
    );
    if restricted {
        let res = client
            .post(format!("{root}/snapshot"))
            .headers(headers.clone())
            .json(&json!({}))
            .send()
            .await?;
        ensure!(res.status() == 403, "REST scope check");
    }
    let req = || {
        tonic::Request::from_parts(
            MetadataMap::from_headers(headers.clone()),
            Default::default(),
            Request {
                input_json: b"{}".to_vec(),
            },
        )
    };
    let mut grpc = BillingClient::connect(base.to_owned()).await?;
    let described = grpc.describe(req()).await?.into_inner();
    ensure!(
        serde_json::from_slice::<Value>(&described.result_json)? == expected,
        "gRPC discovery mismatch"
    );
    if restricted {
        ensure!(
            grpc.snapshot(req()).await.unwrap_err().code() == Code::PermissionDenied,
            "gRPC scope check"
        );
    }
    let mut request = format!("{}/ws", root.replacen("http:", "ws:", 1)).into_client_request()?;
    request.headers_mut().extend(headers.clone());
    let (mut socket, _) = connect_async(request).await?;
    for method in ["describe", "snapshot"] {
        if method == "snapshot" && !restricted {
            break;
        }
        let cmd = json!({"id":"fixture","method":method,"params":{}});
        socket.send(Message::Text(cmd.to_string().into())).await?;
        let msg = socket
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("socket disconnected"))??;
        let reply: Value = serde_json::from_str(msg.to_text()?)?;
        ensure!(reply["id"] == "fixture", "WebSocket response ID mismatch");
        if method == "describe" {
            ensure!(reply["result"] == expected, "WebSocket discovery mismatch");
        } else {
            ensure!(reply["error"]["status"] == 403, "WebSocket scope check");
        }
    }
    socket.close(None).await?;
    let rpc = |method: &str, params: Value| {
        client
            .post(format!("{root}/mcp"))
            .headers(headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
    };
    let hello=rpc("initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"billing-test","version":"1"}}))
        .send().await?.error_for_status()?.json::<Value>().await?;
    ensure!(
        hello["result"]["serverInfo"]["name"] == "spitzli-billing",
        "MCP initialization failed"
    );
    let tools = rpc("tools/list", json!({}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let tools = tools["result"]["tools"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("MCP tools missing"))?;
    ensure!(
        tools.len() == schemas().len(),
        "MCP discovery size mismatch"
    );
    for tool in tools {
        let name = tool["name"]
            .as_str()
            .and_then(|n| n.strip_prefix("billing_"))
            .ok_or_else(|| anyhow::anyhow!("MCP tool namespace mismatch"))?;
        ensure!(
            tool["inputSchema"] == expected["actions"][name],
            "MCP schema mismatch: {name}"
        );
    }
    let action = |name: &str| rpc("tools/call", json!({"name":name,"arguments":{}}));
    let reply = action("billing_describe")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        reply["result"]["structuredContent"] == expected,
        "MCP discovery mismatch"
    );
    if restricted {
        let denied = action("billing_snapshot")
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        ensure!(
            denied["result"]["structuredContent"]["status"] == 403,
            "MCP scope check"
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let base = env::var("BILLING_TEST_BASE")?;
    let address = base
        .strip_prefix("http://127.0.0.1:")
        .and_then(|p| p.parse::<u16>().ok());
    ensure!(
        address.is_some_and(|p| p != 0),
        "expected local disposable HTTP server"
    );
    tokio::time::timeout(
        Duration::from_secs(20),
        check(&base, credentials("BILLING_TEST_TOKEN")?, false),
    )
    .await??;
    println!("Billing discovery matched on REST, gRPC, WebSocket and MCP.");
    if env::var_os("BILLING_TEST_GATEWAY").is_some() {
        tokio::time::timeout(Duration::from_secs(20), check(&base, gateway()?, true)).await??;
        println!("Gateway action scope was enforced by all four transports.");
    }
    Ok(())
}
