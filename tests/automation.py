"""Advance a disposable ledger only, let the real background task close a period."""
from pathlib import Path
import tempfile
import time
from billing import database, service, ACCOUNT, SUB, SCOPE, SUBJECT, age_period

with tempfile.TemporaryDirectory() as tmp, database() as (sql, dsn):
    with service(Path(tmp), dsn) as c:
        config = dict(enabled=True, providers=[], invoice_terms_days=7, grace_days=2,
                      automation={"period_close_delay_seconds": 0, "reconcile_seconds": 60})
        c.request("configure", c.intent(dict(config, automation={"reconcile_seconds": 901})), 422)
        c.write("configure", config)
        c.write("register_account", dict(id=ACCOUNT, scope="workspace", scope_id=SCOPE,
                                          currency="eur", country="DE", buyer_kind="business"))
        for plan_id, interval, charge, sub in [("setup","once","one_time","421"),("monthly","month","recurring",SUB)]:
            plan = dict(version=1,currency="eur",interval=interval,charges=[dict(type=charge,amount=600)])
            c.write("publish_offer", dict(id=plan_id, revision=1, name=plan_id, plan=plan, trial_days=0,
                                          limits={"seats":3}))
            tariff=dict(offer=plan_id,revision=1)
            enrollment=dict(id=sub,account=ACCOUNT,tariff=tariff,seats=1)
            if interval=="once":
                coupon=dict(tariff=tariff,discount_bps=2500,periods=1,
                            expires_at=int(time.time())+600,max_redemptions=3)
                c.write("configure",dict(config,coupons={"FIRST":coupon}))
                enrollment["coupon"]="FIRST"
                assert c.read("quote",dict(tariff=tariff,usage={},coupon="FIRST"))["total"]==450
            result = c.write("subscribe", enrollment)
            if interval=="once":
                assert not result["eligible"]
                subject={"subscription":sub}
                c.request("subscribe",c.intent(dict(enrollment,id="422")),409)
                c.write("configure",config)
                invoice = c.write("close_period", subject)
                assert invoice["quote"]["total"]==450
                assert not c.read("entitlement", subject)["eligible"]
                c.write("settle_invoice", dict(invoice=invoice["id"],currency="eur",amount=450,reference="bank1"))
                assert c.read("entitlement",subject)["eligible"]
                c.write("cancel",subject)
                assert not c.read("entitlement",subject)["eligible"]
        c.write("configure",dict(config,retired_offers=["monthly@1"],suspended_accounts=[ACCOUNT]))
        assert not c.read("entitlement",SUBJECT)["eligible"]
        c.request("subscribe",c.intent(dict(enrollment,id="999")),403)
        c.write("configure",dict(config,retired_offers=["monthly@1"]))
        assert c.read("entitlement",SUBJECT)["eligible"]
        c.request("subscribe",c.intent(dict(enrollment,id="999")),403)
        age_period(sql,SUB)
        deadline=time.monotonic()+25
        while time.monotonic()<deadline:
            result=c.request("invoices")
            if len(result["result"])==2:
                break
            time.sleep(.25)
        assert len(result["result"])==2
        c.revision=result["revision"]
        assert c.read("audit")[0]["actor"]=="billing-worker"
        assert c.read("entitlement",SUBJECT)["eligible"]
        assert c.read("snapshot")["subscriptions"][SUB]["period"]==2
        assert c.read("invoices")[SUB+"-1"]["quote"]["total"]==600
        print("One-time settlement, cancellation and automatic period close passed.")
