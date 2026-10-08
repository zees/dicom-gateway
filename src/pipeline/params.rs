/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! Parameters a script declares in `fn parameters()`: what they are, how
//! the configured values are checked against them, and how the config
//! editor shows and reads them.
//!
//! ```rhai
//! fn parameters() {
//!     #{
//!         suffix: #{ type: "string", default_value: " [GW]", label: "Suffix", help: "…" },
//!         settle_secs: #{ type: "int", default_value: 60, min: 1, max: 3600 },
//!     }
//! }
//! ```
//!
//! `default` is a reserved word in Rhai, hence `default_value`; a quoted
//! `"default"` key is read as well.

use std::path::Path;

use anyhow::{anyhow, bail, Result};
use rhai::{Dynamic, Map};

/// What kind of value a parameter takes, and so which control edits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    String,
    Int,
    Float,
    Bool,
    /// A file name inside the pipeline's `files` folder.
    File,
    /// A list of texts.
    List,
    /// Texts by key.
    Map,
}

impl ParamKind {
    pub const ALL: [ParamKind; 7] = [
        ParamKind::String, ParamKind::Int, ParamKind::Float, ParamKind::Bool,
        ParamKind::File, ParamKind::List, ParamKind::Map,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ParamKind::String => "string",
            ParamKind::Int => "int",
            ParamKind::Float => "float",
            ParamKind::Bool => "bool",
            ParamKind::File => "file",
            ParamKind::List => "list",
            ParamKind::Map => "map",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

#[derive(Debug, Clone)]
pub struct ParamSpec {
    pub name: String,
    pub kind: ParamKind,
    pub default: Option<toml::Value>,
    pub required: bool,
    pub label: String,
    pub help: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// Read what `parameters()` returned.
pub fn specs_from(declared: Dynamic) -> Result<Vec<ParamSpec>> {
    let map = declared
        .try_cast::<Map>()
        .ok_or_else(|| anyhow!("parameters() must return a map of parameter name to declaration"))?;
    let mut specs = Vec::new();
    for (name, decl) in map {
        let name = name.to_string();
        let decl = decl
            .try_cast::<Map>()
            .ok_or_else(|| anyhow!("parameter {name}: the declaration must be a map like #{{ type: \"string\" }}"))?;
        let text = |key: &str| decl.get(key).map(|v| v.to_string()).unwrap_or_default();
        let number = |key: &str| -> Result<Option<f64>> {
            match decl.get(key) {
                None => Ok(None),
                Some(v) => v
                    .as_int()
                    .map(|i| i as f64)
                    .or_else(|_| v.as_float())
                    .map(Some)
                    .map_err(|_| anyhow!("parameter {name}: {key} must be a number")),
            }
        };
        for key in decl.keys() {
            if !["type", "default_value", "default", "required", "label", "help", "min", "max"].contains(&key.as_str()) {
                bail!("parameter {name}: unknown declaration key {key:?}");
            }
        }
        let kind = ParamKind::parse(&text("type")).ok_or_else(|| {
            anyhow!("parameter {name}: type must be one of {}",
                    ParamKind::ALL.map(ParamKind::name).join(", "))
        })?;
        let default = match decl.get("default_value").or_else(|| decl.get("default")) {
            None => None,
            Some(v) => {
                let value = to_toml(v).map_err(|e| anyhow!("parameter {name}: default: {e}"))?;
                check_value(kind, &value).map_err(|e| anyhow!("parameter {name}: default: {e}"))?;
                Some(value)
            }
        };
        let required = match decl.get("required") {
            None => false,
            Some(v) => v.as_bool().map_err(|_| anyhow!("parameter {name}: required must be true or false"))?,
        };
        specs.push(ParamSpec {
            label: if text("label").is_empty() { name.clone() } else { text("label") },
            help: text("help"),
            min: number("min")?,
            max: number("max")?,
            name,
            kind,
            default,
            required,
        });
    }
    Ok(specs)
}

/// A script value as TOML: what a default looks like in the file.
fn to_toml(v: &Dynamic) -> Result<toml::Value> {
    if let Ok(s) = v.clone().into_immutable_string() {
        return Ok(toml::Value::String(s.to_string()));
    }
    if let Ok(i) = v.as_int() {
        return Ok(toml::Value::Integer(i));
    }
    if let Ok(f) = v.as_float() {
        return Ok(toml::Value::Float(f));
    }
    if let Ok(b) = v.as_bool() {
        return Ok(toml::Value::Boolean(b));
    }
    if v.is_array() {
        let array = v.clone().into_array().expect("array");
        return Ok(toml::Value::Array(array.iter().map(to_toml).collect::<Result<_>>()?));
    }
    if v.is_map() {
        let map = v.clone().try_cast::<Map>().expect("map");
        return Ok(toml::Value::Table(
            map.iter().map(|(k, v)| Ok((k.to_string(), to_toml(v)?))).collect::<Result<_>>()?,
        ));
    }
    bail!("a {} cannot be a parameter value", v.type_name())
}

fn is_scalar(v: &toml::Value) -> bool {
    matches!(v, toml::Value::String(_) | toml::Value::Integer(_) | toml::Value::Float(_) | toml::Value::Boolean(_))
}

/// Whether `value` is of `kind`.
fn check_value(kind: ParamKind, value: &toml::Value) -> Result<()> {
    let ok = match kind {
        ParamKind::String | ParamKind::File => value.is_str(),
        ParamKind::Int => value.is_integer(),
        ParamKind::Float => value.is_float() || value.is_integer(),
        ParamKind::Bool => value.is_bool(),
        ParamKind::List => value.as_array().is_some_and(|a| a.iter().all(is_scalar)),
        ParamKind::Map => value.as_table().is_some_and(|t| t.values().all(is_scalar)),
    };
    if !ok {
        bail!("expected {}, found {}", describe(kind), value.type_str());
    }
    Ok(())
}

fn describe(kind: ParamKind) -> &'static str {
    match kind {
        ParamKind::String => "a text",
        ParamKind::File => "a file name",
        ParamKind::Int => "a whole number",
        ParamKind::Float => "a number",
        ParamKind::Bool => "true or false",
        ParamKind::List => "a list of values",
        ParamKind::Map => "a table of key = value",
    }
}

/// The configured parameters checked against a declaration.
pub struct Checked {
    /// What a hook sees in `ctx.params`.
    pub params: toml::Table,
    /// Everything that does not fit the declaration, each as one sentence.
    pub problems: Vec<String>,
}

/// The parameters a hook sees, and what is wrong with them.
///
/// Problems do not stop the pipeline (the gateway warns and starts, so it can
/// still be repaired from the browser editor): a value of the wrong type
/// gives way to the default, if there is one, and everything else is passed
/// on as configured. A hook that depends on it fails when it runs.
pub fn effective(specs: &[ParamSpec], given: &toml::Table, files: Option<&Path>) -> Checked {
    let mut problems = Vec::new();
    for name in given.keys() {
        if !specs.iter().any(|s| s.name == *name) {
            problems.push(format!(
                "unknown parameter {name:?} (the script declares {})",
                if specs.is_empty() { "none".to_string() } else {
                    specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
                }
            ));
        }
    }
    // Undeclared names are passed on as written.
    let mut out: toml::Table = given
        .iter()
        .filter(|(name, _)| !specs.iter().any(|s| s.name == **name))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for spec in specs {
        let Some(value) = given.get(&spec.name).or(spec.default.as_ref()) else {
            if spec.required {
                problems.push(format!("parameter {:?} is required", spec.name));
            }
            continue;
        };
        if let Err(e) = check_value(spec.kind, value) {
            problems.push(format!("parameter {:?}: {e}", spec.name));
            out.insert(spec.name.clone(), spec.default.clone().unwrap_or_else(|| value.clone()));
            continue;
        }
        if let Some(n) = value.as_float().or_else(|| value.as_integer().map(|i| i as f64))
            && (spec.min.is_some_and(|min| n < min) || spec.max.is_some_and(|max| n > max))
        {
            problems.push(format!(
                "parameter {:?}: {n} is outside {}..{}",
                spec.name,
                spec.min.map(|m| m.to_string()).unwrap_or_default(),
                spec.max.map(|m| m.to_string()).unwrap_or_default()
            ));
        }
        if spec.kind == ParamKind::File {
            let name = value.as_str().unwrap_or_default();
            match files {
                None => problems.push(format!("parameter {:?} names a file, but the pipeline has no files folder", spec.name)),
                Some(dir) => match super::script::file_in(dir, name) {
                    Ok(path) if path.is_file() => {}
                    Ok(path) => problems.push(format!("parameter {:?}: {} does not exist", spec.name, path.display())),
                    Err(e) => problems.push(format!("parameter {:?}: {e}", spec.name)),
                },
            }
        }
        out.insert(spec.name.clone(), value.clone());
    }
    Checked { params: out, problems }
}

// ── The config editor's side ────────────────────────────────────────────────────

/// A value as the editor shows it: lists one per line, tables `key = value`
/// per line, everything else as written.
pub fn to_form(value: &toml::Value) -> String {
    let scalar = |v: &toml::Value| match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match value {
        toml::Value::Array(a) => a.iter().map(scalar).collect::<Vec<_>>().join("\n"),
        toml::Value::Table(t) => t.iter().map(|(k, v)| format!("{k} = {}", scalar(v))).collect::<Vec<_>>().join("\n"),
        other => scalar(other),
    }
}

/// What the editor submitted for a parameter of `kind`, as the value to
/// write; `None` leaves the key out (so the default applies). Text that does
/// not fit the kind is kept as text, so the check names the problem instead
/// of the input silently disappearing.
pub fn from_form(kind: ParamKind, text: &str) -> Option<toml::Value> {
    let t = text.trim();
    match kind {
        ParamKind::Bool => Some(toml::Value::Boolean(t == "on" || t == "true")),
        _ if t.is_empty() => None,
        ParamKind::String | ParamKind::File => Some(toml::Value::String(text.to_string())),
        ParamKind::Int => Some(t.parse().map(toml::Value::Integer).unwrap_or_else(|_| toml::Value::String(t.into()))),
        ParamKind::Float => Some(t.parse().map(toml::Value::Float).unwrap_or_else(|_| toml::Value::String(t.into()))),
        ParamKind::List => Some(toml::Value::Array(
            t.lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| toml::Value::String(l.into())).collect(),
        )),
        ParamKind::Map => {
            let mut table = toml::Table::new();
            for line in t.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let Some((key, value)) = line.split_once('=') else {
                    return Some(toml::Value::String(format!("{line:?} is not key = value")));
                };
                table.insert(key.trim().to_string(), toml::Value::String(value.trim().to_string()));
            }
            Some(toml::Value::Table(table))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(source: &str) -> Result<Vec<ParamSpec>> {
        let engine = rhai::Engine::new();
        specs_from(engine.eval::<Dynamic>(source).unwrap())
    }

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    const DECLARED: &str = r#"#{
        suffix: #{ type: "string", default_value: " [GW]", label: "Suffix" },
        settle_secs: #{ type: "int", "default": 60, min: 1, max: 3600 },
        defaults: #{ type: "map", required: true },
        aets: #{ type: "list" },
        strict: #{ type: "bool", default_value: false },
    }"#;

    #[test]
    fn a_declaration_is_read_with_its_defaults() {
        let s = specs(DECLARED).unwrap();
        let suffix = s.iter().find(|p| p.name == "suffix").unwrap();
        assert_eq!(suffix.kind, ParamKind::String);
        assert_eq!(suffix.default, Some(toml::Value::String(" [GW]".into())));
        assert_eq!(suffix.label, "Suffix");
        let settle = s.iter().find(|p| p.name == "settle_secs").unwrap();
        assert_eq!((settle.min, settle.max), (Some(1.0), Some(3600.0)));
        assert_eq!(s.iter().find(|p| p.name == "aets").unwrap().label, "aets", "label defaults to the name");
    }

    #[test]
    fn a_bad_declaration_is_named() {
        for (source, expected) in [
            (r#"#{ a: #{ type: "number" } }"#, "type must be one of"),
            (r#"#{ a: #{ type: "int", default_value: "x" } }"#, "default"),
            (r#"#{ a: #{ type: "int", maximum: 3 } }"#, "unknown declaration key"),
            (r#"#{ a: "int" }"#, "must be a map"),
            (r#"[1]"#, "map of parameter name"),
        ] {
            let err = specs(source).unwrap_err().to_string();
            assert!(err.contains(expected), "{source}: {err}");
        }
    }

    #[test]
    fn configured_values_are_checked_and_defaults_filled_in() {
        let s = specs(DECLARED).unwrap();
        let ok = effective(&s, &table("[defaults]\nInstitutionName = \"X\""), None);
        assert!(ok.problems.is_empty(), "{:?}", ok.problems);
        let out = ok.params;
        assert_eq!(out["suffix"].as_str(), Some(" [GW]"));
        assert_eq!(out["settle_secs"].as_integer(), Some(60));
        assert!(!out.contains_key("aets"), "no default, not given: absent");

        let bad = effective(&s, &table("sufix = \"x\"\nsettle_secs = 0\nstrict = \"yes\""), None);
        let err = bad.problems.join("; ");
        for expected in ["unknown parameter \"sufix\"", "outside 1..3600", "\"strict\": expected true or false",
                         "\"defaults\" is required"] {
            assert!(err.contains(expected), "{expected}: {err}");
        }
        // Still usable: the wrong type gives way to the default, the rest is
        // passed on as configured.
        assert_eq!(bad.params["strict"].as_bool(), Some(false));
        assert_eq!(bad.params["settle_secs"].as_integer(), Some(0));
        assert_eq!(bad.params["sufix"].as_str(), Some("x"));
    }

    #[test]
    fn a_file_parameter_must_name_a_file_in_the_files_folder() {
        let s = specs(r#"#{ plan: #{ type: "file" } }"#).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plan.dcm"), b"x").unwrap();
        let problems = |t: &str, dir: Option<&Path>| effective(&s, &table(t), dir).problems.join("; ");
        assert_eq!(problems("plan = \"plan.dcm\"", Some(dir.path())), "");
        assert!(problems("plan = \"other.dcm\"", Some(dir.path())).contains("does not exist"));
        assert!(problems("plan = \"../x\"", Some(dir.path())).contains("inside the files folder"));
        assert!(problems("plan = \"plan.dcm\"", None).contains("no files folder"));
    }

    #[test]
    fn form_text_round_trips_for_every_kind() {
        for (kind, value) in [
            (ParamKind::String, toml::Value::String(" [GW]".into())),
            (ParamKind::Int, toml::Value::Integer(60)),
            (ParamKind::Float, toml::Value::Float(1.5)),
            (ParamKind::Bool, toml::Value::Boolean(true)),
            (ParamKind::List, toml::Value::Array(vec!["A".into(), "B".into()])),
            (ParamKind::Map, toml::Value::Table(table("InstitutionName = \"Example Hospital\"\nAccessionNumber = \"NONE\""))),
        ] {
            let text = to_form(&value);
            let text = if kind == ParamKind::Bool { "on".to_string() } else { text };
            assert_eq!(from_form(kind, &text), Some(value), "{kind:?}");
        }
        assert_eq!(from_form(ParamKind::Int, " "), None, "empty: default applies");
        assert_eq!(from_form(ParamKind::Bool, ""), Some(toml::Value::Boolean(false)));
        assert!(from_form(ParamKind::Int, "abc").unwrap().is_str(), "kept, so the check names it");
    }
}
