"""Integration with local Cloud config-serve, the Cloud fixture IdP and Billing.

Build the Core server with the postgres feature in SPITZLI_CLOUD_SOURCE first.
This test accepts no externally supplied database, issuer or billing endpoint.
"""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
from urllib.error import HTTPError
from urllib.parse import urlparse
from urllib.request import Request

from billing import ACCOUNT, LOCAL, ROOT, SCOPE, SUB, SUBJECT, database, eventually, service

CORE = Path(os.getenv("SPITZLI_CLOUD_SOURCE", ROOT.parent / "cloud-stripe-operator")).resolve()
SERVER = Path(os.getenv("SPITZLI_CORE_SERVER", CORE / "target/debug/server")).resolve()
ENV = {key: value for key, value in os.environ.items()
       if key in {"PATH", "HOME", "LANG", "TMPDIR", "XDG_CACHE_HOME"}}
# Keep disposable credentials in the parent/child pipe. Reuse the Core's issuer
# and staff verification fixtures instead of minting our own authentication.
ISSUER = """
import {startIssuer} from "./tests/issuer.ts";
const issuer = startIssuer();
const audience = "sandbox-staff";
const client_id = "sandbox-staff-client";
const subject = "staff-fixture";
const staff = (sub) => issuer.userInfoToken(sub, audience, {azp: client_id}, {
  email_verified: true, "urn:zitadel:iam:user:resourceowner:id": "staff",
});
const step = (age) => issuer.token(subject, client_id, undefined, 300, {
  azp: client_id, auth_time: Math.floor(Date.now()/1000)-age, amr:["pwd","mfa"],
});
console.log(JSON.stringify({
  identity: { issuer: issuer.origin, audience, client_id, subjects: [subject],
    userinfo_url: issuer.origin + "/userinfo",
    required_userinfo_claim: {name:"urn:zitadel:iam:user:resourceowner:id",value:"staff"} },
  staff:staff(subject), other:staff("not-on-list"), fresh:step(10), stale:step(800),
}));
"""


@contextmanager
def child(cmd, **kwargs):
    process = subprocess.Popen(cmd, cwd=CORE, **kwargs)
    try:
        yield process
    finally:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def migrate(sql, admin):
    for role in ["api", "worker", "builder", "reporter", "reveal", "operator_reveal"]:
        sql(f"CREATE ROLE spitzli_{role} NOLOGIN;")
    subprocess.run([SERVER, "migrate"], cwd=CORE, check=True, stdout=subprocess.DEVNULL,
                   env={**ENV, "CLOUD_ADMIN_DSN": admin}, timeout=90)
    password = secrets.token_hex(24)
    sql(f"""\\connect cloud
        CREATE ROLE sandbox_config LOGIN PASSWORD '{password}';
        GRANT USAGE ON SCHEMA public TO sandbox_config;
        GRANT SELECT ON cloud_schema,installation_config TO sandbox_config;
        GRANT EXECUTE ON FUNCTION persist_billing_decision(bigint,bigint,text,jsonb),read_billing_policy(),change_billing_policy(bigint,jsonb,text),
          expire_customer_invitations(text),bound_file_destinations(),read_saas_control(),
          change_saas_control(bigint,text,text,jsonb,bytea,text),
          save_installation_config(bigint,jsonb,jsonb,text,text,text[]),
          operator_revoke_unlisted_viewer_grants(text,text[],text) TO sandbox_config;
    """)
    version = int(sql("\\connect cloud\nSELECT max(version) FROM cloud_schema;"))
    assert version >= 74
    if version >= 76:
        # config-serve reads operator IAM at startup, even for a billing-only test.
        sql("\\connect cloud\nGRANT EXECUTE ON FUNCTION read_operator_iam() TO sandbox_config;")
    return f"postgresql://sandbox_config:{password}@127.0.0.1:{urlparse(admin).port}/cloud"


@contextmanager
def operator(directory, dsn, billing, approvals=None):
    with child(["bun", "-e", ISSUER], env=ENV, stdout=subprocess.PIPE, text=True) as issuer:
        data = json.loads(issuer.stdout.readline())
        config = directory / "operator.json"
        config.write_text(json.dumps({"operator_identity": data["identity"]}))
        config.chmod(0o600)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            address = "127.0.0.1:" + str(sock.getsockname()[1])
        env = {**ENV, "CLOUD_CONFIG_DSN": dsn, "CLOUD_CONFIG_LISTEN": address,
               "CLOUD_BILLING_ADDRESS": billing.base.removeprefix("http://"),
               "CLOUD_BILLING_INSTALLATION": billing.installation,
               "CLOUD_BILLING_TOKEN_FILE": str(directory / "gateway")}
        if approvals:
            env["CLOUD_BILLING_DEPENDENCIES_FILE"] = str(approvals)
        command = [SERVER, "--config", config]
        subprocess.run([*command, "config-import"], env=env, cwd=CORE, check=True, stdout=subprocess.DEVNULL)
        with child([*command, "config-serve"], env=env, stdout=subprocess.DEVNULL) as process:
            def call(action, body=None, *, status=200, who="staff", step=None, revision=None):
                if process.poll() is not None:
                    raise RuntimeError("config-serve stopped prematurely")
                headers = {"Content-Type": "application/json"}
                if who:
                    headers["Authorization"] = "Bearer " + data[who]
                if step:
                    headers["x-spitzli-step-up"] = data[step]
                if revision is not None:
                    headers["If-Match"] = f'"{revision}"'
                verb = "GET" if body is None else "PUT" if action == "policy" else "POST"
                request = Request(f"http://{address}/v1/operator/billing/{action}",
                                  json.dumps(body).encode() if body is not None else None, headers, method=verb)
                try:
                    response = LOCAL.open(request, timeout=8)
                except HTTPError as exc:
                    response = exc
                with response:
                    assert response.status == status, (action, response.status, status)
                    if status == 200:
                        result = json.load(response)
                        assert response.headers["cache-control"] == "no-store"
                        if action == "policy":
                            assert response.headers["etag"] == f'"{result["revision"]}"'
                        else:
                            assert len(response.headers.get("x-request-id", "")) == 32
                        return result

            eventually(lambda: call("policy", who=None, status=401))
            def through_browser():
                subprocess.run(["bun", str(ROOT / "tests/operator.ts"), str(CORE),
                                f"http://{address}", str(directory)], input=data["staff"],
                               text=True, check=True, timeout=30, cwd=CORE, env=ENV)
            call.through_browser = through_browser
            yield call


def exercise(call, client, sql):
    assert call("policy") == {"revision": 0, "policy": None}
    call("policy", who="other", status=403)
    call("describe", {}, status=403)
    policy = {"enabled": True, "installation_id": "123", "actions": ["describe", "snapshot", "configure"], "grants": []}
    for step in (None, "stale"):
        call("policy", policy, step=step, revision=0, status=403)
    call("policy", policy, step="fresh", status=428)
    call("policy", dict(policy, installation_id="456"), step="fresh", revision=0, status=422)
    assert call("policy", policy, step="fresh", revision=0)["revision"] == 1
    call("policy", policy, step="fresh", revision=0, status=412)
    assert call("describe", {}) == client.request("describe")
    assert call("snapshot", {})["revision"] == 0
    call("audit", {}, status=403)
    cfg = {"enabled": True, "providers": [], "invoice_terms_days": 14, "grace_days": 3}
    first = client.intent(cfg)
    assert call("configure", first)["revision"] == 1
    assert call("configure", first)["revision"] == 1
    client.revision = 1
    client.request("configure", first, 409)  # same operation with another actor
    assert json.loads(client.read("audit")[0]["actor"])[1] == "staff-fixture"
    call.through_browser()
    client.revision += 1
    assert client.read("snapshot")["settings"]["grace_days"] == 6
    # This second policy restricts the subscription to a particular account,
    # scope and offer revision and caps the limits returned by the plugin.
    grant = dict(SUBJECT, account=ACCOUNT, scope="organization", scope_id=SCOPE,
                 offer="pro", offer_revision=1, limits={"storage": 5})
    policy["actions"] += ["register_account", "publish_offer", "subscribe", "entitlement"]
    policy["grants"] = [grant]
    assert call("policy", policy, step="fresh", revision=1)["revision"] == 2

    def write(method, data):
        result = call(method, client.intent(data))
        client.revision += 1
        assert result["revision"] == client.revision

    write("register_account", {"id": ACCOUNT, "scope": "organization", "scope_id": SCOPE,
          "currency": "eur", "country": "DE", "buyer_kind": "consumer"})
    write("publish_offer", {"id": "pro", "name": "Pro", "revision": 1, "trial_days": 0,
          "limits": {"storage": 20, "users": 10}, "payment": None,
          "plan": {"version": 1, "interval": "month", "currency": "eur",
                   "charges": [{"type": "recurring", "amount": 900}]}})
    write("subscribe", {"id": SUB, "account": ACCOUNT, "tariff": {"offer": "pro", "revision": 1}, "seats": 3})
    decision = call("entitlement", SUBJECT)
    assert decision["policy_revision"] == 2 and decision["billing_revision"] == client.revision
    assert decision["result"]["granted"] and decision["result"]["limits"] == {"storage": 5}
    policy["grants"] = [dict(grant, scope_id="987")]
    call("policy", policy, step="fresh", revision=2)
    denied = call("entitlement", SUBJECT)["result"]
    assert not denied["granted"] and denied["limits"] == {}
    def db(command):
        return sql("\\connect cloud\n" + command)
    db("INSERT INTO organizations(id) VALUES(1001); INSERT INTO projects(id,organization,quota) VALUES(201,1001,4),(202,1001,4);")
    def reserve(project):
        return db(f"WITH used AS (UPDATE projects SET reserved=reserved+1 WHERE id={project} AND reserved<quota RETURNING id) SELECT count(*) FROM used;")
    grant=dict(subscription="451",scope="project",scope_id="201",account="351",offer="app",offer_revision=1,limits={"apps":1})
    policy["grants"]=[grant]
    call("policy",dict(policy, grants=[grant,dict(grant,subscription="452")]),step="fresh",revision=3,status=422)
    call("policy",policy,step="fresh",revision=3)
    assert reserve(201)=="0" and reserve(202)=="1"
    write("register_account",dict(id="351",scope="project",scope_id="201",currency="eur",country="DE",buyer_kind="business"))
    write("publish_offer",dict(id="app",name="Hosting",revision=1,trial_days=0,limits={"apps":5},
          plan={"version":1,"interval":"month","currency":"eur","charges":[{"type":"recurring","amount":900}]}))
    write("subscribe",dict(id="451",account="351",tariff={"offer":"app","revision":1},seats=1))
    caps=call("entitlement",{"subscription":"451"})["result"]
    assert caps["granted"] and caps["limits"]=={"apps":1}
    assert reserve(201)=="1" and reserve(201)=="0"
    db("UPDATE projects SET reserved=reserved-1 WHERE id=201;")
    write("configure",dict(cfg, suspended_accounts=["351"]))
    assert not call("entitlement", {"subscription":"451"})["result"]["granted"]
    assert reserve(201)=="0"
    write("configure",cfg)
    assert call("entitlement", {"subscription":"451"})["result"]["granted"]
    assert reserve(201)=="1"
    call("policy", dict(policy, enabled=False), step="fresh", revision=4)
    assert reserve(201)=="1"
    call("describe", {}, status=403)


def main():
    if not SERVER.is_file():
        raise RuntimeError("Build the Core server with PostgreSQL first or set SPITZLI_CORE_SERVER")
    subprocess.run(["cargo", "build", "--locked", "--offline", "--bin", "cloud-plugin-billing"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp, database(core=True) as (sql, dsn, admin):
        directory = Path(tmp)
        config_dsn = migrate(sql, admin)
        with service(directory, dsn) as client, operator(directory, config_dsn, client) as call:
            exercise(call, client, sql)
        assert sql("\\connect cloud\nSELECT count(*) FROM billing_policy_history WHERE subject='staff-fixture';") == "5"
    print("Cloud config-serve, local IdP, operator MFA policy, billing dispatch and entitlement caps passed.")


if __name__ == "__main__":
    main()
