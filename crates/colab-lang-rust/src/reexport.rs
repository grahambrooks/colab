//! Merging a function repeated in files of one crate by re-export (Atrium's
//! duplicate refactoring, the multi-file step): the copy kept stays where
//! it is; every other copy becomes `use crate::<kept's module>::<name>;`
//! at that copy's own visibility, so every caller of it, in its file or
//! through its path, still reaches the same function.
//!
//! What it checks, refusing otherwise:
//!
//! - every copy is a free function at the top of its file (not a method,
//!   not in an inline module), identical to the kept one, carrying no
//!   attribute a `use` can't (doc comments stay, on the `use`);
//! - every file is in the same crate: which crate and module a file is
//!   is worked out by following `mod` declarations from the crate roots
//!   (`#[path]`, `mod.rs` and `name.rs` included), never from file names;
//! - the kept function's module is visible from each other copy's; the
//!   kept function itself is widened only as far as needed (and the plan
//!   says so).
//!
//! What it can't check, so it hands it on: the same text can name
//! different items in two files (`helper()` is `a::helper` in one and
//! `b::helper` in the other). The plan lists every name each copy refers
//! to (`resolve`), in the same order, for the caller to ask the language
//! server where each resolves.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use colab_core::{DuplicateEdit, DuplicateFileEdits, DuplicatePlace, DuplicatePlan};
use colab_syntax::Node;

/// How far an item is visible, narrowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Vis {
    /// Its module and the modules inside it.
    Private,
    /// `pub(super)`, `pub(self)`, `pub(in …)`: no further than its parent's
    /// module (`pub(in …)` taken at its narrowest useful reading).
    Super,
    /// `pub(crate)`.
    Crate,
    /// `pub`.
    Pub,
}

impl Vis {
    pub(crate) fn of(item: Node<'_>) -> (Vis, Option<Node<'_>>) {
        let Some(v) = item.children().find(|c| c.kind_name() == "visibility") else {
            return (Vis::Private, None);
        };
        let text: String = v.text().chars().filter(|c| !c.is_whitespace()).collect();
        let vis = match text.as_str() {
            "pub" => Vis::Pub,
            "pub(crate)" => Vis::Crate,
            _ => Vis::Super,
        };
        (vis, Some(v))
    }

    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Vis::Private => "",
            Vis::Super => "pub(super) ",
            Vis::Crate => "pub(crate) ",
            Vis::Pub => "pub ",
        }
    }
}

/// One module on a path from the crate root.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    pub(crate) name: String,
    pub(crate) vis: Vis,
}

/// Where a file sits: its crate root and its module path.
#[derive(Debug, Clone)]
pub(crate) struct Module {
    pub(crate) root: PathBuf,
    pub(crate) path: Vec<Segment>,
}

pub(crate) fn parse(text: &str) -> std::rc::Rc<colab_syntax::Tree> {
    colab_rewrite::syntax::parse_cached(&colab_parse_rust::PARSER, text)
}

/// A `#[path = "…"]` attribute's value, on a `mod` item.
fn path_attr(module: Node<'_>) -> Option<String> {
    module
        .children()
        .filter(|c| c.kind_name() == "attr")
        .find_map(|a| {
            let meta = a
                .descendants()
                .find(|d| d.kind_name() == "key_value_meta")?;
            let key = meta.descendants().find(|d| d.kind_name() == "ident")?;
            if key.text() != "path" {
                return None;
            }
            let lit = meta.descendants().find(|d| d.kind_name() == "string")?;
            Some(lit.text().trim_matches('"').to_string())
        })
}

/// Every file reachable from `roots` by `mod` declarations, with its module.
pub(crate) fn modules(
    roots: &[PathBuf],
    read: &dyn Fn(&Path) -> Option<String>,
) -> HashMap<PathBuf, Module> {
    fn walk_items(
        items: Node<'_>,
        file: &Path,
        children: &Path,
        path: &[Segment],
        root: &Path,
        read: &dyn Fn(&Path) -> Option<String>,
        out: &mut HashMap<PathBuf, Module>,
    ) {
        for m in items.named_children().filter(|c| c.kind_name() == "module") {
            let Some(name) = m.child_by_field("name").map(|n| n.text().to_string()) else {
                continue;
            };
            let mut inner = path.to_vec();
            inner.push(Segment {
                name: name.clone(),
                vis: Vis::of(m).0,
            });
            if let Some(body) = m.child_by_field("body") {
                // Inline: its items are in this file; its `mod x;` files
                // live in a folder named after it.
                walk_items(body, file, &children.join(&name), &inner, root, read, out);
                continue;
            }
            let (child, child_dir) = match path_attr(m) {
                Some(p) => {
                    let f = file.parent().unwrap_or(Path::new("")).join(p);
                    let dir = f.parent().unwrap_or(Path::new("")).to_path_buf();
                    (f, dir)
                }
                None => {
                    let flat = children.join(format!("{name}.rs"));
                    if read(&flat).is_some() {
                        (flat, children.join(&name))
                    } else {
                        let nested = children.join(&name).join("mod.rs");
                        (nested, children.join(&name))
                    }
                }
            };
            walk_file(&child, &child_dir, inner, root, read, out);
        }
    }
    fn walk_file(
        file: &Path,
        children: &Path,
        path: Vec<Segment>,
        root: &Path,
        read: &dyn Fn(&Path) -> Option<String>,
        out: &mut HashMap<PathBuf, Module>,
    ) {
        if out.contains_key(file) {
            return;
        }
        let Some(text) = read(file) else { return };
        out.insert(
            file.to_path_buf(),
            Module {
                root: root.to_path_buf(),
                path: path.clone(),
            },
        );
        let tree = parse(&text);
        walk_items(tree.root(), file, children, &path, root, read, out);
    }
    let mut out = HashMap::new();
    for root in roots {
        let dir = root.parent().unwrap_or(Path::new("")).to_path_buf();
        walk_file(root, &dir, Vec::new(), root, read, &mut out);
    }
    out
}

/// Whether module path `from` can see an item at `target` (its module path
/// then the item itself), each declared with its visibility.
pub(crate) fn visible(from: &[Segment], target: &[Segment]) -> bool {
    let within = |prefix: &[Segment]| {
        from.len() >= prefix.len() && from.iter().zip(prefix).all(|(a, b)| a.name == b.name)
    };
    target.iter().enumerate().all(|(i, s)| match s.vis {
        Vis::Pub | Vis::Crate => true,
        Vis::Private => within(&target[..i]),
        Vis::Super => within(&target[..i.saturating_sub(1)]),
    })
}

/// The free function at the top of `source` within lines `start..=end`.
fn top_function<'t>(
    root: Node<'t>,
    source: &str,
    start: u32,
    end: u32,
) -> Result<Node<'t>, String> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let at = |line: u32| starts.get(line as usize).copied().unwrap_or(source.len());
    let lines = at(start.saturating_sub(1))..at(end);
    // A function's doc comments and attributes are part of its node; the
    // run may start at the `fn` line, so match by its name.
    let found: Vec<Node<'t>> = root
        .descendants()
        .filter(|n| {
            n.kind_name() == "fn"
                && n.child_by_field("name")
                    .is_some_and(|m| lines.start <= m.start())
                && n.end() <= lines.end
        })
        .collect();
    match found.as_slice() {
        [f] if f.parent().is_some_and(|p| p.kind_name() == "source_file") => Ok(*f),
        [_] => Err(
            "isn't a free function at the top of its file (a method, or in an inline module)"
                .into(),
        ),
        [] => Err("holds no whole function".into()),
        _ => Err("holds more than one function: merge one at a time".into()),
    }
}

/// The function's text without its doc comments and attributes: what must
/// match (a copy's attributes refuse on their own; the kept one's stay).
pub(crate) fn body_text(f: Node<'_>) -> &str {
    let start = f
        .children()
        .find(|c| {
            !matches!(c.kind_name(), "doc_comment" | "attr") && !c.is_trivia() && !c.is_extra()
        })
        .map_or(f.start(), |c| c.start());
    &f.tree().text()[start..f.end()]
}

/// Every name the function refers to: `name_ref`s, but not its own name.
pub(crate) fn names(f: Node<'_>) -> Vec<Range<usize>> {
    f.descendants()
        .filter(|d| d.kind_name() == "name_ref")
        .map(|d| d.range())
        .collect()
}

/// The plan (see the module's comment).
pub fn plan(
    places: &[DuplicatePlace],
    keep: usize,
    roots: &[PathBuf],
    read: &dyn Fn(&Path) -> Option<String>,
) -> DuplicatePlan {
    let refuse = |reason: &'static str, detail: String| DuplicatePlan::refused(reason, detail);
    if places.len() < 2 || keep >= places.len() {
        return refuse("extract_failed", "a merge needs two or more copies".into());
    }
    let mut seen = std::collections::HashSet::new();
    if !places.iter().all(|p| seen.insert(&p.path)) {
        return refuse(
            "extract_failed",
            "two copies are in one file: merging across files needs one copy per file".into(),
        );
    }
    let trees: Vec<_> = places.iter().map(|p| parse(&p.source)).collect();
    let mut functions = Vec::new();
    for (k, (p, t)) in places.iter().zip(&trees).enumerate() {
        match top_function(t.root(), &p.source, p.start_line, p.end_line) {
            Ok(f) => functions.push(f),
            Err(why) => return refuse("extract_failed", format!("copy {} {why}", k + 1)),
        }
    }
    let kept = functions[keep];
    for (k, f) in functions.iter().enumerate().filter(|(k, _)| *k != keep) {
        if let Some(a) = f.children().find(|c| c.kind_name() == "attr") {
            return refuse(
                "extract_failed",
                format!(
                    "copy {} carries `{}`: a `use` can't stand in for it",
                    k + 1,
                    a.text()
                ),
            );
        }
    }
    if let Some(k) = functions
        .iter()
        .position(|f| body_text(*f) != body_text(kept))
    {
        return refuse(
            "signatures_differ",
            format!(
                "copy {} isn't the same function as copy {}",
                k + 1,
                keep + 1
            ),
        );
    }
    let name = kept
        .child_by_field("name")
        .map_or("", |n| n.text())
        .to_string();
    let modules = modules(roots, read);
    let Some(kept_module) = modules.get(&places[keep].path).cloned() else {
        return refuse(
            "multi_file",
            format!(
                "{} isn't reached from the crate's roots by `mod`",
                places[keep].path.display()
            ),
        );
    };
    let (kept_vis, kept_vis_node) = Vis::of(kept);
    let mut needed = kept_vis;
    let mut files = Vec::new();
    for (k, (p, f)) in places.iter().zip(&functions).enumerate() {
        if k == keep {
            continue;
        }
        let Some(module) = modules.get(&p.path) else {
            return refuse(
                "multi_file",
                format!(
                    "{} isn't reached from the crate's roots by `mod`",
                    p.path.display()
                ),
            );
        };
        if module.root != kept_module.root {
            return refuse(
                "multi_file",
                format!(
                    "copy {} is in another crate ({}): merging across crates is a later step",
                    k + 1,
                    module.root.display()
                ),
            );
        }
        if !visible(&module.path, &kept_module.path) {
            return refuse(
                "extract_failed",
                format!(
                    "the kept function's module isn't visible from copy {}'s",
                    k + 1
                ),
            );
        }
        // The copy's own visibility, kept on the `use`; the kept function
        // must be at least that visible, and visible from here.
        let (copy_vis, copy_vis_node) = Vis::of(*f);
        needed = needed.max(copy_vis);
        let item = |v: Vis| Segment {
            name: name.clone(),
            vis: v,
        };
        while !visible(
            &module.path,
            &[kept_module.path.clone(), vec![item(needed)]].concat(),
        ) {
            needed = match needed {
                Vis::Private => Vis::Super,
                Vis::Super => Vis::Crate,
                _ => Vis::Pub,
            };
        }
        let path: Vec<&str> = kept_module.path.iter().map(|s| s.name.as_str()).collect();
        let full = if path.is_empty() {
            format!("crate::{name}")
        } else {
            format!("crate::{}::{name}", path.join("::"))
        };
        let vis_text = copy_vis_node.map_or(String::new(), |v| format!("{} ", v.text()));
        let start = f
            .children()
            .find(|c| c.kind_name() != "doc_comment" && !c.is_trivia() && !c.is_extra())
            .map_or(f.start(), |c| c.start());
        let edit = DuplicateEdit {
            range: start..f.end(),
            text: format!("{vis_text}use {full};"),
        };
        let mut result = p.source.clone();
        result.replace_range(edit.range.clone(), &edit.text);
        files.push(DuplicateFileEdits {
            path: p.path.clone(),
            edits: vec![edit],
            result,
        });
    }
    let mut widened = None;
    if needed > kept_vis {
        let p = &places[keep];
        let edit = match kept_vis_node {
            Some(v) => DuplicateEdit {
                range: v.range(),
                text: needed.keyword().trim_end().to_string(),
            },
            None => {
                let at = kept
                    .children()
                    .find(|c| {
                        !matches!(c.kind_name(), "doc_comment" | "attr")
                            && !c.is_trivia()
                            && !c.is_extra()
                    })
                    .map_or(kept.start(), |c| c.start());
                DuplicateEdit {
                    range: at..at,
                    text: needed.keyword().to_string(),
                }
            }
        };
        let mut result = p.source.clone();
        result.replace_range(edit.range.clone(), &edit.text);
        widened = Some(needed.keyword().trim_end().to_string());
        files.push(DuplicateFileEdits {
            path: p.path.clone(),
            edits: vec![edit],
            result,
        });
    }
    for f in &files {
        if parse(&f.result)
            .root()
            .descendants()
            .any(|n| n.is_error() || n.is_missing())
        {
            return refuse(
                "not_syntactic",
                format!("the planned {} has a syntax error", f.path.display()),
            );
        }
    }
    let first_line = |f: Node<'_>| body_text(f).lines().next().unwrap_or("").to_string();
    DuplicatePlan {
        edits: Vec::new(),
        function: match &widened {
            Some(v) => format!("{} (widened to {v})", first_line(kept)),
            None => first_line(kept),
        },
        calls: files
            .iter()
            .flat_map(|f| f.edits.iter().map(|e| e.text.clone()))
            .filter(|t| t.contains("use "))
            .collect(),
        result: String::new(),
        refusal: None,
        files,
        resolve: functions.iter().map(|f| names(*f)).collect(),
        scopes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crate in memory: `files` by path under `/c/src`.
    fn crate_of(files: &[(&str, &str)]) -> impl Fn(&Path) -> Option<String> + use<> {
        let map: HashMap<PathBuf, String> = files
            .iter()
            .map(|(p, t)| (Path::new("/c/src").join(p), (*t).to_string()))
            .collect();
        move |p: &Path| map.get(p).cloned()
    }

    const F: &str = "pub fn total(items: &[u64]) -> u64 {\n    let sum: u64 = items.iter().sum();\n    let tax = sum / 10;\n    sum + tax\n}\n";

    fn places(read: &dyn Fn(&Path) -> Option<String>, files: &[&str]) -> Vec<DuplicatePlace> {
        files
            .iter()
            .map(|f| {
                let path = Path::new("/c/src").join(f);
                let source = read(&path).unwrap();
                let start = source
                    .find("pub fn total")
                    .or_else(|| source.find("fn total"))
                    .unwrap();
                let line =
                    |b: usize| u32::try_from(source[..b].matches('\n').count()).unwrap_or(0) + 1;
                let end = start + source[start..].find("\n}\n").unwrap() + 2;
                DuplicatePlace {
                    path,
                    start_line: line(start),
                    end_line: line(end),
                    source,
                }
            })
            .collect()
    }

    #[test]
    fn the_other_copy_becomes_a_use_of_the_kept_one() {
        let read = crate_of(&[
            ("lib.rs", "pub mod a;\npub mod b;\n"),
            ("a.rs", F),
            (
                "b.rs",
                &format!("/// Totals.\n{F}\npub fn uses() -> u64 {{\n    total(&[1])\n}}\n"),
            ),
        ]);
        let ps = places(&read, &["a.rs", "b.rs"]);
        let p = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read);
        assert!(p.refusal.is_none(), "{p:#?}");
        assert_eq!(p.files.len(), 1, "{p:#?}");
        let b = &p.files[0];
        assert!(
            b.result
                .starts_with("/// Totals.\npub use crate::a::total;\n"),
            "{}",
            b.result
        );
        assert!(b.result.contains("total(&[1])"));
        assert_eq!(p.resolve.len(), 2);
        assert_eq!(p.resolve[0].len(), p.resolve[1].len());
    }

    #[test]
    fn a_private_kept_function_is_widened_only_as_far_as_needed() {
        let private = F.replace("pub fn", "fn");
        let read = crate_of(&[
            ("lib.rs", "mod a;\nmod b;\n"),
            ("a.rs", &private),
            ("b.rs", &private),
        ]);
        let ps = places(&read, &["a.rs", "b.rs"]);
        let p = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read);
        assert!(p.refusal.is_none(), "{p:#?}");
        // b's copy was private: a private `use`; a's widened to pub(super),
        // enough for its sibling module.
        let b = p.files.iter().find(|f| f.path.ends_with("b.rs")).unwrap();
        assert!(b.result.starts_with("use crate::a::total;"), "{}", b.result);
        let a = p.files.iter().find(|f| f.path.ends_with("a.rs")).unwrap();
        assert!(a.result.starts_with("pub(super) fn total"), "{}", a.result);
        assert!(p.function.contains("widened to pub(super)"));
    }

    #[test]
    fn modules_come_from_mod_declarations_not_file_names() {
        let read = crate_of(&[
            (
                "lib.rs",
                "pub mod util;\n#[path = \"odd/place.rs\"]\npub mod b;\n",
            ),
            ("util/mod.rs", "pub mod a;\n"),
            ("util/a.rs", F),
            ("odd/place.rs", F),
        ]);
        let ps = places(&read, &["util/a.rs", "odd/place.rs"]);
        let p = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read);
        assert!(p.refusal.is_none(), "{p:#?}");
        assert!(
            p.files[0]
                .result
                .starts_with("pub use crate::util::a::total;"),
            "{}",
            p.files[0].result
        );
    }

    #[test]
    fn another_crate_a_private_module_or_an_attribute_refuse() {
        // Two crates: the library and a binary.
        let read = crate_of(&[("lib.rs", F), ("bin/tool.rs", F)]);
        let ps = places(&read, &["lib.rs", "bin/tool.rs"]);
        let roots = [
            PathBuf::from("/c/src/lib.rs"),
            PathBuf::from("/c/src/bin/tool.rs"),
        ];
        let r = plan(&ps, 0, &roots, &read).refusal.unwrap();
        assert!(r.detail.contains("another crate"), "{}", r.detail);

        // a lives in a private module inside x; y can't see it.
        let read = crate_of(&[
            ("lib.rs", "pub mod x;\npub mod y;\n"),
            ("x.rs", "mod a;\n"),
            ("x/a.rs", F),
            ("y.rs", F),
        ]);
        let ps = places(&read, &["x/a.rs", "y.rs"]);
        let r = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read)
            .refusal
            .unwrap();
        assert!(r.detail.contains("isn't visible"), "{}", r.detail);

        let read = crate_of(&[
            ("lib.rs", "pub mod a;\npub mod b;\n"),
            ("a.rs", F),
            ("b.rs", &format!("#[inline]\n{F}")),
        ]);
        let ps = places(&read, &["a.rs", "b.rs"]);
        let r = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read)
            .refusal
            .unwrap();
        assert!(r.detail.contains("#[inline]"), "{}", r.detail);
    }
}
