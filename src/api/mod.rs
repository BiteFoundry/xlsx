//! Shared validation and compact output budgets for all four transports.
pub(crate) mod catalog;
pub(crate) mod schemas;
use crate::ops::{self, OpsError, PathScope};
use bitefoundry_mcp::{Args, McpToolDef, ToolCallOutput};
use schemas::{Method, SPECS};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::sync::LazyLock;

pub(crate) static TOOLS: LazyLock<Vec<McpToolDef>> = LazyLock::new(schemas::tools);
pub(crate) type Result<T> = std::result::Result<T, OpsError>;
pub(crate) fn bad(e: impl ToString) -> OpsError {
    OpsError::BadRequest(e.to_string())
}
pub(crate) fn string<'a>(a: &'a Value, k: &str) -> Result<&'a str> {
    a[k].as_str()
        .ok_or_else(|| bad(format!("{k} must be a string")))
}
pub(crate) fn flag(a: &Value, k: &str) -> bool {
    a[k] == true
}

// Serde engine types allow additional fields. Check supplied keys recursively against
// the typed wire form, including nested objects inside arrays.
pub(crate) fn decode<T: DeserializeOwned + Serialize>(raw: &Value) -> Result<T> {
    fn check(raw: &Value, typed: &Value) -> Result<()> {
        if let Some(map) = raw.as_object() {
            for (k, v) in map {
                check(
                    v,
                    typed
                        .get(k)
                        .ok_or_else(|| bad(format!("unknown field {k}")))?,
                )?
            }
        } else if let Some(list) = raw.as_array() {
            for (i, v) in list.iter().enumerate() {
                check(v, &typed[i])?
            }
        }
        Ok(())
    }
    let parsed = T::deserialize(raw).map_err(bad)?;
    check(raw, &json!(parsed))?;
    Ok(parsed)
}

pub(crate) fn validate(name: &str, a: &Value, batch: bool) -> Result<Method> {
    let i = SPECS
        .iter()
        .position(|s| s.0 == name)
        .ok_or_else(|| bad("unknown operation"))?;
    let method = SPECS[i].1;
    if batch && (method != Method::Write || !schemas::batch_allowed(name)) {
        return Err(bad("operation not allowed in edits"));
    }
    let schema = &TOOLS[i].input_schema;
    let props = schema["properties"].as_object().unwrap();
    let allowed: Vec<_> = props
        .keys()
        .map(String::as_str)
        .filter(|k| {
            !batch
                || !matches!(
                    *k,
                    "path" | "output_path" | "strip_signatures" | "force_unprotect" | "defer"
                )
        })
        .collect();
    let args = Args::new(a).map_err(bad)?;
    args.reject_unknown(&allowed).map_err(bad)?;
    for key in schema["required"].as_array().unwrap() {
        let k = key.as_str().unwrap();
        if !(batch && k == "path") && a.get(k).is_none() {
            return Err(bad(format!("missing {k}")));
        }
    }
    fn field(k: &str, v: &Value, p: &Value) -> Result<()> {
        let is = |t: &Value| match t.as_str() {
            Some("string") => v.is_string(),
            Some("integer") => v.as_u64().is_some(),
            Some("number") => v.is_number(),
            Some("boolean") => v.is_boolean(),
            Some("array") => v.is_array(),
            Some("object") => v.is_object(),
            Some("null") => v.is_null(),
            _ => true,
        };
        let valid = match &p["type"] {
            Value::Array(types) => types.iter().any(is),
            t => is(t),
        };
        if !valid || p["enum"].as_array().is_some_and(|e| !e.contains(v)) {
            return Err(bad(format!(
                "{k} must be {}",
                p.get("enum").unwrap_or(&p["type"])
            )));
        }

        if let Some(props) = p["properties"].as_object() {
            for (child, item) in v.as_object().into_iter().flatten() {
                field(
                    child,
                    item,
                    props
                        .get(child)
                        .ok_or_else(|| bad(format!("unknown field {child}")))?,
                )?;
            }
        }
        if p["items"]["properties"].is_object() {
            for item in v.as_array().unwrap() {
                field(k, item, &p["items"])?
            }
        }
        Ok(())
    }
    for (k, v) in args.as_map() {
        field(k, v, &props[k])?
    }
    Ok(method)
}

pub(crate) fn execute(
    scope: &PathScope,
    name: &str,
    a: &Value,
    max: usize,
) -> Result<ToolCallOutput> {
    let method = validate(name, a, false)?;
    let v = if method == Method::Write {
        ops::write::run(scope, name, a)?
    } else {
        ops::read::run(scope, name, a, max)?
    };
    render(method, name, v, max)
}

/// Fits a result into `max` characters, summarizing what a write already saved.
pub(crate) fn render(
    method: Method,
    name: &str,
    mut v: Value,
    max: usize,
) -> Result<ToolCallOutput> {
    let warnings = v.as_object_mut().and_then(|o| o.remove("warnings"));
    // Warnings are texts or structured objects, and stay as the write reported them.
    let output = |v: &Value, warned: bool| {
        let mut v = v.clone();
        if let Some(warnings) = warnings.as_ref().filter(|_| warned) {
            v["warnings"] = warnings.clone();
        }
        ToolCallOutput::json_structured(&v).map_err(bad)
    };
    let fits = |out: &ToolCallOutput| out.text.chars().count() <= max;
    let full = output(&v, true)?;
    if fits(&full) {
        return Ok(full);
    }
    if method == Method::Write {
        let mut summary = json!({"saved":true,"truncated":true});
        for key in [
            "output",
            "count",
            "pages",
            "added",
            "updated",
            "removed",
            "errors",
            "submitted",
        ] {
            if let Some(value) = v.get(key) {
                summary[key] = value.clone()
            }
        }
        for key in [
            "edited",
            "recalculated",
            "validation_alerts",
            "objects",
            "added_parts",
            "skipped_coords",
        ] {
            if let Some(list) = v[key].as_array() {
                summary[key] = json!(list.len())
            }
        }
        // The warnings outlast the summary, and nothing here may fail a finished write.
        let marker = json!({"saved":true,"truncated":true});
        for (v, warned) in [(&summary, true), (&marker, true), (&summary, false)] {
            let out = output(v, warned)?;
            if fits(&out) {
                return Ok(out);
            }
        }
        return output(&summary, true);
    }
    if name == "page-preview" {
        // The images come beside this text, so a preview is cut down rather than refused.
        let mut summary = json!({"page_count":v["page_count"],"truncated":true});
        if let Some(page) = v.get("page") {
            summary["page"] = page.clone();
        }
        let out = output(&summary, true)?;
        if fits(&out) {
            return Ok(out);
        }
        v = json!({"truncated":true});
    } else if let Some(sheets) = v["sheets"].as_array() {
        v = json!({"total":sheets.len(),"truncated":true});
    }
    let mut out = output(&v, true)?;
    if v.get("total").is_some() && matches!(name, "info" | "list-sheets") {
        out = out.with_warning("Raise --max-output-chars")
    }
    let n = out.text.chars().count();
    if n > max {
        return Err(minimum(n));
    }
    Ok(out)
}

pub(crate) fn minimum(n: usize) -> OpsError {
    bad(format!("min {n} chars required, raise --max-output-chars"))
}

pub(crate) fn page(
    mut base: Value,
    key: &str,
    items: impl Iterator<Item = Value>,
    offset: usize,
    total: usize,
    max: usize,
) -> Result<Value> {
    let get = key == "cells";
    let cursor = if get { "next_address" } else { "next_offset" };
    base["total"] = json!(total);
    base[key] = json!([]);
    let mut size = 0;
    let mut count = 0;
    let mut accepted = vec![];
    let mut items = items.peekable();
    // Account for the compact array contents once. Cursor size varies at each boundary.
    let envelope = |v: &mut Value, n: usize, next: Option<&Value>| {
        let more = offset + n < total;
        v["truncated"] = json!(more);
        v[cursor] = if !more {
            Value::Null
        } else if get {
            json!(format!(
                "'{}'!{}@{}",
                v["sheet"].as_str().unwrap().replace('\'', "''"),
                v["range"].as_str().unwrap(),
                next.unwrap()["address"].as_str().unwrap()
            ))
        } else {
            json!(offset + n)
        };
    };
    while let Some(item) = items.next() {
        size += item.to_string().chars().count() + usize::from(!accepted.is_empty());
        accepted.push(item);
        envelope(&mut base, accepted.len(), items.peek());
        if base.to_string().chars().count() + size <= max {
            count = accepted.len()
        }
        if size > max {
            break;
        }
    }
    if count == 0 && !accepted.is_empty() {
        envelope(&mut base, 1, accepted.get(1).or_else(|| items.peek()));
        base["excerpted"] = json!(true);
        let first = &accepted[0];
        let mut low = 0;
        let mut high = first.to_string().chars().count();
        let excerpt = |n| {
            if get {
                json!([{"address":first["address"],"display":first["display"].as_str().unwrap_or_default().chars().take(n).collect::<String>(),"excerpted":true}])
            } else {
                json!([{"excerpt":first.to_string().chars().take(n).collect::<String>()}])
            }
        };
        base[key] = excerpt(0);
        let min = base.to_string().chars().count();
        if min > max {
            return Err(minimum(min));
        }
        while low < high {
            let mid = (low + high).div_ceil(2);
            base[key] = excerpt(mid);
            if base.to_string().chars().count() <= max {
                low = mid
            } else {
                high = mid - 1
            }
        }
        base[key] = excerpt(low);
    } else {
        envelope(
            &mut base,
            count,
            accepted.get(count).or_else(|| items.peek()),
        );
        accepted.truncate(count);
        base[key] = Value::Array(accepted);
    }
    Ok(base)
}
