//! Dedicated loopback channel for the authenticated customer Console.
//! The Console verifies the current organization owner with Core on every call.
//! The operator and payment credentials never enter the Console.
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    subscription: String,
    operation_id: String,
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/customer/organizations/{org}", get(summary))
        .route("/v1/customer/organizations/{org}/{action}", post(session))
}
fn check(s: &Service, headers: &HeaderMap, org: &str) -> Outcome<()> {
    let key = s.customer.as_ref().ok_or(Status::NOT_FOUND)?;
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    if !valid_id(org)
        || headers.get_all(header::AUTHORIZATION).iter().count() != 1
        || headers.contains_key(header::ORIGIN)
        || !auth.is_some_and(|v| bool::from(v.ct_eq(key)))
    {
        return Err(Status::FORBIDDEN);
    }
    Ok(())
}
async fn load(s: &Service) -> Outcome<(i64, Ledger)> {
    let row = s
        .pool
        .get()
        .await
        .map_err(|_| DOWN)?
        .query_one(
            "SELECT revision, document FROM billing.state WHERE installation=$1",
            &[&s.installation],
        )
        .await
        .map_err(|_| DOWN)?;
    Ok((
        row.get(0),
        serde_json::from_value(row.get(1)).map_err(|_| DOWN)?,
    ))
}
fn belongs(ledger: &Ledger, sub: &Subscription, org: &str) -> bool {
    ledger
        .accounts
        .get(&sub.account)
        .is_some_and(|a| matches!(a.scope, Scope::Organization) && a.scope_id == org)
}
fn project(ledger: &Ledger, org: &str) -> Outcome<Value> {
    let mut subscriptions = Vec::new();
    let mut invoices = Vec::new();
    let now = chrono::Utc::now().timestamp();
    for s in ledger
        .subscriptions
        .values()
        .filter(|s| belongs(ledger, s, org))
    {
        let offer = ledger.tariff(&s.tariff)?;
        let view = ledger.view(&s.id, now)?;
        let paid = s.payment.as_ref();
        subscriptions.push(json!({"id":s.id,"name":offer.name,"interval":offer.plan.interval,
 "status":view["status"],"end":s.end,"trial_until":s.trial_until,"cancel_at":s.cancel_at,
 "limits":view["limits"],"currency":offer.plan.currency,
 "amount":if paid.is_some(){Some(offer.plan.quote(&pricing::Usage::default()).map_err(|_|DOWN)?.total)}else{None},
 "checkout":paid.is_some_and(|p|p.session_id.is_none())&&ledger.available(&s.account,&s.tariff).is_ok(),
 "portal":paid.is_some_and(|p|p.provider_subscription.is_some())}));
        for bill in ledger
            .invoices
            .values()
            .filter(|i| i.subscription == s.id && i.account == s.account)
        {
            invoices.push(json!({"name":ledger.tariff(&bill.tariff)?.name,"start":bill.start,
 "end":bill.end,"due":bill.due,"settled":bill.receipt.is_some(),"amount":bill.quote.total,"currency":bill.quote.currency}));
        }
    }
    invoices.sort_by_key(|i| std::cmp::Reverse(i["end"].as_i64()));
    Ok(json!({"subscriptions":subscriptions,"invoices":invoices}))
}
async fn summary(
    State(s): State<Shared>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Outcome<impl IntoResponse> {
    check(&s, &headers, &org)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(project(&load(&s).await?.1, &org)?),
    ))
}
async fn session(
    State(s): State<Shared>,
    headers: HeaderMap,
    Path((org, action)): Path<(String, String)>,
    Json(input): Json<Action>,
) -> Outcome<impl IntoResponse> {
    check(&s, &headers, &org)?;
    let (revision, ledger) = load(&s).await?;
    let sub = ledger.sub(&input.subscription)?;
    if !belongs(&ledger, sub, &org) || !matches!(action.as_str(), "portal" | "checkout") {
        return Err(Status::NOT_FOUND);
    }
    let p = sub.payment.as_ref().ok_or(CONFLICT)?;
    if action == "portal" && p.provider_subscription.is_none() {
        return Err(CONFLICT);
    }
    if input.operation_id.len() != 32 || !input.operation_id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(BAD);
    }
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| DOWN)?;
    let payload = json!({"expected_revision":revision,"operation_id":format!("customer_{}",input.operation_id),"data":{"subscription":sub.id}});
    let result = store::execute(
        &s,
        &format!("organization-owner:{org}"),
        &hex::encode(id),
        &action,
        &payload,
        None,
    )
    .await?;
    let url = result["result"]["url"].as_str().ok_or(CONFLICT)?;
    let parsed = url::Url::parse(url).map_err(|_| DOWN)?;
    let host = if action == "checkout" {
        "checkout.stripe.com"
    } else {
        "billing.stripe.com"
    };
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(host)
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(DOWN);
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"url":url})),
    ))
}
