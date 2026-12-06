//! Typed structures for the configuration file as written, before it is checked. Each struct rejects unknown fields.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_norway::{Mapping, Value};

/// Top level of the main config file or of an included file.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FileText {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, deserialize_with = "string_or_number")]
    pub interval: Option<String>,
    #[serde(default)]
    pub watch: Option<bool>,
    #[serde(default, deserialize_with = "string_or_number")]
    pub watch_delay: Option<String>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub archive: Option<ArchiveText>,
    #[serde(default)]
    pub dashboard: Option<DashboardText>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    /// Profiles stay as raw YAML until a job merges them in. Their fields get a separate check beforehand. That way a typo in a profile is reported against the profile itself.
    #[serde(default)]
    pub profiles: Mapping,
    /// Jobs stay as raw YAML too. Their profiles and variables have to be merged in before the typed form can be built.
    #[serde(default)]
    pub jobs: Mapping,
}

/// Archive settings.
#[derive(Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchiveText {
    #[serde(default, deserialize_with = "string_or_number")]
    pub max_size: Option<String>,
}

/// Dashboard settings.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DashboardText {
    pub port: u16,
    #[serde(default = "default_recent_events")]
    pub recent_events: usize,
    #[serde(default = "default_refresh")]
    pub refresh: u64,
}

fn default_recent_events() -> usize { 200 }
fn default_refresh() -> u64 { 10 }

/// Job body after its profiles are merged in and its variables are expanded.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct JobText {
    #[serde(default)]
    pub profile: Vec<String>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub each: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub sides: Mapping,
    #[serde(default)]
    pub where_: BTreeMap<String, Value>,
    #[serde(default)]
    pub split: Vec<String>,
    #[serde(default, deserialize_with = "string_or_null")]
    pub flow: String,
    #[serde(default, deserialize_with = "string_or_null")]
    pub resolve: String,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default = "default_true")]
    pub copy_times: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub watch: bool,
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub on: BTreeMap<String, CommandText>,
    #[serde(default)]
    pub transform: BTreeMap<String, CommandText>,
}

fn default_true() -> bool { true }

/// Fields allowed in a job body. Profiles are checked against this list too.
pub const JOB_FIELDS: [&str; 15] = ["profile", "vars", "each", "sides", "where", "split", "flow", "resolve", "ignore", "copy_times", "read_only", "watch", "log", "on", "transform"];

/// Shell command from the config, written as a bare string or as a mapping with `run` and `timeout`.
#[derive(Clone, Debug)]
pub struct CommandText {
    pub run: String,
    pub timeout: Option<String>,
}

impl<'de> Deserialize<'de> for CommandText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<CommandText, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Full { run: String, #[serde(default, deserialize_with = "string_or_number")] timeout: Option<String> }
        match Value::deserialize(d)? {
            Value::String(run) => Ok(CommandText { run, timeout: None }),
            v @ Value::Mapping(_) => {
                let full: Full = serde_norway::from_value(v).map_err(serde::de::Error::custom)?;
                Ok(CommandText { run: full.run, timeout: full.timeout })
            }
            other => Err(serde::de::Error::custom(format!("a command is {}. Write it as a string, or as a mapping with run and an optional timeout", yaml_kind(&other)))),
        }
    }
}

/// Accept a bare number as well as a string. A value such as `interval: 0` then goes on to the duration check, where it gets a clear error message in place of a YAML type error.
pub fn string_or_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Value::deserialize(d)? {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        Value::Number(n) => Ok(Some(n.to_string())),
        other => Err(serde::de::Error::custom(format!("a duration or size setting is {}. Write a duration such as \"30s\" or a size such as \"100MB\"", yaml_kind(&other)))),
    }
}

/// Accept a string or a YAML null. A blank `flow` or `resolve` then reads as an empty string.
pub fn string_or_null<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// Describe the YAML type of a value for error messages.
pub fn yaml_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Sequence(_) => "a list",
        Value::Mapping(_) => "a mapping",
        Value::Tagged(_) => "a tagged value",
    }
}

/// Rename the `where` key to `where_`, the name of the struct field, before deserializing. Rust reserves `where` as a keyword.
pub fn rename_where(body: &mut Mapping) {
    if let Some(v) = body.remove(Value::String("where".into())) {
        body.insert(Value::String("where_".into()), v);
    }
}
