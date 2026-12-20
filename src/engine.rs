use super::*;
use chrono::{DateTime, Months};
use pricing::{Charge, Interval, Usage};
use serde::de::DeserializeOwned;
use tokio_postgres::Transaction;

pub fn parse<T: DeserializeOwned>(v: &Value) -> Outcome<T> {
    serde_json::from_value(v.clone()).map_err(|_| BAD)
}
fn require(valid: bool) -> Outcome<()> {
    if valid { Ok(()) } else { Err(BAD) }
}
fn unique(fresh: bool) -> Outcome<()> {
    if fresh { Ok(()) } else { Err(CONFLICT) }
}
fn calendar(start: i64, interval: Interval) -> Outcome<Option<i64>> {
    let months = match interval {
        Interval::Month => 1,
        Interval::Year => 12,
        Interval::Once => return Ok(None),
    };
    Ok(Some(
        DateTime::from_timestamp(start, 0)
            .and_then(|d| d.checked_add_months(Months::new(months)))
            .ok_or(BAD)?
            .timestamp(),
    ))
}
impl Ledger {
    pub fn tariff(&self, choice: &Selection) -> Outcome<&Offer> {
        self.offers
            .get(&key(&choice.offer, choice.revision))
            .ok_or(Status::NOT_FOUND)
    }
    pub fn sub(&self, id: &str) -> Outcome<&Subscription> {
        self.subscriptions.get(id).ok_or(Status::NOT_FOUND)
    }
    pub fn enabled(&self) -> Outcome<&Settings> {
        self.settings
            .as_ref()
            .filter(|s| s.enabled)
            .ok_or(Status::FORBIDDEN)
    }
    pub fn available(&self, account: &str, choice: &Selection) -> Outcome<()> {
        let settings = self.enabled()?;
        if settings
            .retired_offers
            .as_ref()
            .is_some_and(|set| set.contains(&key(&choice.offer, choice.revision)))
            || settings
                .suspended_accounts
                .as_ref()
                .is_some_and(|set| set.contains(account))
        {
            return Err(Status::FORBIDDEN);
        }
        Ok(())
    }
    pub fn coupon(
        &self,
        code: Option<&str>,
        choice: &Selection,
        now: i64,
    ) -> Outcome<Option<Coupon>> {
        let Some(code) = code else { return Ok(None) };
        let c = self
            .enabled()?
            .coupons
            .as_ref()
            .and_then(|coupons| coupons.get(code))
            .ok_or(BAD)?;
        require(
            now < c.expires_at
                && c.tariff.offer == choice.offer
                && c.tariff.revision == choice.revision,
        )?;
        unique(
            self.redemptions
                .get(code)
                .is_none_or(|set| set.len() < c.max_redemptions as usize),
        )?;
        Ok(Some(c.clone()))
    }
    pub fn calculate(
        &self,
        choice: &Selection,
        usage: &Usage,
        coupon: Option<&Coupon>,
        period: u32,
    ) -> Outcome<pricing::Quote> {
        let mut plan = self.tariff(choice)?.plan.clone();
        if let Some(c) = coupon
            && c.tariff.offer == choice.offer
            && c.tariff.revision == choice.revision
            && period <= c.periods
        {
            plan.discount_bps = plan.discount_bps.checked_add(c.discount_bps).ok_or(BAD)?;
        }
        plan.quote(usage).map_err(|_| BAD)
    }
    pub fn view(&self, id: &str, now: i64) -> Outcome<Value> {
        let s = self.sub(id)?;
        let a = &self.accounts[&s.account];
        let plan = self.tariff(&s.tariff)?;
        let mut until = s.end;
        let mut status = "active";
        if let Some(p) = &s.payment {
            until = p.confirmed_until;
            if until.is_none_or(|t| t <= now) {
                status = "unconfirmed"
            }
        }
        if s.trial_until.is_some_and(|t| t > now) {
            status = "trial";
            until = s.trial_until
        }
        for bill in self
            .invoices
            .values()
            .filter(|i| i.subscription == id && i.receipt.is_none())
        {
            until = Some(until.map_or(bill.grace_end, |t| t.min(bill.grace_end)));
            if bill.due <= now {
                status = "past_due"
            }
        }
        if let Some(t) = s.cancel_at {
            until = Some(until.map_or(t, |u| u.min(t)))
        }
        if until.is_some_and(|t| t <= now) {
            status = "expired"
        }
        if plan.plan.interval == Interval::Once && !matches!(status, "trial") {
            let bill = self.invoices.get(&format!("{}-{}", s.id, s.period));
            status = if bill.is_some_and(|i| i.receipt.is_some()) {
                "active"
            } else {
                "unconfirmed"
            };
            // A paid, non-recurring entitlement is re-evaluated on every request.
            until = Some(now + 900);
        }
        if (s.closed && plan.plan.interval != Interval::Once)
            || s.cancel_at.is_some_and(|t| t <= now)
        {
            status = "cancelled"
        }
        if self
            .settings
            .as_ref()
            .and_then(|s| s.suspended_accounts.as_ref())
            .is_some_and(|set| set.contains(&a.id))
        {
            status = "suspended"
        }
        if self.enabled().is_err() {
            status = "disabled"
        }
        let active = matches!(status, "active" | "trial" | "past_due");
        Ok(
            json!({"subscription":s.id,"account":s.account,"scope":a.scope,"scope_id":a.scope_id,
 "offer":plan.id,"offer_revision":plan.revision,"status":status,"valid_until":until,
 "eligible":active,"limits":if active{json!(plan.limits)}else{json!({})}}),
        )
    }
    fn select(&self, account: &str, choice: &Selection) -> Outcome<&Offer> {
        self.available(account, choice)?;
        let a = self.accounts.get(account).ok_or(BAD)?;
        let t = self.tariff(choice)?;
        require(t.plan.currency == a.currency)?;
        if let Some(p) = &t.payment {
            require(self.enabled()?.providers.contains(&p.provider))?
        }
        Ok(t)
    }
    fn register(&mut self, a: Account) -> Outcome<Value> {
        require(
            valid_id(&a.id)
                && valid_id(&a.scope_id)
                && a.currency.len() == 3
                && a.currency.bytes().all(|c| c.is_ascii_lowercase())
                && a.country.len() == 2
                && a.country.bytes().all(|c| c.is_ascii_uppercase()),
        )?;
        unique(!self.accounts.contains_key(&a.id))?;
        self.accounts.insert(a.id.clone(), a.clone());
        Ok(json!(a))
    }
    fn publish(&mut self, o: Offer, service: &Service) -> Outcome<Value> {
        require(
            slug(&o.id)
                && o.revision > 0
                && !o.name.trim().is_empty()
                && o.name.len() < 256
                && o.trial_days <= 366
                && o.limits.keys().all(|s| slug(s)),
        )?;
        o.plan.validate().map_err(|_| BAD)?;
        if let Some(binding) = &o.payment {
            // Stripe's first adapter only represents a fixed monthly recurring price.
            require(
                self.enabled()?.providers.contains(&binding.provider)
                    && service.providers.contains_key(&binding.provider)
                    && slug(&binding.offer)
                    && binding.revision > 0
                    && o.trial_days == 0
                    && o.plan.interval == Interval::Month
                    && matches!(o.plan.charges.as_slice(),[Charge::Recurring{amount}] if *amount>0)
                    && o.plan.discount_bps == 0
                    && o.plan.discount_amount == 0,
            )?;
        }
        let k = key(&o.id, o.revision);
        unique(
            !self.offers.contains_key(&k)
                && (o.revision == 1 || self.offers.contains_key(&key(&o.id, o.revision - 1))),
        )?;
        self.offers.insert(k, o.clone());
        Ok(json!(o))
    }
    fn enroll(&mut self, p: Enrollment, now: i64) -> Outcome<Value> {
        require(valid_id(&p.id))?;
        unique(!self.subscriptions.contains_key(&p.id))?;
        let offer = self.select(&p.account, &p.tariff)?;
        let payment = offer.payment.is_some();
        let interval = offer.plan.interval;
        let trial = (offer.trial_days > 0).then_some(now + 86400 * i64::from(offer.trial_days));
        if trial.is_some() {
            unique(
                self.trials
                    .insert(format!("{}:{}", p.account, p.tariff.offer)),
            )?
        }
        let coupon = self.coupon(p.coupon.as_deref(), &p.tariff, now)?;
        if let Some(code) = p.coupon {
            unique(
                self.redemptions
                    .entry(code)
                    .or_default()
                    .insert(p.account.clone()),
            )?;
        }
        let start = trial.unwrap_or(now);
        let end = if payment {
            None
        } else {
            calendar(start, interval)?
        };
        let sub = Subscription {
            coupon,
            id: p.id.clone(),
            account: p.account,
            tariff: p.tariff,
            seats: p.seats,
            start,
            end,
            period: 1,
            trial_until: trial,
            cancel_at: None,
            next: None,
            closed: false,
            payment: payment.then(|| Payment {
                attempt_key: String::new(),
                session_id: None,
                confirmed_until: None,
                status: "pending".into(),
                provider_subscription: None,
            }),
        };
        self.subscriptions.insert(p.id.clone(), sub);
        self.view(&p.id, now)
    }
    pub async fn apply(
        &mut self,
        service: &Service,
        tx: &Transaction<'_>,
        method: &str,
        data: &Value,
        op: &str,
        now: i64,
    ) -> Outcome<Value> {
        if !matches!(
            method,
            "configure" | "settle_invoice" | "cancel" | "reconcile" | "portal"
        ) {
            self.enabled()?;
        }
        match method {
            "configure" => {
                let config: Settings = parse(data)?;
                require(
                    config.automation.as_ref().is_none_or(|a| {
                        a.reconcile_seconds.is_none_or(|n| (30..=600).contains(&n))
                            && a.period_close_delay_seconds.is_none_or(|n| n <= 86400)
                    }) && config.grace_days <= 365
                        && config.invoice_terms_days <= 365
                        && config
                            .providers
                            .iter()
                            .all(|v| service.providers.contains_key(v)),
                )?;
                for (code, c) in config.coupons.iter().flatten() {
                    let tariff = self.tariff(&c.tariff)?;
                    require(
                        slug(code)
                            && c.max_redemptions > 0
                            && c.periods > 0
                            && c.discount_bps > 0
                            && c.expires_at > 0
                            && tariff.payment.is_none()
                            && u32::from(c.discount_bps) + u32::from(tariff.plan.discount_bps)
                                <= 10000,
                    )?;
                }
                require(
                    config
                        .retired_offers
                        .iter()
                        .flatten()
                        .all(|id| self.offers.contains_key(id))
                        && config
                            .suspended_accounts
                            .iter()
                            .flatten()
                            .all(|id| self.accounts.contains_key(id)),
                )?;
                self.settings = Some(config);
                Ok(json!(self.settings))
            }
            "register_account" => self.register(parse(data)?),
            "publish_offer" => self.publish(parse(data)?, service),
            "subscribe" => self.enroll(parse(data)?, now),
            "change_plan" => {
                let p: Change = parse(data)?;
                let sub = self.sub(&p.subscription)?;
                let next = self.select(&sub.account, &p.tariff)?;
                require(
                    !sub.closed
                        && sub.end.is_some()
                        && sub.payment.is_none()
                        && sub.cancel_at.is_none()
                        && next.payment.is_none(),
                )?;
                let id = p.subscription.clone();
                self.subscriptions.get_mut(&id).ok_or(BAD)?.next = Some(p);
                Ok(json!(self.sub(&id)?))
            }
            "cancel" => {
                let p: Subject = parse(data)?;
                let s = self.subscriptions.get_mut(&p.subscription).ok_or(BAD)?;
                // Never report a remote subscription cancelled on a local change alone.
                require(s.payment.is_none() && s.cancel_at.is_none())?;
                s.cancel_at = Some(if s.trial_until.is_some_and(|t| now < t) {
                    s.closed = true;
                    now
                } else {
                    s.end.unwrap_or(now)
                });
                s.next = None;
                Ok(json!(s))
            }
            "add_credit" => {
                let c: Credit = parse(data)?;
                require(
                    self.accounts.contains_key(&c.account) && c.amount > 0 && slug(&c.reference),
                )?;
                unique(self.receipts.insert(c.reference))?;
                let balance = self.balances.entry(c.account).or_default();
                *balance = balance.checked_add(c.amount).ok_or(BAD)?;
                Ok(json!({"balance":balance}))
            }
            "record_usage" => {
                let r: Reading = parse(data)?;
                let s = self.sub(&r.subscription)?;
                require(
                    !s.closed
                        && s.cancel_at.is_none_or(|t| t > r.observed_at)
                        && s.start <= r.observed_at
                        && r.observed_at <= now
                        && s.end.is_none_or(|t| r.observed_at < t)
                        && s.payment.is_none()
                        && self
                            .tariff(&s.tariff)?
                            .plan
                            .charges
                            .iter()
                            .any(|c| c.metric() == Some(&r.metric)),
                )?;
                let units = i64::try_from(r.units).map_err(|_| BAD)?;
                tx.execute("INSERT INTO billing.meter(installation,subscription,period,metric,observed_at,units,operation_id) VALUES($1,$2,$3,$4,$5,$6,$7)",
 &[&service.installation,&s.id,&i64::from(s.period),&r.metric,&r.observed_at,&units,&op]).await.map_err(|_|DOWN)?;
                Ok(json!({"recorded":true,"period":s.period}))
            }
            "close_period" => {
                self.close(tx, &service.installation, parse(data)?, now)
                    .await
            }
            "settle_invoice" => {
                let p: Settlement = parse(data)?;
                let bill = self.invoices.get_mut(&p.invoice).ok_or(BAD)?;
                require(
                    slug(&p.reference)
                        && bill.quote.total == p.amount
                        && bill.quote.currency == p.currency,
                )?;
                unique(bill.receipt.is_none() && self.receipts.insert(p.reference.clone()))?;
                bill.receipt = Some(p.reference);
                Ok(json!(bill))
            }
            _ => Err(BAD),
        }
    }
    async fn close(
        &mut self,
        tx: &Transaction<'_>,
        installation: &str,
        p: Subject,
        now: i64,
    ) -> Outcome<Value> {
        let mut s = self.sub(&p.subscription)?.clone();
        let end = s.end.unwrap_or(now);
        require(s.payment.is_none() && !s.closed && s.start <= now && end <= now)?;
        let mut usage = Usage {
            seats: s.seats.into(),
            first_period: s.period == 1,
            prepaid: self.balances.get(&s.account).copied().unwrap_or_default(),
            ..Usage::default()
        };
        for row in tx.query("SELECT metric,units FROM billing.meter WHERE installation=$1 AND subscription=$2 AND period=$3 ORDER BY observed_at,operation_id",
 &[&installation,&s.id,&i64::from(s.period)]).await.map_err(|_|DOWN)?{
 usage.metrics.entry(row.get(0)).or_default().push(row.get::<_,i64>(1) as u64);
 }
        let quote = self.calculate(&s.tariff, &usage, s.coupon.as_ref(), s.period)?;
        self.balances
            .insert(s.account.clone(), quote.credit_remaining);
        let id = format!("{}-{}", s.id, s.period);
        let due = now + i64::from(self.enabled()?.invoice_terms_days) * 86400;
        let bill = Invoice {
            id: id.clone(),
            account: s.account.clone(),
            subscription: s.id.clone(),
            period: s.period,
            start: s.start,
            end,
            tariff: s.tariff.clone(),
            receipt: (quote.total == 0).then(|| "covered".into()),
            quote,
            due,
            grace_end: due + i64::from(self.enabled()?.grace_days) * 86400,
        };
        unique(self.invoices.insert(id, bill.clone()).is_none())?;
        if s.cancel_at.is_some() {
            s.closed = true
        } else if s.end.is_some() {
            if let Some(next) = s.next.take() {
                s.tariff = next.tariff;
                s.seats = next.seats
            }
            s.period = s.period.checked_add(1).ok_or(BAD)?;
            s.start = end;
            s.end = calendar(end, self.tariff(&s.tariff)?.plan.interval)?;
        } else {
            s.closed = true
        }
        self.subscriptions.insert(s.id.clone(), s);
        Ok(json!(bill))
    }
}
