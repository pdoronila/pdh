//! Code mode's catalog (ADR 0030, decision 2): which tools a script may
//! call, and the compact TypeScript declarations `code.run`'s description
//! lists for them. Pure functions; the registry supplies specs and config.

use serde_json::Value;

use crate::registry::glob;

/// Tools a script may never call, whatever the config says.
const NEVER: [&str; 3] = ["code.run", "agent.run", "plan.submit"];
const NEVER_PREFIXES: [&str; 2] = ["codemax.", "self."];

/// Nesting deeper than this renders as `any`.
const MAX_DEPTH: usize = 4;

/// Whether a script may call the tool `spec` describes; `Err` says why not.
/// `allowlisted` is the agent's allowlist (empty or `*` = every tool),
/// `globs` the code-mode `callable` globs, `mode` the session mode's
/// narrower globs (plan mode: the plan-allowed tools), if any. Flags come
/// from the spec itself (`callers`, `requires_approval`, `catalog`). The
/// registry uses this one check for both the catalog it offers and the
/// nested calls it refuses.
pub(crate) fn callable(
    spec: &Value,
    allowlisted: &[String],
    globs: &[String],
    mode: Option<&[String]>,
) -> Result<(), String> {
    let name = spec["name"].as_str().unwrap_or_default();
    let everything = allowlisted.is_empty() || allowlisted.iter().any(|g| g == "*");
    if !everything && !allowlisted.iter().any(|g| glob(g, name)) {
        return Err(format!("{name} is not available to this agent"));
    }
    if NEVER.contains(&name) || NEVER_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return Err(format!("{name} can't be called from a script"));
    }
    if spec["catalog"] == true {
        return Err(format!("{name} runs scripts; a script can't call it"));
    }
    if spec["requires_approval"] == true {
        return Err(format!(
            "{name} is guarded (needs a human's approval); call it directly"
        ));
    }
    if let Some(callers) = spec["callers"].as_array()
        && !callers.iter().any(|c| c == "code")
    {
        return Err(format!("{name} can only be called directly"));
    }
    if !globs.iter().any(|g| glob(g, name)) {
        return Err(format!("{name} is not in code mode's `callable` list"));
    }
    if let Some(mode) = mode
        && !mode.iter().any(|g| glob(g, name))
    {
        return Err(format!("{name} can't be called from a script in this mode"));
    }
    Ok(())
}

/// One declaration line per spec, sorted by name:
/// `fs.read(i:{path:string,offset?:number}):Promise<any>`.
pub(crate) fn declarations(specs: &[Value]) -> String {
    let mut lines: Vec<(String, String)> = specs
        .iter()
        .filter_map(|s| {
            let name = s["name"].as_str()?;
            let line = format!(
                "{}(i:{}):Promise<any>",
                path(name),
                ts(&s["input_schema"], 0)
            );
            Some((name.to_owned(), line))
        })
        .collect();
    lines.sort();
    lines
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `fs.read` → `fs.read`; `web-search` → `["web-search"]`.
fn path(name: &str) -> String {
    let mut out = String::new();
    for (i, seg) in name.split('.').enumerate() {
        if is_ident(seg) {
            if i > 0 {
                out.push('.');
            }
            out.push_str(seg);
        } else {
            out.push('[');
            out.push_str(&quote(seg));
            out.push(']');
        }
    }
    out
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn quote(s: &str) -> String {
    Value::String(s.to_owned()).to_string()
}

fn union(parts: Vec<String>) -> String {
    let mut seen: Vec<String> = Vec::new();
    for p in parts {
        if !seen.contains(&p) {
            seen.push(p);
        }
    }
    if seen.is_empty() || seen.iter().any(|p| p == "any") {
        return "any".into();
    }
    seen.join("|")
}

/// A JSON schema as a TypeScript type.
fn ts(schema: &Value, depth: usize) -> String {
    if depth > MAX_DEPTH {
        return "any".into();
    }
    if let Some(values) = schema["enum"].as_array() {
        return union(
            values
                .iter()
                .map(|v| match v {
                    Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {
                        v.to_string()
                    }
                    _ => "any".into(),
                })
                .collect(),
        );
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(options) = schema[key].as_array() {
            return union(options.iter().map(|o| ts(o, depth + 1)).collect());
        }
    }
    match &schema["type"] {
        Value::String(t) => typed(t, schema, depth),
        Value::Array(types) => union(
            types
                .iter()
                .map(|t| {
                    t.as_str()
                        .map_or_else(|| "any".into(), |t| typed(t, schema, depth))
                })
                .collect(),
        ),
        _ => "any".into(),
    }
}

fn typed(t: &str, schema: &Value, depth: usize) -> String {
    match t {
        "string" => "string".into(),
        "number" | "integer" => "number".into(),
        "boolean" => "boolean".into(),
        "null" => "null".into(),
        "array" => {
            let item = match schema.get("items") {
                Some(items) => ts(items, depth + 1),
                None => "any".into(),
            };
            if item.contains('|') {
                format!("({item})[]")
            } else {
                format!("{item}[]")
            }
        }
        "object" => object(schema, depth),
        _ => "any".into(),
    }
}

fn object(schema: &Value, depth: usize) -> String {
    let Some(props) = schema["properties"].as_object().filter(|p| !p.is_empty()) else {
        return "object".into();
    };
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort();
    let fields: Vec<String> = keys
        .into_iter()
        .map(|k| {
            let key = if is_ident(k) { k.clone() } else { quote(k) };
            let opt = if required.contains(&k.as_str()) {
                ""
            } else {
                "?"
            };
            format!("{key}{opt}:{}", ts(&props[k], depth + 1))
        })
        .collect();
    format!("{{{}}}", fields.join(","))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn all() -> Vec<String> {
        vec!["*".into()]
    }

    #[test]
    fn declarations_snapshot() {
        let specs = [
            json!({ "name": "fs.read", "input_schema": {
                "type": "object",
                "properties": { "path": { "type": "string" }, "offset": { "type": "integer" } },
                "required": ["path"],
            }}),
            json!({ "name": "web-search", "input_schema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "mode": { "enum": ["fast", "deep"] },
                    "n": { "enum": [1, 5] },
                },
                "required": ["query", "mode"],
            }}),
            json!({ "name": "mcp.my-server.go", "input_schema": {
                "type": "object",
                "properties": {
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "ids": { "type": "array", "items": { "type": ["string", "number"] } },
                    "any_list": { "type": "array" },
                    "maybe": { "type": ["string", "null"] },
                    "either": { "anyOf": [{ "type": "boolean" }, { "type": "integer" }] },
                    "one": { "oneOf": [{ "type": "string" }, { "type": "null" }] },
                    "odd-key": { "type": "boolean" },
                },
                "required": ["odd-key"],
            }}),
            json!({ "name": "deep", "input_schema": {
                "type": "object",
                "properties": { "a": { "type": "object", "properties": {
                    "b": { "type": "object", "properties": {
                        "c": { "type": "object", "properties": {
                            "d": { "type": "object", "properties": {
                                "e": { "type": "string" } } } } } } } } } },
                "required": ["a"],
            }}),
            json!({ "name": "empty", "input_schema": { "type": "object" } }),
            json!({ "name": "none", "input_schema": {} }),
        ];
        let expected = [
            r#"deep(i:{a:{b?:{c?:{d?:{e?:any}}}}}):Promise<any>"#,
            r#"empty(i:object):Promise<any>"#,
            r#"fs.read(i:{offset?:number,path:string}):Promise<any>"#,
            r#"mcp["my-server"].go(i:{any_list?:any[],either?:boolean|number,ids?:(string|number)[],maybe?:string|null,"odd-key":boolean,one?:string|null,tags?:string[]}):Promise<any>"#,
            r#"none(i:any):Promise<any>"#,
            r#"["web-search"](i:{mode:"fast"|"deep",n?:1|5,query:string}):Promise<any>"#,
        ]
        .join("\n");
        assert_eq!(declarations(&specs), expected);
    }

    #[test]
    fn callable_refuses_with_a_reason() {
        let ok = json!({ "name": "fs.read" });
        assert_eq!(callable(&ok, &[], &all(), None), Ok(()));
        assert_eq!(callable(&ok, &["fs.*".into()], &all(), None), Ok(()));
        let refused = |spec: Value, allow: &[String], globs: &[String]| {
            callable(&spec, allow, globs, None).unwrap_err()
        };
        assert!(refused(ok.clone(), &["git.*".into()], &all()).contains("not available"));
        assert!(refused(ok.clone(), &[], &["git.*".into()]).contains("callable"));
        assert!(
            refused(json!({ "name": "x", "callers": ["direct"] }), &[], &all())
                .contains("directly")
        );
        assert_eq!(
            callable(
                &json!({ "name": "x", "callers": ["direct", "code"] }),
                &[],
                &all(),
                None
            ),
            Ok(())
        );
        assert!(
            refused(
                json!({ "name": "x", "requires_approval": true }),
                &[],
                &all()
            )
            .contains("guarded")
        );
        assert!(refused(json!({ "name": "x", "catalog": true }), &[], &all()).contains("scripts"));
        for name in [
            "code.run",
            "agent.run",
            "plan.submit",
            "codemax.stop",
            "self.merge",
        ] {
            assert!(
                callable(&json!({ "name": name }), &[], &all(), None).is_err(),
                "{name}"
            );
        }
        // A mode's globs narrow the callable ones; they never widen them.
        let plan: Vec<String> = vec!["fs.read".into(), "search.*".into()];
        assert_eq!(callable(&ok, &[], &all(), Some(&plan)), Ok(()));
        let edit = json!({ "name": "edit.replace" });
        assert_eq!(
            callable(&edit, &[], &all(), Some(&plan)).unwrap_err(),
            "edit.replace can't be called from a script in this mode"
        );
        assert!(
            callable(&ok, &[], &["git.*".into()], Some(&plan))
                .unwrap_err()
                .contains("callable")
        );
        assert!(callable(&json!({ "name": "code.run" }), &[], &all(), Some(&all())).is_err());
    }
}
