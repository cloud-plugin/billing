use super::*;
use pricing::Usage;
use zeroize::Zeroizing;
pub struct Endpoint {
    pub origin: String,
    pub token: Zeroizing<String>,
}
#[derive(PartialEq)]
pub struct Call {
    provider: String,
    body: Value,
    subscription: String,
    change: Option<Change>,
}
impl Call {
    pub fn prepare(
        service: &Service,
        ledger: &Ledger,
        method: &str,
        id: &str,
        op: &str,
        data: &Value,
    ) -> Outcome<Self> {
        let sub = ledger.sub(id)?;
        let account = &ledger.accounts[&sub.account];
        let plan = ledger.tariff(&sub.tariff)?;
        let binding = plan.payment.clone().ok_or(BAD)?;
        let payment = sub.payment.as_ref().ok_or(BAD)?;
        if !service.providers.contains_key(&binding.provider) {
            return Err(DOWN);
        }
        let mut change = None;
        let body = match method {
            "change_plan" => {
                let request: Change = engine::parse(data)?;
                ledger.available(&sub.account, &request.tariff)?;
                let target = ledger.tariff(&request.tariff)?;
                let next = target.payment.as_ref().ok_or(BAD)?;
                if sub.next.is_some()
                    || request.seats != sub.seats
                    || payment.provider_subscription.is_none()
                    || payment.status != "active"
                    || payment
                        .confirmed_until
                        .is_none_or(|t| t <= chrono::Utc::now().timestamp())
                    || !ledger.enabled()?.providers.contains(&binding.provider)
                    || next.provider != binding.provider
                    || target.plan.currency != plan.plan.currency
                    || (next.offer == binding.offer && next.revision == binding.revision)
                {
                    return Err(CONFLICT);
                }
                let amount = target.plan.quote(&Usage::default()).map_err(|_| BAD)?.total;
                change = Some(request);
                json!({"billing_account":account.id,"attempt_key":payment.attempt_key,
                    "session_id":payment.session_id.as_ref().ok_or(CONFLICT)?,"operation_id":op,
                    "offer":next.offer,"revision":next.revision,"expected_currency":target.plan.currency,
                    "expected_unit_amount":amount})
            }
            "checkout" => {
                ledger.available(&sub.account, &sub.tariff)?;
                if !ledger.enabled()?.providers.contains(&binding.provider)
                    || payment.session_id.is_some()
                {
                    return Err(CONFLICT);
                }
                let amount = plan.plan.quote(&Usage::default()).map_err(|_| BAD)?.total;
                json!({"billing_account":account.id,"attempt_key":op,"buyer_kind":account.buyer_kind,"invoice_country":account.country,
 "offer":binding.offer,"revision":binding.revision,"expected_unit_amount":amount,"expected_currency":account.currency})
            }
            "cancel" => {
                if payment.provider_subscription.is_none() {
                    return Err(CONFLICT);
                }
                json!({"billing_account":account.id,"attempt_key":payment.attempt_key,
                    "session_id":payment.session_id.as_ref().ok_or(CONFLICT)?,"operation_id":op})
            }
            "portal" => json!({"billing_account":account.id,"attempt_key":op}),
            "reconcile" => {
                json!({"billing_account":account.id,"session_id":payment.session_id.as_ref().ok_or(CONFLICT)?,"attempt_key":payment.attempt_key})
            }
            _ => return Err(BAD),
        };
        Ok(Self {
            provider: binding.provider.clone(),
            body,
            subscription: id.into(),
            change,
        })
    }
    pub async fn send(&self, s: &Service, method: &str) -> Outcome<Value> {
        let endpoint = s.providers.get(&self.provider).ok_or(DOWN)?;
        let mut response = s
            .client
            .post(format!("{}/billing/{method}", endpoint.origin))
            .bearer_auth(endpoint.token.as_str())
            .json(&self.body)
            .send()
            .await
            .map_err(|_| DOWN)?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                400 | 422 => BAD,
                409 => CONFLICT,
                _ => DOWN,
            });
        }
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.map_err(|_| DOWN)? {
            if bytes.len() + chunk.len() > 32768 {
                return Err(DOWN);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| DOWN)
    }
    pub fn accept(
        &self,
        ledger: &mut Ledger,
        method: &str,
        result: Value,
        now: i64,
    ) -> Outcome<Value> {
        let sub = ledger.sub(&self.subscription)?;
        if method == "change_plan" {
            let change = self.change.as_ref().ok_or(BAD)?;
            let p = sub.payment.as_ref().ok_or(BAD)?;
            if sub.next.is_some()
                || result["scheduled"] != true
                || result["billing_account"] != sub.account
                || result["session_id"] != self.body["session_id"]
                || result["offer"] != self.body["offer"]
                || result["revision"] != self.body["revision"]
                || result["subscription_id"].as_str() != p.provider_subscription.as_deref()
                || p.provider_subscription.is_none()
            {
                return Err(Status::BAD_GATEWAY);
            }
            ledger
                .subscriptions
                .get_mut(&self.subscription)
                .ok_or(BAD)?
                .next = Some(change.clone());
            return Ok(
                json!({"subscription":self.subscription,"scheduled":true,"tariff":change.tariff}),
            );
        }
        // Change the pinned revision only when the provider itself reports the
        // new item. An unpaid first invoice on the new price revokes eligibility.
        if method == "reconcile"
            && let Some(next) = sub.next.clone()
        {
            let target = ledger.tariff(&next.tariff)?.payment.as_ref().ok_or(BAD)?;
            if result["offer"] == target.offer && result["revision"] == target.revision {
                let s = ledger
                    .subscriptions
                    .get_mut(&self.subscription)
                    .ok_or(BAD)?;
                s.tariff = next.tariff;
                s.next = None;
                s.seats = next.seats;
            }
        }
        let sub = ledger.sub(&self.subscription)?;
        let a = &ledger.accounts[&sub.account];
        let plan = ledger.tariff(&sub.tariff)?;
        let binding = plan.payment.clone().ok_or(BAD)?;
        let amount = plan.plan.quote(&Usage::default()).map_err(|_| BAD)?.total;
        let p = ledger
            .subscriptions
            .get_mut(&self.subscription)
            .and_then(|s| s.payment.as_mut())
            .ok_or(BAD)?;
        if method == "cancel" {
            if result["cancel_at_period_end"] != true
                || result["session_id"] != self.body["session_id"]
                || result["billing_account"] != a.id
                || result["subscription_id"].as_str() != p.provider_subscription.as_deref()
                || p.provider_subscription.is_none()
            {
                return Err(Status::BAD_GATEWAY);
            }
            p.status = "cancel_at_period_end".into();
            return Ok(
                json!({"cancel_at_period_end":true,"session_id":p.session_id,
                "billing_account":a.id,"subscription_id":p.provider_subscription}),
            );
        }
        if method == "reconcile" {
            if result["session_id"] != self.body["session_id"]
                || result["attempt_key"] != p.attempt_key
                || result["billing_account"] != a.id
                || result["offer"] != binding.offer
                || result["revision"] != binding.revision
                || result["currency"] != a.currency
                || result["unit_amount"] != amount
            {
                return Err(Status::BAD_GATEWAY);
            }
            let status = result["subscription_status"].as_str().unwrap_or_default();
            let sub_id = result["subscription_id"].as_str().filter(|v| !v.is_empty());
            if p.provider_subscription
                .as_deref()
                .is_some_and(|s| Some(s) != sub_id)
            {
                return Err(Status::BAD_GATEWAY);
            }
            let active = result["active"] == true
                && result["paid"] == true
                && result["status"] == "complete"
                && status == "active"
                && sub_id.is_some()
                && result["invoice_country"] == a.country;
            p.confirmed_until = active.then_some(now + 900);
            p.status = if status.is_empty() {
                result["status"].as_str().ok_or(DOWN)?
            } else {
                status
            }
            .into();
            p.provider_subscription = sub_id.map(String::from);
            return ledger.view(&self.subscription, now);
        }
        let id = result["id"].as_str().filter(|v| slug(v)).ok_or(DOWN)?;
        if method == "checkout" {
            p.attempt_key = self.body["attempt_key"].as_str().ok_or(DOWN)?.to_owned();
            p.session_id = Some(id.to_owned());
            p.status = "checkout".into();
        }
        // Do not forward arbitrary fields from the payment provider.
        if let Some(url) = result["url"].as_str() {
            let parsed = url::Url::parse(url).map_err(|_| DOWN)?;
            if parsed.scheme() != "https"
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(DOWN);
            }
            return Ok(json!({"id":id,"url":url}));
        }
        if method == "checkout"
            && result["ui_mode"] == "elements"
            && result["client_secret"].is_string()
        {
            return Ok(
                json!({"id":id,"ui_mode":"elements","client_secret":result["client_secret"]}),
            );
        }
        Err(DOWN)
    }
}
