//! Frozen pricing oracle from official provider cards.
//! Expected amounts are deliberate constants; no fixture regeneration computes them.
use chrono::{DateTime, Utc};
use odometer_lib::model::{Session, TierBucket, TokenHistoryPoint, TokenTotals};
use odometer_lib::query::{price_buckets_detailed, price_session_details, price_tokens, RateTable};
use odometer_lib::rates::{PricingBasis, RateCard};

fn instant(value: &str) -> DateTime<Utc> {
    value.parse().unwrap()
}

fn tokens(cache_write: bool) -> TokenTotals {
    TokenTotals {
        input_tokens: 1_000_000,
        cached_input_tokens: 200_000,
        cache_creation_input_tokens: if cache_write { 100_000 } else { 0 },
        output_tokens: 500_000,
        reasoning_output_tokens: 100_000,
        total_tokens: 1_500_000,
        ..Default::default()
    }
}

#[test]
fn current_standard_prices_cover_new_models_without_fallback_or_double_counting() {
    let rates = RateCard::load_bundled().unwrap();
    let now = instant("2026-11-18T00:00:00Z");
    for (model, harness, table, writes, expected) in [
        ("gpt-6.1-sol", "codex", RateTable::Plan, false, 165.5),
        ("gpt-6-sol", "codex", RateTable::Plan, false, 166.0),
        ("gpt-6-luna", "codex", RateTable::Plan, false, 8.3),
        ("gpt-6.1-sol", "codex", RateTable::Api, false, 6.62),
        ("gpt-6-sol", "codex", RateTable::Api, false, 6.64),
        ("gpt-6-luna", "codex", RateTable::Api, false, 0.332),
        (
            "claude-opus-5-5",
            "claude_code",
            RateTable::Plan,
            true,
            13.34,
        ),
        (
            "claude-sonnet-5-5",
            "claude_code",
            RateTable::Plan,
            true,
            6.67,
        ),
        (
            "gemini-3.8-flash",
            "gemini_cli",
            RateTable::Plan,
            false,
            2.49,
        ),
        (
            "gemini-3.5-flash",
            "gemini_cli",
            RateTable::Plan,
            false,
            5.73,
        ),
        (
            "gemini-3.5-flash-lite",
            "gemini_cli",
            RateTable::Plan,
            false,
            1.496,
        ),
        (
            "gemini-3.1-flash-lite",
            "gemini_cli",
            RateTable::Plan,
            false,
            0.955,
        ),
    ] {
        let mut usage = tokens(writes);
        usage.cache_creation_5m_input_tokens = usage.cache_creation_input_tokens;
        let priced = price_tokens(&rates, harness, model, None, &usage, table, now);
        assert_eq!(priced.basis, PricingBasis::Direct, "{model}");
        assert!((priced.amount.unwrap() - expected).abs() < 1e-10, "{model}");
    }
    assert!(
        rates.models.contains_key("codex-auto-review"),
        "historical row survives"
    );
    assert_eq!(
        price_tokens(
            &rates,
            "codex",
            "codex-auto-review",
            None,
            &tokens(false),
            RateTable::Plan,
            now
        )
        .amount,
        None
    );
}

#[test]
fn november_codex_models_charge_published_standard_and_fast_rates() {
    let rates = RateCard::load_bundled().unwrap();
    let now = instant("2026-11-18T00:00:00Z");
    for (model, credits, api, fast_credits, fast_allowance, fast_api) in [
        ("gpt-6.2-astra", 662.0, 26.68, 1324.0, 1324.0, 53.36),
        ("gpt-6.2-sol", 165.5, 6.67, 331.0, 331.0, 13.34),
        ("gpt-6.1-terra", 82.75, 3.335, 165.5, 206.875, 6.67),
    ] {
        for (table, tier, expected) in [
            (RateTable::Plan, None, credits),
            (RateTable::Api, None, api),
            (RateTable::Plan, Some("priority"), fast_allowance),
            (RateTable::Api, Some("priority"), fast_api),
            (RateTable::PurchasedCredits, Some("priority"), fast_credits),
            (
                RateTable::IncludedAllowance,
                Some("priority"),
                fast_allowance,
            ),
            (RateTable::ApiEstimate, Some("priority"), fast_api),
        ] {
            let usage = tokens(matches!(table, RateTable::Api | RateTable::ApiEstimate));
            let priced = price_tokens(&rates, "codex", model, tier, &usage, table, now);
            assert_eq!(priced.basis, PricingBasis::Direct, "{model}");
            let actual = priced.amount.unwrap();
            assert!(
                (actual - expected).abs() < 1e-10,
                "{model}: {actual} != {expected}"
            );
        }
    }
}

#[test]
fn november_codex_ultrafast_rolls_over_at_pacific_midnight() {
    let rates = RateCard::load_bundled().unwrap();
    let before = instant("2027-03-01T07:59:59Z");
    let after = instant("2027-03-01T08:00:00Z");
    for (model, table, before_amount, after_amount) in [
        ("gpt-6.2-astra", RateTable::Plan, 3972.0, 3972.0),
        ("gpt-6.2-astra", RateTable::Api, 80.04, 160.08),
        ("gpt-6.2-astra", RateTable::PurchasedCredits, 1986.0, 3972.0),
        (
            "gpt-6.2-astra",
            RateTable::IncludedAllowance,
            3972.0,
            3972.0,
        ),
        ("gpt-6.2-astra", RateTable::ApiEstimate, 80.04, 160.08),
        ("gpt-6.2-sol", RateTable::PurchasedCredits, 496.5, 993.0),
        ("gpt-6.2-sol", RateTable::IncludedAllowance, 993.0, 993.0),
        ("gpt-6.2-sol", RateTable::ApiEstimate, 20.01, 40.02),
    ] {
        for (now, expected) in [(before, before_amount), (after, after_amount)] {
            let usage = tokens(matches!(table, RateTable::Api | RateTable::ApiEstimate));
            let actual = price_tokens(
                &rates,
                "codex",
                model,
                Some("ultrafast"),
                &usage,
                table,
                now,
            )
            .amount
            .unwrap();
            assert!(
                (actual - expected).abs() < 1e-10,
                "{model}: {actual} != {expected}"
            );
        }
    }
    for table in [
        RateTable::Plan,
        RateTable::Api,
        RateTable::PurchasedCredits,
        RateTable::IncludedAllowance,
        RateTable::ApiEstimate,
    ] {
        assert_eq!(
            price_tokens(
                &rates,
                "codex",
                "gpt-6.1-terra",
                Some("ultrafast"),
                &tokens(true),
                table,
                after
            )
            .amount,
            None
        );
    }
}

#[test]
fn november_codex_long_context_uplift_applies_only_to_dated_api() {
    let rates = RateCard::load_bundled().unwrap();
    let now = instant("2026-11-18T00:00:00Z");
    assert_eq!(
        price_tokens(
            &rates,
            "codex",
            "gpt-6.2-astra",
            None,
            &tokens(true),
            RateTable::Plan,
            now
        )
        .amount,
        Some(642.0)
    );
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/conformance/detail-pricing-cases.json"
    ))
    .unwrap();
    let mut session: Session = serde_json::from_value(fixture["base_session"].clone()).unwrap();
    session.model = Some("gpt-6.2-astra".into());
    session.tokens_history = vec![TokenHistoryPoint {
        timestamp: now,
        model: session.model.clone(),
        service_tier: None,
        request_input_tokens: Some(272_001),
        total_tokens: 1_500_000,
        delta: tokens(true),
    }];
    let pricing = price_session_details(session, &rates, now).pricing;
    assert!((pricing.time_aware_api.unwrap().pricing.total - 43.36).abs() < 1e-10);
    assert_eq!(
        pricing.dated_purchased_credits.unwrap().pricing.total,
        642.0
    );
    assert_eq!(
        pricing.dated_included_allowance.unwrap().pricing.total,
        642.0
    );
}

#[test]
fn november_codex_dated_credits_use_each_events_ultrafast_rate() {
    let rates = RateCard::load_bundled().unwrap();
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/conformance/detail-pricing-cases.json"
    ))
    .unwrap();
    let mut session: Session = serde_json::from_value(fixture["base_session"].clone()).unwrap();
    session.model = Some("gpt-6.2-sol".into());
    let now = instant("2027-03-01T08:00:00Z");
    session.tokens_history = [instant("2027-03-01T07:59:59Z"), now]
        .into_iter()
        .map(|timestamp| TokenHistoryPoint {
            timestamp,
            model: session.model.clone(),
            service_tier: Some("ultrafast".into()),
            request_input_tokens: Some(272_000),
            total_tokens: 1_500_000,
            delta: tokens(false),
        })
        .collect();
    let pricing = price_session_details(session, &rates, now).pricing;
    assert_eq!(
        pricing.dated_purchased_credits.unwrap().pricing.total,
        1489.5
    );
    assert_eq!(
        pricing.dated_included_allowance.unwrap().pricing.total,
        1986.0
    );
}

#[test]
fn gemini_rollover_uses_event_dates_but_expired_flat_reference_is_unavailable() {
    let mut rates = RateCard::load_bundled().unwrap();
    let before = instant("2026-12-31T23:59:59Z");
    let after = instant("2027-01-01T00:00:00Z");
    let source: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/conformance/detail-pricing-cases.json"
    ))
    .unwrap();
    let mut session: Session = serde_json::from_value(source["base_session"].clone()).unwrap();
    session.harness = odometer_lib::provider::gemini_cli_provider_id();
    session.model = Some("gemini-3.8-flash".into());
    session.tokens_history = [before, after]
        .into_iter()
        .map(|timestamp| TokenHistoryPoint {
            timestamp,
            model: session.model.clone(),
            service_tier: None,
            request_input_tokens: Some(1_000_000),
            total_tokens: 1_500_000,
            delta: tokens(false),
        })
        .collect();
    session.turns = vec![odometer_lib::model::TurnInfo {
        turn_id: "synthetic-turn".into(),
        model: session.model.clone(),
        tokens: tokens(false),
        ..Default::default()
    }];
    let dated = price_session_details(session.clone(), &rates, before)
        .pricing
        .time_aware_api
        .unwrap();
    assert_eq!(
        dated.surface,
        odometer_lib::rates::PricingSurface::GeminiApiUsd
    );
    assert!((dated.pricing.total - 7.47).abs() < 1e-10);
    assert_eq!(dated.applied_rate_periods.len(), 2);
    let bucket = TierBucket {
        model: "gemini-3.8-flash".into(),
        service_tier: None,
        tokens: tokens(false),
    };
    let flat = price_buckets_detailed(
        &rates,
        "gemini_cli",
        std::slice::from_ref(&bucket),
        RateTable::Plan,
        before,
    )
    .unwrap();
    assert!((flat.total - 2.49).abs() < 1e-10);
    let expired =
        price_buckets_detailed(&rates, "gemini_cli", &[bucket], RateTable::Plan, after).unwrap();
    assert_eq!(expired.total, 0.0);
    assert!(expired.by_model[0].unpriced);
    assert!(expired.missing_models.is_empty());
    assert_eq!(expired.unpriced_models, ["gemini-3.8-flash"]);
    let details = price_session_details(session, &rates, after);
    assert_eq!(details.pricing.plan.total, 0.0);
    assert_eq!(details.pricing.plan.unpriced_models, ["gemini-3.8-flash"]);
    assert_eq!(details.session.tokens_history.len(), 2);
    assert_eq!(details.session.tokens_history[1].delta, tokens(false));
    assert!(
        details
            .pricing
            .turn_prices
            .values()
            .next()
            .unwrap()
            .plan
            .unpriced
    );
    rates
        .model_aliases
        .insert("temporary-alias".into(), "gemini-3.8-flash".into());
    assert_eq!(
        price_tokens(
            &rates,
            "gemini_cli",
            "temporary-alias",
            None,
            &tokens(false),
            RateTable::Plan,
            after
        )
        .amount,
        None
    );
    // A deliberate custom reference is usable, but has no bundled verification.
    rates.models.get_mut("gemini-3.8-flash").unwrap().input = 1.5;
    rates
        .models
        .get_mut("gemini-3.8-flash")
        .unwrap()
        .cached_input = 0.15;
    rates.models.get_mut("gemini-3.8-flash").unwrap().output = 7.5;
    rates.models.get_mut("gemini-3.8-flash").unwrap().reasoning = 7.5;
    rates.flat_rate_expires_at.remove("gemini-3.8-flash");
    rates.rate_provenance.remove("models/gemini-3.8-flash");
    rates.upgrade_review.push("models/gemini-3.8-flash".into());
    let revised: RateCard = serde_json::from_value(serde_json::to_value(rates).unwrap()).unwrap();
    assert!(
        (price_tokens(
            &revised,
            "gemini_cli",
            "gemini-3.8-flash",
            None,
            &tokens(false),
            RateTable::Plan,
            after
        )
        .amount
        .unwrap()
            - 4.98)
            .abs()
            < 1e-10
    );
    assert!(!revised
        .rate_provenance
        .contains_key("models/gemini-3.8-flash"));
}

#[test]
fn aliases_and_fallbacks_cannot_charge_an_excluded_historical_row() {
    let mut rates = RateCard::load_bundled().unwrap();
    rates
        .model_aliases
        .insert("user-review".into(), "codex-auto-review".into());
    rates.floating_model_aliases.insert(
        "floating-review".into(),
        odometer_lib::rates::FloatingAlias {
            target: "codex-auto-review".into(),
            expires_at: instant("2027-01-01T00:00:00Z").date_naive(),
            source_url: "https://example.test/synthetic".into(),
        },
    );
    rates
        .fallback_models
        .insert("codex".into(), "codex-auto-review".into());
    let now = instant("2026-10-04T00:00:00Z");
    for model in ["user-review", "floating-review", "unknown-synthetic"] {
        assert_eq!(
            price_tokens(
                &rates,
                "codex",
                model,
                None,
                &tokens(false),
                RateTable::Plan,
                now
            )
            .amount,
            None
        );
        let bucket = TierBucket {
            model: model.into(),
            service_tier: None,
            tokens: tokens(false),
        };
        let totals =
            price_buckets_detailed(&rates, "codex", &[bucket], RateTable::Plan, now).unwrap();
        assert_eq!(totals.unpriced_models, [model]);
        assert_eq!(totals.by_model[0].basis, PricingBasis::Unavailable);
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/conformance/detail-pricing-cases.json"
        ))
        .unwrap();
        let mut session: Session = serde_json::from_value(source["base_session"].clone()).unwrap();
        session.model = Some(model.into());
        session.tokens_total = tokens(false);
        session.tokens_by_model = std::collections::HashMap::from([(model.into(), tokens(false))]);
        session.tokens_history.clear();
        session.turns = vec![odometer_lib::model::TurnInfo {
            turn_id: "excluded".into(),
            model: session.model.clone(),
            tokens: tokens(false),
            ..Default::default()
        }];
        let details = price_session_details(session, &rates, now);
        assert_eq!(details.pricing.plan.unpriced_models, [model]);
        assert!(details.pricing.turn_prices["excluded"].plan.unpriced);
        assert_eq!(details.session.tokens_total, tokens(false));
    }
}

#[test]
fn identical_gemini_events_reject_anthropic_rules_and_accept_only_gemini_rules() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/conformance/detail-pricing-cases.json"
    ))
    .unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "Gemini retains legacy Anthropic scenario mapping")
        .unwrap();
    let mut session_value = fixture["base_session"].clone();
    session_value
        .as_object_mut()
        .unwrap()
        .extend(case["session"].as_object().unwrap().clone());
    let session: Session = serde_json::from_value(session_value).unwrap();
    let mut rates: RateCard = serde_json::from_value(fixture["rate_card"].clone()).unwrap();
    let now = instant("2026-08-01T00:00:00Z");
    let wrong_surface = price_session_details(session.clone(), &rates, now);
    assert!(wrong_surface.pricing.time_aware_api.is_none());
    assert!((wrong_surface.pricing.plan.total - 11.45).abs() < 1e-10);
    let mut matching = rates
        .pricing_catalog
        .rate_periods
        .iter()
        .find(|period| period.id == "anthropic")
        .unwrap()
        .clone();
    matching.id = "synthetic-gemini".into();
    matching.surface = odometer_lib::rates::PricingSurface::GeminiApiUsd;
    rates.pricing_catalog.rate_periods.push(matching);
    let correct_surface = price_session_details(session, &rates, now);
    assert_eq!(correct_surface.pricing.plan, wrong_surface.pricing.plan);
    let dated = correct_surface.pricing.time_aware_api.unwrap();
    assert!((dated.pricing.total - 11.45).abs() < 1e-10);
    assert_eq!(dated.applied_rate_periods, ["synthetic-gemini"]);
}

#[test]
fn v19_aliases_and_fast_tier_modifiers_price_without_fallback() {
    let rates = RateCard::load_bundled().unwrap();
    assert_eq!(rates.version, 19);
    let now = instant("2026-12-21T00:00:00Z");

    // 1M input (200k cached, 800k uncached), 500k output (100k reasoning)
    for (model, harness, expected_basis, resolved, expected) in [
        (
            "gemini-helium",
            "antigravity",
            PricingBasis::Direct,
            "gemini-helium",
            4.965,
        ),
        (
            "gemini-4-hydrogen-tiered-xhigh",
            "antigravity",
            PricingBasis::Aliased,
            "gemini-4-hydrogen",
            4.965,
        ),
        (
            "gemini-helium-tiered-xhigh",
            "antigravity",
            PricingBasis::Aliased,
            "gemini-helium",
            4.965,
        ),
        (
            "gemini-4-argon-trial",
            "antigravity",
            PricingBasis::Aliased,
            "gemini-4-carbon",
            13.24,
        ),
        (
            "gemini-3.8-flash-n",
            "antigravity",
            PricingBasis::Aliased,
            "gemini-3.8-flash",
            2.49,
        ),
        (
            "claude-opus-5-5-high",
            "antigravity",
            PricingBasis::Aliased,
            "claude-opus-5-5",
            13.24,
        ),
        (
            "claude-sonnet-5-5-high",
            "antigravity",
            PricingBasis::Aliased,
            "claude-sonnet-5-5",
            6.62,
        ),
    ] {
        let priced = price_tokens(
            &rates,
            harness,
            model,
            None,
            &tokens(false),
            RateTable::Plan,
            now,
        );
        assert_eq!(priced.basis, expected_basis, "{model}");
        assert_eq!(priced.resolved_model, resolved, "{model}");
        let actual = priced.amount.unwrap();
        assert!(
            (actual - expected).abs() < 1e-10,
            "{model}: {actual} != {expected}"
        );
    }

    // Anthropic Fast mode (2x)
    for (model, standard_cost) in [("claude-opus-5", 16.725), ("claude-opus-5-5", 13.34)] {
        let mut usage = tokens(true);
        usage.cache_creation_5m_input_tokens = usage.cache_creation_input_tokens;
        let priced = price_tokens(
            &rates,
            "claude_code",
            model,
            Some("fast"),
            &usage,
            RateTable::Plan,
            now,
        );
        assert_eq!(priced.basis, PricingBasis::Direct, "{model} fast");
        let actual = priced.amount.unwrap();
        let expected = standard_cost * 2.0;
        assert!(
            (actual - expected).abs() < 1e-10,
            "{model} fast: {actual} != {expected}"
        );
    }

    // Codex GPT-5.6 Terra and Luna priority/fast tiers (2x API & PurchasedCredits, 2.5x IncludedAllowance)
    for (model, credits_std, api_std) in [
        ("gpt-5.6-terra", 191.0, 7.64),
        ("gpt-5.6-luna", 19.1, 0.764),
    ] {
        for (table, mult, base) in [
            (RateTable::Api, 2.0, api_std),
            (RateTable::ApiEstimate, 2.0, api_std),
            (RateTable::PurchasedCredits, 2.0, credits_std),
            (RateTable::IncludedAllowance, 2.5, credits_std),
            (RateTable::Plan, 2.5, credits_std),
        ] {
            let is_api = matches!(table, RateTable::Api | RateTable::ApiEstimate);
            let usage = tokens(is_api);
            let priced = price_tokens(&rates, "codex", model, Some("priority"), &usage, table, now);
            let expected_basis = if is_api {
                PricingBasis::Estimated
            } else {
                PricingBasis::Direct
            };
            assert_eq!(priced.basis, expected_basis, "{model} {table:?}");
            let actual = priced.amount.unwrap();
            let expected = base * mult;
            assert!(
                (actual - expected).abs() < 1e-10,
                "{model} {table:?}: {actual} != {expected}"
            );
        }
    }
}
