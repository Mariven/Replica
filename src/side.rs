//! Sides, keys, and locations. A job refers to its sides by name. This module expands each side into locations on disk and works out which files at different locations are copies of each other.
//!
//! A side lists one or more patterns. The variables that appear on all the sides of a job are its identity variables, and their values make up a file's key. When a variable appears on only some of the sides, each of those sides becomes several locations, one for each set of values found on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::disk::{EntryKind, Disk};
use crate::pattern::{Binding, Pattern, describe_binding};

/// Separates the `name=value` pairs in a key's canonical text. It is a control character, which is safe to use because the values are paths.
const KEY_SEP: char = '\u{1f}';

/// The identity of a file within a job: the values of its identity variables.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(Binding);

impl Key {
    /// A key from a full binding, keeping only the identity variables.
    pub fn from_binding(binding: &Binding, identity: &BTreeSet<String>) -> Key {
        Key(binding.iter().filter(|(k, _)| identity.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    /// The key of a job without identity variables.
    pub fn empty() -> Key {
        Key(Binding::new())
    }

    /// The identity variables and their values.
    pub fn binding(&self) -> &Binding {
        &self.0
    }

    /// The stable text stored in the database: `name=value` pairs in name order.
    pub fn canonical(&self) -> String {
        self.0.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(&KEY_SEP.to_string())
    }

    /// Parse a key from its canonical text.
    pub fn parse(text: &str) -> Key {
        if text.is_empty() {
            return Key::empty();
        }
        Key(text.split(KEY_SEP).filter_map(|pair| pair.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect())
    }
}

impl fmt::Display for Key {
    /// Show the value alone if the key has one variable, and `name=value` pairs if it has more. The empty key shows as `(the file)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() { f.write_str("(the file)") } else { f.write_str(&describe_binding(&self.0)) }
    }
}

/// A pattern of a side, with a label if the side lists several patterns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabeledPattern {
    /// If the side lists several patterns, the map key or the pattern text as written.
    pub label: Option<String>,
    pub pattern: Pattern,
}

/// A side of a job, with the patterns listed for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
    pub name: String,
    pub patterns: Vec<LabeledPattern>,
}

impl Side {
    /// A side with one pattern.
    pub fn single(name: &str, pattern: Pattern) -> Side {
        Side { name: name.to_owned(), patterns: vec![LabeledPattern { label: None, pattern }] }
    }

    /// The variable names appearing in any of the side's patterns.
    pub fn var_names(&self) -> BTreeSet<String> {
        self.patterns.iter().flat_map(|l| l.pattern.var_names().into_iter().map(str::to_owned)).collect()
    }

    /// The locations of the side. A pattern with fan-out variables gives a location for each set of values found on disk.
    pub fn expand(&self, identity: &BTreeSet<String>, disk: &dyn Disk) -> Result<Vec<Location>> {
        let mut out = Vec::new();
        for loc in &self.patterns {
            let split: BTreeSet<String> = loc.pattern.var_names().into_iter().map(str::to_owned).filter(|v| !identity.contains(v)).collect();
            if split.is_empty() {
                out.push(Location::new(&self.name, loc.label.clone(), Binding::new(), loc.pattern.clone()));
                continue;
            }
            for binding in enumerate_split(&loc.pattern, &split, disk).with_context(|| format!("expanding side {:?} at {}", self.name, loc.pattern))? {
                let bound = loc.pattern.bind(&binding)?;
                out.push(Location::new(&self.name, loc.label.clone(), binding, bound));
            }
        }
        Ok(out)
    }
}

/// Find the values of the fan-out variables by listing directories below the pattern's root, a segment at a time. The loader checks that fan-out variables come before identity variables, so the walk stops after the last fan-out segment.
fn enumerate_split(pattern: &Pattern, split: &BTreeSet<String>, disk: &dyn Disk) -> Result<Vec<Binding>> {
    let last_split = pattern.var_segments().iter().filter(|(_, v)| split.contains(&v.name)).map(|(d, _)| *d).max().unwrap_or(0);
    let mut frontier: Vec<(PathBuf, Binding)> = vec![(pattern.root().to_path_buf(), Binding::new())];
    for depth in 0..=last_split {
        let mut next = Vec::new();
        for (dir, binding) in frontier {
            // A literal segment is appended to the path without listing the directory. A variable segment is matched against each entry in it.
            if let Some(name) = pattern.segment_literal(depth) {
                next.push((dir.join(name), binding));
                continue;
            }
            let more_below = depth + 1 < pattern.segments_below_root();
            for entry in disk.list(&dir).with_context(|| format!("listing {}", dir.display()))? {
                if entry.kind == EntryKind::Other || (more_below && entry.kind != EntryKind::Dir) {
                    continue;
                }
                if let Some(Some((name, value))) = pattern.match_segment(depth, &entry.name) {
                    let mut b = binding.clone();
                    b.insert(name, value);
                    next.push((dir.join(&entry.name), b));
                }
            }
        }
        frontier = next;
    }
    Ok(frontier.into_iter().map(|(_, b)| b).collect())
}

/// A location of a side on disk. It has the side name, a label if the side lists several patterns, the fan-out values, and the pattern with those values filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub side: String,
    pub label: Option<String>,
    pub split: Binding,
    /// The pattern with the fan-out values filled in, leaving only identity variables.
    pub pattern: Pattern,
    /// The id the database keeps records under: the side name, followed by `[label]` and `[name=value, ...]` when they apply.
    id: String,
}

impl Location {
    /// Build a location and compute its id.
    pub fn new(side: &str, label: Option<String>, split: Binding, pattern: Pattern) -> Location {
        let mut id = side.to_owned();
        if let Some(l) = &label {
            id.push_str(&format!("[{l}]"));
        }
        if !split.is_empty() {
            let pairs: Vec<String> = split.iter().map(|(k, v)| format!("{k}={v}")).collect();
            id.push_str(&format!("[{}]", pairs.join(", ")));
        }
        Location { side: side.to_owned(), label, split, pattern, id }
    }

    /// The id the database keeps this location's records under.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The directory holding the location's files, or the parent directory of its single file.
    pub fn root(&self) -> &Path {
        self.pattern.root()
    }

    /// The path of a key at this location.
    pub fn locate(&self, key: &Key) -> Result<PathBuf> {
        self.pattern.substitute(key.binding())
    }

    /// The key of a path, or None if the path does not match the location's pattern.
    pub fn identify(&self, path: &Path, identity: &BTreeSet<String>) -> Option<Key> {
        self.pattern.matches(path).map(|b| Key::from_binding(&b, identity))
    }

    /// The text shown after the side name: the fan-out values if there are any, otherwise the label if there is one.
    pub fn qualifier(&self) -> Option<String> {
        if !self.split.is_empty() {
            Some(self.split.values().cloned().collect::<Vec<_>>().join(", "))
        } else {
            self.label.clone()
        }
    }
}

/// Names to show for a list of locations. A side with one location shows as the side name alone. Otherwise a location shows as `side (qualifier)`, or as `side (path suffix)` if it has no qualifier or shares it with another location of the side.
pub fn display_names(locations: &[Location]) -> Vec<String> {
    locations.iter().map(|r| {
        let siblings: Vec<&Location> = locations.iter().filter(|o| o.side == r.side).collect();
        if siblings.len() == 1 {
            return r.side.clone();
        }
        if let Some(q) = r.qualifier() {
            if siblings.iter().filter(|o| o.qualifier().as_deref() == Some(q.as_str())).count() == 1 {
                return format!("{} ({q})", r.side);
            }
        }
        // Lengthen the path suffix a component at a time until no other location of the side ends the same way.
        let comps = |x: &Location| -> Vec<String> { x.pattern.footprint().iter().map(|c| c.to_string_lossy().into_owned()).collect() };
        let own = comps(r);
        let others: Vec<Vec<String>> = siblings.iter().map(|o| comps(o)).collect();
        let mut k = 1;
        while k < own.len() {
            let suffix = &own[own.len() - k..];
            if others.iter().filter(|c| c.len() >= k && &c[c.len() - k..] == suffix).count() == 1 {
                break;
            }
            k += 1;
        }
        format!("{} ({})", r.side, own[own.len() - k.min(own.len())..].join("/"))
    }).collect()
}

/// Check the variables of a job against the identity and fan-out sets from the loader. Each pattern must have all the identity variables. A fan-out variable must match a single segment and come before any identity variable.
pub fn validate_vars(sides: &[Side], identity: &BTreeSet<String>, split: &BTreeSet<String>) -> Result<()> {
    for side in sides {
        for loc in &side.patterns {
            let own: BTreeSet<String> = loc.pattern.var_names().into_iter().map(str::to_owned).collect();
            let missing: Vec<&String> = identity.iter().filter(|v| !own.contains(*v)).collect();
            if !missing.is_empty() {
                bail!("side {:?}: pattern {} lacks identity variable(s) {:?}, which its sibling patterns have", side.name, loc.pattern, missing);
            }
            for var in loc.pattern.vars() {
                if split.contains(&var.name) && var.multi {
                    bail!("side {:?}: fan-out variable {{{}...}} must match a single segment, since locations are enumerated from directory entries", side.name, var.name);
                }
            }
            // Fan-out variables must come first so that a location's root is a directory above all of its files.
            let segs = loc.pattern.var_segments();
            let first_identity = segs.iter().filter(|(_, v)| identity.contains(&v.name)).map(|(d, _)| *d).min();
            let last_split = segs.iter().filter(|(_, v)| split.contains(&v.name)).map(|(d, _)| *d).max();
            if let (Some(fi), Some(lf)) = (first_identity, last_split) {
                if lf > fi {
                    bail!("side {:?}: pattern {} has a fan-out variable after an identity variable; fan-out variables must come first", side.name, loc.pattern);
                }
            }
        }
    }
    Ok(())
}

/// Walk a location and collect the keys of its files. The walk goes down to the pattern's depth, skips files whose tail matches an ignore glob, and matches the other regular files against the pattern.
pub fn discover_keys(location: &Location, identity: &BTreeSet<String>, ignore: &[globset::GlobMatcher], disk: &dyn Disk) -> Result<Discovery> {
    let mut found = Discovery::default();
    let root = location.root();
    let max_depth = location.pattern.depth();
    if max_depth == Some(0) {
        return Ok(found);
    }
    let mut stack = vec![PathBuf::new()];
    while let Some(job) = stack.pop() {
        let dir = root.join(&job);
        let depth = job.components().count();
        let entries = match disk.list(&dir) {
            Ok(e) => e,
            Err(e) if depth == 0 => return Err(e).with_context(|| format!("walking {}", dir.display())),
            Err(e) => {
                found.failures.push(format!("skipped {}: {e}", dir.display()));
                continue;
            }
        };
        for entry in entries {
            let child = job.join(&entry.name);
            match entry.kind {
                EntryKind::Dir => {
                    // Files in this subdirectory are depth + 2 segments below the root, so descend only if that is within max_depth.
                    if max_depth.is_none_or(|max| depth + 1 < max) {
                        stack.push(child);
                    }
                }
                EntryKind::File if !crate::disk::is_own_file(&entry.name) => {
                    let tail = child.to_string_lossy().into_owned();
                    if ignore.iter().any(|g| g.is_match(&tail)) {
                        continue;
                    }
                    if let Some(key) = location.identify(&root.join(&child), identity) {
                        found.keys.insert(key);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(found)
}

/// Keys found under a location, along with a message for each unreadable subfolder.
#[derive(Default, Debug)]
pub struct Discovery {
    pub keys: BTreeSet<Key>,
    pub failures: Vec<String>,
}

/// Compile the ignore globs. Each is matched against the tail of a path, with `*` staying within a segment.
pub fn compile_ignore(globs: &[String]) -> Result<Vec<globset::GlobMatcher>> {
    globs.iter().map(|g| {
        Ok(globset::GlobBuilder::new(g).literal_separator(true).build().with_context(|| format!("bad ignore glob {g:?}"))?.compile_matcher())
    }).collect()
}

/// Map location ids to locations for quick lookup.
pub fn by_id(locations: &[Location]) -> BTreeMap<&str, &Location> {
    locations.iter().map(|r| (r.id(), r)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Local;
    use std::fs;
    use tempfile::TempDir;

    fn side(name: &str, text: &str) -> Side {
        Side::single(name, Pattern::parse(text).unwrap())
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn keys_round_trip_and_display() {
        let b: Binding = [("path", "docs/a.md"), ("project", "x")].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let key = Key::from_binding(&b, &set(&["path"]));
        assert_eq!(key.to_string(), "docs/a.md");
        assert_eq!(Key::parse(&key.canonical()), key);
        assert_eq!(Key::empty().canonical(), "");
        assert_eq!(Key::parse(""), Key::empty());
        assert_eq!(Key::empty().to_string(), "(the file)");
        let two = Key::from_binding(&b, &set(&["path", "project"]));
        assert_eq!(two.to_string(), "path=docs/a.md, project=x");
        assert_eq!(Key::parse(&two.canonical()), two);
    }

    #[test]
    fn validate_vars_checks_consistency_arity_and_order() {
        let sides = vec![side("source", "/u/rules/main.md"), side("dest", "/u/Projects/{project}/docs/style/main.md")];
        assert!(validate_vars(&sides, &set(&[]), &set(&["project"])).is_ok());
        let bad = vec![side("a", "/x/{name}/{project}/f.md"), side("b", "/y/{name}.md")];
        assert!(validate_vars(&bad, &set(&["name"]), &set(&["project"])).unwrap_err().to_string().contains("fan-out variable after"));
        let multi = vec![side("a", "/x/{sub...}/f.md"), side("b", "/y/f.md")];
        assert!(validate_vars(&multi, &set(&[]), &set(&["sub"])).unwrap_err().to_string().contains("single segment"));
        let mixed = Side { name: "d".into(), patterns: vec![
            LabeledPattern { label: None, pattern: Pattern::parse("/p/{path...}").unwrap() },
            LabeledPattern { label: None, pattern: Pattern::parse("/q/fixed.md").unwrap() },
        ] };
        assert!(validate_vars(&[side("s", "/s/{path...}"), mixed], &set(&["path"]), &set(&[])).unwrap_err().to_string().contains("lacks identity variable"));
    }

    #[test]
    fn expansion_enumerates_split_directories() {
        let tmp = TempDir::new().unwrap();
        let projects = tmp.path().join("Projects");
        for p in ["alpha", "beta", ".git"] {
            fs::create_dir_all(projects.join(p).join("docs")).unwrap();
        }
        fs::write(projects.join("stray.txt"), "").unwrap();
        let text = format!("{}/{{project: [a-z]*}}/docs/{{path...}}", projects.display());
        let dest = side("dest", &text);
        let locations = dest.expand(&set(&["path"]), &Local).unwrap();
        let ids: Vec<&str> = locations.iter().map(|r| r.id()).collect();
        assert_eq!(ids, vec!["dest[project=alpha]", "dest[project=beta]"]);
        assert_eq!(locations[0].root(), projects.join("alpha/docs"));
        let key = Key::parse("path=guide.md");
        assert_eq!(locations[1].locate(&key).unwrap(), projects.join("beta/docs/guide.md"));
        assert_eq!(locations[1].identify(&projects.join("beta/docs/guide.md"), &set(&["path"])), Some(key));
        assert_eq!(display_names(&locations), vec!["dest (alpha)", "dest (beta)"]);
        // A side without fan-out variables has a single location, shown by the side name alone.
        let plain = side("source", "/u/rules/");
        let one = plain.expand(&set(&["path"]), &Local).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].id(), "source");
        assert_eq!(display_names(&one), vec!["source"]);
    }

    #[test]
    fn list_locations_get_labels_and_unique_names() {
        let dest = Side { name: "dest".into(), patterns: vec![
            LabeledPattern { label: Some("~/x/rules".into()), pattern: Pattern::parse("/u/x/rules/").unwrap() },
            LabeledPattern { label: Some("~/y/rules".into()), pattern: Pattern::parse("/u/y/rules/").unwrap() },
        ] };
        let locations = dest.expand(&set(&["path"]), &Local).unwrap();
        assert_eq!(locations.iter().map(|r| r.id()).collect::<Vec<_>>(), vec!["dest[~/x/rules]", "dest[~/y/rules]"]);
        assert_eq!(display_names(&locations), vec!["dest (~/x/rules)", "dest (~/y/rules)"]);
        let unlabeled: Vec<Location> = locations.iter().map(|r| Location::new("dest", None, Binding::new(), r.pattern.clone())).collect();
        assert_eq!(display_names(&unlabeled), vec!["dest (x/rules)", "dest (y/rules)"]);
    }

    #[test]
    fn discovery_respects_depth_ignore_and_own_files() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("top.md"), "").unwrap();
        fs::write(root.join(".DS_Store"), "").unwrap();
        fs::write(root.join("x.replica.tmp"), "").unwrap();
        fs::create_dir_all(root.join("docs/sub")).unwrap();
        fs::write(root.join("docs/mid.md"), "").unwrap();
        fs::write(root.join("docs/sub/deep.md"), "").unwrap();
        let identity = set(&["path"]);
        let ignore = compile_ignore(&["**/.DS_Store".into(), ".DS_Store".into()]).unwrap();
        let names = |r: &Location| -> Vec<String> {
            discover_keys(r, &identity, &ignore, &Local).unwrap().keys.iter().map(|k| k.to_string()).collect()
        };
        let all = Location::new("s", None, Binding::new(), Pattern::parse(&format!("{}/", root.display())).unwrap());
        assert_eq!(names(&all), vec!["docs/mid.md", "docs/sub/deep.md", "top.md"]);
        let one = Location::new("s", None, Binding::new(), Pattern::parse(&format!("{}/{{path...: *.md}}", root.display())).unwrap());
        assert_eq!(names(&one), vec!["top.md"]);
        let two = Location::new("s", None, Binding::new(), Pattern::parse(&format!("{}/{{path...: docs/*.md}}", root.display())).unwrap());
        assert_eq!(names(&two), vec!["docs/mid.md"]);
        let absent = Location::new("s", None, Binding::new(), Pattern::parse(&format!("{}/absent/", root.display())).unwrap());
        assert!(names(&absent).is_empty());
    }
}
