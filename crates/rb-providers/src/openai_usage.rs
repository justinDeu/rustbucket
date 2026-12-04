//! ChatGPT/Codex subscription usage client.
//!
//! Fetches the 5-hour rolling window and the weekly cap (the limits the
//! ChatGPT UI shows) from ChatGPT's `wham/usage` endpoint, authenticated with
//! the OAuth access token from the daemon's stored `secrets.json`. Account-wide,
//! so it is surfaced separately from per-turn [`crate::Usage`].
//!
//! The endpoint's JSON shape is unstable across versions, so the parser is
//! defensive: it accepts the known variants (key names, percent vs remaining,
//! nested `primary_window`, ms vs seconds, swapped window order) documented by
//! the reference reverse-engineering:
//! <https://knightli.com/en/2026/04/12/codex-usage-quota-check/>
//!
//! No live token was available in the build environment to capture a fresh
//! response, so the parser and its fixtures are derived from that reference
//! (which enumerates the shapes the endpoint has returned) rather than from a
//! single capture. The token is never printed or logged.

use crate::{SubscriptionUsage, SubscriptionWindow};
use anyhow::Result;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue, USER_AGENT};
use reqwest_middleware::ClientWithMiddleware;
use serde_json::Value;

/// Keys the endpoint has used for the 5-hour (primary) window, in lookup
/// order. Mirrors the reference's primary-key list.
const PRIMARY_KEYS: [&str; 4] = [
    "five_hour",
    "five_hour_limit",
    "five_hour_rate_limit",
    "primary",
];
/// Keys the endpoint has used for the weekly (secondary) window.
const SECONDARY_KEYS: [&str; 4] = ["weekly", "weekly_limit", "weekly_rate_limit", "secondary"];

/// Fetch and parse the current ChatGPT/Codex subscription usage of the
/// backend under `base_url`. `client` is reused from the provider (retry
/// middleware included) and `headers` carry the account's credential.
pub async fn fetch(
    client: &ClientWithMiddleware,
    base_url: &str,
    mut headers: HeaderMap,
) -> Result<SubscriptionUsage> {
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    // The endpoint rejects requests that don't look like browser traffic.
    headers.insert("Origin", HeaderValue::from_static("https://chatgpt.com"));
    headers.insert("Referer", HeaderValue::from_static("https://chatgpt.com/"));
    headers.insert(USER_AGENT, HeaderValue::from_static("Mozilla/5.0"));

    tracing::info!("fetching ChatGPT/Codex subscription usage");
    let response = client
        .get(format!("{base_url}/wham/usage"))
        .headers(headers)
        .send()
        .await?
        .error_for_status()?;

    let body: Value = response.json().await?;
    let usage = parse_subscription_usage(&body);
    tracing::info!(
        five_hour_left = ?usage.five_hour.as_ref().and_then(|w| w.percent_left),
        weekly_left = ?usage.weekly.as_ref().and_then(|w| w.percent_left),
        "parsed ChatGPT/Codex subscription usage",
    );
    Ok(usage)
}

/// Parse a `wham/usage` response body into subscription usage. Pure (no I/O)
/// so it can be unit-tested against fixtures.
pub fn parse_subscription_usage(body: &Value) -> SubscriptionUsage {
    let Some(rate_limits) = first_object(body, &["rate_limit", "rate_limits"]) else {
        return SubscriptionUsage::default();
    };
    let (five_hour, weekly) = parse_rate_limits(rate_limits);
    SubscriptionUsage { five_hour, weekly }
}

fn parse_rate_limits(data: &Value) -> (Option<SubscriptionWindow>, Option<SubscriptionWindow>) {
    let primary = candidate(data, &PRIMARY_KEYS, "primary_window");
    let secondary = candidate(data, &SECONDARY_KEYS, "secondary_window");

    let primary_is_weekly = primary
        .as_ref()
        .and_then(infer_name)
        .is_some_and(|n| n == WindowName::Weekly);
    let secondary_is_five_hour = secondary
        .as_ref()
        .and_then(infer_name)
        .is_some_and(|n| n == WindowName::FiveHour);

    // Single-window misplacement: when only one window is present, trust its
    // true length over the key it arrived under. (The endpoint sometimes
    // nests both limits under one key or swaps their order.) When both are
    // present the key-based slotting is trusted.
    match (primary, secondary) {
        (Some(window), None) if primary_is_weekly => (None, Some(window)),
        (None, Some(window)) if secondary_is_five_hour => (Some(window), None),
        (primary, secondary) => (primary, secondary),
    }
}

/// Find and parse the first present window among `keys`, falling back to the
/// nested `fallback` (`primary_window` / `secondary_window`).
fn candidate(data: &Value, keys: &[&str], fallback: &str) -> Option<SubscriptionWindow> {
    for key in keys {
        if let Some(parsed) = data.get(*key).and_then(parse_limit_entry) {
            return Some(parsed);
        }
    }
    data.get(fallback).and_then(parse_limit_entry)
}

/// Parse a single rate-limit entry. Returns `None` for non-objects so an
/// unexpected scalar under a window key doesn't short-circuit the other
/// window.
fn parse_limit_entry(value: &Value) -> Option<SubscriptionWindow> {
    let value = resolve_limit_window(value);
    if !value.is_object() {
        return None;
    }
    Some(SubscriptionWindow {
        percent_left: get_percent_left(value),
        reset_at_ms: value
            .get("reset_time_ms")
            .or_else(|| value.get("reset_at"))
            .and_then(epoch_ms),
        limit_window_seconds: value.get("limit_window_seconds").and_then(as_u64_safe),
    })
}

/// If an entry lacks both `reset_at` and `reset_time_ms` but carries a nested
/// `primary_window` object, the real window lives inside that sub-object.
fn resolve_limit_window(value: &Value) -> &Value {
    if value.get("reset_at").is_none()
        && value.get("reset_time_ms").is_none()
        && let Some(inner) = value.get("primary_window")
        && inner.is_object()
    {
        return inner;
    }
    value
}

/// Remaining percent of the window. Accepts `percent_left` (preferred),
/// `remaining_percent`, or derives it from `used_percent` as `100 - used`.
fn get_percent_left(value: &Value) -> Option<f32> {
    if let Some(p) = value
        .get("percent_left")
        .or_else(|| value.get("remaining_percent"))
        && let Some(f) = p.as_f64()
    {
        return Some(f as f32);
    }
    value
        .get("used_percent")
        .and_then(|v| v.as_f64())
        .map(|used| (100.0 - used).max(0.0) as f32)
}

/// Normalize a reset timestamp to epoch milliseconds. Newer responses send
/// milliseconds; older ones send seconds. A value past ~10^11 can only be
/// milliseconds, so anything smaller is treated as seconds and scaled up.
fn epoch_ms(value: &Value) -> Option<u64> {
    let raw = as_u64_safe(value)?;
    if raw > 100_000_000_000 {
        Some(raw)
    } else {
        Some(raw.saturating_mul(1000))
    }
}

/// Coerce a JSON number (int or float) to `u64`. Returns `None` for
/// non-numbers or negatives.
fn as_u64_safe(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    let f = value.as_f64()?;
    (f.is_finite() && f >= 0.0).then_some(f as u64)
}

/// First value among `keys` that is a JSON object.
fn first_object<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|k| data.get(*k))
        .find(|v| v.is_object())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowName {
    FiveHour,
    Weekly,
}

/// Infer a window's name from its length: ≤6h → five-hour, ≥6 days → weekly.
fn infer_name(window: &SubscriptionWindow) -> Option<WindowName> {
    let secs = window.limit_window_seconds?;
    if secs <= 6 * 3600 {
        Some(WindowName::FiveHour)
    } else if secs >= 6 * 24 * 3600 {
        Some(WindowName::Weekly)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_percent_left_shape() {
        let body = serde_json::json!({
            "rate_limit": {
                "five_hour": {
                    "percent_left": 80,
                    "reset_time_ms": 1750000000000_u64,
                    "limit_window_seconds": 18000
                },
                "weekly": {
                    "percent_left": 55,
                    "reset_time_ms": 1750500000000_u64,
                    "limit_window_seconds": 604800
                }
            }
        });

        let usage = parse_subscription_usage(&body);
        let five = usage.five_hour.expect("five_hour window");
        assert_eq!(five.percent_left, Some(80.0));
        assert_eq!(five.reset_at_ms, Some(1_750_000_000_000));
        assert_eq!(five.limit_window_seconds, Some(18000));
        let weekly = usage.weekly.expect("weekly window");
        assert_eq!(weekly.percent_left, Some(55.0));
    }

    #[test]
    fn derives_from_used_percent_and_normalizes_seconds() {
        // `rate_limits` (plural) key; `used_percent`; `reset_at` in seconds.
        let body = serde_json::json!({
            "rate_limits": {
                "five_hour": {
                    "used_percent": 25.0,
                    "reset_at": 1750000000_u64,
                    "limit_window_seconds": 18000
                },
                "weekly": {
                    "used_percent": 60.0,
                    "reset_at": 1750500000000_u64,
                    "limit_window_seconds": 604800
                }
            }
        });

        let usage = parse_subscription_usage(&body);
        let five = usage.five_hour.expect("five_hour window");
        assert_eq!(five.percent_left, Some(75.0));
        // seconds → ms
        assert_eq!(five.reset_at_ms, Some(1_750_000_000_000));
        let weekly = usage.weekly.expect("weekly window");
        assert_eq!(weekly.percent_left, Some(40.0));
    }

    #[test]
    fn accepts_remaining_percent_and_single_window() {
        let body = serde_json::json!({
            "rate_limit": {
                "primary_window": {
                    "remaining_percent": 12.5,
                    "reset_time_ms": 1750000000000_u64,
                    "limit_window_seconds": 18000
                }
            }
        });

        let usage = parse_subscription_usage(&body);
        assert_eq!(
            usage.five_hour.as_ref().and_then(|w| w.percent_left),
            Some(12.5)
        );
        assert!(usage.weekly.is_none());
    }

    #[test]
    fn relabels_single_window_by_length() {
        // Only a window under the `five_hour` key, but its length is a week —
        // it belongs in the weekly slot.
        let body = serde_json::json!({
            "rate_limit": {
                "five_hour": {
                    "percent_left": 10,
                    "reset_time_ms": 1750000000000_u64,
                    "limit_window_seconds": 604800
                }
            }
        });

        let usage = parse_subscription_usage(&body);
        assert!(usage.five_hour.is_none());
        let weekly = usage.weekly.expect("weekly window");
        assert_eq!(weekly.percent_left, Some(10.0));
    }

    #[test]
    fn unwraps_nested_primary_window() {
        let body = serde_json::json!({
            "rate_limit": {
                "primary": {
                    "primary_window": {
                        "percent_left": 90,
                        "reset_time_ms": 1750000000000_u64,
                        "limit_window_seconds": 18000
                    }
                }
            }
        });

        let usage = parse_subscription_usage(&body);
        assert_eq!(
            usage.five_hour.as_ref().and_then(|w| w.percent_left),
            Some(90.0)
        );
    }

    #[test]
    fn no_rate_limit_yields_default() {
        let body = serde_json::json!({ "unrelated": true });
        let usage = parse_subscription_usage(&body);
        assert!(usage.five_hour.is_none());
        assert!(usage.weekly.is_none());
    }

    #[test]
    fn rate_limit_not_an_object_is_ignored() {
        let body = serde_json::json!({ "rate_limit": "unavailable" });
        let usage = parse_subscription_usage(&body);
        assert!(usage.five_hour.is_none());
        assert!(usage.weekly.is_none());
    }

    #[test]
    fn non_object_window_entry_is_skipped_not_fatal() {
        // `five_hour` is a stray string; the weekly window must still parse.
        let body = serde_json::json!({
            "rate_limit": {
                "five_hour": "n/a",
                "weekly": {
                    "percent_left": 33,
                    "reset_time_ms": 1750000000000_u64,
                    "limit_window_seconds": 604800
                }
            }
        });

        let usage = parse_subscription_usage(&body);
        assert!(usage.five_hour.is_none());
        assert_eq!(
            usage.weekly.as_ref().and_then(|w| w.percent_left),
            Some(33.0)
        );
    }

    #[test]
    fn epoch_seconds_and_milliseconds_both_normalize_to_ms() {
        assert_eq!(
            epoch_ms(&serde_json::json!(1750000000_u64)),
            Some(1_750_000_000_000)
        );
        assert_eq!(
            epoch_ms(&serde_json::json!(1750000000000_u64)),
            Some(1_750_000_000_000)
        );
        assert_eq!(epoch_ms(&serde_json::json!("soon")), None);
    }
}
