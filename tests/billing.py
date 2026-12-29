"""Offline cross-transport and ledger tests. Uses only a fresh local Postgres.

Run with Python 3 and the postgres:19.0-alpine image already present. The test
builds the service and transport client offline. No external provider is used.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener

ROOT = Path(__file__).resolve().parents[1]
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug"
LOCAL = build_opener(ProxyHandler({}))
ACCOUNT = "9007199254740993"
SCOPE = "9007199254740995"
SUB = "9007199254740997"
SUBJECT = {"subscription": SUB}


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def eventually(check):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        try:
            return check()
        except (URLError, subprocess.CalledProcessError):
            time.sleep(0.1)
    raise RuntimeError("local billing fixture never became ready")


@contextmanager
def database(*, core=False):
    host = os.getenv("DOCKER_HOST") or run("docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}")
    if not host.startswith("unix://"):
        raise RuntimeError("billing tests require a local Docker socket")
    password = secrets.token_hex(24)
    bootstrap = secrets.token_hex(24)
    container = run(
        "docker", "run", "--pull=never", "--rm", "-d", "--publish", "127.0.0.1::5432",
        "--env", "POSTGRES_PASSWORD", "postgres:19.0-alpine",
        env={**os.environ, "POSTGRES_PASSWORD": bootstrap},
    )
    try:
        port = run("docker", "port", container, "5432/tcp").rsplit(":", 1)[1]

        def sql(statement):
            return run(
                "docker", "exec", "-i", container, "psql", "-XAtq", "-h", "127.0.0.1",
                "-U", "postgres", "-v", "ON_ERROR_STOP=1",
                input=statement, stderr=subprocess.PIPE,
            )

        eventually(lambda: sql("SELECT 1;"))
        for migration in sorted((ROOT / "sql").glob("*.sql")):
            sql(migration.read_text())
        sql(
            f"CREATE ROLE billing_app LOGIN PASSWORD '{password}';"
            "GRANT USAGE ON SCHEMA billing TO billing_app;"
            "GRANT SELECT, INSERT, UPDATE ON billing.state, billing.operations TO billing_app;"
            "GRANT SELECT, INSERT ON billing.meter TO billing_app;"
        )
        dsn = f"postgresql://billing_app:{password}@127.0.0.1:{port}/postgres"
        if core:
            sql("CREATE DATABASE cloud")
            yield sql, dsn, f"postgresql://postgres:{bootstrap}@127.0.0.1:{port}/cloud"
        else:
            yield sql, dsn
    finally:
        subprocess.run(["docker", "stop", "-t", "5", container], check=True, stdout=subprocess.DEVNULL)


@contextmanager
def service(directory, dsn, installation="123", tls=""):
    token, gateway = secrets.token_hex(32), secrets.token_hex(32)
    customer = secrets.token_hex(32)
    for name, value in [("operator", token), ("gateway", gateway), ("customer",customer)]:
        path = directory / name
        path.write_text(value)
        path.chmod(0o600)
    config = directory / "config.yml"
    config.write_text(
        f"listen: 127.0.0.1:0\ninstallation: '{installation}'\n"
        f"customer_token_file: {directory / 'customer'}\n"
        f"operator_token_file: {directory / 'operator'}\n"
        f"gateway_token_file: {directory / 'gateway'}\nproviders: {{}}\n{tls}"
    )
    log = directory / "server.log"
    with log.open("w") as stream:
        process = subprocess.Popen(
            [TARGET / "cloud-plugin-billing", config],
            env={**os.environ, "BILLING_DSN": dsn, "NO_COLOR": "1"},
            stdout=stream, stderr=subprocess.STDOUT,
        )
        try:
            def base_url():
                match = re.search(r"address=127\.0\.0\.1:(\d+)", log.read_text())
                if match is None:
                    if process.poll() is not None:
                        raise RuntimeError("billing process failed to start")
                    raise URLError("billing service not listening yet")
                base = f"http://127.0.0.1:{match[1]}"
                with LOCAL.open(base + "/readyz", timeout=3) as response:
                    assert response.status == 204
                return base

            base = eventually(base_url)
            client=Client(base, token, gateway, installation)
            client.customer=customer
            yield client
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            assert token not in log.read_text() and gateway not in log.read_text() and dsn not in log.read_text()


class Client:
    def __init__(self, base, token, gateway, installation):
        self.base = base
        self.token = token
        self.gateway = gateway
        self.installation = installation
        self.revision = 0

    def transport_check(self):
        subprocess.run(
            [TARGET / "examples/transport_check"], check=True, timeout=50,
            env={**os.environ, "BILLING_TEST_BASE": self.base, "BILLING_TEST_TOKEN": self.token,
                 "BILLING_TEST_GATEWAY": self.gateway, "BILLING_TEST_INSTALLATION": self.installation},
        )

    def request(self, method, data=None, expected=200, token=None):
        headers = {"Authorization": f"Bearer {self.token if token is None else token}", "Content-Type": "application/json"}
        request = Request(self.base + "/v1/billing/" + method, json.dumps(data or {}).encode(), headers)
        try:
            response = LOCAL.open(request, timeout=5)
        except HTTPError as exc:
            response = exc
        with response:
            allowed = (expected,) if isinstance(expected, int) else expected
            assert response.status in allowed, (method, response.status, allowed)
            if response.status == 200:
                assert response.headers["cache-control"] == "no-store"
                return json.load(response)
            return response.status

    def read(self, method, data=None):
        result = self.request(method, data)
        assert result["revision"] == self.revision
        return result["result"]

    def intent(self, data):
        return {"operation_id": secrets.token_hex(16), "expected_revision": self.revision, "data": data}

    def write(self, method, data):
        result = self.request(method, self.intent(data))
        self.revision += 1
        assert result["revision"] == self.revision
        return result["result"]


def age_period(sql, subscription):
    # Simulate the passage of one month inside the throwaway database. Keep
    # readings within the same interval. No clock override in the server.
    assert subscription.isdecimal()
    sql(f"""
        BEGIN;
        UPDATE billing.state SET document = jsonb_set(
          jsonb_set(document,'{{subscriptions,{subscription},start}}',
            to_jsonb((document #>> '{{subscriptions,{subscription},start}}')::bigint - 2592000)),
          '{{subscriptions,{subscription},end}}', to_jsonb(extract(epoch from now())::bigint - 2))
          WHERE installation='123';
        UPDATE billing.meter SET observed_at=observed_at-2592000
          WHERE installation='123' AND subscription='{subscription}';
        COMMIT;
    """)


def exercise(c, sql):
    c.transport_check()
    c.request("snapshot", expected=401, token="wrong")
    c.request("snapshot", expected=401, token=c.gateway)
    config = {"enabled": True, "providers": [], "invoice_terms_days": 0, "grace_days": 0}
    account = {"id": ACCOUNT, "scope": "organization", "scope_id": SCOPE,
               "currency": "eur", "country": "DE", "buyer_kind": "consumer"}
    c.request("register_account", c.intent(account), 403)
    c.request("configure", c.intent(dict(config, providers=["unknown"])), 422)
    # Two distinct operations using one revision must never overwrite each other.
    candidates = [c.intent(config), c.intent(config)]
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda p: c.request("configure", p, (200, 409)), candidates))
    assert results.count(409) == 1
    c.revision += 1
    success = candidates[1 - results.index(409)]
    assert c.request("configure", success)["revision"] == c.revision
    c.request("configure", dict(success, data=dict(config, enabled=False)), 409)
    c.write("register_account", account)
    c.request("register_account", c.intent(account), 409)
    c.request("register_account", c.intent(dict(account, id=1)), 422)
    plan = {"version": 1, "currency": "eur", "interval": "month", "charges": [
        {"type": "recurring", "amount": 900}, {"type": "one_time", "amount": 500},
        {"type": "seats", "included": 2, "unit_amount": 100},
        {"type": "metered", "metric": "gb", "aggregation": "sum", "included": 10, "unit_amount": 5},
    ]}
    offer = {"id": "hybrid", "revision": 1, "name": "Hybrid", "plan": plan,
             "trial_days": 0, "limits": {"storage": 100}, "payment": None}
    tariff = {"offer": offer["id"], "revision": 1}
    c.request("publish_offer", c.intent(dict(offer, revision=2)), 409)
    c.write("publish_offer", offer)
    c.request("publish_offer", c.intent(offer), 409)
    c.write("publish_offer", dict(offer, revision=2, limits={"storage": 250}))
    preview = c.read("quote", {"tariff": tariff, "usage": {
        "seats": 3, "metrics": {"gb": [11, 9]}, "prepaid": 150, "first_period": True}})
    assert preview["subtotal"] == 1550 and preview["total"] == 1400
    enroll = {"id": SUB, "account": ACCOUNT, "tariff": tariff, "seats": 3}
    active = c.write("subscribe", enroll)
    def customer(org, token, status):
        req=Request(c.base+"/v1/customer/organizations/"+org,headers={"Authorization":"Bearer "+token})
        try:
            response=LOCAL.open(req,timeout=5)
        except HTTPError as error:
            response=error
        with response:
            assert response.status==status
            if status==200:
                return json.load(response)
    customer(SCOPE,c.token,403)
    c.request("snapshot",token=c.customer,expected=401)
    assert customer("412",c.customer,200)=={"subscriptions":[],"invoices":[]}
    visible=customer(SCOPE,c.customer,200)
    assert visible["subscriptions"][0]["id"]==SUB
    assert "account" not in visible["subscriptions"][0] and "payment" not in visible["subscriptions"][0]
    assert active["scope_id"] == SCOPE and active["limits"] == {"storage": 100}
    assert active["eligible"] and active["valid_until"] > time.time()
    c.request("close_period", c.intent(SUBJECT), 422)
    c.write("change_plan", dict(SUBJECT, tariff=dict(tariff, revision=2), seats=4))
    assert c.read("entitlement", SUBJECT)["offer_revision"] == 1
    credit = {"account": ACCOUNT, "amount": 150, "reference": "bank-payment-1"}
    c.write("add_credit", credit)
    c.request("add_credit", c.intent(credit), 409)
    reading = dict(SUBJECT, metric="gb", units=11, observed_at=int(time.time()))
    c.request("record_usage", c.intent(dict(reading, metric="invalid")), 422)
    c.request("record_usage", c.intent(dict(reading, observed_at=int(time.time()) + 3600)), 422)
    intent = c.intent(reading)
    with ThreadPoolExecutor(max_workers=6) as pool:
        replies = list(pool.map(lambda _: c.request("record_usage", intent), range(6)))
    c.revision += 1
    assert all(r == replies[0] and r["revision"] == c.revision for r in replies)
    c.write("record_usage", dict(reading, units=9))
    assert sql("SELECT count(*) FROM billing.meter") == "2"
    age_period(sql, SUB)
    assert not c.read("entitlement", SUBJECT)["eligible"]
    bill = c.write("close_period", SUBJECT)
    assert bill["quote"] == preview
    assert c.read("snapshot")["balances"][ACCOUNT] == 0
    expired = c.read("entitlement", SUBJECT)
    assert not expired["eligible"] and expired["limits"] == {}
    assert c.read("invoices")[bill["id"]]["receipt"] is None
    payment = {"invoice": bill["id"], "amount": 1400, "currency": "eur", "reference": "bank-payment-2"}
    c.request("settle_invoice", c.intent(dict(payment, amount=1399)), 422)
    c.write("settle_invoice", payment)
    resumed = c.read("entitlement", SUBJECT)
    assert resumed["eligible"] and resumed["limits"] == {"storage": 250}
    c.request("settle_invoice", c.intent(payment), 409)
    c.write("cancel", SUBJECT)
    age_period(sql, SUB)
    last = c.write("close_period", SUBJECT)
    assert last["quote"]["subtotal"] == 1100
    assert c.read("entitlement", SUBJECT)["status"] == "cancelled"
    c.request("close_period", c.intent(SUBJECT), 422)
    c.write("publish_offer", dict(offer, id="trial", trial_days=7))
    trial = dict(enroll, id="100", tariff={"offer": "trial", "revision": 1})
    trial_info = c.write("subscribe", trial)
    assert trial_info["status"] == "trial" and 6 * 86400 < trial_info["valid_until"] - time.time() <= 7 * 86400
    c.request("subscribe", c.intent(dict(trial, id="101")), 409)
    c.write("configure", dict(config, enabled=False))
    assert not c.read("entitlement", {"subscription": "100"})["eligible"]
    assert c.request("record_usage", intent) == replies[0]
    assert len(c.read("audit")) == c.revision
    return intent, replies[0], c.revision


def main():
    subprocess.run(["cargo", "build", "--locked", "--offline", "--bin", "cloud-plugin-billing",
                    "--example", "transport_check"], check=True, cwd=ROOT)
    with tempfile.TemporaryDirectory() as tmp, database() as (sql, dsn):
        directory = Path(tmp)
        with service(directory, dsn) as client:
            replay, original, revision = exercise(client, sql)
        with service(directory, dsn) as restarted:
            restarted.revision = revision
            assert restarted.request("record_usage", replay) == original
            assert len(restarted.read("invoices")) == 2
        with service(directory, dsn, installation="456") as isolated:
            assert isolated.read("snapshot")["accounts"] == {}
            assert isolated.read("audit") == []
            assert isolated.read("invoices") == {}
    print("Billing transport, CAS, replay, periods, credit, grace, settlement and isolation tests passed.")


if __name__ == "__main__":
    main()
