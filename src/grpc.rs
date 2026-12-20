//! Native gRPC using the same authorized dispatcher as REST. Tonic handles
//! framing and method selection. Keep the original HTTP metadata intact.
use crate::{Shared, dispatch};
use axum::{
    Router,
    extract::{Request as HttpRequest, State},
    http::{HeaderMap, StatusCode, Version, header},
    response::IntoResponse,
    routing::post,
};
use serde_json::Value;
use tonic::{Request, Response, Status, codegen::Service, server::NamedService};

pub mod wire {
    tonic::include_proto!("spitzli.billing.v1");
}
use wire::{
    billing_server::{Billing, BillingServer},
    entitlements_server::{Entitlements, EntitlementsServer},
    invoicing_server::{Invoicing, InvoicingServer},
    metering_server::{Metering, MeteringServer},
    payment_server::{Payment, PaymentServer},
};

// Configuration references, private operator information, and session
// credentials must not end up in diagnostics from generated clients.
impl std::fmt::Debug for wire::Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request").finish_non_exhaustive()
    }
}
impl std::fmt::Debug for wire::Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response").finish_non_exhaustive()
    }
}

struct Operator {
    state: Shared,
    headers: HeaderMap,
}

fn grpc_error(code: StatusCode) -> Status {
    match code {
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            Status::invalid_argument("invalid billing request")
        }
        StatusCode::UNAUTHORIZED => Status::unauthenticated("authentication required"),
        StatusCode::FORBIDDEN => Status::permission_denied("billing operation denied"),
        StatusCode::NOT_FOUND => Status::not_found("billing resource not found"),
        StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => {
            Status::failed_precondition("billing state changed")
        }
        StatusCode::TOO_MANY_REQUESTS | StatusCode::PAYLOAD_TOO_LARGE => {
            Status::resource_exhausted("request limit exceeded")
        }
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT => {
            Status::unavailable("billing provider unavailable")
        }
        _ => Status::internal("billing operation failed"),
    }
}

fn object(json: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(json).ok()?;
    value.is_object().then_some(value)
}

impl Operator {
    async fn call(
        &self,
        method: &'static str,
        request: Request<wire::Request>,
    ) -> Result<Response<wire::Response>, Status> {
        let input = object(&request.into_inner().input_json)
            .ok_or_else(|| Status::invalid_argument("expected a JSON object"))?;
        let reply = dispatch(&self.state, &self.headers, method, input)
            .await
            .map_err(grpc_error)?;
        let result_json =
            serde_json::to_vec(&reply).map_err(|_| Status::internal("cannot serialize result"))?;
        Ok(Response::new(wire::Response { result_json }))
    }
}

fn valid_transport(req: &HttpRequest) -> bool {
    let media = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    req.version() == Version::HTTP_2
        && matches!(media, "application/grpc" | "application/grpc+proto")
}

// The generated server traits enforce that every method has a handler.
// Derive the dispatch name directly from each generated Rust method.
macro_rules! services {
    ($($service:ident, $server:ident => [$($method:ident),+ $(,)?]),+ $(,)?) => {
        $(
            #[tonic::async_trait]
            impl $service for Operator {
                $(
                    async fn $method(&self, req: Request<wire::Request>) -> Result<Response<wire::Response>, Status> {
                        self.call(stringify!($method),req).await
                    }
                )+
            }
        )+

        pub fn router() -> Router<Shared> {
            Router::new()
            $(.route(&format!("/{}/{{method}}", $server::<Operator>::NAME), post(
                |State(state): State<Shared>, req: HttpRequest| async move {
                    if !valid_transport(&req) {
                        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
                    }
                    let op = Operator { state, headers: req.headers().clone() };
                    let Ok(response) = $server::new(op)
                        .max_decoding_message_size(128*1024)
                        .call(req).await;
                    response.into_response()
                }
            )))+
        }

        #[cfg(test)]
        #[test]
        fn rpc_methods_and_discovery_are_in_sync() {
            let registered:std::collections::BTreeSet<_> = [$($(stringify!($method),)+)+].into_iter().collect();
            assert_eq!(registered,crate::schemas().into_keys().collect());
        }
    };
}

services!(
    Billing, BillingServer => [
        describe, snapshot, configure, register_account, publish_offer, quote,
        subscribe, change_plan, cancel, add_credit, audit,
    ],
    Payment, PaymentServer => [checkout, reconcile, portal],
    Metering, MeteringServer => [record_usage],
    Entitlements, EntitlementsServer => [entitlement],
    Invoicing, InvoicingServer => [close_period, settle_invoice, invoices],
);

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use serde_json::json;

    #[test]
    fn protobuf_round_trip_preserves_ids_and_omits_payload_from_debug() {
        let params = json!({"account":"9223372036854775807","amount":9007199254740993_u64});
        let req = wire::Request {
            input_json: serde_json::to_vec(&params).unwrap(),
        };
        let decoded = wire::Request::decode(req.encode_to_vec().as_slice()).unwrap();
        assert_eq!(object(&decoded.input_json), Some(params));
        assert!(!format!("{decoded:?}").contains("922337"));
        let response = wire::Response {
            result_json: b"secret".to_vec(),
        };
        assert!(!format!("{response:?}").contains("secret"));
        for malformed in ["", "[]", "42", "null", "{"] {
            assert!(object(malformed.as_bytes()).is_none());
        }
    }

    #[test]
    fn distinguishes_unauthenticated_from_unauthorized_and_retryable_errors() {
        assert_eq!(
            grpc_error(StatusCode::UNAUTHORIZED).code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            grpc_error(StatusCode::FORBIDDEN).code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            grpc_error(StatusCode::CONFLICT).code(),
            tonic::Code::FailedPrecondition
        );
        assert_eq!(
            grpc_error(StatusCode::BAD_GATEWAY).code(),
            tonic::Code::Unavailable
        );
    }
}
