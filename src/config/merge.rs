//! Helpers that combine the pieces of a configuration. They expand `${name}` variables, merge profiles into job bodies, read and merge included files, and make a copy of a job for each combination of its `each` values.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_norway::{Mapping, Value};

/// Replace each `${name}` in a string with its value from `scope`. References inside a value are expanded as well. An unknown name or a cycle is an error.
pub fn expand_vars(text: &str, scope: &BTreeMap<String, String>) -> Result<String> {
    expand_with_stack(text, scope, false, &mut Vec::new())
}

/// Like expand_vars, but leave an unknown name as written. Commands get this treatment: their other placeholders, such as `${key}`, are filled in when the command runs.
pub fn expand_vars_lenient(text: &str, scope: &BTreeMap<String, String>) -> Result<String> {
    expand_with_stack(text, scope, true, &mut Vec::new())
}

/// Recursive step of expand_vars and expand_vars_lenient. `stack` holds the names under expansion. Meeting one of those names again means the references form a cycle.
fn expand_with_stack(text: &str, scope: &BTreeMap<String, String>, lenient: bool, stack: &mut Vec<String>) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else { bail!("unclosed ${{ in {text:?}. End the variable name with }}") };
        let name = &after[..end];
        let Some(value) = scope.get(name) else {
            if lenient {
                out.push_str(&rest[start..start + 3 + end]);
                rest = &after[end + 1..];
                continue;
            }
            bail!("undefined variable ${{{name}}} in {text:?}. Define it under vars, or fix the name")
        };
        if stack.iter().any(|n| n == name) {
            bail!("circular variable reference through ${{{name}}}. Change one of the variables to break the loop");
        }
        stack.push(name.to_owned());
        let expanded = expand_with_stack(value, scope, lenient, stack)?;
        stack.pop();
        out.push_str(&expanded);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Job fields that hold commands. Unknown placeholders in them stay in place until the command runs.
const COMMAND_FIELDS: [&str; 2] = ["on", "transform"];

/// Expand variables in each string of a YAML value, including mapping keys. Strings under `on` and `transform` keep unknown placeholders.
pub fn expand_value(v: &Value, scope: &BTreeMap<String, String>) -> Result<Value> {
    expand_inner(v, scope, false)
}

/// Recursive step of expand_value. `lenient` is true inside `on` and `transform`.
fn expand_inner(v: &Value, scope: &BTreeMap<String, String>, lenient: bool) -> Result<Value> {
    let expand = |s: &str| if lenient { expand_vars_lenient(s, scope) } else { expand_vars(s, scope) };
    Ok(match v {
        Value::String(s) => Value::String(expand(s)?),
        Value::Mapping(m) => {
            let mut out = Mapping::new();
            for (k, val) in m {
                let key_text = k.as_str();
                let k = match key_text {
                    Some(s) => Value::String(expand(s)?),
                    None => k.clone(),
                };
                let inner_lenient = lenient || key_text.is_some_and(|s| COMMAND_FIELDS.contains(&s));
                out.insert(k, expand_inner(val, scope, inner_lenient)?);
            }
            Value::Mapping(out)
        }
        Value::Sequence(seq) => Value::Sequence(seq.iter().map(|v| expand_inner(v, scope, lenient)).collect::<Result<_>>()?),
        other => other.clone(),
    })
}

/// Deep-merge `over` into `base`. If both are mappings, each key of `over` is merged into the same key of `base`, or added if `base` lacks it. Otherwise `over` replaces `base`. Lists count as plain values here and get replaced whole.
pub fn deep_merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(existing) => deep_merge(existing, v),
                    None => { b.insert(k.clone(), v.clone()); }
                }
            }
        }
        (base, over) => *base = over.clone(),
    }
}

/// Merge a job body over its profiles, in layers. First comes the profile `default` if it exists, then each listed profile in order, then the body itself. Later layers win.
/// Profiles listed by a profile are merged before it. A profile that lists itself, directly or through other profiles, is an error.
pub fn assemble(body: &Mapping, profiles: &Mapping) -> Result<Mapping> {
    let mut out = Value::Mapping(Mapping::new());
    if let Some(defaults) = profiles.get("default") {
        merge_profile("default", defaults, profiles, &mut out, &mut vec!["default".to_owned()])?;
    }
    for name in listed_profiles(body)? {
        let profile = profiles.get(name.as_str()).with_context(|| format!("profile {name:?} is not defined. Define it under profiles, or fix the name"))?;
        merge_profile(&name, profile, profiles, &mut out, &mut vec![name.clone()])?;
    }
    let mut own = body.clone();
    own.remove("profile");
    deep_merge(&mut out, &Value::Mapping(own));
    match out {
        Value::Mapping(m) => Ok(m),
        _ => unreachable!("merging mappings yields a mapping"),
    }
}

/// Merge a profile into `out`, after the profiles it lists. `chain` holds the profiles under merge. A name that shows up in it twice means the profiles list each other in a cycle.
fn merge_profile(name: &str, profile: &Value, profiles: &Mapping, out: &mut Value, chain: &mut Vec<String>) -> Result<()> {
    let Value::Mapping(map) = profile else { bail!("profile {name:?} must be a mapping of job fields") };
    for sub in listed_profiles(map)? {
        if chain.contains(&sub) {
            bail!("profiles list each other in a cycle: {} -> {sub}. Remove one of these profile entries", chain.join(" -> "));
        }
        let inner = profiles.get(sub.as_str()).with_context(|| format!("profile {name:?} lists profile {sub:?}, but no profile has that name. Define it under profiles, or fix the name"))?;
        chain.push(sub.clone());
        merge_profile(&sub, inner, profiles, out, chain)?;
        chain.pop();
    }
    let mut own = map.clone();
    own.remove("profile");
    deep_merge(out, &Value::Mapping(own));
    Ok(())
}

/// Names in the `profile` field of a body. Its value is a string or a list of strings.
fn listed_profiles(body: &Mapping) -> Result<Vec<String>> {
    Ok(match body.get("profile") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Sequence(items)) => items.iter().map(|v| v.as_str().map(str::to_owned).with_context(|| format!("the profile list contains {}. Write each profile name as a string", super::text::yaml_kind(v)))).collect::<Result<_>>()?,
        Some(other) => bail!("profile is {}. Write a profile name or a list of names", super::text::yaml_kind(other)),
    })
}

/// Make a copy of a job for each combination of its `each` values. Each copy is named after the job with its values appended, as in `rules-alpha-x`, and gets those values as variables.
pub fn stamp(name: &str, body: &Mapping) -> Result<Vec<(String, Mapping, BTreeMap<String, String>)>> {
    let each: BTreeMap<String, Vec<String>> = match body.get("each") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(v) => serde_norway::from_value(v.clone()).with_context(|| format!("job {name:?}: each must map variable names to lists of values"))?,
    };
    if each.is_empty() {
        return Ok(vec![(name.to_owned(), body.clone(), BTreeMap::new())]);
    }
    let mut combos: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    for (var, values) in &each {
        if values.is_empty() {
            bail!("job {name:?}: each.{var} lists no values. Give it at least one value");
        }
        combos = combos.into_iter().flat_map(|c| values.iter().map(move |v| { let mut c = c.clone(); c.insert(var.clone(), v.clone()); c })).collect();
    }
    let mut body = body.clone();
    body.remove("each");
    Ok(combos.into_iter().map(|c| {
        let suffix: Vec<&str> = c.values().map(String::as_str).collect();
        (format!("{name}-{}", suffix.join("-")), body.clone(), c)
    }).collect())
}

/// Find the files for an include entry. An entry is a path with optional wildcards in its file name. Relative entries are resolved against the folder of the including file.
pub fn included_files(entry: &str, base: &Path) -> Result<Vec<PathBuf>> {
    let expanded = shellexpand::tilde(entry).into_owned();
    let path = if Path::new(&expanded).is_absolute() { PathBuf::from(&expanded) } else { base.join(&expanded) };
    let text = path.to_string_lossy().into_owned();
    if !text.contains(['*', '?', '[']) {
        if !path.is_file() {
            bail!("included file {} does not exist", path.display());
        }
        return Ok(vec![path]);
    }
    let dir = path.parent().with_context(|| format!("include {entry:?} has no directory"))?;
    let name = path.file_name().with_context(|| format!("include {entry:?} has no file name"))?.to_string_lossy().into_owned();
    if dir.to_string_lossy().contains(['*', '?', '[']) {
        bail!("include {entry:?}: wildcards are allowed in the file name alone");
    }
    let matcher = globset::GlobBuilder::new(&name).literal_separator(true).build().with_context(|| format!("include {entry:?}"))?.compile_matcher();
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir).with_context(|| format!("include {entry:?}: reading {}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false) && matcher.is_match(e.file_name().to_string_lossy().as_ref()))
        .map(|e| e.path())
        .collect();
    found.sort();
    Ok(found)
}

/// Merge the vars, profiles, jobs, and ignore list of an included file into the main file. A name defined in both files is an error.
pub fn merge_included(main: &mut super::text::FileText, other: super::text::FileText, main_path: &Path, other_path: &Path) -> Result<()> {
    if other.state.is_some() || other.interval.is_some() || other.watch.is_some() || other.watch_delay.is_some() || other.read_only.is_some() || other.archive.is_some() || other.dashboard.is_some() || !other.include.is_empty() {
        bail!("included file {} may only set vars, profiles, jobs, and ignore", other_path.display());
    }
    for (k, v) in other.vars {
        if main.vars.contains_key(&k) {
            bail!("variable {k:?} is defined in both {} and {}. Rename or remove one of them", main_path.display(), other_path.display());
        }
        main.vars.insert(k, v);
    }
    for (k, v) in other.profiles {
        if main.profiles.contains_key(&k) {
            bail!("profile {:?} is defined in both {} and {}. Rename or remove one of them", k.as_str().unwrap_or("?"), main_path.display(), other_path.display());
        }
        main.profiles.insert(k, v);
    }
    for (k, v) in other.jobs {
        if main.jobs.contains_key(&k) {
            bail!("job {:?} is defined in both {} and {}. Rename or remove one of them", k.as_str().unwrap_or("?"), main_path.display(), other_path.display());
        }
        main.jobs.insert(k, v);
    }
    main.ignore.extend(other.ignore);
    Ok(())
}

/// Keys of `body` missing from `allowed`. check_profiles calls this before any job merges the profiles in.
pub fn unknown_fields(body: &Mapping, allowed: &[&str]) -> BTreeSet<String> {
    body.keys().filter_map(|k| k.as_str()).filter(|k| !allowed.contains(k)).map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn yaml(text: &str) -> Mapping {
        serde_norway::from_str(text).unwrap()
    }

    #[test]
    fn variables_expand_recursively_and_refuse_cycles_and_unknowns() {
        let sc = scope(&[("state", "/live"), ("logs", "${state}/logs"), ("job", "r")]);
        assert_eq!(expand_vars("${logs}/${job}.log", &sc).unwrap(), "/live/logs/r.log");
        assert_eq!(expand_vars("~/x/{name}.md", &sc).unwrap(), "~/x/{name}.md", "path variables pass through");
        assert!(expand_vars("${nope}", &sc).unwrap_err().to_string().contains("undefined variable"));
        let cyc = scope(&[("a", "${b}"), ("b", "${a}")]);
        assert!(expand_vars("${a}", &cyc).unwrap_err().to_string().contains("circular"));
        assert!(expand_vars("${open", &sc).unwrap_err().to_string().contains("unclosed"));
    }

    #[test]
    fn deep_merge_adds_inside_mappings_and_replaces_scalars_and_lists() {
        let mut base: Value = serde_norway::from_str("a: 1\nm: { x: 1, y: 2 }\nl: [1, 2]\n").unwrap();
        let over: Value = serde_norway::from_str("a: 2\nm: { y: 3, z: 4 }\nl: [9]\n").unwrap();
        deep_merge(&mut base, &over);
        let got: Value = serde_norway::from_str("a: 2\nm: { x: 1, y: 3, z: 4 }\nl: [9]\n").unwrap();
        assert_eq!(base, got);
    }

    #[test]
    fn profiles_assemble_in_order_with_defaults_first() {
        let profiles = yaml("default: { log: default.log, copy_times: false }\ntwo-way: { flow: \"a <-> b\", resolve: newer }\nloud: { profile: two-way, resolve: \"a > b\" }\n");
        let body = yaml("profile: loud\nsides: { a: /a/, b: /b/ }\ncopy_times: true\n");
        let out = assemble(&body, &profiles).unwrap();
        assert_eq!(out.get("flow").unwrap().as_str(), Some("a <-> b"));
        assert_eq!(out.get("resolve").unwrap().as_str(), Some("a > b"), "the listing profile overrides the one it lists");
        assert_eq!(out.get("log").unwrap().as_str(), Some("default.log"));
        assert_eq!(out.get("copy_times").unwrap().as_bool(), Some(true), "the body wins over all of its profiles");
        assert!(out.get("profile").is_none());
        let err = assemble(&yaml("profile: nope\n"), &profiles).unwrap_err().to_string();
        assert!(err.contains("profile \"nope\" is not defined"), "{err}");
        let cyc = yaml("a: { profile: b }\nb: { profile: a }\n");
        assert!(assemble(&yaml("profile: a\n"), &cyc).unwrap_err().to_string().contains("cycle"));
    }

    #[test]
    fn each_stamps_out_combinations() {
        let body = yaml("each: { project: [alpha, beta], side: [x] }\nsides: { a: \"/p/${project}/${side}/\" }\n");
        let copies = stamp("rules", &body).unwrap();
        let names: Vec<&str> = copies.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["rules-alpha-x", "rules-beta-x"]);
        assert!(copies[0].1.get("each").is_none());
        assert_eq!(copies[1].2["project"], "beta");
        assert_eq!(stamp("plain", &yaml("sides: {}\n")).unwrap().len(), 1);
        assert!(stamp("bad", &yaml("each: { p: [] }\n")).unwrap_err().to_string().contains("lists no values"));
    }

    #[test]
    fn includes_resolve_files_and_globs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("jobs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.yaml"), "").unwrap();
        std::fs::write(dir.join("b.yaml"), "").unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();
        let found = included_files("jobs/*.yaml", tmp.path()).unwrap();
        assert_eq!(found, vec![dir.join("a.yaml"), dir.join("b.yaml")]);
        assert_eq!(included_files("jobs/a.yaml", tmp.path()).unwrap(), vec![dir.join("a.yaml")]);
        assert!(included_files("jobs/zzz.yaml", tmp.path()).unwrap_err().to_string().contains("does not exist"));
        assert!(included_files("*/x.yaml", tmp.path()).unwrap_err().to_string().contains("file name alone"));
    }
}
