use crate::pricing::{Plan, Quote, Usage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap as Map, BTreeSet};

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Empty {}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub providers: BTreeSet<String>,
    pub invoice_terms_days: u16,
    pub grace_days: u16,
    pub automation: Option<Automation>,
    pub retired_offers: Option<BTreeSet<String>>,
    pub suspended_accounts: Option<BTreeSet<String>>,
    pub coupons: Option<Map<String, Coupon>>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Automation {
    pub reconcile_seconds: Option<u32>,
    pub period_close_delay_seconds: Option<u32>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub id: String,
    pub scope: Scope,
    pub scope_id: String,
    pub currency: String,
    pub country: String,
    pub buyer_kind: Buyer,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub id: String,
    pub revision: u32,
    pub name: String,
    pub plan: Plan,
    pub trial_days: u16,
    pub limits: Map<String, u64>,
    pub payment: Option<Binding>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub provider: String,
    pub offer: String,
    pub revision: u32,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub offer: String,
    pub revision: u32,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub id: String,
    pub account: String,
    pub tariff: Selection,
    pub seats: u32,
    pub coupon: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Coupon {
    pub tariff: Selection,
    pub discount_bps: u16,
    pub periods: u32,
    pub expires_at: i64,
    pub max_redemptions: u32,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub subscription: String,
    pub tariff: Selection,
    pub seats: u32,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    pub subscription: String,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Credit {
    pub account: String,
    pub amount: u64,
    pub reference: String,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reading {
    pub subscription: String,
    pub observed_at: i64,
    pub metric: String,
    pub units: u64,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Settlement {
    pub invoice: String,
    pub amount: u64,
    pub currency: String,
    pub reference: String,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub tariff: Selection,
    pub usage: Usage,
    pub coupon: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub id: String,
    pub account: String,
    pub tariff: Selection,
    pub seats: u32,
    pub start: i64,
    pub end: Option<i64>,
    pub period: u32,
    pub trial_until: Option<i64>,
    pub cancel_at: Option<i64>,
    pub next: Option<Change>,
    pub payment: Option<Payment>,
    pub closed: bool,
    pub coupon: Option<Coupon>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Payment {
    pub attempt_key: String,
    pub session_id: Option<String>,
    pub confirmed_until: Option<i64>,
    pub status: String,
    pub provider_subscription: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Invoice {
    pub id: String,
    pub account: String,
    pub subscription: String,
    pub period: u32,
    pub start: i64,
    pub end: i64,
    pub tariff: Selection,
    pub quote: Quote,
    pub due: i64,
    pub grace_end: i64,
    pub receipt: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Write<T> {
    #[schemars(regex(pattern = "^[a-zA-Z0-9_-]{16,96}$"))]
    pub operation_id: String,
    #[schemars(range(min = 0))]
    pub expected_revision: i64,
    pub data: T,
}
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Organization,
    Workspace,
    Project,
    App,
}
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Buyer {
    Consumer,
    Business,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ledger {
    pub settings: Option<Settings>,
    pub accounts: Map<String, Account>,
    pub offers: Map<String, Offer>,
    pub subscriptions: Map<String, Subscription>,
    pub invoices: Map<String, Invoice>,
    pub balances: Map<String, u64>,
    pub receipts: BTreeSet<String>,
    pub trials: BTreeSet<String>,
    pub redemptions: Map<String, BTreeSet<String>>,
}

pub fn key(id: &str, revision: u32) -> String {
    format!("{id}@{revision}")
}
pub fn valid_id(id: &str) -> bool {
    id.parse::<i64>()
        .is_ok_and(|v| v > 0 && v.to_string() == id)
}
pub fn slug(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}
