use super::*;
use chrono::Utc;
use engine::parse;

fn unavailable(_: tokio_postgres::Error) -> Status {
    DOWN
}

pub async fn execute(
    service: &Service,
    actor: &str,
    request: &str,
    method: &str,
    input: &Value,
    permissions: Option<&[String]>,
) -> Outcome<Value> {
    let mut client = service.pool.get().await.map_err(|_| DOWN)?;
    let installation = &service.installation;
    let mut tx = client.transaction().await.map_err(unavailable)?;
    let operation = input["operation_id"].as_str();
    let query = if operation.is_some() {
        "SELECT revision, document FROM billing.state WHERE installation=$1 FOR UPDATE"
    } else {
        "SELECT revision,document FROM billing.state WHERE installation=$1"
    };
    let row = tx
        .query_one(query, &[installation])
        .await
        .map_err(unavailable)?;
    let mut revision: i64 = row.get(0);
    let mut ledger: Ledger = serde_json::from_value(row.get(1)).map_err(|_| DOWN)?;
    if let Some(grants) = permissions {
        check_provider(&ledger, method, input, grants)?;
    }
    let now = Utc::now().timestamp();
    let Some(op) = operation else {
        let result = match method {
            "snapshot" => json!(ledger),
            "invoices" => json!(ledger.invoices),
            "audit" => {
                let rows=tx.query("SELECT action,actor,request_id,operation_id,revision,extract(epoch from created_at)::bigint FROM billing.operations WHERE installation=$1 ORDER BY created_at DESC,operation_id LIMIT 200",&[installation]).await.map_err(unavailable)?;
                Value::Array(rows.into_iter().map(|r|json!({"action":r.get::<_,String>(0),"actor":r.get::<_,String>(1),"request_id":r.get::<_,String>(2),"operation_id":r.get::<_,String>(3),"revision":r.get::<_,Option<i64>>(4),"created_at":r.get::<_,i64>(5)})).collect())
            }
            "quote" => {
                let p: Preview = parse(input)?;
                let coupon = ledger.coupon(p.coupon.as_deref(), &p.tariff, now)?;
                json!(ledger.calculate(&p.tariff, &p.usage, coupon.as_ref(), 1)?)
            }
            "entitlement" => ledger.view(&parse::<Subject>(input)?.subscription, now)?,
            _ => return Err(BAD),
        };
        return Ok(json!({"revision":revision,"result":result}));
    };
    let previous=tx.query_opt("SELECT actor=$3 AND action=$4 AND input=$5,result FROM billing.operations WHERE installation=$1 AND operation_id=$2",&[installation,&op,&actor,&method,&input]).await.map_err(unavailable)?;
    if let Some(row) = &previous {
        if !row.get::<_, bool>(0) {
            return Err(CONFLICT);
        }
        if let Some(answer) = row.get::<_, Option<Value>>(1) {
            return Ok(answer);
        }
    } else if input["expected_revision"] != revision {
        return Err(CONFLICT);
    }
    let data = &input["data"];

    let sub_id = data["subscription"].as_str().unwrap_or_default();
    let remote = matches!(method, "checkout" | "portal" | "reconcile")
        || (matches!(method, "cancel" | "change_plan") && ledger.sub(sub_id)?.payment.is_some());
    let call = if remote {
        Some(payment::Call::prepare(
            service, &ledger, method, sub_id, op, data,
        )?)
    } else {
        None
    };
    if previous.is_none() {
        tx.execute("INSERT INTO billing.operations(installation,operation_id,actor,request_id,action,input) VALUES($1,$2,$3,$4,$5,$6)",
 &[installation,&op,&actor,&request,&method,&input]).await.map_err(|e|if e.code()==Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION){CONFLICT}else{DOWN})?;
    }
    let result = if let Some(call) = call {
        // Commit intent before contacting any provider. A retry carries exactly the same ID.
        tx.commit().await.map_err(unavailable)?;
        tx = client.transaction().await.map_err(unavailable)?;
        // Serialize requests for a single subscription without holding the ledger lock across IO.
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&format!("{installation}:{sub_id}")],
        )
        .await
        .map_err(unavailable)?;
        let row=tx.query_one("SELECT result, created_at > now()-interval '23 hours' FROM billing.operations WHERE installation=$1 AND operation_id=$2",&[installation,&op]).await.map_err(unavailable)?;
        if let Some(answer) = row.get::<_, Option<Value>>(0) {
            return Ok(answer);
        }
        if !row.get::<_, bool>(1) {
            return Err(CONFLICT);
        }
        // A concurrent plan change may have completed while waiting for the
        // subscription lock. Validate the latest binding before provider IO.
        let current: Ledger = serde_json::from_value(
            tx.query_one(
                "SELECT document FROM billing.state WHERE installation=$1",
                &[installation],
            )
            .await
            .map_err(unavailable)?
            .get(0),
        )
        .map_err(|_| DOWN)?;
        let fresh = payment::Call::prepare(service, &current, method, sub_id, op, data)?;
        if fresh != call {
            return Err(CONFLICT);
        }
        let reply = call.send(service, method).await?;
        let row = tx
            .query_one(query, &[installation])
            .await
            .map_err(unavailable)?;
        revision = row.get(0);
        ledger = serde_json::from_value(row.get(1)).map_err(|_| DOWN)?;
        call.accept(&mut ledger, method, reply, Utc::now().timestamp())?
    } else {
        ledger.apply(service, &tx, method, data, op, now).await?
    };
    revision = revision.checked_add(1).ok_or(DOWN)?;
    tx.execute(
        "UPDATE billing.state SET revision=$2,document=$3 WHERE installation=$1",
        &[installation, &revision, &json!(ledger)],
    )
    .await
    .map_err(unavailable)?;
    let answer = json!({"revision":revision,"result":result});
    let durable = if matches!(method, "checkout" | "portal") {
        json!({"revision":revision,"result":{"id":result["id"],"replayed":true}})
    } else {
        answer.clone()
    };
    tx.execute("UPDATE billing.operations SET revision=$3,result=$4 WHERE installation=$1 AND operation_id=$2",&[installation,&op,&revision,&durable]).await.map_err(unavailable)?;
    tx.commit().await.map_err(unavailable)?;
    Ok(answer)
}

// Validate the actual provider of an existing subscription inside the same
// transaction that admits the operation. Never trust a provider name supplied
// alongside a subscription ID.
fn check_provider(ledger: &Ledger, method: &str, input: &Value, grants: &[String]) -> Outcome<()> {
    let permitted = |alias: &str| {
        grants
            .iter()
            .any(|g| g.strip_prefix("payment.") == Some(alias))
    };
    let data = &input["data"];
    let selected = match method {
        "configure" => {
            let config: Settings = parse(data)?;
            if !config.providers.iter().all(|p| permitted(p)) {
                return Err(Status::FORBIDDEN);
            }
            None
        }
        "publish_offer" => parse::<Offer>(data)?.payment,
        "subscribe" | "change_plan" => ledger.tariff(&parse(&data["tariff"])?)?.payment.clone(),
        "entitlement" | "checkout" | "reconcile" | "portal" | "cancel" => {
            let p: Subject = parse(if method == "entitlement" { input } else { data })?;
            ledger
                .tariff(&ledger.sub(&p.subscription)?.tariff)?
                .payment
                .clone()
        }
        _ => None,
    };
    if selected.is_some_and(|p| !permitted(&p.provider)) {
        return Err(Status::FORBIDDEN);
    }
    Ok(())
}
