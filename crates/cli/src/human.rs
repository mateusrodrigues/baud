//! Output for people. Scripts should use `--json`, whose shape the method
//! schemas pin down; this text may change.

use std::fmt::Write;

use baud_proto::methods::session::{BlockInfo, Closed, SessionListResult, WindowInfo};
use baud_proto::methods::{ApiDescribeResult, ApiListResult};
use serde_json::Value;

pub fn api_list(r: &ApiListResult) -> String {
    let width = r.methods.iter().map(|m| m.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for m in &r.methods {
        let _ = writeln!(out, "{:width$}  {}", m.name, m.summary);
    }
    out
}

pub fn api_describe(r: &ApiDescribeResult) -> String {
    let mut out = format!("{}: {}\n", r.name, r.summary);
    for (title, schema) in [("Params", &r.params), ("Result", &r.result)] {
        let _ = writeln!(out, "\n{title}:");
        let fields = fields(schema);
        if fields.is_empty() {
            let _ = writeln!(out, "  (none)");
            continue;
        }
        let width = fields.iter().map(|f| f.0.len()).max().unwrap_or(0);
        let tw = fields.iter().map(|f| f.1.len()).max().unwrap_or(0);
        for (name, ty, doc) in fields {
            let line = format!("  {name:width$}  {ty:tw$}  {doc}");
            let _ = writeln!(out, "{}", line.trim_end());
        }
    }
    out.push_str("\nFull JSON Schemas: baud api describe --json ");
    out.push_str(&r.name);
    out.push('\n');
    out
}

/// A schema's top-level properties as (name, type, description). Optional
/// ones get a `?` after the name.
fn fields(schema: &Value) -> Vec<(String, String, String)> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    props
        .iter()
        .map(|(name, p)| {
            let name = if required.contains(&name.as_str()) {
                name.clone()
            } else {
                format!("{name}?")
            };
            let doc = p
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            (name, type_name(p), doc)
        })
        .collect()
}

fn type_name(s: &Value) -> String {
    if let Some(r) = s.get("$ref").and_then(Value::as_str) {
        return r.rsplit('/').next().unwrap_or(r).to_owned();
    }
    match s.get("type") {
        Some(Value::String(t)) if t == "array" => {
            format!("{}[]", s.get("items").map_or("any".into(), type_name))
        }
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(ts)) => {
            let names: Vec<String> = ts
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "null")
                .map(|t| {
                    if t == "array" {
                        format!("{}[]", s.get("items").map_or("any".into(), type_name))
                    } else {
                        t.to_owned()
                    }
                })
                .collect();
            names.join("|")
        }
        _ => match s.get("anyOf").or_else(|| s.get("oneOf")) {
            Some(Value::Array(alts)) => alts
                .iter()
                .filter(|a| a.get("type").and_then(Value::as_str) != Some("null"))
                .map(type_name)
                .collect::<Vec<_>>()
                .join("|"),
            _ => "any".into(),
        },
    }
}

pub fn session_list(r: &SessionListResult) -> String {
    if r.sessions.is_empty() {
        return "No sessions.\n".into();
    }
    let mut out = String::new();
    for s in &r.sessions {
        let _ = writeln!(out, "{}{}", s.id, label(&s.label));
        for w in &s.windows {
            window(&mut out, w, w.id == s.active_window);
        }
    }
    out
}

fn window(out: &mut String, w: &WindowInfo, active: bool) {
    let _ = writeln!(
        out,
        "  {}{}  {}x{}{}",
        w.id,
        label(&w.label),
        w.size.cols,
        w.size.rows,
        if active { "  active" } else { "" }
    );
    for b in &w.blocks {
        block(out, b, b.id == w.focused);
    }
}

fn block(out: &mut String, b: &BlockInfo, focused: bool) {
    let a = b.area;
    let _ = writeln!(
        out,
        "    {}{}  {}x{} at {},{}  {}{}",
        b.id,
        label(&b.label),
        a.cols,
        a.rows,
        a.col,
        a.row,
        if b.running { "running" } else { "not running" },
        if focused { "  focused" } else { "" }
    );
}

fn label(l: &Option<String>) -> String {
    l.as_ref().map_or(String::new(), |l| format!(" ({l})"))
}

pub fn closed(c: &Closed) -> String {
    let mut out = String::new();
    for id in c.blocks.iter().chain(&c.windows).chain(&c.sessions) {
        let _ = writeln!(out, "closed {id}");
    }
    out
}

/// IDs, one per line.
pub fn ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for id in ids {
        out.push_str(id);
        out.push('\n');
    }
    out
}

/// Pretty JSON, for results that have no human form (`api call`).
pub fn json(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).expect("JSON values serialize");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_proto::methods::session::SessionCreate;
    use baud_proto::methods::{MethodInfo, find};

    #[test]
    fn describe_lists_fields() {
        let d = MethodInfo::of::<SessionCreate>().describe();
        let text = api_describe(&d);
        assert!(text.starts_with("session.create: "), "{text}");
        assert!(text.contains("  label?    string"), "{text}");
        assert!(text.contains("  command?  string[]"), "{text}");
        assert!(text.contains("  session  string"), "{text}");
    }

    #[test]
    fn describe_names_refs_and_empty_params() {
        let text = api_describe(&find("session.new_split").unwrap().describe());
        assert!(text.contains("direction  Direction"), "{text}");
        let text = api_describe(&find("session.list").unwrap().describe());
        assert!(text.contains("Params:\n  (none)"), "{text}");
        assert!(text.contains("  sessions   SessionInfo[]"), "{text}");
        assert!(text.contains("  event_seq  integer"), "{text}");
    }
}
