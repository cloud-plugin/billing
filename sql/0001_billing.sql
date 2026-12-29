BEGIN;
CREATE SCHEMA billing;
REVOKE ALL ON SCHEMA billing FROM PUBLIC;
CREATE TABLE billing.state (
  installation text PRIMARY KEY,
  revision bigint NOT NULL DEFAULT 0 CHECK (revision >= 0),
  document jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(document)='object')
);
CREATE TABLE billing.operations (
  installation text NOT NULL REFERENCES billing.state,
  operation_id text NOT NULL,
  actor text NOT NULL,
  request_id text NOT NULL,
  action text NOT NULL,
  input jsonb NOT NULL CHECK (jsonb_typeof(input)='object'),
  created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
  revision bigint CHECK (revision>0),
  result jsonb,
  CHECK ((revision IS NULL) = (result IS NULL)),
  PRIMARY KEY (installation,operation_id),
  UNIQUE (installation,revision)
);
CREATE TABLE billing.meter (
  installation text NOT NULL,
  subscription text NOT NULL,
  period bigint NOT NULL,
  metric text NOT NULL,
  observed_at bigint NOT NULL,
  units bigint NOT NULL CHECK (units>=0),
  operation_id text NOT NULL,
  PRIMARY KEY (installation,operation_id),
  FOREIGN KEY(installation,operation_id) REFERENCES billing.operations(installation,operation_id)
);
CREATE INDEX operations_by_installation ON billing.operations(installation,created_at DESC,operation_id);
CREATE INDEX meter_by_period ON billing.meter(installation,subscription,period,observed_at,operation_id);
CREATE UNIQUE INDEX one_checkout_per_subscription ON billing.operations(installation,(input->'data'->>'subscription')) WHERE action='checkout';
COMMIT;
