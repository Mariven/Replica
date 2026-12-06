//! Sides, keys, and locations. A job refers to its sides by name. Functions here expand each side into locations on disk. They also give each file a key, to match up copies of the same file across locations.
//!
//! Within a job, each side lists one or more patterns. Variables found on all sides of the job are identity variables. Their values make up the key of a file. Split variables appear on just some of the sides. Each side with a split variable becomes several locations, one for each set of values found on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::disk::{EntryKind, Disk};
use crate::pattern::{Binding, Pattern, describe_binding};

/// Separator between the `name=value` pairs in a key's canonical text. As a control character, it is safe to use between values made of file paths.
const KEY_SEP: char = '\u{1f}';

/// Identity of a file within a job, made of the values of its identity variables.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(Binding);

impl Key {
    /// Build a key from the identity variables of a full binding.
    pub fn from_binding(binding: &Binding, identity: &BTreeSet<String>) -> Key {
        Key(binding.iter().filter(|(k, _)| identity.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    /// Empty key, for a job with no identity variables.
    pub fn empty() -> Key {
        Key(Binding::new())
    }

    /// Identity variables of the key, with their values.
    pub fn binding(&self) -> &Binding {
        &self.0
    }

    /// Stable text for the database, made of `name=value` pairs in name order.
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
    /// Show a key with one variable as its value alone. Show a larger key as `name=value` pairs, and the empty key as `(the file)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() { f.write_str("(the file)") } else { f.write_str(&describe_binding(&self.0)) }
    }
}

/// Entry in a side's list of patterns, with a label when the side lists several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabeledPattern {
    /// Map key or written pattern text, present when the side lists several patterns.
    pub label: Option<String>,
    pub pattern: Pattern,
}

/// Named end of a job, such as `source` or `dest`, with its list of patterns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
    pub name: String,
    pub patterns: Vec<LabeledPattern>,
}

impl Side {
    /// Build a side from a single pattern.
    pub fn single(name: &str, pattern: Pattern) -> Side {
        Side { name: name.to_owned(), patterns: vec![LabeledPattern { label: None, pattern }] }
    }

    /// Names of the variables in any of the side's patterns.
    pub fn var_names(&self) -> BTreeSet<String> {
        self.patterns.iter().flat_map(|l| l.pattern.var_names().into_iter().map(str::to_owned)).collect()
    }

    /// Expand the side into locations. For a pattern with split variables, list the folders on disk and make a location for each set of values.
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

/// Find the values of the split variables by listing directories below the pattern's root, one segment at a time. Since `validate_vars` requires split variables to come before identity variables, the walk stops after the last split segment.
fn enumerate_split(pattern: &Pattern, split: &BTreeSet<String>, disk: &dyn Disk) -> Result<Vec<Binding>> {
    let last_split = pattern.var_segments().iter().filter(|(_, v)| split.contains(&v.name)).map(|(d, _)| *d).max().unwrap_or(0);
    let mut frontier: Vec<(PathBuf, Binding)> = vec![(pattern.root().to_path_buf(), Binding::new())];
    for depth in 0..=last_split {
        let mut next = Vec::new();
        for (dir, binding) in frontier {
            // Literal segments extend the path directly, with no listing. For a variable segment, match each entry of the directory against the segment.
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

/// Folder or file on disk covered by a side. Each location carries:
/// - the side name
/// - a label, when the side lists several patterns
/// - the values of the split variables
/// - the pattern with those values filled in
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub side: String,
    pub label: Option<String>,
    pub split: Binding,
    /// Pattern with the split values filled in. Identity variables are the only variables left in it.
    pub pattern: Pattern,
    /// Database id for the location's records. It consists of the side name, followed by `[label]` and `[name=value, ...]` when they apply.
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

    /// Database id for this location's records.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Directory with the location's files, or the parent directory for a single-file location.
    pub fn root(&self) -> &Path {
        self.pattern.root()
    }

    /// Path of the file for a key at this location.
    pub fn locate(&self, key: &Key) -> Result<PathBuf> {
        self.pattern.substitute(key.binding())
    }

    /// Key for a path, or None when the path falls outside the location's pattern.
    pub fn identify(&self, path: &Path, identity: &BTreeSet<String>) -> Option<Key> {
        self.pattern.matches(path).map(|b| Key::from_binding(&b, identity))
    }

    /// Text to show after the side name: the split values when present, or else the label.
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
        // Add path components to the suffix until it is unique among the side's locations.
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

/// Check the variables of a job against the identity and split sets from the loader. Each pattern needs all the identity variables. Split variables must match a single segment and come before the identity variables.
pub fn validate_vars(sides: &[Side], identity: &BTreeSet<String>, split: &BTreeSet<String>) -> Result<()> {
    for side in sides {
        for loc in &side.patterns {
            let own: BTreeSet<String> = loc.pattern.var_names().into_iter().map(str::to_owned).collect();
            let missing: Vec<&String> = identity.iter().filter(|v| !own.contains(*v)).collect();
            if !missing.is_empty() {
                bail!("side {:?}: pattern {} lacks identity variable(s) {:?}. All patterns of a job need the same identity variables.", side.name, loc.pattern, missing);
            }
            for var in loc.pattern.vars() {
                if split.contains(&var.name) && var.multi {
                    bail!("side {:?}: split variable {{{}...}} must match a single segment. Replica finds split values by listing directory entries.", side.name, var.name);
                }
            }
            // With split variables first, a location's root is a directory above all of its files.
            let segs = loc.pattern.var_segments();
            let first_identity = segs.iter().filter(|(_, v)| identity.contains(&v.name)).map(|(d, _)| *d).min();
            let last_split = segs.iter().filter(|(_, v)| split.contains(&v.name)).map(|(d, _)| *d).max();
            if let (Some(fi), Some(lf)) = (first_identity, last_split) {
                if lf > fi {
                    bail!("side {:?}: pattern {} has a split variable after an identity variable. Split variables must come first.", side.name, loc.pattern);
                }
            }
        }
    }
    Ok(())
}

/// Walk a location down to the pattern's depth and collect the keys of its files. Files with a tail matching an ignore glob are skipped. Other regular files are matched against the pattern.
pub fn discover_keys(location: &Location, identity: &BTreeSet<String>, ignore: &[globset::GlobMatcher], disk: &dyn Disk) -> Result<Discovery> {
    let mut found = Discovery::default();
    let root = location.root();
    let max_depth = location.pattern.depth();
    if max_depth == Some(0) {
        return Ok(found);
    }
    let mut stack = vec![PathBuf::new()];
    while let Some(relative) = stack.pop() {
        let dir = root.join(&relative);
        let depth = relative.components().count();
        let entries = match disk.list(&dir) {
            Ok(e) => e,
            Err(e) if depth == 0 => return Err(e).with_context(|| format!("walking {}", dir.display())),
            Err(e) => {
                found.failures.push(format!("skipped {}: {e}", dir.display()));
                continue;
            }
        };
        for entry in entries {
            let child = relative.join(&entry.name);
            match entry.kind {
                EntryKind::Dir => {
                    // Files in this subdirectory lie depth + 2 segments below the root. Descend into it when that depth is within max_depth.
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

/// Compile the ignore globs for matching against the tail of a path. In these globs, `*` stays within a segment.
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
        assert!(validate_vars(&bad, &set(&["name"]), &set(&["project"])).unwrap_err().to_string().contains("split variable after"));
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
        // Sides with no split variables have a single location, shown by the side name alone.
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
