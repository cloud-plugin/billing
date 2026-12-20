use super::*;
use serde_json::{Value, json};

fn plan(charges: Value) -> Plan {
    serde_json::from_value(json!({
        "version":1,"currency":"eur","interval":"month","charges":charges
    }))
    .unwrap()
}

fn usage(values: &[u64]) -> Usage {
    Usage {
        metrics: BTreeMap::from([("storage".into(), values.to_vec())]),
        ..Usage::default()
    }
}

#[test]
fn monthly_hybrid_first_and_renewal_periods() {
    let mut p = plan(json!([
        {"type":"recurring","amount":901},
        {"type":"one_time","amount":500},
        {"type":"seats","included":2,"unit_amount":100},
        {"type":"metered","metric":"storage","aggregation":"sum","included":100,"unit_amount":3}
    ]));
    p.discount_bps = 1250;
    p.discount_amount = 10;
    let u = Usage {
        seats: 5,
        first_period: true,
        prepaid: 90,
        proration: Some(Proration {
            used: 15,
            period: 30,
        }),
        ..usage(&[45, 60])
    };
    let q = p.quote(&u).unwrap();
    assert_eq!(
        q.lines.iter().map(|l| l.amount).collect::<Vec<_>>(),
        [451, 500, 150, 15]
    );
    assert_eq!(
        (
            q.subtotal,
            q.discount,
            q.credit_used,
            q.credit_remaining,
            q.total
        ),
        (1116, 150, 90, 0, 876)
    );
    let renewal = p
        .quote(&Usage {
            seats: 5,
            ..usage(&[0])
        })
        .unwrap();
    assert_eq!(renewal.lines[1].amount, 0);
    assert_eq!(renewal.subtotal, 1201);
    assert_eq!(
        serde_json::from_value::<Quote>(serde_json::to_value(&q).unwrap()).unwrap(),
        q
    );
}

#[test]
fn annual_seats_and_credit_cap() {
    let mut p = plan(json!([{"type":"seats","included":2,"unit_amount":33}]));
    p.interval = Interval::Year;
    for (seats, charge) in [(0, 0), (2, 0), (3, 17), (5, 50)] {
        let q = p
            .quote(&Usage {
                seats,
                prepaid: 100,
                proration: Some(Proration {
                    used: 183,
                    period: 366,
                }),
                ..Usage::default()
            })
            .unwrap();
        assert_eq!(
            (q.subtotal, q.total, q.credit_remaining),
            (charge, 0, 100 - charge)
        );
    }
}

#[test]
fn one_time_and_free_plans() {
    let mut p = plan(json!([{"type":"one_time","amount":499}]));
    p.interval = Interval::Once;
    assert_eq!(p.quote(&Usage::default()).unwrap().total, 499);
    assert_eq!(
        p.quote(&Usage {
            proration: Some(Proration { used: 1, period: 2 }),
            ..Usage::default()
        }),
        Err(PricingError::Proration)
    );
    p.charges = vec![Charge::Recurring { amount: 0 }];
    assert_eq!(p.validate(), Err(PricingError::Plan));
    p.interval = Interval::Month;
    assert_eq!(p.quote(&Usage::default()).unwrap().total, 0);
}

#[test]
fn aggregation_and_allowances_keep_fractional_units() {
    for (op, expected) in [("sum", 21), ("max", 12), ("last", 0), ("average", 1)] {
        let p = plan(
            json!([{"type":"metered","metric":"storage","aggregation":op,"included":3,"unit_amount":3}]),
        );
        assert_eq!(p.quote(&usage(&[2, 7, 1])).unwrap().total, expected);
        assert_eq!(p.quote(&usage(&[])).unwrap().total, 0);
        assert_eq!(p.quote(&Usage::default()).unwrap().total, 0);
    }
    let p = plan(
        json!([{"type":"metered","metric":"storage","aggregation":"average","included":3,"unit_amount":3}]),
    );
    let q = p.quote(&usage(&[4, 3])).unwrap();
    assert_eq!(
        (
            q.lines[0].units,
            q.lines[0].remainder,
            q.lines[0].divisor,
            q.total
        ),
        (0, 1, 2, 2)
    );
    assert_eq!(p.quote(&usage(&[1, 2])).unwrap().total, 0);
}

#[test]
fn graduated_tiers_and_fractional_boundaries() {
    let p = plan(
        json!([{"type":"tiered","metric":"storage","aggregation":"average","included":2,
        "tiers":[{"up_to":2,"unit_amount":10},{"up_to":7,"unit_amount":5},{"unit_amount":1}]}]),
    );
    for (samples, expected) in [
        ([1, 1], 0),
        ([2, 4], 10),
        ([4, 4], 20),
        ([4, 5], 23),
        ([9, 9], 45),
        ([9, 10], 46),
        ([20, 20], 56),
    ] {
        assert_eq!(p.quote(&usage(&samples)).unwrap().total, expected);
    }
}

#[test]
fn rejects_malformed_pricing_and_usage() {
    let mut p = plan(json!([{"type":"recurring","amount":1}]));
    for (used, period) in [(0, 0), (2, 1)] {
        assert_eq!(
            p.quote(&Usage {
                proration: Some(Proration { used, period }),
                ..Usage::default()
            }),
            Err(PricingError::Proration)
        );
    }
    assert_eq!(p.quote(&usage(&[1])), Err(PricingError::Usage));
    p.version = 2;
    assert_eq!(p.validate(), Err(PricingError::Version));
    p.version = 1;
    p.discount_bps = 10001;
    assert_eq!(p.validate(), Err(PricingError::Plan));
    p.discount_bps = 0;
    p.currency = "EUR".into();
    assert_eq!(p.validate(), Err(PricingError::Plan));
    assert_eq!(plan(json!([])).validate(), Err(PricingError::Plan));
    for malformed in [
        json!({"type":"recurring","amount":1.5}),
        json!({"type":"recurring","amount":1,"extra":2}),
        json!({"type":"one_time","amount":-42}),
    ] {
        assert!(serde_json::from_value::<Charge>(malformed).is_err());
    }
    assert!(serde_json::from_value::<Usage>(json!({"unapproved_credit":123})).is_err());
    let schema = serde_json::to_value(schemars::schema_for!(Plan)).unwrap();
    assert_eq!(schema["properties"]["discount_bps"]["maximum"], 10000);
}

#[test]
fn rejects_incomplete_tiers_and_invalid_metrics() {
    let tier = |up_to: Option<u64>| Tier {
        up_to,
        unit_amount: 2,
    };
    for limits in [
        vec![],
        vec![Some(5)],
        vec![Some(0), None],
        vec![Some(4), Some(4), None],
        vec![Some(5), Some(2), None],
        vec![None, None],
        vec![Some(u64::MAX), None],
    ] {
        let mut p = plan(json!([]));
        p.charges.push(Charge::Tiered {
            metric: "m".into(),
            aggregation: Aggregation::Sum,
            included: 0,
            tiers: limits.into_iter().map(tier).collect(),
        });
        assert_eq!(p.validate(), Err(PricingError::Tiers));
    }
    let metric = |m: &str| json!({"type":"metered","metric":m,"aggregation":"max","unit_amount":2});
    for charges in [
        json!([metric("")]),
        json!([metric("inv alid")]),
        json!([metric("a"), metric("a")]),
    ] {
        assert_eq!(plan(charges).validate(), Err(PricingError::Metric));
    }
}

#[test]
fn arithmetic_limits_never_wrap() {
    let max = u64::MAX;
    let mut p = plan(json!([{"type":"recurring","amount":max}]));
    p.discount_bps = 10000;
    p.discount_amount = max;
    let q = p
        .quote(&Usage {
            prepaid: max,
            proration: Some(Proration {
                used: max,
                period: max,
            }),
            ..Usage::default()
        })
        .unwrap();
    assert_eq!(
        (q.subtotal, q.discount, q.credit_remaining, q.total),
        (max, max, max, 0)
    );
    p.charges.push(Charge::Recurring { amount: 1 });
    assert_eq!(p.quote(&Usage::default()), Err(PricingError::Overflow));
    let p =
        plan(json!([{"type":"metered","metric":"storage","aggregation":"sum","unit_amount":2}]));
    assert_eq!(p.quote(&usage(&[max])), Err(PricingError::Overflow));
    assert_eq!(p.quote(&usage(&[max, 1])), Err(PricingError::Overflow));
    let p = plan(
        json!([{"type":"metered","metric":"storage","aggregation":"average","unit_amount":1}]),
    );
    assert_eq!(p.quote(&usage(&[max, max])).unwrap().total, max);
}
