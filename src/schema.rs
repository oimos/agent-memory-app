//! Minimal JSON Schema validator for the subset used by bundled CCMEM schemas:
//! `type` (string or array), `enum`, `required`, `properties`, `additionalProperties: false`,
//! `items`, `minimum`. Unsupported keywords are rejected at load time so a schema cannot
//! silently validate less than it claims.
use anyhow::{Result, bail};
use serde_json::Value;

pub const EXPORT_SCHEMAS: &[(&str, &str)] = &[
    ("manifest-v1", include_str!("../schemas/export/manifest-v1.schema.json")),
    ("retrieval-trace-v1", include_str!("../schemas/export/retrieval-trace-v1.schema.json")),
    ("feedback-v1", include_str!("../schemas/export/feedback-v1.schema.json")),
    ("change-v1", include_str!("../schemas/export/change-v1.schema.json")),
    ("evaluation-result-v1", include_str!("../schemas/export/evaluation-result-v1.schema.json")),
    ("aggregate-v1", include_str!("../schemas/export/aggregate-v1.schema.json")),
    ("replay-query-v1", include_str!("../schemas/export/replay-query-v1.schema.json")),
];

const KNOWN: &[&str] = &["$schema", "$id", "title", "description", "type", "enum", "required", "properties", "additionalProperties", "items", "minimum"];

pub fn get(name: &str) -> Result<Value> {
    let (_, s) = EXPORT_SCHEMAS.iter().find(|(n, _)| *n == name).ok_or_else(|| anyhow::anyhow!("unknown schema {name}"))?;
    let v: Value = serde_json::from_str(s)?;
    check_supported(&v, "#")?;
    Ok(v)
}

fn check_supported(s: &Value, at: &str) -> Result<()> {
    let Some(o) = s.as_object() else { bail!("{at}: schema must be an object") };
    for k in o.keys() {
        if !KNOWN.contains(&k.as_str()) {
            bail!("{at}: unsupported schema keyword {k}");
        }
    }
    if let Some(p) = o.get("properties").and_then(|p| p.as_object()) {
        for (k, v) in p {
            check_supported(v, &format!("{at}/properties/{k}"))?;
        }
    }
    if let Some(i) = o.get("items") {
        check_supported(i, &format!("{at}/items"))?;
    }
    Ok(())
}

fn type_ok(t: &str, v: &Value) -> bool {
    match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        _ => false,
    }
}

/// Returns a list of violations (empty = valid).
pub fn validate(schema: &Value, v: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    walk(schema, v, "$", &mut errs);
    errs
}

fn walk(s: &Value, v: &Value, at: &str, errs: &mut Vec<String>) {
    if let Some(t) = s.get("type") {
        let ok = match t {
            Value::String(t) => type_ok(t, v),
            Value::Array(ts) => ts.iter().filter_map(|x| x.as_str()).any(|t| type_ok(t, v)),
            _ => false,
        };
        if !ok {
            errs.push(format!("{at}: expected type {t}, got {}", short(v)));
            return;
        }
    }
    if let Some(e) = s.get("enum").and_then(|e| e.as_array())
        && !e.contains(v)
    {
        errs.push(format!("{at}: value {} not in enum", short(v)));
    }
    if let (Some(m), Some(n)) = (s.get("minimum").and_then(|m| m.as_f64()), v.as_f64())
        && n < m
    {
        errs.push(format!("{at}: {n} < minimum {m}"));
    }
    if let Some(o) = v.as_object() {
        if let Some(req) = s.get("required").and_then(|r| r.as_array()) {
            for r in req.iter().filter_map(|r| r.as_str()) {
                if !o.contains_key(r) {
                    errs.push(format!("{at}: missing required {r}"));
                }
            }
        }
        let props = s.get("properties").and_then(|p| p.as_object());
        for (k, x) in o {
            match props.and_then(|p| p.get(k)) {
                Some(ps) => walk(ps, x, &format!("{at}.{k}"), errs),
                None if s.get("additionalProperties") == Some(&Value::Bool(false)) => errs.push(format!("{at}: unexpected property {k}")),
                None => {}
            }
        }
    }
    if let (Some(items), Some(a)) = (s.get("items"), v.as_array()) {
        for (i, x) in a.iter().enumerate() {
            walk(items, x, &format!("{at}[{i}]"), errs);
        }
    }
}

fn short(v: &Value) -> String {
    let s = v.to_string();
    if s.len() > 40 { format!("{}…", crate::util::truncate_utf8(&s, 40)) } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn all_bundled_schemas_load() {
        for (n, _) in EXPORT_SCHEMAS {
            get(n).unwrap();
        }
    }

    #[test]
    fn validates_subset() {
        let s = get("feedback-v1").unwrap();
        let good = json!({"schema_version":1,"trace_id":"t","rating":"useful","reason_category":null,"actor":"human","ts":"x","reason_text_included":false});
        assert!(validate(&s, &good).is_empty());
        let mut bad = good.clone();
        bad["rating"] = json!("great");
        bad["extra"] = json!(1);
        bad.as_object_mut().unwrap().remove("ts");
        let e = validate(&s, &bad);
        assert_eq!(e.len(), 3, "{e:?}");
        let mut bad2 = good;
        bad2["reason_text_included"] = json!(true);
        assert_eq!(validate(&s, &bad2).len(), 1);
    }

    #[test]
    fn rejects_unknown_keyword() {
        assert!(check_supported(&json!({"type":"string","pattern":"x"}), "#").is_err());
    }
}
