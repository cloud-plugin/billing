//! Deterministic quotes for a single period. All money is in minor units.
//! The caller owns calendar boundaries, metering order, discounts, eligibility
//! and the transaction that consumes prepaid credit. Quoting has no side effects.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const BASIS: u64 = 10_000;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Pricing schema version, independent of the catalog revision.
    #[schemars(range(min = 1, max = 1))]
    pub version: u32,
    #[schemars(regex(pattern = "^[a-z]{3}$"))]
    pub currency: String,
    pub interval: Interval,
    /// Use an explicit zero amount for a free plan.
    #[schemars(length(min = 1, max = 128))]
    pub charges: Vec<Charge>,
    /// Percentage of the subtotal, in basis points. Applied before discount_amount.
    #[serde(default)]
    #[schemars(range(max = 10000))]
    pub discount_bps: u16,
    #[serde(default)]
    pub discount_amount: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Interval {
    Month,
    Year,
    Once,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Charge {
    /// Flat amount for one complete month or year.
    Recurring { amount: u64 },
    /// Billed once on activation, even for a partial first period.
    OneTime { amount: u64 },
    Seats {
        #[serde(default)]
        included: u64,
        unit_amount: u64,
    },
    Metered {
        #[schemars(regex(pattern = "^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$"))]
        metric: String,
        aggregation: Aggregation,
        #[serde(default)]
        included: u64,
        unit_amount: u64,
    },
    /// Graduated pricing. The included units are removed before applying tiers.
    Tiered {
        #[schemars(regex(pattern = "^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$"))]
        metric: String,
        aggregation: Aggregation,
        #[serde(default)]
        included: u64,
        #[schemars(length(min = 1, max = 128))]
        tiers: Vec<Tier>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Tier {
    /// Cumulative upper bound in billable units. Only the last tier is unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_to: Option<u64>,
    pub unit_amount: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Aggregation {
    Sum,
    Max,
    Last,
    /// Arithmetic mean of equally weighted samples. Round only the final line.
    Average,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Usage {
    pub seats: u64,
    /// Samples for this period in chronological order. Missing metrics count as zero.
    pub metrics: BTreeMap<String, Vec<u64>>,
    pub first_period: bool,
    /// Available prepaid balance in the same currency as the plan.
    pub prepaid: u64,
    /// Scales recurring and seat charges only. Metered data covers actual consumption.
    pub proration: Option<Proration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Proration {
    pub used: u64,
    #[schemars(range(min = 1))]
    pub period: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub currency: String,
    pub subtotal: u64,
    pub discount: u64,
    pub credit_used: u64,
    pub credit_remaining: u64,
    pub total: u64,
    /// Same order as the immutable charges of the selected plan revision.
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub charge_index: u32,
    /// Billable units after allowances. For fractional averages, add remainder/divisor.
    pub units: u64,
    pub remainder: u64,
    pub divisor: u64,
    /// Prorated amount before invoice-level discounts and credits.
    pub amount: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PricingError {
    #[error("unsupported pricing version")]
    Version,
    #[error("invalid plan, interval or discount")]
    Plan,
    #[error("invalid or duplicate metric")]
    Metric,
    #[error("tiers must increase and end in one unbounded tier")]
    Tiers,
    #[error("invalid proration")]
    Proration,
    #[error("usage contains an unknown metric")]
    Usage,
    #[error("billing quantity or amount is out of range")]
    Overflow,
}

impl Plan {
    pub fn validate(&self) -> Result<(), PricingError> {
        if self.version != 1 {
            return Err(PricingError::Version);
        }
        if self.currency.len() != 3
            || !self.currency.bytes().all(|b| b.is_ascii_lowercase())
            || !(1..=128).contains(&self.charges.len())
            || u64::from(self.discount_bps) > BASIS
        {
            return Err(PricingError::Plan);
        }
        let mut metrics = BTreeSet::new();
        for charge in &self.charges {
            if self.interval == Interval::Once && !matches!(charge, Charge::OneTime { .. }) {
                return Err(PricingError::Plan);
            }
            if let Some(metric) = charge.metric()
                && (!(1..=128).contains(&metric.len())
                    || !metric.as_bytes()[0].is_ascii_alphanumeric()
                    || !metric
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
                    || !metrics.insert(metric))
            {
                return Err(PricingError::Metric);
            }
            if let Charge::Tiered { tiers, .. } = charge {
                if !(1..=128).contains(&tiers.len())
                    || tiers.last().is_none_or(|t| t.up_to.is_some())
                {
                    return Err(PricingError::Tiers);
                }
                let mut lower = 0;
                for tier in &tiers[..tiers.len() - 1] {
                    let upper = tier.up_to.ok_or(PricingError::Tiers)?;
                    if upper <= lower || upper == u64::MAX {
                        return Err(PricingError::Tiers);
                    }
                    lower = upper;
                }
            }
        }
        Ok(())
    }

    pub fn quote(&self, usage: &Usage) -> Result<Quote, PricingError> {
        self.validate()?;
        if let Some(p) = usage.proration
            && (p.period == 0 || p.used > p.period || self.interval == Interval::Once)
        {
            return Err(PricingError::Proration);
        }
        if usage
            .metrics
            .keys()
            .any(|name| !self.charges.iter().any(|c| c.metric() == Some(name)))
        {
            return Err(PricingError::Usage);
        }

        let mut lines = Vec::with_capacity(self.charges.len());
        let mut subtotal = 0_u64;
        for (index, charge) in self.charges.iter().enumerate() {
            let quantity = charge.quantity(usage, self.interval)?;
            let amount = charge.amount(quantity, usage.proration)?;
            subtotal = subtotal.checked_add(amount).ok_or(PricingError::Overflow)?;
            lines.push(Line {
                charge_index: u32::try_from(index).map_err(|_| PricingError::Overflow)?,
                units: quantity.units,
                remainder: quantity.remainder,
                divisor: quantity.divisor,
                amount,
            });
        }
        let percent = scale(subtotal, self.discount_bps.into(), BASIS)?;
        let discount = percent + self.discount_amount.min(subtotal - percent);
        let due = subtotal - discount;
        let credit_used = usage.prepaid.min(due);
        Ok(Quote {
            currency: self.currency.clone(),
            subtotal,
            discount,
            credit_used,
            credit_remaining: usage.prepaid - credit_used,
            total: due - credit_used,
            lines,
        })
    }
}

/// A product of two u64s fits in u128. Round half up using the remainder,
/// avoiding an overflowing addition to the product near the u128 limit.
fn scale(value: u64, multiplier: u64, divisor: u64) -> Result<u64, PricingError> {
    let numerator = u128::from(value) * u128::from(multiplier);
    let divisor = u128::from(divisor);
    let rounded = numerator / divisor + u128::from(numerator % divisor >= divisor.div_ceil(2));
    u64::try_from(rounded).map_err(|_| PricingError::Overflow)
}

#[derive(Clone, Copy)]
struct Quantity {
    units: u64,
    remainder: u64,
    divisor: u64,
}

impl Quantity {
    fn whole(units: u64) -> Self {
        Self {
            units,
            remainder: 0,
            divisor: 1,
        }
    }

    fn from_samples(
        samples: &[u64],
        aggregation: Aggregation,
        included: u64,
    ) -> Result<Self, PricingError> {
        if samples.is_empty() {
            return Ok(Self::whole(0));
        }
        let value = match aggregation {
            Aggregation::Last => samples[samples.len() - 1],
            Aggregation::Max => samples.iter().copied().max().unwrap_or_default(),
            Aggregation::Sum => samples
                .iter()
                .try_fold(0_u64, |sum, &sample| sum.checked_add(sample))
                .ok_or(PricingError::Overflow)?,
            Aggregation::Average => {
                let divisor = u64::try_from(samples.len()).map_err(|_| PricingError::Overflow)?;
                // At most u64::MAX samples of at most u64::MAX each.
                let sum: u128 = samples.iter().copied().map(u128::from).sum();
                let billable = sum.saturating_sub(u128::from(included) * u128::from(divisor));
                return Ok(Self {
                    units: u64::try_from(billable / u128::from(divisor))
                        .map_err(|_| PricingError::Overflow)?,
                    remainder: u64::try_from(billable % u128::from(divisor))
                        .map_err(|_| PricingError::Overflow)?,
                    divisor,
                });
            }
        };
        Ok(Self::whole(value.saturating_sub(included)))
    }

    fn rated(self, price: u64) -> Result<u64, PricingError> {
        let fraction = scale(self.remainder, price, self.divisor)?;
        self.units
            .checked_mul(price)
            .and_then(|a| a.checked_add(fraction))
            .ok_or(PricingError::Overflow)
    }

    fn graduated(self, tiers: &[Tier]) -> Result<u64, PricingError> {
        let mut amount = 0_u64;
        let mut lower = 0;
        for tier in tiers {
            let upper = tier.up_to.unwrap_or(u64::MAX);
            // A fraction at an exact tier boundary is charged at the next rate.
            let last = self.units < upper || (self.units == upper && self.remainder == 0);
            let quantity = Self {
                units: self.units.min(upper) - lower,
                remainder: if last { self.remainder } else { 0 },
                divisor: self.divisor,
            };
            amount = amount
                .checked_add(quantity.rated(tier.unit_amount)?)
                .ok_or(PricingError::Overflow)?;
            if last {
                return Ok(amount);
            }
            lower = upper;
        }
        Err(PricingError::Tiers)
    }
}

impl Charge {
    pub fn metric(&self) -> Option<&str> {
        match self {
            Self::Metered { metric, .. } | Self::Tiered { metric, .. } => Some(metric),
            _ => None,
        }
    }

    fn quantity(&self, usage: &Usage, interval: Interval) -> Result<Quantity, PricingError> {
        Ok(match self {
            Self::Recurring { .. } => Quantity::whole(1),
            Self::OneTime { .. } => {
                Quantity::whole(u64::from(usage.first_period || interval == Interval::Once))
            }
            Self::Seats { included, .. } => Quantity::whole(usage.seats.saturating_sub(*included)),
            Self::Metered {
                metric,
                aggregation,
                included,
                ..
            }
            | Self::Tiered {
                metric,
                aggregation,
                included,
                ..
            } => {
                let samples = usage.metrics.get(metric).map_or(&[][..], Vec::as_slice);
                Quantity::from_samples(samples, *aggregation, *included)?
            }
        })
    }

    fn amount(
        &self,
        quantity: Quantity,
        proration: Option<Proration>,
    ) -> Result<u64, PricingError> {
        let full = match self {
            Self::OneTime { amount } => return quantity.rated(*amount),
            Self::Metered { unit_amount, .. } => return quantity.rated(*unit_amount),
            Self::Tiered { tiers, .. } => return quantity.graduated(tiers),
            Self::Seats { unit_amount, .. } => quantity.rated(*unit_amount)?,
            Self::Recurring { amount } => *amount,
        };
        match proration {
            Some(p) => scale(full, p.used, p.period),
            None => Ok(full),
        }
    }
}

#[cfg(test)]
mod tests;
