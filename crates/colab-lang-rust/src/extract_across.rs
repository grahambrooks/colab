//! Extracting statements repeated in files of one crate into one shared
//! function (Atrium's duplicate refactoring, R2), from rust-analyzer's own
//! "Extract into function" at every copy, as the extract within one file
//! is (`colab_rewrite::dedupe_plan`).
//!
//! The caller applies the language server's extract at each copy to a
//! copy of that copy's file and hands over the texts. Then:
//!
//! 1. in each text, the one function the extract added, and the copy's
//!    call (what differs from the file once that function is taken out,
//!    within the copy's lines);
//! 2. every copy's function must be the same text once named as asked and
//!    taken out of its indentation: the server decided its signature,
//!    borrows and returns, and they must agree;
//! 3. a function the server put in an impl (a copy in a method) becomes a
//!    free function if it takes no `self` and names no `Self`; otherwise
//!    it depends on its type and is refused;
//! 4. the function goes once into the file of the copy at `keep`, after
//!    the top-level item holding that copy, visible to every copy's
//!    module and no further; each other copy's call names it by its path
//!    (`crate::a::shared(…)`).
//!
//! Which module a file is comes from `mod` declarations
//! (`crate::reexport`). The plan lists every name each copy refers to
//! (`resolve`): moving code between files is safe only if the same text
//! names the same items in every file, which the caller checks with the
//! language server.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use colab_core::{DuplicateEdit, DuplicateFileEdits, DuplicatePlace, DuplicatePlan};
use colab_rewrite::dedupe::RUST_FLOW;
use colab_rewrite::dedupe_plan::{
    added_function, first_difference, function_names, line_span, rename,
    slices_for_borrowed_owners, without_std_paths,
};
use colab_syntax::Node;

use crate::reexport::{Segment, Vis, modules, parse, visible};

/// Spaces at the start of the line holding byte `at`.
fn indent_at(source: &str, at: usize) -> String {
    let line = source[..at].rfind('\n').map_or(0, |i| i + 1);
    source[line..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// `text`, its lines after the first moved out by `indent`.
fn dedent(text: &str, indent: &str) -> String {
    text.split('\n')
        .enumerate()
        .map(|(i, l)| {
            if i == 0 {
                l
            } else {
                l.strip_prefix(indent).unwrap_or(l)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The leaf tokens of `n`.
fn leaves<'t>(n: Node<'t>) -> impl Iterator<Item = Node<'t>> {
    n.descendants().filter(|d| d.children().next().is_none())
}

/// What one copy's extract gave: its function (named, dedented), and its
/// call: the bytes of the original file it replaces and the text.
struct Copy {
    function: String,
    call: (Range<usize>, String),
    shown: String,
    /// The server put the function in an impl, so the call says `Self::`.
    in_impl: bool,
}

fn copy_of(
    place: &DuplicatePlace,
    text: &str,
    name: &str,
    k: usize,
) -> Result<Copy, Box<DuplicatePlan>> {
    let refuse = |why: String| {
        Box::new(DuplicatePlan::refused(
            "extract_failed",
            format!("at copy {}, {why}", k + 1),
        ))
    };
    let source = &place.source;
    let before = function_names(&colab_parse_rust::PARSER, &RUST_FLOW, source);
    if before.contains(name) {
        return Err(Box::new(DuplicatePlan::refused(
            "extract_failed",
            format!(
                "{} already has a function called `{name}`",
                place.path.display()
            ),
        )));
    }
    let tree = parse(text);
    let (range, generated) = added_function(&RUST_FLOW, tree.root(), &before)
        .map_err(|why| refuse(format!("the language server's extract {why}")))?;
    let added = tree
        .root()
        .descendants()
        .find(|n| n.kind_name() == "fn" && n.range() == range)
        .ok_or_else(|| refuse("the added function wasn't found again".into()))?;
    let in_impl = added
        .parent()
        .is_some_and(|p| p.kind_name() == "assoc_item_list");
    if added.descendants().any(|d| d.kind_name() == "self_param")
        || leaves(added).any(|t| t.text() == "Self")
    {
        return Err(Box::new(DuplicatePlan::refused(
            "cannot_move",
            format!(
                "at copy {}, the extracted code uses `self` or `Self`: it depends on its type",
                k + 1
            ),
        )));
    }
    let start = text[..range.start].trim_end().len();
    let without = format!("{}{}", &text[..start], &text[range.end..]);
    let prefix = source
        .bytes()
        .zip(without.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let prefix = (0..=prefix)
        .rev()
        .find(|&i| source.is_char_boundary(i) && without.is_char_boundary(i))
        .unwrap_or(0);
    let suffix = source[prefix..]
        .bytes()
        .rev()
        .zip(without[prefix..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let changed = prefix..source.len() - suffix;
    let lines = line_span(source, place.start_line, place.end_line);
    if changed.start < lines.start || changed.end > lines.end {
        return Err(refuse(
            "the language server's extract changed more than the copy".into(),
        ));
    }
    let call = rename(&without[prefix..without.len() - suffix], generated, name);
    let from = without[..prefix].rfind('\n').map_or(0, |i| i + 1);
    let end = without.len() - suffix;
    let to = without[end..].find('\n').map_or(without.len(), |i| end + i);
    Ok(Copy {
        function: dedent(
            &rename(&text[range.clone()], generated, name),
            &indent_at(text, range.start),
        ),
        call: (changed, call),
        shown: rename(&without[from..to], generated, name),
        in_impl,
    })
}

/// The plan (see the module's comment).
pub fn plan(
    places: &[DuplicatePlace],
    extracted: &[String],
    name: &str,
    keep: usize,
    roots: &[PathBuf],
    read: &dyn Fn(&Path) -> Option<String>,
) -> DuplicatePlan {
    let refuse = DuplicatePlan::refused;
    if places.len() < 2 || extracted.len() != places.len() || keep >= places.len() {
        return refuse(
            "extract_failed",
            "a plan needs the language server's extract at every copy".into(),
        );
    }
    let mut copies = Vec::new();
    for (k, (p, t)) in places.iter().zip(extracted).enumerate() {
        match copy_of(p, t, name, k) {
            Ok(c) => copies.push(c),
            Err(plan) => return *plan,
        }
    }
    if let Some(k) = copies
        .iter()
        .position(|c| without_std_paths(&c.function) != without_std_paths(&copies[0].function))
    {
        return refuse(
            "signatures_differ",
            format!(
                "the function extracted at copy 1 and at copy {} differ: {}",
                k + 1,
                first_difference(&copies[0].function, &copies[k].function)
            ),
        );
    }
    // Modules, one crate.
    let modules = modules(roots, read);
    let mut paths = Vec::new();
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
        paths.push(m.clone());
        if m.root != paths[0].root {
            return refuse(
                "multi_file",
                format!(
                    "copy {} is in another crate: extracting across crates is a later step",
                    k + 1
                ),
            );
        }
    }
    let kept = &paths[keep];
    // Visible from every copy's module, no further.
    let mut vis = Vis::Private;
    let item = |v: Vis| Segment {
        name: name.to_string(),
        vis: v,
    };
    while paths
        .iter()
        .any(|m| !visible(&m.path, &[kept.path.clone(), vec![item(vis)]].concat()))
    {
        vis = match vis {
            Vis::Private => Vis::Super,
            Vis::Super => Vis::Crate,
            _ => Vis::Pub,
        };
    }
    let kept_source = &places[keep].source;
    let kept_tree = parse(kept_source);
    if kept_tree
        .root()
        .named_children()
        .filter_map(|c| c.child_by_field("name"))
        .any(|n| n.text() == name)
    {
        return refuse(
            "extract_failed",
            format!(
                "{} already has a top-level `{name}`",
                places[keep].path.display()
            ),
        );
    }
    // After the top-level item holding the kept copy.
    let at = copies[keep].call.0.start;
    let Some(holder) = kept_tree
        .root()
        .named_children()
        .find(|c| c.start() <= at && at < c.end())
    else {
        return refuse(
            "extract_failed",
            "the kept copy isn't inside a top-level item".into(),
        );
    };
    // The kept copy's own text: its spelling of each type resolves in the
    // kept file. Borrowed `Vec`s and `String`s become slices (`ptr_arg`).
    let function = format!(
        "{}{}",
        vis.keyword(),
        slices_for_borrowed_owners(&copies[keep].function)
            .trim_start_matches("pub ")
            .trim_start_matches("pub(crate) ")
    );
    let generated_self = |c: &Copy| c.in_impl;
    let mut edits: BTreeMap<PathBuf, Vec<DuplicateEdit>> = BTreeMap::new();
    let mut shown = Vec::new();
    for (k, (p, c)) in places.iter().zip(&copies).enumerate() {
        let same_module = paths[k]
            .path
            .iter()
            .map(|s| &s.name)
            .eq(kept.path.iter().map(|s| &s.name));
        let path = if same_module {
            name.to_string()
        } else if kept.path.is_empty() {
            format!("crate::{name}")
        } else {
            let segs: Vec<&str> = kept.path.iter().map(|s| s.name.as_str()).collect();
            format!("crate::{}::{name}", segs.join("::"))
        };
        let qualify = |t: &str| {
            let t = if generated_self(c) {
                t.replace(&format!("Self::{name}("), &format!("{name}("))
            } else {
                t.to_string()
            };
            if path == name {
                t
            } else {
                rename(&t, name, &path)
            }
        };
        shown.push(qualify(&c.shown));
        edits
            .entry(p.path.clone())
            .or_default()
            .push(DuplicateEdit {
                range: c.call.0.clone(),
                text: qualify(&c.call.1),
            });
    }
    edits
        .entry(places[keep].path.clone())
        .or_default()
        .push(DuplicateEdit {
            range: holder.end()..holder.end(),
            text: format!("\n\n{function}"),
        });
    let mut files = Vec::new();
    for (path, mut list) in edits {
        list.sort_by_key(|e| (e.range.start, e.range.end));
        if list.windows(2).any(|w| w[0].range.end > w[1].range.start) {
            return refuse(
                "overlap",
                format!("the copies' edits to {} overlap", path.display()),
            );
        }
        let Some(source) = places.iter().find(|p| p.path == path).map(|p| &p.source) else {
            continue;
        };
        let mut result = String::with_capacity(source.len());
        let mut at = 0;
        for e in &list {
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
    let resolve = places
        .iter()
        .map(|p| {
            let lines = line_span(&p.source, p.start_line, p.end_line);
            let tree = parse(&p.source);
            tree.root()
                .descendants()
                .filter(|d| {
                    d.kind_name() == "name_ref" && lines.start <= d.start() && d.end() <= lines.end
                })
                .map(|d| d.range())
                .collect()
        })
        .collect();
    // Each copy's enclosing function: its locals and parameters outside
    // the copy are passed in, the same by name in every copy.
    let scopes = places
        .iter()
        .map(|p| {
            let lines = line_span(&p.source, p.start_line, p.end_line);
            let tree = parse(&p.source);
            let mut up = tree.root().covering(lines.clone());
            while let Some(n) = up {
                if n.kind_name() == "fn" {
                    return n.range();
                }
                up = n.parent();
            }
            lines
        })
        .collect();
    DuplicatePlan {
        edits: Vec::new(),
        function,
        calls: shown,
        result: String::new(),
        refusal: None,
        files,
        resolve,
        scopes,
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

    const RUN: &str = "    let sum: u64 = prices.iter().sum();\n    let tax = sum / 10;\n    let total = sum + tax;\n";

    fn file(fname: &str) -> String {
        format!("pub fn {fname}(prices: &[u64]) -> u64 {{\n{RUN}    total * 2\n}}\n")
    }

    /// rust-analyzer's extract of lines 2–4, as it writes it.
    fn extracted(fname: &str) -> String {
        format!(
            "pub fn {fname}(prices: &[u64]) -> u64 {{\n    let total = fun_name(prices);\n    total * 2\n}}\n\nfn fun_name(prices: &[u64]) -> u64 {{\n    let sum: u64 = prices.iter().sum();\n    let tax = sum / 10;\n    let total = sum + tax;\n    total\n}}\n"
        )
    }

    fn place(read: &dyn Fn(&Path) -> Option<String>, f: &str) -> DuplicatePlace {
        let path = Path::new("/c/src").join(f);
        DuplicatePlace {
            source: read(&path).unwrap(),
            path,
            start_line: 2,
            end_line: 4,
        }
    }

    #[test]
    fn copies_in_two_files_call_one_function_in_the_kept_file() {
        let read = crate_of(&[
            ("lib.rs", "pub mod a;\npub mod b;\n"),
            ("a.rs", &file("one")),
            ("b.rs", &file("two")),
        ]);
        let places = [place(&read, "a.rs"), place(&read, "b.rs")];
        let p = plan(
            &places,
            &[extracted("one"), extracted("two")],
            "order_total",
            0,
            &[PathBuf::from("/c/src/lib.rs")],
            &read,
        );
        assert!(p.refusal.is_none(), "{p:#?}");
        let a = p.files.iter().find(|f| f.path.ends_with("a.rs")).unwrap();
        let b = p.files.iter().find(|f| f.path.ends_with("b.rs")).unwrap();
        assert!(
            a.result.contains("    let total = order_total(prices);\n"),
            "{}",
            a.result
        );
        assert!(
            a.result
                .contains("}\n\npub(super) fn order_total(prices: &[u64]) -> u64 {\n    let sum"),
            "{}",
            a.result
        );
        assert!(
            b.result
                .contains("    let total = crate::a::order_total(prices);\n"),
            "{}",
            b.result
        );
        assert!(!b.result.contains("fn order_total"), "{}", b.result);
        assert_eq!(p.resolve.len(), 2);
        assert_eq!(p.resolve[0].len(), p.resolve[1].len());
    }

    #[test]
    fn a_copy_in_a_method_becomes_a_free_function_unless_it_needs_self() {
        let method = format!(
            "pub struct S;\n\nimpl S {{\n    pub fn go(&self, prices: &[u64]) -> u64 {{\n{}        total * 2\n    }}\n}}\n",
            RUN.replace("    ", "        ")
        );
        let method_extracted = "pub struct S;\n\nimpl S {\n    pub fn go(&self, prices: &[u64]) -> u64 {\n        let total = Self::fun_name(prices);\n        total * 2\n    }\n\n    fn fun_name(prices: &[u64]) -> u64 {\n        let sum: u64 = prices.iter().sum();\n        let tax = sum / 10;\n        let total = sum + tax;\n        total\n    }\n}\n";
        let read = crate_of(&[
            ("lib.rs", "mod a;\nmod b;\n"),
            ("a.rs", &file("one")),
            ("b.rs", &method),
        ]);
        let mut b = place(&read, "b.rs");
        (b.start_line, b.end_line) = (5, 7);
        let places = [place(&read, "a.rs"), b];
        let p = plan(
            &places,
            &[extracted("one"), method_extracted.into()],
            "order_total",
            0,
            &[PathBuf::from("/c/src/lib.rs")],
            &read,
        );
        assert!(p.refusal.is_none(), "{p:#?}");
        let b = p.files.iter().find(|f| f.path.ends_with("b.rs")).unwrap();
        assert!(
            b.result
                .contains("        let total = crate::a::order_total(prices);\n"),
            "{}",
            b.result
        );

        let needs_self = method_extracted
            .replace("fn fun_name(prices", "fn fun_name(&self, prices")
            .replace("Self::fun_name(prices)", "self.fun_name(prices)");
        let p = plan(
            &places,
            &[extracted("one"), needs_self],
            "order_total",
            0,
            &[PathBuf::from("/c/src/lib.rs")],
            &read,
        );
        assert_eq!(p.refusal.unwrap().reason, "cannot_move");
    }

    #[test]
    fn different_signatures_or_another_crate_refuse() {
        let read = crate_of(&[
            ("lib.rs", "pub mod a;\npub mod b;\n"),
            ("a.rs", &file("one")),
            ("b.rs", &file("two")),
        ]);
        let places = [place(&read, "a.rs"), place(&read, "b.rs")];
        let other = extracted("two").replace(
            "prices: &[u64]) -> u64 {\n    let sum",
            "prices: &[u64]) -> u128 {\n    let sum",
        );
        let p = plan(
            &places,
            &[extracted("one"), other],
            "order_total",
            0,
            &[PathBuf::from("/c/src/lib.rs")],
            &read,
        );
        assert_eq!(p.refusal.unwrap().reason, "signatures_differ");

        let read = crate_of(&[("lib.rs", &file("one")), ("bin/t.rs", &file("two"))]);
        let places = [place(&read, "lib.rs"), place(&read, "bin/t.rs")];
        let roots = [
            PathBuf::from("/c/src/lib.rs"),
            PathBuf::from("/c/src/bin/t.rs"),
        ];
        let p = plan(
            &places,
            &[extracted("one"), extracted("two")],
            "order_total",
            0,
            &roots,
            &read,
        );
        assert!(p.refusal.unwrap().detail.contains("another crate"));
    }
}
