//! Storage-independent request comparison using the retained analysis arithmetic.
use crate::valuation::{
    MetricCoverage, RawUsage, ValuationMissingReason, amount_only, reference_bounds_semantics,
    reference_usage_semantics,
};
use hiroute_domain::ObservationQueryError as Error;
use hiroute_domain::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ApiComparisonPricingV1 {
    pub source_id: String,
    pub source_digest: String,
    pub model_id: String,
    pub standard_tokens: bool,
    pub semantics: UsageSemanticsV1,
}
impl ApiComparisonPricingV1 {
    pub fn from_execution(pricing: &ExecutionPricingEvidenceV1) -> Option<Self> {
        if pricing.validate().is_err() {
            return None;
        }
        let quote = pricing.quote.as_ref()?;
        Some(Self {
            source_id: quote.exact_target.source_id.clone(),
            source_digest: quote.exact_target.source_identity_digest.to_string(),
            model_id: model_key(&quote.exact_target.model_identity).into(),
            standard_tokens: quote.billing_context == PriceBillingContextV1::StandardTokens,
            semantics: pricing.usage_semantics,
        })
    }
}
pub struct ApiComparisonInputV1 {
    pub request_id: String,
    pub anchor_id: String,
    pub terminal: bool,
    pub partial: bool,
    pub accepted_ordinal: Option<u64>,
    pub traffic: String,
    pub ordinal: Option<u64>,
    pub pricing: Option<ApiComparisonPricingV1>,
    pub usage: RawUsage,
}
#[derive(Default)]
pub struct RequestCost {
    pub id: String,
    pub anchor: String,
    pub attempts: u64,
    pub complete: bool,
    pub known: Option<u64>,
    pub known_seen: bool,
    pub missing_price: u64,
    pub missing_usage: u64,
    pub pending: bool,
    pub reference: Option<u64>,
    pub reference_bounds: Option<(u64, u64)>,
}
pub struct Comparison {
    pub requests: BTreeMap<String, RequestCost>,
    pub excluded: u64,
    pub used: BTreeSet<String>,
}

/// One source/model price index and exact request accumulator shared by both stores.
pub struct ApiComparisonAccumulator<'a> {
    index: HashMap<(&'a str, &'a str, &'a str), &'a ApiEquivalentPriceV1>,
    reference: Option<&'a ApiEquivalentPriceV1>,
    data: Comparison,
    excluded: BTreeSet<String>,
    validated_prices: BTreeSet<&'a str>,
    validated_reference: bool,
}
impl<'a> ApiComparisonAccumulator<'a> {
    pub fn new(
        prices: &'a [ApiEquivalentPriceV1],
        reference: Option<&'a ApiEquivalentPriceV1>,
        currency: &str,
    ) -> Self {
        let mut index = HashMap::new();
        for p in prices {
            if p.quote.currency != currency {
                continue;
            }
            let target = &p.quote.exact_target;
            index
                .entry((
                    target.source_id.as_str(),
                    target.source_identity_digest.as_str(),
                    model_key(&target.model_identity),
                ))
                .or_insert(p);
            if let Some(id) = &p.execution_model_configuration_id {
                index
                    .entry((
                        target.source_id.as_str(),
                        target.source_identity_digest.as_str(),
                        id.as_str(),
                    ))
                    .or_insert(p);
            }
        }
        Self {
            index,
            reference,
            data: Comparison {
                requests: BTreeMap::new(),
                excluded: 0,
                used: BTreeSet::new(),
            },
            excluded: BTreeSet::new(),
            validated_prices: BTreeSet::new(),
            validated_reference: false,
        }
    }
    pub fn add(&mut self, input: ApiComparisonInputV1) -> Result<(), Error> {
        if input.traffic != "normal" {
            if self.excluded.insert(input.request_id) {
                self.data.excluded += 1;
            }
            return Ok(());
        }
        let c = self
            .data
            .requests
            .entry(input.request_id.clone())
            .or_insert(RequestCost {
                id: input.request_id,
                anchor: input.anchor_id,
                complete: input.terminal && !input.partial,
                known: Some(0),
                ..Default::default()
            });
        c.attempts += u64::from(input.ordinal.is_some());
        let identity = input.pricing.as_ref();
        let price = identity
            .filter(|id| id.standard_tokens)
            .and_then(|id| {
                self.index.get(&(
                    id.source_id.as_str(),
                    id.source_digest.as_str(),
                    id.model_id.as_str(),
                ))
            })
            .copied();
        if let Some((identity, price)) = identity.zip(price) {
            if self.validated_prices.insert(price.binding_id.as_str()) {
                crate::valuation::validate_quote(&price.quote).map_err(|_| Error::InvalidQuery)?;
            }
            self.data.used.insert(price.binding_id.clone());
            let amount = amount_only(
                &price.quote,
                &reference_usage_semantics(identity.semantics, &input.usage, &price.quote),
            );
            if amount.coverage != MetricCoverage::Complete {
                c.complete = false;
                c.missing_usage += u64::from(
                    amount
                        .missing
                        .contains(&Some(ValuationMissingReason::UsageUnknown)),
                );
                c.missing_price += u64::from(
                    amount
                        .missing
                        .contains(&Some(ValuationMissingReason::PriceUnknown)),
                );
            }
            if let Some(v) = amount.known_sum_micros {
                c.known_seen = true;
                c.known = c.known.and_then(|s| s.checked_add(v));
            } else {
                c.complete = false;
            }
        } else {
            c.complete = false;
            c.missing_price += 1;
        }
        if input.ordinal.is_some() && input.ordinal == input.accepted_ordinal {
            if let Some(p) = self
                .reference
                .filter(|_| identity.is_some() && !self.validated_reference)
            {
                crate::valuation::validate_quote(&p.quote).map_err(|_| Error::InvalidQuery)?;
                self.validated_reference = true;
            }
            c.reference = self.reference.zip(identity).and_then(|(p, i)| {
                let a = amount_only(
                    &p.quote,
                    &reference_usage_semantics(i.semantics, &input.usage, &p.quote),
                );
                (a.coverage == MetricCoverage::Complete)
                    .then_some(a.known_sum_micros)
                    .flatten()
            });
            c.reference_bounds = c.reference.map(|v| (v, v)).or_else(|| {
                self.reference.zip(identity).and_then(|(p, i)| {
                    reference_bounds_semantics(i.semantics, &input.usage, &p.quote)
                })
            });
        }
        Ok(())
    }
    pub fn finish(self) -> super::legacy::ProjectedComparison {
        super::legacy::aggregate(self.data)
    }
    pub fn into_data(self) -> Comparison {
        self.data
    }
}
pub(super) fn model_key(model: &PriceModelIdentityV1) -> &str {
    match model {
        PriceModelIdentityV1::CatalogModel(id) | PriceModelIdentityV1::LocalModel(id) => id,
    }
}
