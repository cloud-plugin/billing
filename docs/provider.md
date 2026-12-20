# Payment adapter interoperability

Use a distinct private endpoint and credential per installation. The v1
adapter boundary uses authenticated POST /billing/{method} on an approved
loopback address. Each request is an installation service action, separate
from the customer identity and the Core operator's context. Alternative
providers must implement the same contract and validate the customer's
account binding. Raw credentials, external callback URLs and upstream
error bodies never come from the billing operation.

| Method | Required input | Successful result |
| --- | --- | --- |
| checkout | billing_account, attempt_key, offer, revision, buyer_kind, invoice_country, expected_unit_amount, expected_currency | id and HTTPS url, or id, ui_mode=elements and client_secret |
| portal | billing_account, attempt_key | id and private HTTPS url |
| reconcile | billing_account, original attempt_key, session_id | matching session, account, offer, revision, currency, unit_amount, verified invoice_country, subscription_id, subscription_status, status, paid and active |
| cancel | reconcile fields plus operation_id | billing_account, session_id, subscription_id, cancel_at_period_end=true |
| change_plan | cancel fields plus new offer, revision, expected_currency and expected_unit_amount | same binding, new offer, revision and scheduled=true |

The operator binds the payment alias to a host-approved manifest and the
Billing host maps the same alias to its endpoint and credential. Bind only
implementations of the approved service version. A provider must never
interpret an unconfirmed payment or a checkout redirect as a settled invoice.
Reconcile has to verify the relevant subscription item against the invoice
and distinguish pending, completed and cancelled states. A change to a
previously unseen binding is rejected. Preserve the old invoice history.
The provider must deduplicate writes. A timeout is an unknown outcome.
The service retries with the original operation identity. Operator retries
use exactly the original operation ID and payload. The current service
allows one checkout attempt per subscription. After an expired session
or an unresolved attempt outside the retry window, check the upstream
state before opening a replacement subscription.

For direct monthly Stripe changes, the first confirmed matching item moves
the subscription to the new revision. Unpaid evidence immediately withholds
access. Core requires a grant for that revision. Managed Payments, schedules
with unsupported changes and other unsupported combinations must fail
explicitly. Never issue an extra checkout as a fallback.
