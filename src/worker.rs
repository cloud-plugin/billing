//! Optional scheduled work. Replay keys are stable across process restarts and
//! replicas. The same CAS, audit, price checks and transaction apply as for staff.
use super::*;
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::time::Duration;

pub async fn run(service: Shared) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if sweep(&service).await.is_err() {
            tracing::warn!("billing sweep deferred")
        }
    }
}

fn due(s: &Subscription, config: &Automation, now: i64) -> Option<(&'static str, i64)> {
    if s.closed {
        return None;
    }
    if let Some(payment) = &s.payment {
        let interval = i64::from(config.reconcile_seconds?);
        if payment.session_id.is_some()
            && !matches!(payment.status.as_str(), "expired" | "canceled")
        {
            return Some(("reconcile", now / interval));
        }
    } else if s.end? + i64::from(config.period_close_delay_seconds?) <= now {
        return Some(("close_period", i64::from(s.period)));
    }
    None
}

async fn sweep(service: &Shared) -> Outcome<()> {
    let row = service
        .pool
        .get()
        .await
        .map_err(|_| DOWN)?
        .query_one(
            "SELECT revision,document FROM billing.state WHERE installation=$1",
            &[&service.installation],
        )
        .await
        .map_err(|_| DOWN)?;
    let mut revision: i64 = row.get(0);
    let state: Ledger = serde_json::from_value(row.get(1)).map_err(|_| DOWN)?;
    let Some(automation) = state
        .settings
        .as_ref()
        .filter(|s| s.enabled)
        .and_then(|s| s.automation.as_ref())
    else {
        return Ok(());
    };
    let now = Utc::now().timestamp();
    for s in state.subscriptions.values() {
        let Some((action, slot)) = due(s, automation, now) else {
            continue;
        };
        let id = format!("scheduled_{action}_{}_{slot}", s.id);
        let request = hex::encode(&Sha256::digest(id.as_bytes())[..16]);
        let prior=service.pool.get().await.map_err(|_|DOWN)?.query_opt(
 "SELECT input,result IS NOT NULL FROM billing.operations WHERE installation=$1 AND operation_id=$2",&[&service.installation,&id]).await.map_err(|_|DOWN)?;
        let input = match prior {
            Some(r) if r.get::<_, bool>(1) => continue,
            Some(r) => r.get(0),
            None => {
                json!({"operation_id":id,"expected_revision":revision,"data":{"subscription":s.id}})
            }
        };
        match store::execute(service, "billing-worker", &request, action, &input, None).await {
            Ok(doc) => revision = doc["revision"].as_i64().ok_or(DOWN)?,
            Err(CONFLICT) => break,
            Err(code) => tracing::warn!(%request,%action,%code,"scheduled billing action deferred"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_close_before_the_configured_delay() {
        let s:Subscription=serde_json::from_value(json!({"id":"1","account":"2","start":10,"end":20,"closed":false,"seats":3,"period":1,"tariff":{"offer":"pro","revision":1}})).unwrap();
        let config = Automation {
            reconcile_seconds: Some(60),
            period_close_delay_seconds: Some(5),
        };
        assert_eq!(due(&s, &config, 24), None);
        assert_eq!(due(&s, &config, 25), Some(("close_period", 1)));
    }
}
