//! Response-only desktop pricing. Persisted sessions remain rate-independent.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::model::{Session, SessionSummary, TierBucket, TokenTotals};
use crate::provider::{codex_provider_id, ProviderRegistry};
use crate::query::{
    price_buckets_detailed, service_tier_multiplier, token_cost, CurrentPricing, PricedModel,
    PricedSurface, RangePricing, RateTable,
};
use crate::rates::{PricingBasis, PricingProvenance, PricingSurface, RateCard};

#[derive(Debug, Clone, Serialize)]
pub struct SummaryPricing {
    /// Authoritative cumulative totals from the same proved snapshot as pricing.
    pub tokens: TokenTotals,
    pub category_totals: BTreeMap<crate::model::TaskCategory, crate::model::CategoryMetric>,
    pub pricing: RangePricing,
    pub categories: BTreeMap<String, RangePricing>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionDetails {
    #[serde(flatten)]
    pub session: Session,
    pub pricing: SessionPricing,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionPricing {
    pub plan: PricedSurface,
    pub flat_api: Option<PricedSurface>,
    pub turn_prices: BTreeMap<String, TurnPrices>,
    pub time_aware_api: Option<TimeAwarePricing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<CurrentPricing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dated_purchased_credits: Option<TimeAwarePricing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dated_included_allowance: Option<TimeAwarePricing>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnPrices {
    pub plan: TurnPrice,
    pub api: Option<TurnPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<CurrentTurnPrices>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CurrentTurnPrices {
    pub purchased_credits: TurnPrice,
    pub included_allowance: TurnPrice,
    pub api_estimate: TurnPrice,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnPrice {
    pub cost: f64,
    pub fallback_used: bool,
    pub unpriced: bool,
    pub basis: PricingBasis,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimeAwarePricing {
    #[serde(flatten)]
    pub pricing: PricedSurface,
    pub surface: PricingSurface,
    pub applied_rate_periods: Vec<String>,
    pub applied_modifiers: Vec<String>,
    pub conditional_evidence_missing: Vec<String>,
    pub cache_write_pricing_unmodeled: bool,
    pub unobserved_cache_write_input_multipliers: Vec<f64>,
    pub rules: Vec<PricingRuleSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PricingRuleSummary {
    pub id: String,
    pub label: String,
    pub from: DateTime<Utc>,
    pub to: Option<DateTime<Utc>>,
    pub provenance: PricingProvenance,
}

pub fn price_surfaces(
    buckets: &[TierBucket],
    harness: &str,
    rates: &RateCard,
    now: DateTime<Utc>,
) -> RangePricing {
    RangePricing {
        current: current_pricing(buckets, harness, rates, now),
        plan: price_buckets_detailed(rates, harness, buckets, RateTable::Plan, now)
            .expect("plan table always applies"),
        api: price_buckets_detailed(rates, harness, buckets, RateTable::Api, now),
    }
}

pub fn current_pricing(
    buckets: &[TierBucket],
    harness: &str,
    rates: &RateCard,
    now: DateTime<Utc>,
) -> Option<CurrentPricing> {
    (harness == codex_provider_id().as_str()).then(|| CurrentPricing {
        as_of: now,
        included_allowance_basis: "standard_purchased_credit_rate_reference".to_owned(),
        purchased_credits: price_buckets_detailed(
            rates,
            harness,
            buckets,
            RateTable::PurchasedCredits,
            now,
        )
        .expect("credit table applies"),
        included_allowance: price_buckets_detailed(
            rates,
            harness,
            buckets,
            RateTable::IncludedAllowance,
            now,
        )
        .expect("allowance table applies"),
        api_estimate: price_buckets_detailed(rates, harness, buckets, RateTable::ApiEstimate, now)
            .unwrap_or_else(|| {
                let mut models: Vec<String> = buckets.iter().map(|b| b.model.clone()).collect();
                models.sort();
                models.dedup();
                PricedSurface {
                    total: 0.0,
                    converted: None,
                    by_model: Vec::new(),
                    missing_models: models.clone(),
                    unpriced_models: models,
                }
            }),
    })
}

pub fn price_summary(
    summary: &SessionSummary,
    rates: &RateCard,
    now: DateTime<Utc>,
) -> SummaryPricing {
    SummaryPricing {
        tokens: summary.tokens_total.clone(),
        category_totals: summary.category_totals.clone(),
        pricing: price_surfaces(&summary.buckets, summary.harness.as_str(), rates, now),
        categories: summary
            .category_totals
            .iter()
            .map(|(category, metric)| {
                let name = serde_json::to_value(category)
                    .expect("category serializes")
                    .as_str()
                    .expect("category is a string")
                    .to_owned();
                (
                    name,
                    price_surfaces(&metric.buckets, summary.harness.as_str(), rates, now),
                )
            })
            .collect(),
    }
}

/// Preserves desktop `tokensCost`, including null models and its historical
/// lack of a cache-write provenance downgrade on individual turns.
pub fn price_turn(
    tokens: &TokenTotals,
    model: Option<&str>,
    tier: Option<&str>,
    harness: &str,
    rates: &RateCard,
    table: RateTable,
    now: DateTime<Utc>,
) -> TurnPrice {
    let unpriced = model
        .is_some_and(|model| rates.unpriced_models.iter().any(|value| value == model))
        || (harness == "antigravity" && model.is_none() && tokens.total_tokens > 0);
    let mut result = TurnPrice {
        cost: 0.0,
        fallback_used: false,
        unpriced,
        basis: PricingBasis::Unavailable,
    };
    let Some(model) = model.filter(|_| !unpriced) else {
        return result;
    };
    let rate_table = match table {
        RateTable::Plan | RateTable::PurchasedCredits | RateTable::IncludedAllowance => {
            &rates.models
        }
        RateTable::Api | RateTable::ApiEstimate => &rates.api_models,
    };
    let resolution = rates.resolve_model_pricing(model, harness, rate_table, now);
    result.fallback_used = resolution.fallback_used;
    if matches!(
        table,
        RateTable::PurchasedCredits | RateTable::IncludedAllowance | RateTable::ApiEstimate
    ) {
        let value = crate::query::price_tokens(rates, harness, model, tier, tokens, table, now);
        result.cost = value.amount.unwrap_or(0.0);
        result.basis = value.basis;
        result.unpriced = value.amount.is_none();
        return result;
    }
    result.basis = resolution.basis;
    result.unpriced |= resolution.basis == PricingBasis::Unavailable;
    if resolution.basis != PricingBasis::Unavailable {
        if let Some(rate) = rate_table.get(&resolution.resolved_model) {
            if let Some(multiplier) = crate::query::tier_multiplier(
                rates,
                harness,
                &resolution.resolved_model,
                resolution.fallback_used,
                tier,
                table,
                now,
            ) {
                result.cost = token_cost(tokens, rate, multiplier);
                if harness == crate::provider::claude_code_provider_id().as_str() {
                    result.basis = crate::query::cache_creation_pricing_basis(
                        resolution.basis,
                        harness,
                        rate,
                        tokens,
                    );
                }
            } else {
                result.basis = PricingBasis::Unavailable;
                result.unpriced = true;
            }
        }
    }
    result
}

pub fn price_session_details(
    mut session: Session,
    rates: &RateCard,
    now: DateTime<Utc>,
) -> SessionDetails {
    // Source proofs and event-to-worktree mappings are consumed in the archive.
    session.gemini_source = None;
    session.claude_worktree_history = None;
    if session.codex_usage_lineage.take().is_some() {
        session.legacy_token_deltas.clear();
    }
    let harness = session.harness.as_str();
    let history: Vec<_> = session
        .tokens_history
        .iter()
        .filter_map(|event| {
            event.model.as_ref().map(|model| TierBucket {
                model: model.clone(),
                service_tier: event.service_tier.clone(),
                tokens: event.delta.clone(),
            })
        })
        .collect();
    let fallback_buckets = session
        .tokens_history
        .is_empty()
        .then(|| session.tier_buckets());
    // Preserve per-event clamping when a reconciled subset exceeds its
    // parent counter. Merging usage first can hide that event's charge.
    let mut plan = price_buckets_detailed(
        rates,
        harness,
        fallback_buckets.as_deref().unwrap_or(&history),
        RateTable::Plan,
        now,
    )
    .expect("plan table always applies");
    if session.tokens_history.is_empty() {
        // Keep legacy model rows visible without presenting absent rates as zero.
        for model in session.tokens_by_model.keys() {
            if !plan.by_model.iter().any(|entry| &entry.model == model) {
                let resolution = rates.resolve_model_pricing(model, harness, &rates.models, now);
                let unpriced = resolution.basis == PricingBasis::Unavailable;
                if unpriced && !plan.unpriced_models.contains(model) {
                    plan.unpriced_models.push(model.clone());
                }
                plan.by_model.push(PricedModel {
                    model: model.clone(),
                    cost: 0.0,
                    basis: resolution.basis,
                    unpriced,
                });
            }
        }
        plan.by_model.sort_by(|a, b| a.model.cmp(&b.model));
        plan.unpriced_models.sort();
    }
    // API reference has always used event history, including an empty zero
    // when history is absent, independently of the plan fallback above.
    let is_codex = session.harness == codex_provider_id();
    let flat_api = price_buckets_detailed(
        rates,
        harness,
        &history,
        if is_codex {
            RateTable::Api
        } else {
            RateTable::Plan
        },
        now,
    );
    let turn_prices = session
        .turns
        .iter()
        .map(|turn| {
            (
                turn.turn_id.clone(),
                TurnPrices {
                    current: is_codex.then(|| CurrentTurnPrices {
                        purchased_credits: price_turn(
                            &turn.tokens,
                            turn.model.as_deref(),
                            turn.service_tier.as_deref(),
                            harness,
                            rates,
                            RateTable::PurchasedCredits,
                            now,
                        ),
                        included_allowance: price_turn(
                            &turn.tokens,
                            turn.model.as_deref(),
                            turn.service_tier.as_deref(),
                            harness,
                            rates,
                            RateTable::IncludedAllowance,
                            now,
                        ),
                        api_estimate: price_turn(
                            &turn.tokens,
                            turn.model.as_deref(),
                            turn.service_tier.as_deref(),
                            harness,
                            rates,
                            RateTable::ApiEstimate,
                            now,
                        ),
                    }),
                    plan: price_turn(
                        &turn.tokens,
                        turn.model.as_deref(),
                        turn.service_tier.as_deref(),
                        harness,
                        rates,
                        RateTable::Plan,
                        now,
                    ),
                    api: (is_codex && flat_api.is_some()).then(|| {
                        price_turn(
                            &turn.tokens,
                            turn.model.as_deref(),
                            turn.service_tier.as_deref(),
                            harness,
                            rates,
                            RateTable::Api,
                            now,
                        )
                    }),
                },
            )
        })
        .collect();
    let time_aware_api = time_aware_pricing(&session, rates);
    let current = current_pricing(
        fallback_buckets.as_deref().unwrap_or(&history),
        harness,
        rates,
        now,
    );
    let dated_purchased_credits = is_codex
        .then(|| time_aware_surface(&session, rates, PricingSurface::CodexPurchasedCredits))
        .flatten();
    let dated_included_allowance = is_codex
        .then(|| time_aware_surface(&session, rates, PricingSurface::CodexIncludedAllowance))
        .flatten();
    SessionDetails {
        session,
        pricing: SessionPricing {
            plan,
            flat_api,
            turn_prices,
            time_aware_api,
            current,
            dated_purchased_credits,
            dated_included_allowance,
        },
    }
}

fn push_unique<T: PartialEq>(values: &mut Vec<T>, value: T) {
    if !values.contains(&value) {
        values.push(value);
    }
}

pub fn time_aware_pricing(session: &Session, rates: &RateCard) -> Option<TimeAwarePricing> {
    if session.tokens_history.is_empty() || rates.pricing_catalog.rate_periods.is_empty() {
        return None;
    }
    // Billing rules must stay inside the provider's API surface.
    let surface = if session.harness == codex_provider_id() {
        PricingSurface::OpenaiApiUsd
    } else if session.harness.as_str() == "gemini_cli" {
        PricingSurface::GeminiApiUsd
    } else if session.harness.as_str() == "claude_code" {
        PricingSurface::AnthropicApiUsd
    } else {
        return None;
    };
    time_aware_surface(session, rates, surface)
}

pub fn time_aware_surface(
    session: &Session,
    rates: &RateCard,
    surface: PricingSurface,
) -> Option<TimeAwarePricing> {
    if session.tokens_history.is_empty() {
        return None;
    }
    let mut result = TimeAwarePricing {
        pricing: PricedSurface {
            total: 0.0,
            converted: None,
            by_model: Vec::new(),
            missing_models: Vec::new(),
            unpriced_models: Vec::new(),
        },
        surface,
        applied_rate_periods: Vec::new(),
        applied_modifiers: Vec::new(),
        conditional_evidence_missing: Vec::new(),
        cache_write_pricing_unmodeled: false,
        unobserved_cache_write_input_multipliers: Vec::new(),
        rules: Vec::new(),
    };
    let mut cache_creation_observed = false;
    for event in &session.tokens_history {
        let Some(model) = event.model.as_deref() else {
            if event.delta.total_tokens > 0 {
                return None;
            }
            continue;
        };
        if rates.unpriced_models.iter().any(|value| value == model) {
            return None;
        }
        let catalog = &rates.pricing_catalog;
        let table = if surface == PricingSurface::OpenaiApiUsd {
            &rates.api_models
        } else {
            &rates.models
        };
        let resolution =
            rates.resolve_model_pricing(model, session.harness.as_str(), table, event.timestamp);
        if resolution.basis == PricingBasis::FreeLocal {
            if let Some(existing) = result
                .pricing
                .by_model
                .iter_mut()
                .find(|entry| entry.model == model)
            {
                existing.basis = PricingBasis::FreeLocal;
            } else {
                result.pricing.by_model.push(PricedModel {
                    model: model.to_owned(),
                    cost: 0.0,
                    basis: PricingBasis::FreeLocal,
                    unpriced: false,
                });
            }
            continue;
        }
        // A catalog can directly evidence a model missing from the flat map or
        // whose flat reference expired. A fallback must never borrow the
        // fallback model's historical rules.
        let canonical = if resolution.fallback_used {
            model
        } else if resolution.basis == PricingBasis::Unavailable {
            rates.resolve_alias_name(model)
        } else {
            resolution.resolved_model.as_str()
        };
        let period = catalog.rate_at(surface, canonical, event.timestamp)?;
        let mut modifiers = event
            .request_input_tokens
            .map(|input| catalog.modifiers_for_request(surface, canonical, event.timestamp, input))
            .unwrap_or_default();
        // When multiple RequestInputTokenThreshold modifiers match, keep only
        // the highest threshold rather than multiplying overlapping tiers.
        let highest_threshold = modifiers
            .iter()
            .filter_map(|m| match m.condition {
                crate::rates::PricingCondition::RequestInputTokenThreshold {
                    greater_than, ..
                } => Some(greater_than),
                _ => None,
            })
            .max();
        if let Some(max_t) = highest_threshold {
            modifiers.retain(|m| match m.condition {
                crate::rates::PricingCondition::RequestInputTokenThreshold {
                    greater_than, ..
                } => greater_than == max_t,
                _ => true,
            });
        }
        let tier = match event.service_tier.as_deref() {
            None | Some("default" | "standard") => "standard",
            Some("fast") => "fast",
            Some("priority") if session.harness == codex_provider_id() => "fast",
            Some("ultrafast") => "ultrafast",
            _ => return None,
        };
        if let Some(rule) = catalog.modifier_for_tier(surface, canonical, event.timestamp, tier) {
            modifiers.push(rule);
        } else if tier != "standard" {
            // Preserve only the explicitly evidenced historical API exceptions.
            if surface != PricingSurface::OpenaiApiUsd
                || !matches!(canonical, "gpt-5.5" | "gpt-5.4")
                || tier != "fast"
            {
                return None;
            }
        }
        if event.request_input_tokens.is_none() {
            for modifier in &catalog.conditional_modifiers {
                if modifier.surface == surface
                    && modifier.model == canonical
                    && matches!(
                        modifier.condition,
                        crate::rates::PricingCondition::RequestInputTokenThreshold { .. }
                    )
                    && event.timestamp >= modifier.from
                    && modifier.to.is_none_or(|end| event.timestamp < end)
                {
                    push_unique(
                        &mut result.conditional_evidence_missing,
                        modifier.id.clone(),
                    );
                }
            }
        }
        let input = modifiers
            .iter()
            .fold(1.0, |value, modifier| value * modifier.multipliers.input);
        let output = modifiers
            .iter()
            .fold(1.0, |value, modifier| value * modifier.multipliers.output);
        let mut rate = period.rate.clone();
        rate.input *= input;
        rate.cached_input *= input;
        rate.cache_creation_input = Some(period.rate.cache_creation_rate() * input);
        rate.cache_creation_1h_input = Some(period.rate.cache_creation_1h_rate() * input);
        rate.output *= output;
        rate.reasoning *= output;
        let cost = token_cost(
            &event.delta,
            &rate,
            if tier == "fast"
                && surface == PricingSurface::OpenaiApiUsd
                && catalog
                    .modifier_for_tier(surface, canonical, event.timestamp, tier)
                    .is_none()
            {
                service_tier_multiplier(canonical, Some("fast"), RateTable::Api)
            } else {
                1.0
            },
        );
        result.pricing.total += cost;
        let base_basis = if matches!(
            resolution.basis,
            PricingBasis::Aliased | PricingBasis::FloatingAlias
        ) {
            resolution.basis
        } else {
            PricingBasis::Direct
        };
        let basis = crate::query::cache_creation_pricing_basis(
            base_basis,
            session.harness.as_str(),
            &period.rate,
            &event.delta,
        );
        if let Some(existing) = result
            .pricing
            .by_model
            .iter_mut()
            .find(|entry| entry.model == model)
        {
            existing.cost += cost;
            if existing.basis != PricingBasis::Estimated {
                existing.basis = basis;
            }
        } else {
            result.pricing.by_model.push(PricedModel {
                model: model.to_owned(),
                cost,
                basis,
                unpriced: false,
            });
        }
        push_unique(&mut result.applied_rate_periods, period.id.clone());
        if let Some(multiplier) = period.cache_write_input_multiplier {
            push_unique(
                &mut result.unobserved_cache_write_input_multipliers,
                multiplier,
            );
            if event.delta.cache_creation_input_tokens > 0 {
                cache_creation_observed = true;
            }
        }
        for modifier in modifiers {
            push_unique(&mut result.applied_modifiers, modifier.id.clone());
        }
    }
    result.cache_write_pricing_unmodeled =
        !result.unobserved_cache_write_input_multipliers.is_empty() && !cache_creation_observed;
    result.rules = rates
        .pricing_catalog
        .rate_periods
        .iter()
        .filter(|rule| result.applied_rate_periods.contains(&rule.id))
        .map(|rule| PricingRuleSummary {
            id: rule.id.clone(),
            label: rule.label.clone(),
            from: rule.from,
            to: rule.to,
            provenance: rule.provenance.clone(),
        })
        .chain(
            rates
                .pricing_catalog
                .conditional_modifiers
                .iter()
                .filter(|rule| result.applied_modifiers.contains(&rule.id))
                .map(|rule| PricingRuleSummary {
                    id: rule.id.clone(),
                    label: rule.label.clone(),
                    from: rule.from,
                    to: rule.to,
                    provenance: rule.provenance.clone(),
                }),
        )
        .collect();
    if result.pricing.unpriced_models.is_empty()
        || result.pricing.by_model.iter().any(|model| !model.unpriced)
    {
        result.pricing.converted = crate::query::convert_total(
            rates,
            match surface {
                PricingSurface::CodexPlanCredits
                | PricingSurface::CodexPurchasedCredits
                | PricingSurface::CodexIncludedAllowance => "credits",
                PricingSurface::OpenaiApiUsd
                | PricingSurface::AnthropicApiUsd
                | PricingSurface::GeminiApiUsd => "USD",
            },
            result.pricing.total,
        );
    }
    Some(result)
}

pub fn enrich_correlation_pricing(
    result: &mut crate::correlation::CorrelationResult,
    rates: &RateCard,
    now: DateTime<Utc>,
) {
    for event in &mut result.results {
        for observation in [&mut event.before, &mut event.after] {
            observation.pricing_by_harness.clear();
            for descriptor in ProviderRegistry::builtin().descriptors() {
                let buckets = observation
                    .buckets_by_harness
                    .get(&descriptor.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                observation.pricing_by_harness.insert(
                    descriptor.id.clone(),
                    price_surfaces(buckets, descriptor.id.as_str(), rates, now),
                );
            }
            for (harness, buckets) in &observation.buckets_by_harness {
                observation
                    .pricing_by_harness
                    .entry(harness.clone())
                    .or_insert_with(|| price_surfaces(buckets, harness.as_str(), rates, now));
            }
        }
    }
}
