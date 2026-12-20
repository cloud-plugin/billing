pub mod auth;
pub mod channels;
mod customer;
mod engine;
pub mod grpc;
pub mod model;
mod payment;
pub mod pricing;
mod store;
pub mod worker;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, StatusCode as Status, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use deadpool_postgres::Pool;
use model::*;
pub use payment::Endpoint;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const DOWN: Status = Status::SERVICE_UNAVAILABLE;
const BAD: Status = Status::UNPROCESSABLE_ENTITY;
const CONFLICT: Status = Status::CONFLICT;
type Outcome<T> = Result<T, Status>;
pub struct Service {
    pub installation: String,
    pub pool: Pool,
    pub token: Zeroizing<Vec<u8>>,
    pub customer: Option<Zeroizing<Vec<u8>>>,
    pub gateway: Zeroizing<Vec<u8>>,
    pub providers: BTreeMap<String, Endpoint>,
    pub client: reqwest::Client,
}
pub type Shared = Arc<Service>;

macro_rules! catalog {
 ($($name:literal : $input:ty),* $(,)?)=>{
 pub fn schemas()->BTreeMap<&'static str,Value>{
 BTreeMap::from([$(($name,json!(schemars::schema_for!($input)))),*])
 }
 fn canonical(method:&str,input:Value)->Outcome<Value>{
 match method{
 $($name=>serde_json::from_value::<$input>(input).map(|p|json!(p)).map_err(|_|BAD),)*
 _=>Err(Status::NOT_FOUND)}
 }
 };
}
catalog! {
 "describe":Empty,"snapshot":Empty,"configure":Write<Settings>,
 "register_account":Write<Account>,"publish_offer":Write<Offer>,"quote":Preview,
 "subscribe":Write<Enrollment>,"change_plan":Write<Change>,"cancel":Write<Subject>,
 "add_credit":Write<Credit>,"audit":Empty,"checkout":Write<Subject>,
 "reconcile":Write<Subject>,"portal":Write<Subject>,"record_usage":Write<Reading>,
 "entitlement":Subject,"close_period":Write<Subject>,"settle_invoice":Write<Settlement>,"invoices":Empty
}

fn operator(headers: &HeaderMap, service: &Service) -> bool {
    headers.get_all(header::AUTHORIZATION).iter().count() == 1
        && !headers.contains_key(auth::HEADER)
        && headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
            .is_some_and(|v| bool::from(v.ct_eq(&service.token)))
}

async fn access(State(service): State<Shared>, req: Request, next: Next) -> Response {
    if req.headers().contains_key(header::ORIGIN)
        || !(operator(req.headers(), &service)
            || auth::authenticate_http(req.headers(), &service.gateway).is_ok())
    {
        return Status::UNAUTHORIZED.into_response();
    }
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}
pub async fn dispatch(
    service: &Shared,
    headers: &HeaderMap,
    method: &str,
    input: Value,
) -> Outcome<Value> {
    let input = canonical(method, input)?;
    let op = input.get("operation_id").and_then(Value::as_str);
    if op.is_some_and(|s| {
        s.starts_with("scheduled_")
            || !(16..=96).contains(&s.len())
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }) {
        return Err(BAD);
    }
    let (actor, request, permissions) = if operator(headers, service) {
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| DOWN)?;
        ("operator-service".to_owned(), hex::encode(id), None)
    } else {
        let ctx = auth::require_http(
            headers,
            &service.gateway,
            &service.installation,
            &format!("billing.{method}"),
            &auth::installation(),
            op.is_some(),
        )?;
        if ctx.operation_id != op.unwrap_or_default() {
            return Err(Status::FORBIDDEN);
        }
        (
            json!([ctx.issuer, ctx.subject]).to_string(),
            ctx.request_id,
            Some(ctx.permissions),
        )
    };
    let result = if method == "describe" {
        Ok(
            json!({"version":1,"actions":schemas(),"available_providers":service.providers.keys().collect::<Vec<_>>()}),
        )
    } else {
        store::execute(
            service,
            &actor,
            &request,
            method,
            &input,
            permissions.as_deref(),
        )
        .await
    };
    tracing::info!(%request,%method,operation=op.unwrap_or_default(),ok=result.is_ok(),"billing operation");
    result
}
async fn handler(
    State(s): State<Shared>,
    headers: HeaderMap,
    Path(method): Path<String>,
    Json(input): Json<Value>,
) -> Outcome<Json<Value>> {
    Ok(Json(dispatch(&s, &headers, &method, input).await?))
}
async fn ready(State(s): State<Shared>) -> Outcome<Status> {
    s.pool
        .get()
        .await
        .map_err(|_| DOWN)?
        .query_one(
            "SELECT revision FROM billing.state WHERE installation=$1",
            &[&s.installation],
        )
        .await
        .map_err(|_| DOWN)?;
    Ok(Status::NO_CONTENT)
}
pub async fn router(s: Shared) -> anyhow::Result<Router> {
    anyhow::ensure!(
        valid_id(&s.installation)
            && s.gateway.len() >= 32
            && s.token.len() >= 32
            && s.gateway != s.token
            && s.customer
                .as_ref()
                .is_none_or(|v| v.len() >= 32 && v != &s.token && v != &s.gateway),
        "invalid installation or credential separation"
    );
    let db = s.pool.get().await?;
    db.execute(
        "INSERT INTO billing.state(installation) VALUES($1) ON CONFLICT DO NOTHING",
        &[&s.installation],
    )
    .await?;
    Ok(Router::new()
        .route("/v1/billing/{method}", post(handler))
        .merge(channels::router())
        .merge(grpc::router())
        .route_layer(middleware::from_fn_with_state(s.clone(), access))
        .merge(customer::routes())
        .route("/readyz", get(ready))
        .layer(DefaultBodyLimit::max(131072))
        .with_state(s))
}
