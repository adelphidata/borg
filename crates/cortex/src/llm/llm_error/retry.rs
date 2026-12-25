//! Retry-after extraction: parses the HTTP `Retry-After` header, the structured
//! `error.retry_after` JSON field, Google's `RetryInfo` proto encoding, and
//! free-form "try again in N" hints into a clamped [`Duration`]. Every shape is
//! bounded to `[1s, 24h]` so a degenerate hint can't park a credential.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::LlmError;

/// Ceiling for every retry-after shape: a degenerate provider hint
/// (`retry_after: 999999999`) must not park a credential for a month.
const MAX_RETRY_SECS: u64 = 24 * 60 * 60;

/// Parse an HTTP `Retry-After` header value. RFC 9110 allows two forms: a
/// delta in seconds (e.g. `"300"`) or an HTTP-date
/// (`"Wed, 21 Oct 2026 07:28:00 GMT"`), read as the time left until that
/// instant. Both clamp to a 24-hour ceiling so a degenerate
/// `Retry-After: 99999999` can't park a credential for a month.
///
/// `Retry-After: 0` and a date already in the past mean "retry now", so they
/// return a zero delay rather than `None` — `None` would hand the decision to
/// the local backoff schedule and wait longer than the provider asked.
/// Negative, non-finite, and unparseable values return `None`.
pub fn parse_retry_after_header(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        return Some(Duration::from_secs_f64(secs.min(MAX_RETRY_SECS as f64)));
    }
    retry_after_http_date(value, chrono::Utc::now())
}

/// Delay until an HTTP-date `Retry-After` value, measured from `now`. The
/// IMF-fixdate form every current server emits is an RFC 2822 date with a
/// `GMT` zone, which chrono's RFC 2822 parser reads directly.
fn retry_after_http_date(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let delta_ms = (at.with_timezone(&chrono::Utc) - now).num_milliseconds();
    let delta_ms = delta_ms.clamp(0, (MAX_RETRY_SECS * 1000) as i64);
    Some(Duration::from_millis(delta_ms as u64))
}

/// Shortest in-loop wait the request retry path honours. A provider (or proxy)
/// that always answers `Retry-After: 0` would otherwise burn every retry in a
/// few milliseconds.
const MIN_IN_LOOP_RETRY: Duration = Duration::from_millis(250);

/// Delay the request retry loop sleeps for a provider hint: the hint itself,
/// floored at [`MIN_IN_LOOP_RETRY`].
pub(crate) fn in_loop_retry_delay(hint: Duration) -> Duration {
    hint.max(MIN_IN_LOOP_RETRY)
}

/// Replace the `retry_after` field on a `Retryable` error with the supplied
/// override. Used by the request path to plumb the HTTP `Retry-After` header
/// in after `classify_status` has already inspected the body. Header wins
/// when both are present (it's authoritative from the provider). The HTTP
/// status is kept: the pool records it on the benched credential.
pub(crate) fn override_retry_after(err: LlmError, override_value: Option<Duration>) -> LlmError {
    let Some(ra) = override_value else {
        return err;
    };
    match err {
        LlmError::Retryable {
            source,
            reason,
            status,
            ..
        } => LlmError::Retryable {
            source,
            retry_after: Some(ra),
            reason,
            status,
        },
        other => other,
    }
}

/// Extract a `retry_after` duration from a JSON error response body. Applies
/// the same finite/positive/24h-clamp guards as `parse_retry_after_header` so
/// a degenerate `"retry_after": -1` or `999999999` doesn't park a credential
/// for absurd durations.
pub fn parse_retry_after(body: &str) -> Option<Duration> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let raw = &v["error"]["retry_after"];
    // Number form is the spec'd shape (OpenAI, OpenRouter native); string form
    // ("30", "1.5") is a fallback for upstreams that pass through a stringified
    // value via OpenRouter's `error.metadata.raw` wrapper. Each candidate is
    // validated finite/positive before short-circuiting so a degenerate
    // `retry_after: 0` doesn't mask a valid Google `retryDelay` fallback.
    let valid = |n: f64| -> Option<f64> {
        if n.is_finite() && n > 0.0 {
            Some(n)
        } else {
            None
        }
    };
    let secs = raw
        .as_f64()
        .and_then(valid)
        .or_else(|| {
            raw.as_str()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .and_then(valid)
        })
        .or_else(|| parse_google_retry_delay(&v).and_then(valid));
    if let Some(secs) = secs {
        return Some(Duration::from_secs_f64(secs.min(MAX_RETRY_SECS as f64)));
    }
    // An error delivered *inside* a stream never had HTTP headers of its own,
    // so providers echo them in the JSON instead: `error.headers` (OpenAI),
    // `error.metadata.headers` (OpenRouter), or top-level `headers`. Same
    // guards as the header path; a zero delay is as meaningless here as above.
    parse_embedded_retry_after_header(&v).filter(|d| !d.is_zero())
}

/// `Retry-After` echoed inside a JSON error body, matched case-insensitively
/// under each place providers are known to put it.
fn parse_embedded_retry_after_header(v: &serde_json::Value) -> Option<Duration> {
    let places = [
        v.get("error").and_then(|e| e.get("headers")),
        v.get("error")
            .and_then(|e| e.get("metadata"))
            .and_then(|m| m.get("headers")),
        v.get("headers"),
    ];
    places
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_object)
        .flat_map(|headers| headers.iter())
        .filter(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .find_map(|(_, value)| match value {
            serde_json::Value::String(s) => parse_retry_after_header(s),
            serde_json::Value::Number(n) => parse_retry_after_header(&n.to_string()),
            _ => None,
        })
}

/// Walk `error.details[]` for the first `retryDelay` string in Google's
/// `RetryInfo` proto encoding (e.g. `"37s"`, `"1.5s"`). Returns seconds as
/// `f64` so the caller can apply the same clamp guards as the other shapes.
fn parse_google_retry_delay(v: &serde_json::Value) -> Option<f64> {
    let details = v.get("error")?.get("details")?.as_array()?;
    for d in details {
        let Some(raw) = d.get("retryDelay").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(stripped) = raw.strip_suffix('s') else {
            continue;
        };
        if let Ok(n) = stripped.parse::<f64>() {
            return Some(n);
        }
    }
    None
}

/// Fallback extraction for free-form provider retry hints when the structured
/// `retry_after` field is absent. Recognizes:
///
/// - JSON `reset_at` / `resets_at` / `retry_until` (top-level, inside the
///   `error` object, OR nested under `error.metadata.raw` — OpenRouter wraps
///   upstream errors there). These are instants, never durations.
/// - Epoch seconds and epoch milliseconds (autodetected via magnitude).
/// - ISO-8601 timestamps.
/// - JSON `resets_in_seconds` in the same places: a duration.
/// - Free-form patterns in error messages: `quotaResetDelay: 2500ms` (Google),
///   `try again in 5 minutes`, `retry after 45 seconds`, `reset after 2m`.
///
/// Clamps the result to `[1s, 24h]` — defends against absurd hints like
/// `retry_after: 999999999`.
pub fn parse_retry_hint_from_body(body: &str) -> Option<Duration> {
    if body.is_empty() {
        return None;
    }
    let now = SystemTime::now();
    let now_unix_ms = now
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)?;

    let try_value = |v: &serde_json::Value| -> Option<Duration> {
        // Try numeric (epoch s or ms).
        if let Some(n) = v.as_f64() {
            let ms = if n.abs() > 1_000_000_000_000.0 {
                n as i64
            } else {
                (n * 1000.0) as i64
            };
            let delta_ms = ms - now_unix_ms;
            if delta_ms > 0 {
                return Some(clamp_retry(Duration::from_millis(delta_ms as u64)));
            }
            return None;
        }
        // Try string (ISO-8601 or numeric-as-string).
        if let Some(s) = v.as_str() {
            if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(s) {
                let ts_ms = ts.timestamp_millis();
                let delta_ms = ts_ms - now_unix_ms;
                if delta_ms > 0 {
                    return Some(clamp_retry(Duration::from_millis(delta_ms as u64)));
                }
            }
            if let Ok(n) = s.parse::<f64>() {
                let ms = if n.abs() > 1_000_000_000_000.0 {
                    n as i64
                } else {
                    (n * 1000.0) as i64
                };
                let delta_ms = ms - now_unix_ms;
                if delta_ms > 0 {
                    return Some(clamp_retry(Duration::from_millis(delta_ms as u64)));
                }
            }
        }
        None
    };

    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);

    for key in ["reset_at", "resets_at", "retry_until"] {
        if let Some(d) = try_value(&parsed[key]) {
            return Some(d);
        }
        // Beside the error's own type and message (usage-limit bodies).
        if let Some(d) = try_value(&parsed["error"][key]) {
            return Some(d);
        }
        // Nested at error.metadata.raw (OpenRouter wraps upstream errors).
        if let Some(d) = try_value(&parsed["error"]["metadata"]["raw"][key]) {
            return Some(d);
        }
        // Sometimes the upstream body is a JSON-encoded string inside `raw`.
        if let Some(s) = parsed["error"]["metadata"]["raw"].as_str() {
            if let Ok(inner) = serde_json::from_str::<serde_json::Value>(s) {
                if let Some(d) = try_value(&inner[key]) {
                    return Some(d);
                }
                if let Some(d) = try_value(&inner["error"][key]) {
                    return Some(d);
                }
            }
        }
    }

    // The same window as a duration. After the instants: a body that names
    // both is exact about the instant and rounds the duration.
    let duration_places = [
        &parsed["resets_in_seconds"],
        &parsed["error"]["resets_in_seconds"],
        &parsed["error"]["metadata"]["raw"]["resets_in_seconds"],
    ];
    if let Some(d) = duration_places.into_iter().find_map(seconds_field) {
        return Some(d);
    }

    // Free-form patterns in `error.message` or root.
    let msg_haystack = [
        parsed["error"]["message"].as_str().unwrap_or(""),
        parsed["message"].as_str().unwrap_or(""),
        body,
    ]
    .join(" ");
    let lower = msg_haystack.to_ascii_lowercase();

    // Google quotaResetDelay
    if let Some(d) = parse_unit_value(&lower, &["quotaresetdelay"]) {
        return Some(clamp_retry(d));
    }
    // "try again in N units" / "retry after N units" / "resets in N units"
    if let Some(d) = parse_unit_value(&lower, RESET_WINDOW_MARKERS) {
        return Some(clamp_retry(d));
    }
    None
}

/// Lead-ins for a wait written as prose, in lowercase.
const RESET_WINDOW_MARKERS: &[&str] = &[
    "try again in",
    "retry after",
    "retry in",
    "resets in",
    "reset in",
    "resets after",
    "reset after",
];

/// A JSON field that holds a wait in seconds, as a number or a numeric
/// string. Zero, negative and non-finite values are no hint at all.
fn seconds_field(v: &serde_json::Value) -> Option<Duration> {
    let secs = v
        .as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite() && *n > 0.0)?;
    Some(clamp_retry(Duration::from_secs_f64(
        secs.min(MAX_RETRY_SECS as f64),
    )))
}

fn clamp_retry(d: Duration) -> Duration {
    let secs = d.as_secs().clamp(1, MAX_RETRY_SECS);
    Duration::from_secs(secs)
}

/// What may stand between a marker and its number: spacing, the punctuation
/// of a JSON field (`quotaResetDelay":"2500ms"`), and "about".
fn is_marker_gap(c: char) -> bool {
    c.is_ascii_whitespace() || matches!(c, ':' | '=' | '"' | '\'' | '\\' | '~')
}

/// The text from the number on, when a number follows the marker directly.
///
/// A number further away belongs to something else: "retry after you update
/// billing (request 81234)" names no wait, and reading one out of it would
/// turn a refusal into a rate limit.
fn number_after_marker(rest: &str) -> Option<&str> {
    let mut rest = rest.trim_start_matches(is_marker_gap);
    for word in ["approximately", "about"] {
        if let Some(after) = rest.strip_prefix(word) {
            rest = after.trim_start_matches(is_marker_gap);
            break;
        }
    }
    rest.starts_with(|c: char| c.is_ascii_digit())
        .then_some(rest)
}

/// Milliseconds in one of `unit`, the word (or letter) that follows the
/// number. No unit is seconds. `None` for a word that is no unit of time:
/// "retry after 30 requests" names no wait.
///
/// Days and weeks are read as what they are. A usage window is often that
/// long ("resets in 3 days"), and read as seconds it became a three-second
/// wait that sent the same refused request again and again.
fn unit_millis(unit: &str) -> Option<f64> {
    Some(match unit {
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1.0,
        "" | "s" | "sec" | "secs" | "second" | "seconds" => 1000.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        "w" | "wk" | "wks" | "week" | "weeks" => 604_800_000.0,
        _ => return None,
    })
}

/// Scan `text` for any of `markers` and parse the duration that follows one
/// directly. The units are those of [`unit_millis`].
fn parse_unit_value(text: &str, markers: &[&str]) -> Option<Duration> {
    markers.iter().find_map(|marker| {
        // Every occurrence: the first may be prose and a later one the hint.
        text.match_indices(marker)
            .find_map(|(start, _)| duration_at(number_after_marker(&text[start + marker.len()..])?))
    })
}

/// The duration at the start of `text`, which begins with a digit: a number
/// and the unit word after it, if one is there.
fn duration_at(text: &str) -> Option<Duration> {
    let digits = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    // "retry after 60." ends a sentence: the dot is not part of the number.
    let num = text[..digits].trim_end_matches('.');
    let n = num.parse::<f64>().ok()?;
    // The unit is on the same line. A word on the next line ("Request ID")
    // is other text, and the number stands alone, in seconds.
    let tail = text[num.len()..].trim_start_matches([' ', '\t']);
    let unit_len = tail
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(tail.len());
    let mult_ms = unit_millis(&tail[..unit_len])?;
    Some(Duration::from_millis((n * mult_ms) as u64))
}
