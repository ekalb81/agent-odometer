//! Shared immutable detail oracle captured from the pre-migration desktop
//! engine. Checks production DTO serialization, not a second pricing formula.
use odometer_lib::model::{Session, SessionSummary, TokenTotals};
use odometer_lib::query::{price_session_details, price_summary};
use odometer_lib::rates::{PricingBasis, RateCard};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/conformance/detail-pricing-cases.json"
    ))
    .unwrap()
}

fn merge(base: &Value, overlay: &Value) -> Value {
    let mut result = base.clone();
    if let Some(fields) = overlay.as_object() {
        result.as_object_mut().unwrap().extend(fields.clone());
    }
    result
}

fn normalize(value: &mut Value) {
    match value {
        Value::Number(number) => {
            let rounded = (number.as_f64().unwrap() * 1e9).round() / 1e9;
            *number = serde_json::Number::from_f64(rounded).unwrap();
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                normalize(item);
            }
            // DTO arrays are sets or keyed breakdowns; their insertion order
            // is representational, not a pricing difference.
            items.sort_by_key(|item| {
                item.get("model")
                    .or_else(|| item.get("id"))
                    .unwrap_or(item)
                    .to_string()
            });
        }
        Value::Object(fields) => {
            for field in fields.values_mut() {
                normalize(field);
            }
        }
        _ => {}
    }
}

#[test]
fn serialized_detail_pricing_matches_legacy_desktop_for_every_case() {
    let fixture = fixture();
    let now = fixture["now"].as_str().unwrap().parse().unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 16, "corpus must not silently lose cases");
    for case in cases {
        let session: Session =
            serde_json::from_value(merge(&fixture["base_session"], &case["session"]))
                .unwrap_or_else(|error| panic!("{}: session {error}", case["name"]));
        let rates: RateCard =
            serde_json::from_value(merge(&fixture["rate_card"], &case["rate_overrides"]))
                .unwrap_or_else(|error| panic!("{}: rates {error}", case["name"]));
        let original = serde_json::to_value(&session).unwrap();
        let details = price_session_details(session, &rates, now);
        let mut wire = serde_json::to_value(details).unwrap();
        let mut actual = wire.as_object_mut().unwrap().remove("pricing").unwrap();
        for field in [
            "current",
            "dated_purchased_credits",
            "dated_included_allowance",
        ] {
            actual.as_object_mut().unwrap().remove(field);
        }
        for prices in actual["turn_prices"].as_object_mut().unwrap().values_mut() {
            prices.as_object_mut().unwrap().remove("current");
        }
        // Price attachment must not alter raw details or persist derived data.
        assert_eq!(
            wire, original,
            "{}: flattened session changed",
            case["name"]
        );
        // Retain the captured desktop oracle while naming intentional
        // correctness fixes; overrides are explicit, never regenerated.
        if case.get("backend_expected_overrides").is_some() {
            assert!(case["divergence_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()));
        }
        let mut expected = merge(&case["expected"], &case["backend_expected_overrides"]);
        // #248: fallback model identity does not establish speed support.
        // Keep the captured oracle immutable and state the intentional change.
        if case["name"] == "fast session and turn costs preserve tier multiplier" {
            expected["flat_api"] = serde_json::json!({ "total": 0, "by_model": [{"model":"gpt-5.5","cost":0,"basis":"unavailable","unpriced":true}], "missing_models":["gpt-5.5"],"unpriced_models":["gpt-5.5"] });
            expected["turn_prices"]["fast"]["api"] = serde_json::json!({"cost":0,"fallback_used":true,"unpriced":true,"basis":"unavailable"});
        }
        // #248: an absent legacy rate is unavailable in the model row and total.
        if case["name"] == "no history unavailable model retains zero breakdown" {
            expected["plan"]["by_model"][0]["unpriced"] = serde_json::json!(true);
            expected["plan"]["unpriced_models"] = serde_json::json!(["unknown"]);
        }
        // The captured Claude record gives no cache write durations. Keep its
        // legacy amounts and mark the five-minute-rate estimate on every surface.
        if case["name"] == "Claude flat and dated API scenario uses Anthropic surface" {
            for surface in ["plan", "flat_api", "time_aware_api"] {
                expected[surface]["by_model"][0]["basis"] = "estimated".into();
            }
            expected["turn_prices"]["claude"]["plan"]["basis"] = "estimated".into();
        }
        normalize(&mut actual);
        normalize(&mut expected);
        assert_eq!(actual, expected, "{}", case["name"]);
    }
}

#[test]
fn claude_duration_prices_and_estimates_match_on_flat_and_dated_surfaces() {
    let fixture = fixture();
    let now = fixture["now"].as_str().unwrap().parse().unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "Claude flat and dated API scenario uses Anthropic surface")
        .unwrap();
    let base_session: Session =
        serde_json::from_value(merge(&fixture["base_session"], &case["session"])).unwrap();
    let base_rates: RateCard = serde_json::from_value(fixture["rate_card"].clone()).unwrap();

    // Ordinary input costs $3, cache reads $0.20, and output $3. The
    // 250k-hour writes cost $5 flat or $6 dated, and the other 250k writes
    // cost $3.125 at $12.50/MTok whether measured as 5m or estimated.
    for (five_minute_tokens, flat_hour_rate, dated_hour_rate, flat, dated, basis) in [
        (
            100_000,
            Some(20.0),
            Some(24.0),
            14.325,
            15.325,
            PricingBasis::Estimated,
        ),
        (
            250_000,
            Some(20.0),
            Some(24.0),
            14.325,
            15.325,
            PricingBasis::Direct,
        ),
        (250_000, None, None, 12.45, 12.45, PricingBasis::Estimated),
    ] {
        let tokens = TokenTotals {
            input_tokens: 1_000_000,
            cached_input_tokens: 200_000,
            cache_creation_input_tokens: 500_000,
            cache_creation_5m_input_tokens: five_minute_tokens,
            cache_creation_1h_input_tokens: 250_000,
            output_tokens: 100_000,
            reasoning_output_tokens: 0,
            total_tokens: 1_100_000,
        };
        let mut session = base_session.clone();
        session.tokens_history[0].delta = tokens.clone();
        session.turns[0].tokens = tokens;
        let mut rates = base_rates.clone();
        rates
            .models
            .get_mut("base-model")
            .unwrap()
            .cache_creation_1h_input = flat_hour_rate;
        rates
            .pricing_catalog
            .rate_periods
            .iter_mut()
            .find(|period| period.id == "anthropic")
            .unwrap()
            .rate
            .cache_creation_1h_input = dated_hour_rate;

        let priced = price_session_details(session, &rates, now).pricing;
        let dated_surface = priced.time_aware_api.unwrap();
        for (surface, amount) in [
            (&priced.plan, flat),
            (&priced.flat_api.unwrap(), flat),
            (&dated_surface.pricing, dated),
        ] {
            assert!((surface.total - amount).abs() < 1e-9);
            assert!((surface.by_model[0].cost - amount).abs() < 1e-9);
            assert_eq!(surface.by_model[0].basis, basis);
            assert!(surface.unpriced_models.is_empty());
        }
        let turn = &priced.turn_prices["claude"].plan;
        assert!((turn.cost - flat).abs() < 1e-9);
        assert_eq!(turn.basis, basis);
    }
}

#[test]
fn no_history_summary_stays_bucket_priced_while_details_retain_legacy_api_zero() {
    let fixture = fixture();
    let session: Session = serde_json::from_value(fixture["base_session"].clone()).unwrap();
    let rates: RateCard = serde_json::from_value(fixture["rate_card"].clone()).unwrap();
    let now = fixture["now"].as_str().unwrap().parse().unwrap();
    let summary = price_summary(&SessionSummary::of(&session), &rates, now);
    let details = price_session_details(session, &rates, now);
    assert_eq!(summary.pricing.plan, details.pricing.plan);
    assert!(summary.pricing.api.unwrap().total > 0.0);
    assert_eq!(details.pricing.flat_api.unwrap().total, 0.0);
    assert!(details.pricing.time_aware_api.is_none());
}

#[test]
fn summary_categories_reuse_the_shared_plan_and_api_surface_contract() {
    let fixture = fixture();
    let session: Session = serde_json::from_value(fixture["base_session"].clone()).unwrap();
    let rates: RateCard = serde_json::from_value(fixture["rate_card"].clone()).unwrap();
    let now = fixture["now"].as_str().unwrap().parse().unwrap();
    let mut summary = SessionSummary::of(&session);
    summary.category_totals = serde_json::from_value(serde_json::json!({
        "other": {
            "turns": 1,
            "tokens": summary.tokens_total,
            "tool_calls": 0,
            "buckets": summary.buckets,
        }
    }))
    .unwrap();
    let priced = price_summary(&summary, &rates, now);
    assert_eq!(priced.categories["other"], priced.pricing);
    let mut actual = serde_json::to_value(&priced.categories["other"].plan).unwrap();
    let mut expected = fixture["cases"][0]["expected"]["plan"].clone();
    normalize(&mut actual);
    normalize(&mut expected);
    assert_eq!(actual, expected);
}
