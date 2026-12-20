//! Private operator WebSocket and Streamable HTTP MCP endpoints. The gateway
//! authorizes the operation. Every invocation reuses the original auth headers.
use crate::{Shared, dispatch, schemas};
use axum::{
    Router,
    body::Body,
    extract::{
        Request as HttpRequest, State,
        ws::{Message, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode as Status, header},
    response::Response,
    routing::{any, get},
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::*,
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

const MAX_REQUEST: usize = 128 * 1024;

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/v1/billing/ws", get(websocket))
        .route("/v1/billing/mcp", any(mcp))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    id: String,
    method: String,
    params: Value,
}

fn command(text: &str) -> Option<Command> {
    let cmd: Command = serde_json::from_str(text).ok()?;
    (!cmd.id.is_empty() && cmd.id.len() <= 128 && cmd.params.is_object()).then_some(cmd)
}

async fn websocket(
    State(state): State<Shared>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, Status> {
    if headers.contains_key(header::ORIGIN) {
        return Err(Status::FORBIDDEN);
    }
    Ok(ws
        .max_message_size(MAX_REQUEST)
        .max_frame_size(MAX_REQUEST)
        .on_upgrade(move |mut socket| async move {
            while let Ok(Some(Ok(message))) =
                tokio::time::timeout(Duration::from_secs(300), socket.recv()).await
            {
                let text = match message {
                    Message::Text(text) => text,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => break,
                };
                let reply = match command(&text) {
                    Some(cmd) => match dispatch(&state, &headers, &cmd.method, cmd.params).await {
                        Ok(result) => json!({"id":cmd.id,"result":result}),
                        Err(status) => json!({"id":cmd.id,"error":{"status":status.as_u16()}}),
                    },
                    None => json!({"id":null,"error":{"status":400}}),
                };
                if socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }))
}

#[derive(Clone)]
struct Tools {
    state: Shared,
    headers: HeaderMap,
}

fn tools() -> Vec<Tool> {
    schemas()
        .into_iter()
        .filter_map(|(method, schema)| {
            let Value::Object(input_schema) = schema else {
                return None;
            };
            let description = input_schema
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("Billing operator action: {}", method.replace('_', " "))
                });
            Some(Tool::new(
                format!("billing_{method}"),
                description,
                input_schema,
            ))
        })
        .collect()
}

fn tool_result(method: &str, data: Value) -> CallToolResult {
    if matches!(method, "checkout" | "portal") {
        // The entire provider response is private, even if a future adapter
        // changes its session format. The trusted client reads only _meta.
        CallToolResult::structured(json!({"created":true})).with_meta(Some(MetaObject(
            JsonObject::from_iter([("spitzli.cloud/session".to_owned(), data)]),
        )))
    } else {
        CallToolResult::structured(data)
    }
}

impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("spitzli-billing", env!("CARGO_PKG_VERSION")),
        )
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().into_iter().find(|t| t.name == name)
    }
    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let method = req
            .name
            .strip_prefix("billing_")
            .filter(|_| self.get_tool(&req.name).is_some())
            .ok_or_else(|| ErrorData::invalid_params("Unknown tool", None))?;
        let input = Value::Object(req.arguments.unwrap_or_default());
        let reply = match dispatch(&self.state, &self.headers, method, input).await {
            Ok(data) => tool_result(method, data),
            Err(code) => CallToolResult::structured_error(json!({"status":code.as_u16()})),
        };
        Ok(reply.into())
    }
}

async fn mcp(State(state): State<Shared>, req: HttpRequest) -> Result<Response, Status> {
    if req.headers().contains_key(header::ORIGIN) {
        return Err(Status::FORBIDDEN);
    }
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_REQUEST);
    let handler = Tools {
        state,
        headers: req.headers().clone(),
    };
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    service
        .oneshot(req)
        .await
        .map(|response| response.map(Body::new))
        .map_err(|_| Status::SERVICE_UNAVAILABLE)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_trusted_client_receives_session_credentials() {
        for operation in ["portal", "checkout"] {
            let payload = json!({"id":"fixture","url":"https://example.test/secret","client_secret":"fixture"});
            let mut response =
                serde_json::to_value(tool_result(operation, payload.clone())).unwrap();
            let meta = response.as_object_mut().unwrap().remove("_meta").unwrap();
            assert_eq!(meta["spitzli.cloud/session"], payload);
            assert!(!response.to_string().contains("secret"));
            assert!(!response.to_string().contains("fixture"));
        }
    }

    #[test]
    fn all_tools_follow_the_operator_schemas() {
        let catalog = schemas();
        let tools = tools();
        assert_eq!(tools.len(), catalog.len());
        for tool in tools {
            let method = tool.name.strip_prefix("billing_").unwrap();
            assert_eq!(
                catalog[method].as_object(),
                Some(tool.input_schema.as_ref())
            );
        }
    }

    #[test]
    fn socket_messages_do_not_accept_credential_overrides() {
        assert!(command(r#"{"id":"one","method":"describe","params":{}}"#).is_some());
        for invalid in [
            r#"{"id":"","method":"snapshot","params":{}}"#,
            r#"{"id":"a","method":"snapshot","params":[]}"#,
            r#"{"id":"a","method":"snapshot","params":{},"headers":{}}"#,
        ] {
            assert!(command(invalid).is_none());
        }
    }
}
