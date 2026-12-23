//! Snapshot normalisation and session statistics: the same rules as the
//! page's `ui/metrics.mjs`. No network, files or state.

use octipus_plugin_sdk::ToolError;
use serde_json::{Map, Value, json};

use crate::time;

/// Key, label and unit of every reading.
const FIELDS: [(&str, &str, &str); 20] = [
    ("prefillTps", "Prefill", "tok/s"),
    ("outputTps", "Output", "tok/s"),
    ("cpuPercent", "CPU usage", "%"),
    ("ramTotalBytes", "System RAM total", "bytes"),
    ("ramAvailableBytes", "System RAM available", "bytes"),
    ("ramUsedBytes", "System RAM used", "bytes"),
    ("containerLimitBytes", "Container RAM limit", "bytes"),
    ("containerUsedBytes", "Container RAM used", "bytes"),
    ("swapUsedBytes", "Swap used", "bytes"),
    ("vramTotalBytes", "GPU VRAM total", "bytes"),
    ("vramUsedBytes", "GPU VRAM used", "bytes"),
    ("vramAvailableBytes", "GPU VRAM available", "bytes"),
    ("gpuPercent", "GPU usage", "%"),
    ("gpuTemperatureC", "GPU temperature", "°C"),
    ("gpuPowerWatts", "GPU power", "W"),
    ("processRssBytes", "Engine resident RAM", "bytes"),
    ("requestsProcessing", "Requests active", "requests"),
    ("requestsDeferred", "Requests queued", "requests"),
    ("contextHighWater", "Context high-water mark", "tokens"),
    ("latencyMs", "Probe latency", "ms"),
];
const MAX_SAMPLES: usize = 5000;

/// A reading: finite and not negative.
fn number(v: Option<&Value>) -> Option<f64> {
    v?.as_f64().filter(|n| valid(*n))
}

fn valid(n: f64) -> bool {
    n.is_finite() && n >= 0.0
}

/// As JSON: whole numbers without a decimal point.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn reading(n: Option<f64>) -> Value {
    match n {
        None => Value::Null,
        Some(n) if n.fract() == 0.0 && n < 9_007_199_254_740_992.0 => json!(n as i64),
        Some(n) => json!(n),
    }
}

/// Whether a JSON value counts as given (JavaScript truthiness, as the page has it).
pub fn given(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(_) => true,
    }
}

/// A given value as text, else `default`.
fn text(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(v) if given(Some(v)) => v.to_string(),
        _ => default.to_owned(),
    }
}

/// The first `max` UTF-16 code units, never half a character.
fn cut(s: String, max: usize) -> String {
    let mut units = 0;
    let end = s.char_indices().find_map(|(i, c)| {
        units += c.len_utf16();
        (units > max).then_some(i)
    });
    end.map_or(s.clone(), |i| s[..i].to_owned())
}

/// The value of one Prometheus sample line, by metric name.
fn sample(line: &str) -> Option<(&str, f64)> {
    let name_end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .filter(|i| *i > 0 && !line.starts_with(|c: char| c.is_ascii_digit()))?;
    let (name, mut rest) = line.split_at(name_end);
    if let Some(labels) = rest.strip_prefix('{') {
        rest = labels.split_once('}')?.1;
    }
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut parts = rest.split_whitespace();
    let value = parts.next()?;
    let timestamp = parts.next().unwrap_or("0");
    if parts.next().is_some() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((name, value.parse().ok().filter(|n| valid(*n))?))
}

/// The sum over all label sets of the metric `name`.
fn metric(samples: &[(&str, f64)], name: &str) -> Option<f64> {
    samples
        .iter()
        .filter(|(n, _)| *n == name)
        .map(|(_, v)| *v)
        .reduce(|a, b| a + b)
}

pub fn normalize(input: Option<&Value>, previous: Option<&Value>) -> Result<Value, ToolError> {
    let input = input
        .filter(|v| v.is_object() || v.is_array())
        .ok_or_else(|| ToolError::new("Snapshot object required."))?;
    let at = input
        .get("at")
        .and_then(Value::as_str)
        .and_then(time::parse)
        .ok_or_else(|| ToolError::new("Snapshot needs a valid at timestamp."))?;
    let metrics = match input.get("metrics") {
        Some(Value::String(s)) if s.encode_utf16().count() <= 1_000_000 => s.as_str(),
        m if !given(m) => "",
        _ => return Err(ToolError::new("Metrics must be text, at most 1 MB.")),
    };
    let samples: Vec<_> = metrics.split('\n').filter_map(sample).collect();
    let llama = |name: &str| metric(&samples, &format!("llamacpp:{name}"));

    let host = input.get("host");
    let mut values: Map<String, Value> = FIELDS
        .iter()
        .map(|(k, ..)| {
            (
                (*k).to_owned(),
                reading(number(host.and_then(|h| h.get(*k)))),
            )
        })
        .collect();
    values["latencyMs"] = reading(number(input.get("latencyMs")));
    values["requestsProcessing"] = reading(llama("requests_processing"));
    values["requestsDeferred"] = reading(llama("requests_deferred"));
    values["contextHighWater"] = reading(llama("n_tokens_max"));

    let counters = [
        ("promptTokens", llama("prompt_tokens_total")),
        ("promptSeconds", llama("prompt_seconds_total")),
        ("outputTokens", llama("tokens_predicted_total")),
        ("outputSeconds", llama("tokens_predicted_seconds_total")),
    ];
    // Counter deltas measure active throughput, not stale lifetime gauges.
    let later = previous
        .and_then(|p| p.get("at")?.as_str())
        .and_then(time::parse)
        .is_some_and(|p| at > p);
    let before = |key: &str| number(previous?.get("counters")?.get(key));
    let mut reset = false;
    for (field, [(tk, tokens), (sk, seconds)]) in [
        ("prefillTps", [counters[0], counters[1]]),
        ("outputTps", [counters[2], counters[3]]),
    ] {
        let mut rate = None;
        if let (Some(a), Some(b), Some(pa), Some(pb), true) =
            (tokens, seconds, before(tk), before(sk), later)
        {
            if a < pa || b < pb {
                reset = true;
            } else if a > pa && b > pb {
                rate = Some((a - pa) / (b - pb));
            }
        }
        values[field] = reading(rate);
    }

    // A model listing does not establish that the model is loaded.
    let models: Vec<Value> = input
        .get("models")
        .and_then(|m| m.get("data")?.as_array())
        .into_iter()
        .flatten()
        .take(100)
        .map(|m| {
            let name = m.get("id").filter(|v| given(Some(v))).or(m.get("name"));
            let state = match m.get("status") {
                Some(s @ (Value::Object(_) | Value::Null)) => text(s.get("value"), "unknown"),
                s => text(s, "advertised"),
            };
            json!({ "name": cut(text(name, "Unnamed model"), 300), "state": state })
        })
        .collect();

    let mut warnings: Vec<String> = input
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(20)
        .map(|w| cut(w.as_str().map_or_else(|| w.to_string(), str::to_owned), 500))
        .collect();
    if !given(host) {
        warnings
            .push("Host collector unavailable: RAM, CPU and GPU readings are unknown.".to_owned());
    }
    if metrics.is_empty() {
        warnings.push("Metrics unavailable. Enable llama-server --metrics.".to_owned());
    }
    if reset {
        warnings.push("Engine counters reset; throughput baseline restarted.".to_owned());
    }
    let counters: Map<_, _> = counters
        .into_iter()
        .map(|(k, v)| (k.to_owned(), reading(v)))
        .collect();
    let health = input.get("health").and_then(|h| h.get("status"));
    Ok(json!({
        "at": time::iso(at),
        "engineId": text(input.get("engineId"), ""),
        "models": models,
        "values": values,
        "counters": counters,
        "warnings": warnings,
        "reset": reset,
        "hostScope": cut(text(input.get("hostScope"), "Host scope unavailable"), 500),
        "health": cut(text(health, "unknown"), 100),
        "sleeping": input.get("props").and_then(|p| p.get("is_sleeping")?.as_bool()),
    }))
}

#[allow(clippy::cast_precision_loss)]
pub fn summarize(samples: Option<&Value>) -> Result<Value, ToolError> {
    let samples = samples
        .and_then(Value::as_array)
        .filter(|s| s.len() <= MAX_SAMPLES)
        .ok_or_else(|| ToolError::new("Session must contain at most 5000 samples."))?;
    let rows: Vec<&Value> = samples
        .iter()
        .filter(|s| {
            s.get("at")
                .and_then(Value::as_str)
                .and_then(time::parse)
                .is_some()
        })
        .collect();
    let metrics: Map<String, Value> = FIELDS
        .iter()
        .map(|(key, label, unit)| {
            let values: Vec<f64> = rows
                .iter()
                .filter_map(|r| number(r.get("values")?.get(*key)))
                .collect();
            let average =
                (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64);
            let summary = json!({
                "label": label,
                "unit": unit,
                "count": values.len(),
                "low": reading(values.iter().copied().reduce(f64::min)),
                "peak": reading(values.iter().copied().reduce(f64::max)),
                "average": reading(average),
            });
            ((*key).to_owned(), summary)
        })
        .collect();
    Ok(json!({
        "count": rows.len(),
        "startedAt": rows.first().map(|r| &r["at"]),
        "stoppedAt": rows.last().map(|r| &r["at"]),
        "metrics": metrics,
        "averageMethod": "Arithmetic mean of valid samples; inactive or missing throughput samples excluded.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(p: u32, s: u32, o: u32, t: u32) -> String {
        format!(
            "llamacpp:prompt_tokens_total {p}\nllamacpp:prompt_seconds_total {s}\nllamacpp:tokens_predicted_total {o}\nllamacpp:tokens_predicted_seconds_total {t}"
        )
    }

    fn at(second: u32, metrics: &str, previous: Option<&Value>) -> Value {
        let at = format!("2026-11-16T00:00:{second:02}Z");
        normalize(Some(&json!({ "at": at, "metrics": metrics })), previous).unwrap()
    }

    #[test]
    fn counter_deltas_give_active_rates_and_idle_stays_unavailable() {
        let a = at(0, &counters(100, 2, 10, 1), None);
        assert_eq!(a["values"]["prefillTps"], Value::Null);
        let b = at(10, &counters(300, 3, 60, 3), Some(&a));
        assert_eq!(b["values"]["prefillTps"], 200);
        assert_eq!(b["values"]["outputTps"], 25);
        let idle = at(20, &counters(300, 3, 60, 3), Some(&b));
        assert_eq!(idle["values"]["outputTps"], Value::Null);
    }

    #[test]
    fn a_counter_reset_and_missing_telemetry_are_said() {
        let a = at(0, &counters(100, 2, 10, 1), None);
        let b = at(10, &counters(1, 1, 1, 1), Some(&a));
        assert_eq!(b["reset"], true);
        assert_eq!(b["values"]["prefillTps"], Value::Null);
        assert_eq!(b["values"]["ramAvailableBytes"], Value::Null);
        assert_eq!(b["warnings"].as_array().unwrap().len(), 2);
        let listed = json!({ "at": "2026-11-16T00:00:00Z", "models": { "data": [{ "id": "Example model" }] } });
        assert_eq!(
            normalize(Some(&listed), None).unwrap()["models"],
            json!([{ "name": "Example model", "state": "advertised" }])
        );
    }

    #[test]
    fn a_summary_skips_invalid_values_and_keeps_zero() {
        let samples: Vec<Value> = [json!(0), json!(2), json!(null), json!("3"), json!(-2)]
            .into_iter()
            .map(|n| json!({ "at": "1970-01-01T00:00:01Z", "values": { "cpuPercent": n } }))
            .chain([
                json!({ "at": "nope", "values": { "cpuPercent": 90 } }),
                json!(null),
            ])
            .collect();
        let out = summarize(Some(&json!(samples))).unwrap();
        assert_eq!(out["count"], 5);
        assert_eq!(
            out["metrics"]["cpuPercent"],
            json!({ "label": "CPU usage", "unit": "%", "count": 2, "low": 0, "peak": 2, "average": 1 })
        );
        assert_eq!(out["metrics"]["outputTps"]["average"], Value::Null);
        assert!(summarize(Some(&json!(vec![Value::Null; 5001]))).is_err());
        assert!(summarize(None).is_err());
    }

    #[test]
    fn prometheus_lines() {
        let text = "# HELP foo\nm{model=\"a\"} 2\r\nm{model=\"b\"} 1 1700000000000\nx NaN\ny -1\nz 1 2 3\n1a 4\nb{} 1e3";
        let s: Vec<_> = text.split('\n').filter_map(sample).collect();
        assert_eq!(s, [("m", 2.0), ("m", 1.0), ("b", 1000.0)]);
        assert_eq!(metric(&s, "m"), Some(3.0));
        assert!(normalize(Some(&json!({ "at": "bad" })), None).is_err());
        assert!(
            normalize(
                Some(&json!({ "at": "2026-11-16T00:00:00Z", "metrics": 4 })),
                None
            )
            .is_err()
        );
    }
}
