# Spitzli Cloud Billing

Optional Rust billing service, Apache-2.0. The Core installation runs without
this service. Billing owns calculations, subscriptions, provider attempts,
usage and invoice records. Cloud operator policy decides the resources a
subscription may unlock. Each provider owns its secrets and payment objects.

## Start privately

1. Build with Rust 1.98 or later and protoc. Run `cargo build --locked`.
2. Apply [0001](sql/0001_billing.sql) once as the owner of an isolated local
   PostgreSQL database. Grant the application role CONNECT and the following
   privileges. Use a separate database and application role per installation.
   Give the process its local DSN via BILLING_DSN.
3. Copy [config.example.yml](manifests/billing/config.example.yml) outside
   the repository. Set the decimal installation ID, two **different** 32-byte
   random tokens encoded as lowercase hex in owner-only regular files, and
   the local service addresses. Provider keys are separate again. Set
   `providers: {}` for invoice-only mode. Use the private billing service
   credential of the payment adapter for each approved alias.
4. Start `target/debug/cloud-plugin-billing /private/billing.yml`.
   GET /readyz probes storage. Both listeners accept loopback only. Keep
   every operator API off public ingress. An optional second TLS socket
   supports WSS, HTTPS and HTTP/2. Keep the token, DSN and certificate
   mounts out of the public Cloud SDK, git and browser clients.

```sql
GRANT USAGE ON SCHEMA billing TO billing_app;
GRANT SELECT, INSERT, UPDATE ON billing.state, billing.operations TO billing_app;
GRANT SELECT, INSERT ON billing.meter TO billing_app;
```

## Control and discovery

Use the operator's **Plugins → Billing** page or the private Core gateway.
GET /v1/operator/billing/policy returns an ETag. PUT on the same resource
requires the matching quoted revision, named staff and a fresh MFA proof.
A policy pins installation, allowed actions and subscription grants.
An example is in [policy.example.json](manifests/billing/policy.example.json).
Only enable needed operations. A plan change requires a matching approval
for its new tariff revision before Core grants increased limits.

POST /v1/operator/billing/describe with an empty JSON object returns the
version, allowed deployment aliases and input schemas. The policy controls
which actions may be invoked. Send the following requests to the same prefix,
replacing describe with the action. Read snapshot to get the current revision.
Every mutation has an operation_id (16–96 ASCII letters, digits, hyphens or
underscores) and expected_revision. Keep the ID and input identical on retry.
The scheduled_ prefix belongs to the worker. A stale revision or changed
request returns 409. A completed Checkout or Portal replay yields a session ID
without its access URL or client secret.

```json
{
  "operation_id": "enable_example_0001",
  "expected_revision": 0,
  "data": {
    "enabled": true, "providers": [], "invoice_terms_days": 14, "grace_days": 3,
    "automation": {"period_close_delay_seconds":3600,"reconcile_seconds":300}
  }
}
```

Use configure with the **entire** settings object. Optional properties
retired_offers (such as ["storage@1"]), suspended_accounts (decimal strings)
and coupons are replaced as well. A retired offer blocks new sales. A
suspension denies eligibility and leaves invoices and existing subscriptions
intact. Changing the allowed provider list affects new authorizations.
Keep previous endpoints available for renewal, cancellation and reconciliation.

The standalone service supports the same operation names through:

* POST /v1/billing/{action} with JSON.
* [Private gRPC](proto/billing.proto) using the matching method under
  spitzli.billing.v1, with UTF-8 JSON bytes in input_json and result_json.
  Use the versioned schemas for individual action payloads.
* /v1/billing/ws over WSS, for example
  `{"id":"q1","method":"snapshot","params":{}}`.
* Streamable HTTP MCP at /v1/billing/mcp, with tool names billing_{action}.
  Session credentials belong to the trusted client in _meta. Keep them out
  of model context and logs.

Direct service access uses the high-privilege installation operator bearer.
The Core gateway uses a distinct credential with a fresh, action-bound
spitzli-invocation. It transmits the verified issuer, subject, installation,
permission, request and operation IDs, expiry and authorized provider aliases.
The context cannot authenticate a request alone. The gateway must discard
untrusted metadata. WebSocket and MCP verify each action. Never share the
operator bearer with a customer or use the service itself as a customer API.

## Example operations

The objects below are the data member of a write. Read operations take their
object directly. IDs stay decimal strings. Times are Unix seconds in UTC.
All monetary values are integer minor units.

| Action | Effect |
| --- | --- |
| describe, snapshot, audit | Schemas, ledger state and latest 200 operations |
| configure | Replace the versioned operating policy |
| register_account | Bind an account to a project, organization, workspace or app |
| publish_offer | Add the next immutable offer revision |
| quote | Preview the price from a tariff and usage without posting charges |
| subscribe, change_plan, cancel | Enroll, request a renewal change or end service |
| record_usage | Append one deduplicated metric observation |
| add_credit | Record credit once against a unique payment reference |
| close_period, invoices, settle_invoice | Close a period, inspect records, record exact settlement |
| checkout, portal, reconcile | Create a provider session or verify current payment state |
| entitlement | Return evidence to Core, which decides eligibility and limits |

register_account

```json
{"id":"10001","scope":"project","scope_id":"42","currency":"eur","country":"DE","buyer_kind":"business"}
```

publish_offer

```json
{
  "id":"storage","revision":1,"name":"Storage Pro","trial_days":0,
  "limits":{"apps":2,"storage_bytes":107374182400},
  "payment":null,
  "plan":{"version":1,"currency":"eur","interval":"month","charges":[
    {"type":"recurring","amount":900},
    {"type":"seats","included":3,"unit_amount":500},
    {"type":"metered","metric":"egress_gb","aggregation":"sum","included":100,"unit_amount":2}
  ]}
}
```

subscribe

```json
{"id":"33","account":"10001","tariff":{"offer":"storage","revision":1},"seats":3}
```

A reading has subscription, metric, observed_at and units. The metric must
belong to the tariff. Missing values count as zero. Aggregations are sum,
max, last and the equally weighted average. Tiered charges use cumulative
bounds and one final unbounded tier. Fixed and percentage discounts apply
before prepaid credit. A coupon in configure maps a code to tariff,
discount_bps, periods, expires_at and max_redemptions. Supply coupon in
subscribe or quote. Redemptions are unique per account and code, and
a redeemed discount remains pinned. Trials are unique per account and offer.
The quote API also supports proration via usage.proration.used and period.
Scheduled changes take effect at renewal without a mid-cycle charge.

An invoice-backed month or year is postpaid. Close it once after the end,
manually or with automation. Settle with invoice, amount, currency and an
independent reference. Unsettled records constrain eligibility after the due
date and grace period. A one-time tariff uses interval once with one_time
charges. Close it explicitly and settle it before access. These are internal
records. External invoicing, fiscal approvals, email delivery, debt collection
and accounting imports require separate integrations.

## Payment providers

For the Stripe sandbox, provision its provider-specific offer or catalog
product, including the hosted/Elements and seller choices. Then set providers
to include its approved alias. Publish a fixed monthly plan with a payment
binding such as `{"provider":"stripe","offer":"hosting","revision":1}`.
The plan must match the provider's expected price and currency. A configured
provider cannot silently take over another provider's subscriptions.
Usage-based, credit, coupon, trial and hybrid offers use the invoice path.
Previews never create provider charges. The current Stripe adapter cannot
automatically collect these variable invoices.

Use checkout with `{"subscription":"33"}` only for a provider-backed plan.
The redirect alone cannot grant access. Reconcile checks account, customer,
session, subscription, invoice, country, currency, product and price. An
active verified result is leased for 15 minutes. Enable reconcile_seconds
(30–600) for automatic refresh. Explicit reconciliation also works.
The worker uses PostgreSQL and ordinary idempotent operations, with no new
queue infrastructure. Unverified results never extend a lease. An ambiguous
provider operation remains in the audit history. After 23 hours, reconcile
manually before retrying instead of issuing a replacement charge.

The worker scans one installation ledger. Usage rows and operation receipts
are stored separately. The ledger snapshot and invoice list are intended for
small installations. Load, retention and large-catalog pagination need
qualification. Expose a distinct role and endpoint per trust boundary.

## Local verification

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 tests/billing.py
python3 tests/automation.py
python3 tests/tls.py
python3 tests/contract.py
python3 tests/core.py
```

The Python tests create disposable PostgreSQL 19 containers. Install the
local postgres:19.0-alpine image first. TLS tests use OpenSSL and Python
websockets. Core tests require a locally built server, Bun and Chromium.
Set SPITZLI_CLOUD_SOURCE to the companion Core checkout. For the integrated
payment path, run tests/operator_billing.py in the Stripe adapter with
SPITZLI_CORE_E2E=1, SPITZLI_CLOUD_SOURCE and SPITZLI_BILLING_SOURCE.
The local test issuer and Stripe responses are fixtures. Real Stripe consent,
a Stripe Test Clock, signed webhook delivery from Stripe and live commerce
are separate acceptance steps.

## Customer Console bridge

Set customer_token_file in the private bootstrap to a third, independent
credential. Omit the field to disable the customer bridge. The Console
server checks live organization ownership in Core on every request.
It uses this narrow credential only on the private loopback channel.
GET /v1/customer/organizations/{org} returns that organization's subscription
summaries and invoice periods. POST on its checkout or portal subpath takes
a subscription and a 32-character hexadecimal operation ID. The service
checks the account's exact organization scope before calling the adapter.
Customer pages only support hosted Stripe test links. The Console credential
must stay private because the service trusts it to select an organization
after Core authorization. It cannot call the operator API.
