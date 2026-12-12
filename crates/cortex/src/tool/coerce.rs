//! Lenient coercion of tool-call arguments for open-weight models.
//!
//! Open-weight models (DeepSeek/Qwen/GLM) frequently emit array or object tool
//! arguments as JSON *strings* — e.g. `{"operations": "[{...}]"}` for a
//! `write_memory` batch, or an array whose items are each a stringified object.
//! Strict `serde_json::from_value` rejects those, producing a synthetic
//! `InvalidArgs` error and wasting a retry round-trip. This module retries the
//! parse with such strings coerced to their parsed form, and likewise numbers
//! and booleans sent as strings (`{"timeout_ms": "5000"}`).

use serde_json::Value;

use super::{Tool, ToolParseError};

/// Most number- or boolean-looking strings a failed call may hold and still
/// have them coerced. The search tries every combination, so this bounds it
/// at 64 parses of a call that has already failed.
const MAX_SCALAR_CANDIDATES: usize = 6;

/// Parse `raw_args` into a typed [`Tool`], retrying with JSON-string
/// arguments coerced to their parsed array/object form, then with number and
/// boolean strings coerced too, if the strict parse fails with
/// [`ToolParseError::InvalidArgs`].
///
/// The coercion is only *kept* when it makes the parse succeed. If the retry
/// still fails, the original strict error is returned unchanged — so a genuinely
/// malformed call still surfaces its real message, and a legitimate string
/// argument is never silently mangled (a string field won't deserialize from an
/// array/object, so a wrongful coercion just fails the retry and is discarded).
pub(crate) fn parse_with_coercion(name: &str, raw_args: Value) -> Result<Tool, ToolParseError> {
    match Tool::parse(name, raw_args.clone()) {
        Ok(tool) => Ok(tool),
        Err(err @ ToolParseError::InvalidArgs { .. }) => {
            let coerced = coerce_json_string_args(&raw_args);
            if let Some(coerced) = &coerced {
                if let Ok(tool) = Tool::parse(name, coerced.clone()) {
                    tracing::debug!(tool = %name, "coerced JSON-string tool args on retry");
                    return Ok(tool);
                }
            }
            if let Some(tool) = parse_with_scalars(name, coerced.unwrap_or(raw_args)) {
                tracing::debug!(tool = %name, "coerced scalar-string tool args on retry");
                return Ok(tool);
            }
            Err(err)
        }
        Err(other) => Err(other),
    }
}

/// The number or boolean `s` spells exactly, if any. An integer only counts
/// when it prints back the same, so an id such as `007` or one too long for
/// 64 bits stays the string it is, and nothing is ever rounded.
pub(crate) fn scalar_from_str(s: &str) -> Option<Value> {
    match s {
        "true" | "True" => return Some(Value::Bool(true)),
        "false" | "False" => return Some(Value::Bool(false)),
        _ => {}
    }
    let number = serde_json::from_str::<serde_json::Number>(s).ok()?;
    (number.to_string() == s).then_some(Value::Number(number))
}

/// Parse with number and boolean strings coerced, changing as few as possible.
///
/// The typed parse is the judge: a field that wants a string rejects the
/// number, so the smallest set that parses never holds a genuine string.
fn parse_with_scalars(name: &str, args: Value) -> Option<Tool> {
    fn paths(v: &Value, at: &str, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => map.iter().for_each(|(k, v)| {
                let k = k.replace('~', "~0").replace('/', "~1");
                paths(v, &format!("{at}/{k}"), out);
            }),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .for_each(|(i, v)| paths(v, &format!("{at}/{i}"), out)),
            Value::String(s) if scalar_from_str(s).is_some() => out.push(at.to_string()),
            _ => {}
        }
    }
    let mut candidates = Vec::new();
    paths(&args, "", &mut candidates);
    if candidates.len() > MAX_SCALAR_CANDIDATES {
        return None;
    }
    let mut subsets: Vec<u32> = (1..1u32 << candidates.len()).collect();
    subsets.sort_by_key(|subset| subset.count_ones());
    subsets.into_iter().find_map(|subset| {
        let mut attempt = args.clone();
        for (i, path) in candidates.iter().enumerate() {
            if subset & (1 << i) != 0 {
                let slot = attempt.pointer_mut(path)?;
                *slot = scalar_from_str(slot.as_str()?)?;
            }
        }
        Tool::parse(name, attempt).ok()
    })
}

/// Walk `args`, replacing any string value that itself parses as a JSON array
/// or object with the parsed value (recursing into arrays/objects). Scalars
/// encoded as strings (`"5"`, `"true"`) are left to [`parse_with_scalars`].
/// Returns `Some(coerced)` only when something actually changed, so the caller
/// can cheaply skip a pointless retry.
fn coerce_json_string_args(args: &Value) -> Option<Value> {
    let mut out = args.clone();
    coerce_in_place(&mut out).then_some(out)
}

/// Recursively coerce JSON-string array/object values in place. Returns whether
/// any value was changed. A replaced value is not recursed into again — the
/// parsed JSON is already structured, and the observed failure modes are one
/// level of stringification, not nested re-encoding.
fn coerce_in_place(v: &mut Value) -> bool {
    match v {
        // `fold`, not `any`: every child must be visited for its side effect.
        // `any` short-circuits on the first coercion and would leave the rest
        // of the arguments un-coerced.
        #[allow(clippy::unnecessary_fold)]
        Value::Object(map) => map
            .values_mut()
            .fold(false, |acc, val| coerce_in_place(val) || acc),
        #[allow(clippy::unnecessary_fold)]
        Value::Array(arr) => arr
            .iter_mut()
            .fold(false, |acc, item| coerce_in_place(item) || acc),
        Value::String(s) => {
            let trimmed = s.trim_start();
            if trimmed.starts_with('[') || trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                    if matches!(parsed, Value::Array(_) | Value::Object(_)) {
                        *v = parsed;
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::names as tn;
    use serde_json::json;

    #[test]
    fn coerces_whole_array_field_sent_as_json_string() {
        // write_memory batch: `operations` is an array of objects, but the model
        // sent the entire array as a JSON string. Strict parse fails; coercion
        // should make it parse.
        let op = json!({"action": "add", "filename": "new.md", "content": "hi"});
        let raw = json!({ "operations": serde_json::to_string(&json!([op])).unwrap() });
        // Strict parse fails on the stringified array...
        assert!(matches!(
            Tool::parse(tn::WRITE_MEMORY, raw.clone()),
            Err(ToolParseError::InvalidArgs { .. })
        ));
        // ...but the coercion-aware parse succeeds.
        assert!(matches!(
            parse_with_coercion(tn::WRITE_MEMORY, raw),
            Ok(Tool::WriteMemory(_))
        ));
    }

    #[test]
    fn coerces_array_items_sent_as_json_strings() {
        // Each array item stringified individually.
        let op = json!({"action": "add", "filename": "new.md", "content": "hi"});
        let raw = json!({ "operations": [serde_json::to_string(&op).unwrap()] });
        assert!(matches!(
            parse_with_coercion(tn::WRITE_MEMORY, raw),
            Ok(Tool::WriteMemory(_))
        ));
    }

    #[test]
    fn well_formed_args_are_untouched() {
        // A correct call must not be altered or double-parsed.
        let raw = json!({
            "operations": [{"action": "add", "filename": "new.md", "content": "hi"}]
        });
        assert!(matches!(
            parse_with_coercion(tn::WRITE_MEMORY, raw),
            Ok(Tool::WriteMemory(_))
        ));
    }

    #[test]
    fn genuinely_malformed_args_keep_their_original_error() {
        // A call that is broken in a way coercion can't fix must still surface
        // an InvalidArgs error (not a false success, not a different error).
        let raw = json!({ "operations": 42 }); // wrong type entirely
        assert!(matches!(
            parse_with_coercion(tn::WRITE_MEMORY, raw),
            Err(ToolParseError::InvalidArgs { .. })
        ));
    }

    #[test]
    fn coerce_leaves_non_json_strings_alone() {
        // Strings that merely start with a bracket-ish char but aren't valid
        // JSON, and ordinary prose, are left as-is (returns None → no change).
        let raw = json!({ "a": "hello", "b": "[not json", "c": "42" });
        assert!(coerce_json_string_args(&raw).is_none());
    }

    #[test]
    fn coerce_reports_change_only_when_it_happens() {
        let changed = json!({ "x": "[1,2,3]" });
        let out = coerce_json_string_args(&changed).expect("should coerce");
        assert_eq!(out["x"], json!([1, 2, 3]));
    }

    #[test]
    fn scalars_sent_as_strings_reach_their_typed_fields() {
        // `command` looks like a number too, and must stay the string it is.
        let raw = json!({"command": "42", "timeout_ms": "5000", "tty": "true"});
        let Ok(Tool::RunShell(args)) = parse_with_coercion(tn::RUN_SHELL, raw) else {
            panic!("scalar strings must be coerced");
        };
        assert_eq!(args.command, "42");
        assert_eq!(args.timeout_ms, Some(5000));
        assert_eq!(args.tty, Some(true));

        // Not a whole number: the model gets its error, never a rounded value.
        let raw = json!({"command": "ls", "timeout_ms": "5000.5"});
        assert!(parse_with_coercion(tn::RUN_SHELL, raw).is_err());
    }

    #[test]
    fn only_an_exact_scalar_spelling_is_converted() {
        for (text, value) in [
            ("5", json!(5)),
            ("-3", json!(-3)),
            ("0.5", json!(0.5)),
            ("9007199254740993", json!(9_007_199_254_740_993_u64)),
            ("True", json!(true)),
        ] {
            assert_eq!(scalar_from_str(text), Some(value), "{text}");
        }
        for text in [
            "",
            " 5",
            "007",
            "5000ms",
            "1e-500",
            "99999999999999999999999",
            "null",
        ] {
            assert_eq!(scalar_from_str(text), None, "{text}");
        }
    }
}
