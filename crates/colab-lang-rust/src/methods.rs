//! Forwarding methods repeated in impls of one crate (Atrium's duplicate
//! refactoring): each method whose body doesn't depend on its type moves
//! once into a free function, in the file of the copy kept, and every
//! copy's body becomes a call to it. The methods stay, so no caller
//! changes; a doc comment or attribute on a method stays on it.
//!
//! A method moves only when the move is mechanical:
//!
//! - no `self` or `Self` in it, other than its `self` parameter;
//! - no generics or `where` clause, on it or on its impl;
//! - every parameter a plain name (`x: T`, `mut x: T`);
//! - no borrowed return type but `&'static` (an elided lifetime would have
//!   tied to the `self` that goes);
//! - not `async`, `const`, `unsafe` or `extern`.
//!
//! The others in the run stay as they are, and the plan says why. Which
//! file a copy is in and the module it is come from `mod` declarations,
//! as for re-exports; the free function is made visible to every copy's
//! module, no further. As for re-exports, the plan lists every name each
//! forwarded copy refers to (`resolve`): the same text may name different
//! items in different files, which the caller checks with the language
//! server.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use colab_core::{DuplicateEdit, DuplicateFileEdits, DuplicatePlace, DuplicatePlan};
use colab_syntax::Node;

use crate::reexport::{Segment, Vis, body_text, modules, names, parse, visible};

/// The methods of an impl whose names start within lines `start..=end`.
fn methods_in<'t>(root: Node<'t>, source: &str, start: u32, end: u32) -> Vec<Node<'t>> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let at = |line: u32| starts.get(line as usize).copied().unwrap_or(source.len());
    let lines = at(start.saturating_sub(1))..at(end);
    root.descendants()
        .filter(|n| {
            n.kind_name() == "fn"
                && n.parent()
                    .is_some_and(|p| p.kind_name() == "assoc_item_list")
                && n.child_by_field("name")
                    .is_some_and(|m| lines.start <= m.start() && m.start() < lines.end)
        })
        .collect()
}

/// The impl a method is in.
fn impl_of(f: Node<'_>) -> Option<Node<'_>> {
    f.parent()?.parent().filter(|i| i.kind_name() == "impl")
}

/// The leaf tokens of `n`.
fn leaves<'t>(n: Node<'t>) -> impl Iterator<Item = Node<'t>> {
    n.descendants().filter(|d| d.children().next().is_none())
}

/// Why `f` can't be moved mechanically, if it can't; else its parameters'
/// names, in order.
fn mechanical(f: Node<'_>) -> Result<Vec<String>, String> {
    let has = |kind: &str| f.children().any(|c| c.kind_name() == kind);
    for kw in ["async_kw", "const_kw", "unsafe_kw", "abi"] {
        if has(kw) {
            return Err(format!("is `{}`", kw.trim_end_matches("_kw")));
        }
    }
    if has("generic_param_list") || has("where_clause") {
        return Err("has generics".into());
    }
    // The impl's generic parameters (`'a`, `T`, `N`) don't exist outside
    // it: a method naming one can't move.
    if let Some(list) =
        impl_of(f).and_then(|i| i.children().find(|c| c.kind_name() == "generic_param_list"))
    {
        let params: Vec<&str> = list
            .named_children()
            .filter_map(|p| {
                p.children()
                    .find(|c| matches!(c.kind_name(), "lifetime" | "name"))
                    .map(|c| c.text())
            })
            .collect();
        if let Some(t) = leaves(f).find(|t| params.contains(&t.text())) {
            return Err(format!("uses its impl's `{}`", t.text()));
        }
    }
    let self_param = f.descendants().find(|d| d.kind_name() == "self_param");
    let outside_param =
        |n: &Node<'_>| self_param.is_none_or(|s| !(s.start() <= n.start() && n.end() <= s.end()));
    if leaves(f).any(|t| matches!(t.text(), "self" | "Self") && outside_param(&t)) {
        return Err("uses `self` or `Self`".into());
    }
    let mut params = Vec::new();
    if let Some(list) = f.child_by_field("parameters") {
        for p in list.named_children().filter(|c| c.kind_name() == "param") {
            let pat = p.named_children().find(|c| !c.is_extra() && !c.is_trivia());
            let name = pat.filter(|n| n.kind_name() == "ident_pat").and_then(|n| {
                n.child_by_field("name")
                    .or_else(|| n.descendants().find(|d| d.kind_name() == "name"))
            });
            match name {
                Some(n) => params.push(n.text().to_string()),
                None => return Err("has a parameter that isn't a plain name".into()),
            }
        }
    }
    if let Some(ret) = f.children().find(|c| c.kind_name() == "ret_type") {
        let borrowed = ret.descendants().any(|d| {
            d.kind_name() == "ref_type"
                && !d
                    .children()
                    .any(|c| c.kind_name() == "lifetime" && c.text() == "'static")
        });
        if borrowed || leaves(ret).any(|t| t.text() == "'_") {
            return Err("returns a borrow tied to its receiver".into());
        }
    }
    Ok(params)
}

/// Spaces at the start of the line holding byte `at`.
fn indent_at(source: &str, at: usize) -> String {
    let line = source[..at].rfind('\n').map_or(0, |i| i + 1);
    source[line..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// `body` (a block) moved out by `indent`: every line after the first
/// loses that much leading whitespace.
fn dedent(body: &str, indent: &str) -> String {
    let mut out = String::new();
    for (i, line) in body.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
            out.push_str(line.strip_prefix(indent).unwrap_or(line));
        } else {
            out.push_str(line);
        }
    }
    out
}

/// The plan (see the module's comment).
pub fn plan(
    places: &[DuplicatePlace],
    keep: usize,
    roots: &[PathBuf],
    read: &dyn Fn(&Path) -> Option<String>,
) -> DuplicatePlan {
    let refuse = DuplicatePlan::refused;
    if places.len() < 2 || keep >= places.len() {
        return refuse("cannot_move", "forwarding needs two or more copies".into());
    }
    let trees: Vec<_> = places.iter().map(|p| parse(&p.source)).collect();
    let runs: Vec<Vec<Node<'_>>> = places
        .iter()
        .zip(&trees)
        .map(|(p, t)| methods_in(t.root(), &p.source, p.start_line, p.end_line))
        .collect();
    if runs[0].is_empty() {
        return refuse("cannot_move", "copy 1 holds no whole method".into());
    }
    for (k, run) in runs.iter().enumerate() {
        let same = run.len() == runs[0].len()
            && run
                .iter()
                .zip(&runs[0])
                .all(|(a, b)| body_text(*a) == body_text(*b));
        if !same {
            return refuse(
                "signatures_differ",
                format!("copy {} doesn't hold the same methods as copy 1", k + 1),
            );
        }
    }
    let mut seen_impls = std::collections::HashSet::new();
    for (k, run) in runs.iter().enumerate() {
        if !impl_of(run[0]).is_some_and(|i| seen_impls.insert((places[k].path.clone(), i.id()))) {
            return refuse(
                "cannot_move",
                format!(
                    "copy {} is in the same impl as another copy: they'd be one method twice",
                    k + 1
                ),
            );
        }
    }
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
    let mut copy_modules = Vec::new();
    for (k, p) in places.iter().enumerate() {
        let Some(m) = modules.get(&p.path) else {
            return refuse(
                "multi_file",
                format!(
                    "{} isn't reached from the crate's roots by `mod`",
                    p.path.display()
                ),
            );
        };
        if m.root != kept_module.root {
            return refuse(
                "multi_file",
                format!(
                    "copy {} is in another crate ({}): forwarding across crates is a later step",
                    k + 1,
                    m.root.display()
                ),
            );
        }
        copy_modules.push(m.path.clone());
    }
    // Which methods move, and why the others don't.
    let mut moving: Vec<(usize, Vec<String>)> = Vec::new();
    let mut left: Vec<String> = Vec::new();
    for (j, f) in runs[keep].iter().enumerate() {
        let name = f.child_by_field("name").map_or("", |n| n.text());
        match mechanical(*f) {
            Ok(params) => moving.push((j, params)),
            Err(why) => left.push(format!("`{name}` {why}")),
        }
    }
    if moving.is_empty() {
        return refuse(
            "cannot_move",
            format!("no method can move: {}", left.join("; ")),
        );
    }
    // The kept file's top-level names: a free function can't take one.
    let kept_source = &places[keep].source;
    let kept_root = trees[keep].root();
    let taken: Vec<&str> = kept_root
        .named_children()
        .filter_map(|c| c.child_by_field("name"))
        .map(|n| n.text())
        .collect();
    let mut edits: BTreeMap<PathBuf, Vec<DuplicateEdit>> = BTreeMap::new();
    let mut functions = Vec::new();
    let mut calls = Vec::new();
    let mut inserts: BTreeMap<usize, String> = BTreeMap::new();
    for (j, params) in &moving {
        let kept = runs[keep][*j];
        let name = kept
            .child_by_field("name")
            .map_or("", |n| n.text())
            .to_string();
        if taken.contains(&name.as_str()) {
            return refuse(
                "cannot_move",
                format!(
                    "{} already has a top-level `{name}`",
                    places[keep].path.display()
                ),
            );
        }
        // Visible from every copy's module.
        let mut vis = Vis::Private;
        let item = |v: Vis| Segment {
            name: name.clone(),
            vis: v,
        };
        while copy_modules
            .iter()
            .any(|m| !visible(m, &[kept_module.path.clone(), vec![item(vis)]].concat()))
        {
            vis = match vis {
                Vis::Private => Vis::Super,
                Vis::Super => Vis::Crate,
                _ => Vis::Pub,
            };
        }
        let indent = indent_at(kept_source, kept.start());
        let list = kept.child_by_field("parameters");
        let param_text: Vec<&str> = list.map_or_else(Vec::new, |l| {
            l.named_children()
                .filter(|c| c.kind_name() == "param")
                .map(|c| c.text())
                .collect()
        });
        let ret = kept
            .children()
            .find(|c| c.kind_name() == "ret_type")
            .map_or(String::new(), |r| format!(" {}", r.text()));
        let Some(body) = kept.child_by_field("body") else {
            return refuse("cannot_move", format!("`{name}` has no body"));
        };
        let function = format!(
            "{}fn {name}({}){ret} {}",
            vis.keyword(),
            param_text.join(", "),
            dedent(body.text(), &indent)
        );
        let Some(holder) = impl_of(kept) else {
            return refuse("cannot_move", format!("`{name}` isn't in an impl"));
        };
        let insert = inserts.entry(holder.end()).or_default();
        insert.push_str("\n\n");
        insert.push_str(&function);
        functions.push(function);
        // Every copy's body calls it.
        for (k, run) in runs.iter().enumerate() {
            let f = run[*j];
            let Some(body) = f.child_by_field("body") else {
                continue;
            };
            let path = if k == keep
                || copy_modules[k]
                    .iter()
                    .map(|s| &s.name)
                    .eq(kept_module.path.iter().map(|s| &s.name))
            {
                name.clone()
            } else if kept_module.path.is_empty() {
                format!("crate::{name}")
            } else {
                let p: Vec<&str> = kept_module.path.iter().map(|s| s.name.as_str()).collect();
                format!("crate::{}::{name}", p.join("::"))
            };
            let indent = indent_at(&places[k].source, f.start());
            let call = format!("{path}({})", params.join(", "));
            calls.push(call.clone());
            edits
                .entry(places[k].path.clone())
                .or_default()
                .push(DuplicateEdit {
                    range: body.range(),
                    text: format!("{{\n{indent}    {call}\n{indent}}}"),
                });
        }
    }
    for (at, text) in inserts {
        edits
            .entry(places[keep].path.clone())
            .or_default()
            .push(DuplicateEdit {
                range: at..at,
                text,
            });
    }
    let mut files = Vec::new();
    for (path, mut list) in edits {
        list.sort_by_key(|e| e.range.start);
        let Some(source) = places.iter().find(|p| p.path == path).map(|p| &p.source) else {
            continue;
        };
        let mut result = String::new();
        let mut at = 0;
        for e in &list {
            if e.range.start < at {
                return refuse(
                    "overlap",
                    format!("the planned edits to {} overlap", path.display()),
                );
            }
            result.push_str(&source[at..e.range.start]);
            result.push_str(&e.text);
            at = e.range.end;
        }
        result.push_str(&source[at..]);
        if parse(&result)
            .root()
            .descendants()
            .any(|n| n.is_error() || n.is_missing())
        {
            return refuse(
                "not_syntactic",
                format!("the planned {} has a syntax error", path.display()),
            );
        }
        files.push(DuplicateFileEdits {
            path,
            edits: list,
            result,
        });
    }
    let resolve: Vec<Vec<Range<usize>>> = runs
        .iter()
        .map(|run| moving.iter().flat_map(|(j, _)| names(run[*j])).collect())
        .collect();
    let mut summary = functions
        .iter()
        .map(|f| f.lines().next().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("; ");
    if !left.is_empty() {
        summary.push_str(" (left as they are: ");
        summary.push_str(&left.join("; "));
        summary.push(')');
    }
    DuplicatePlan {
        edits: Vec::new(),
        function: summary,
        calls,
        result: String::new(),
        refusal: None,
        files,
        resolve,
        scopes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn crate_of(files: &[(&str, &str)]) -> impl Fn(&Path) -> Option<String> + use<> {
        let map: HashMap<PathBuf, String> = files
            .iter()
            .map(|(p, t)| (Path::new("/c/src").join(p), (*t).to_string()))
            .collect();
        move |p: &Path| map.get(p).cloned()
    }

    const NORMALIZE: &str = "    /// Human-readable.\n    pub fn normalize(&self, language: &str) -> String {\n        match language {\n            \"cpp\" => \"C++\".to_string(),\n            other => other.to_uppercase(),\n        }\n    }\n";
    const RECORD: &str = "    fn record(&mut self, n: u32) -> u32 {\n        self.count += n;\n        self.count\n    }\n";

    fn file(ty: &str) -> String {
        format!(
            "pub struct {ty} {{\n    count: u32,\n}}\n\nimpl {ty} {{\n{NORMALIZE}\n{RECORD}}}\n"
        )
    }

    fn places(read: &dyn Fn(&Path) -> Option<String>, files: &[&str]) -> Vec<DuplicatePlace> {
        files
            .iter()
            .map(|f| {
                let path = Path::new("/c/src").join(f);
                let source = read(&path).unwrap();
                let line =
                    |b: usize| u32::try_from(source[..b].matches('\n').count()).unwrap_or(0) + 1;
                let start = source.find("    /// Human").unwrap();
                let end = source.rfind("    }\n}").unwrap();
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
    fn methods_not_using_self_forward_to_one_free_function_and_the_rest_stay() {
        let read = crate_of(&[
            ("lib.rs", "pub mod code;\npub mod files;\n"),
            ("code.rs", &file("Code")),
            ("files.rs", &file("Files")),
        ]);
        let ps = places(&read, &["code.rs", "files.rs"]);
        let p = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read);
        assert!(p.refusal.is_none(), "{p:#?}");
        let code = p
            .files
            .iter()
            .find(|f| f.path.ends_with("code.rs"))
            .unwrap();
        let files = p
            .files
            .iter()
            .find(|f| f.path.ends_with("files.rs"))
            .unwrap();
        // The free function after the kept impl, visible to its sibling.
        assert!(
            code.result.contains("}\n\npub(super) fn normalize(language: &str) -> String {\n    match language {\n        \"cpp\" => \"C++\".to_string(),\n        other => other.to_uppercase(),\n    }\n}\n"),
            "{}",
            code.result
        );
        assert!(code.result.contains("    /// Human-readable.\n    pub fn normalize(&self, language: &str) -> String {\n        normalize(language)\n    }"), "{}", code.result);
        assert!(
            files
                .result
                .contains("        crate::code::normalize(language)\n"),
            "{}",
            files.result
        );
        // `record` uses self: left, and said.
        assert!(files.result.contains("self.count += n;"));
        assert!(
            p.function.contains("`record` uses `self`"),
            "{}",
            p.function
        );
        assert_eq!(p.resolve.len(), 2);
        assert_eq!(p.resolve[0].len(), p.resolve[1].len());
    }

    #[test]
    fn a_generic_impl_holds_back_only_methods_naming_its_parameters() {
        let generic = |ty: &str| {
            format!(
                "pub struct {ty}<'a> {{\n    s: &'a str,\n}}\n\nimpl<'a> {ty}<'a> {{\n{NORMALIZE}\n    fn keep(&self, x: &'a str) -> usize {{\n        x.len()\n    }}\n}}\n"
            )
        };
        let read = crate_of(&[
            ("lib.rs", "mod a;\nmod b;\n"),
            ("a.rs", &generic("A")),
            ("b.rs", &generic("B")),
        ]);
        let ps = places(&read, &["a.rs", "b.rs"]);
        let p = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read);
        assert!(p.refusal.is_none(), "{p:#?}");
        assert!(
            p.function.contains("`keep` uses its impl's `'a`"),
            "{}",
            p.function
        );
        assert!(
            p.files[0]
                .result
                .contains("fn normalize(language: &str) -> String {"),
            "{}",
            p.files[0].result
        );
    }

    #[test]
    fn another_crate_or_a_taken_name_refuse() {
        let read = crate_of(&[("lib.rs", &file("L")), ("bin/t.rs", &file("T"))]);
        let ps = places(&read, &["lib.rs", "bin/t.rs"]);
        let roots = [
            PathBuf::from("/c/src/lib.rs"),
            PathBuf::from("/c/src/bin/t.rs"),
        ];
        let r = plan(&ps, 0, &roots, &read).refusal.unwrap();
        assert!(r.detail.contains("another crate"), "{}", r.detail);

        let taken = format!("{}\nfn normalize() {{}}\n", file("A"));
        let read = crate_of(&[
            ("lib.rs", "mod a;\nmod b;\n"),
            ("a.rs", &taken),
            ("b.rs", &file("B")),
        ]);
        let ps = places(&read, &["a.rs", "b.rs"]);
        let r = plan(&ps, 0, &[PathBuf::from("/c/src/lib.rs")], &read)
            .refusal
            .unwrap();
        assert!(
            r.detail.contains("already has a top-level `normalize`"),
            "{}",
            r.detail
        );
    }
}
