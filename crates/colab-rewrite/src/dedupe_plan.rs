//! Planning a duplicate set's extract within one file (phase R1 of
//! Atrium's duplicate refactoring spec), from a language server's own
//! extract at every place.
//!
//! The server knows the types, borrows and returns; colab doesn't. So the
//! caller asks the server to extract each copy on its own (rust-analyzer's
//! "Extract into function"), and gives this module each resulting text.
//! The plan:
//!
//! 1. finds, in each text, the one function the extract added (a name the
//!    file didn't have);
//! 2. finds each copy's call: what differs from the file once that
//!    function is taken out, which must lie within the copy's lines;
//! 3. requires every copy's function to be the same text, once named as
//!    asked: if the server gave them different signatures, they aren't one
//!    function;
//! 4. builds one set of edits against the file as it was: each copy
//!    becomes its own call (its own borrows and arguments), and the
//!    function is added once, after the first copy's enclosing function,
//!    where the server put it;
//! 5. parses the result and refuses one with a syntax error.

use std::collections::HashSet;
use std::ops::Range;

use colab_core::{DuplicateEdit, DuplicatePlace, DuplicatePlan};
use colab_syntax::{Node, SourceParser};

use crate::dedupe::FlowKinds;

/// The names of the functions `source` declares.
pub fn function_names(
    parser: &'static dyn SourceParser,
    flow: &FlowKinds,
    source: &str,
) -> HashSet<String> {
    let tree = crate::syntax::parse_cached(parser, source);
    tree.root()
        .descendants()
        .filter(|n| flow.functions.contains(&n.kind_name()))
        .filter_map(|n| n.child_by_field("name").map(|m| m.text().to_string()))
        .collect()
}

/// `text` with every whole-word `from` replaced by `to`.
pub fn rename(text: &str, from: &str, to: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + from.len()..].chars().next();
        out.push_str(&rest[..at]);
        if before.is_some_and(word) || after.is_some_and(word) {
            out.push_str(from);
        } else {
            out.push_str(to);
        }
        rest = &rest[at + from.len()..];
    }
    out.push_str(rest);
    out
}

/// `text` with the standard library's module paths dropped
/// (`std::collections::HashSet` → `HashSet`): the language server writes
/// a type as each file spells it, so copies in files importing it
/// differently give the same function spelled two ways. Only for
/// comparing; a confusion it allowed (another crate's `HashSet`) would
/// not compile, which the checks after Apply, or Verify, report.
pub fn without_std_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'scan: while !rest.is_empty() {
        for root in ["std::", "core::", "alloc::"] {
            let boundary = out
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == ':'));
            if boundary && rest.starts_with(root) {
                rest = &rest[root.len()..];
                // Module segments: lowercase names followed by `::`.
                while let Some(end) = rest.find("::") {
                    let seg = &rest[..end];
                    if !seg.is_empty()
                        && seg
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                    {
                        rest = &rest[end + 2..];
                    } else {
                        break;
                    }
                }
                continue 'scan;
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// A Rust function's signature with borrowed `Vec`s and `String`s as
/// slices (`&Vec<T>` → `&[T]`, `&String` → `&str`), as clippy's `ptr_arg`
/// asks: rust-analyzer's extract writes the variable's own type. Callers
/// passing `&v` coerce unchanged. Left as it is when the body asks for a
/// capacity, the one thing a slice can't answer.
pub fn slices_for_borrowed_owners(function: &str) -> String {
    let Some(open) = function.find('{') else {
        return function.to_string();
    };
    if function[open..].contains(".capacity()") {
        return function.to_string();
    }
    let (signature, body) = function.split_at(open);
    let mut out = String::with_capacity(signature.len());
    let mut rest = signature;
    while let Some(at) = rest.find("&Vec<") {
        out.push_str(&rest[..at]);
        let inner_start = at + "&Vec<".len();
        // The matching `>`.
        let mut depth = 1;
        let mut end = None;
        for (i, c) in rest[inner_start..].char_indices() {
            match c {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(inner_start + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            out.push_str(&rest[at..]);
            rest = "";
            break;
        };
        out.push_str("&[");
        out.push_str(&rest[inner_start..end]);
        out.push(']');
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut done = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(at) = rest.find("&String") {
        let after = rest[at + "&String".len()..].chars().next();
        done.push_str(&rest[..at]);
        done.push_str(if after.is_some_and(word) {
            "&String"
        } else {
            "&str"
        });
        rest = &rest[at + "&String".len()..];
    }
    done.push_str(rest);
    done + body
}

/// Where two extracted functions first differ, for a refusal: the line in
/// each, trimmed.
pub fn first_difference(a: &str, b: &str) -> String {
    let mut lines = a.lines().zip(b.lines());
    match lines.find(|(x, y)| x != y) {
        Some((x, y)) => format!("`{}` against `{}`", x.trim(), y.trim()),
        None => "one is longer than the other".into(),
    }
}

/// Bytes of lines `start..=end` (1-based), whole lines.
pub fn line_span(source: &str, start: u32, end: u32) -> Range<usize> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let at = |line: u32| starts.get(line as usize).copied().unwrap_or(source.len());
    at(start.saturating_sub(1))..at(end)
}

/// The function an extract added to `text`: its range and generated name.
pub fn added_function<'t>(
    flow: &FlowKinds,
    root: Node<'t>,
    before: &HashSet<String>,
) -> Result<(Range<usize>, &'t str), String> {
    let added: Vec<(Range<usize>, &str)> = root
        .descendants()
        .filter(|n| flow.functions.contains(&n.kind_name()))
        .filter_map(|n| {
            let name = n.child_by_field("name")?.text();
            (!before.contains(name)).then(|| (n.range(), name))
        })
        .collect();
    match added.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err("added no function".into()),
        many => Err(format!("added {} functions", many.len())),
    }
}

/// The plan for extracting the set (see the module's comment).
pub fn plan(
    parser: &'static dyn SourceParser,
    flow: &FlowKinds,
    places: &[DuplicatePlace],
    extracted: &[String],
    name: &str,
) -> DuplicatePlan {
    if places.len() < 2 || extracted.len() != places.len() {
        return DuplicatePlan::refused(
            "extract_failed",
            "a plan needs the language server's extract at every copy".into(),
        );
    }
    let source = &places[0].source;
    if places
        .iter()
        .any(|p| p.path != places[0].path || p.source != *source)
    {
        return DuplicatePlan::refused("multi_file", "the copies are in more than one file".into());
    }
    let before = function_names(parser, flow, source);
    if before.contains(name) {
        return DuplicatePlan::refused(
            "extract_failed",
            format!("the file already has a function called `{name}`"),
        );
    }
    let mut functions: Vec<String> = Vec::new();
    let mut calls: Vec<(Range<usize>, String)> = Vec::new();
    let mut shown: Vec<String> = Vec::new();
    for (k, (place, text)) in places.iter().zip(extracted).enumerate() {
        let tree = crate::syntax::parse_cached(parser, text);
        let (range, generated) = match added_function(flow, tree.root(), &before) {
            Ok(found) => found,
            Err(why) => {
                return DuplicatePlan::refused(
                    "extract_failed",
                    format!("at copy {}, the language server's extract {why}", k + 1),
                );
            }
        };
        // The text without the added function, and the blank lines the
        // server put before it.
        let start = text[..range.start].trim_end().len();
        let without = format!("{}{}", &text[..start], &text[range.end..]);
        // The copy's call: what differs from the file.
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
            return DuplicatePlan::refused(
                "extract_failed",
                format!(
                    "at copy {}, the language server's extract changed more than the copy",
                    k + 1
                ),
            );
        }
        let call = &without[prefix..without.len() - suffix];
        // The call as shown: its whole lines (the edit itself stays as
        // small as the difference).
        let from = without[..prefix].rfind('\n').map_or(0, |i| i + 1);
        let end = without.len() - suffix;
        let to = without[end..].find('\n').map_or(without.len(), |i| end + i);
        shown.push(rename(&without[from..to], generated, name));
        functions.push(rename(&text[range], generated, name));
        calls.push((changed, rename(call, generated, name)));
    }
    if let Some(k) = functions
        .iter()
        .position(|f| without_std_paths(f) != without_std_paths(&functions[0]))
    {
        return DuplicatePlan::refused(
            "signatures_differ",
            format!(
                "the function extracted at copy 1 and at copy {} differ: {}",
                k + 1,
                first_difference(&functions[0], &functions[k])
            ),
        );
    }

    // The function goes after the first copy's enclosing function, as the
    // server put it, indented as that function is.
    let tree = crate::syntax::parse_cached(parser, source);
    let mut enclosing = tree.root().covering(calls[0].0.clone());
    while let Some(n) = enclosing {
        if flow.functions.contains(&n.kind_name()) {
            break;
        }
        enclosing = n.parent();
    }
    let Some(enclosing) = enclosing else {
        return DuplicatePlan::refused(
            "extract_failed",
            "the first copy isn't inside a function".into(),
        );
    };
    let line_start = source[..enclosing.start()].rfind('\n').map_or(0, |i| i + 1);
    let indent: String = source[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    // Rust: borrowed `Vec`s and `String`s taken as slices (clippy's
    // `ptr_arg`), as rust-analyzer's extract doesn't.
    if std::ptr::eq(flow, &crate::dedupe::RUST_FLOW) {
        functions[0] = slices_for_borrowed_owners(&functions[0]);
    }
    let insert = DuplicateEdit {
        range: enclosing.end()..enclosing.end(),
        text: format!("\n\n{indent}{}", functions[0]),
    };

    let mut edits: Vec<DuplicateEdit> = calls
        .iter()
        .map(|(range, text)| DuplicateEdit {
            range: range.clone(),
            text: text.clone(),
        })
        .collect();
    edits.push(insert);
    edits.sort_by_key(|e| (e.range.start, e.range.end));
    if edits.windows(2).any(|w| w[0].range.end > w[1].range.start) {
        return DuplicatePlan::refused("overlap", "the copies' edits overlap".into());
    }
    let mut result = String::with_capacity(source.len());
    let mut at = 0;
    for e in &edits {
        result.push_str(&source[at..e.range.start]);
        result.push_str(&e.text);
        at = e.range.end;
    }
    result.push_str(&source[at..]);
    let parsed = crate::syntax::parse_cached(parser, &result);
    if parsed
        .root()
        .descendants()
        .any(|n| n.is_error() || n.is_missing())
    {
        return DuplicatePlan::refused(
            "not_syntactic",
            "the planned file has a syntax error".into(),
        );
    }
    DuplicatePlan {
        edits,
        function: functions.swap_remove(0),
        calls: shown,
        result,
        refusal: None,
        files: Vec::new(),
        resolve: Vec::new(),
        scopes: Vec::new(),
    }
}

/// The leading whitespace of the line `at` is on.
fn indent_at(source: &str, at: usize) -> String {
    let line_start = source[..at].rfind('\n').map_or(0, |i| i + 1);
    source[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// Rust's forward (`FlowKinds::forward`): the copy's body becomes a call
/// to the kept function with the copy's own parameters: `self.kept(a, b)`
/// for a method taking `self`, `Self::kept(a)` for an associated function,
/// `kept(a)` for a free one; `.await` when async, inside `unsafe { }` when
/// unsafe. A parameter that's a pattern (`(b, c): (u8, u8)`) can't be
/// passed on by name, so it refuses.
pub fn rust_forward(
    function: Node<'_>,
    kept: &str,
    source: &str,
) -> Result<(Range<usize>, String), String> {
    let body = function
        .child_by_field("body")
        .ok_or("the function has no body")?;
    let mut receiver = None;
    let mut args: Vec<&str> = Vec::new();
    if let Some(params) = function.child_by_field("parameters") {
        for p in params.named_children() {
            match p.kind_name() {
                "self_param" => receiver = Some("self."),
                "param" => {
                    let pattern = p
                        .child_by_field("pattern")
                        .ok_or("a parameter has no name")?;
                    let name = (pattern.kind_name() == "ident_pat")
                        .then(|| pattern.child_by_field("name"))
                        .flatten()
                        .ok_or_else(|| {
                            format!(
                                "the parameter `{}` is a pattern, not a name",
                                pattern.text()
                            )
                        })?;
                    args.push(name.text());
                }
                _ => {}
            }
        }
    }
    let in_impl = function
        .parent()
        .is_some_and(|p| p.kind_name() == "assoc_item_list");
    let callee = match (receiver, in_impl) {
        (Some(r), _) => format!("{r}{kept}"),
        (None, true) => format!("Self::{kept}"),
        (None, false) => kept.to_string(),
    };
    let has = |kind: &str| function.children().any(|c| c.kind_name() == kind);
    let mut call = format!("{callee}({})", args.join(", "));
    if has("async_kw") {
        call += ".await";
    }
    if has("unsafe_kw") {
        call = format!("unsafe {{ {call} }}");
    }
    let indent = indent_at(source, function.start());
    Ok((body.range(), format!("{{\n{indent}    {call}\n{indent}}}")))
}

/// The function each place holds: exactly one, whole, within its lines.
fn place_functions<'t>(
    flow: &FlowKinds,
    root: Node<'t>,
    source: &str,
    places: &[DuplicatePlace],
) -> Result<Vec<Node<'t>>, String> {
    places
        .iter()
        .enumerate()
        .map(|(k, place)| {
            let lines = line_span(source, place.start_line, place.end_line);
            let found: Vec<Node<'t>> = root
                .descendants()
                .filter(|n| flow.functions.contains(&n.kind_name()))
                .filter(|n| lines.start <= n.start() && n.end() <= lines.end)
                .filter(|n| {
                    // Not a function nested in another inside the copy.
                    !n.parent().is_some_and(|p| {
                        let mut up = Some(p);
                        while let Some(a) = up {
                            if flow.functions.contains(&a.kind_name()) && lines.start <= a.start() {
                                return true;
                            }
                            up = a.parent();
                        }
                        false
                    })
                })
                .collect();
            match found.as_slice() {
                [one] => Ok(*one),
                [] => Err(format!("copy {} holds no whole function", k + 1)),
                _ => Err(format!(
                    "copy {} holds {} functions: merge one at a time",
                    k + 1,
                    found.len()
                )),
            }
        })
        .collect()
}

/// Applies non-overlapping `edits` (sorted here) to `source`.
fn apply_edits(source: &str, edits: &mut [DuplicateEdit]) -> Option<String> {
    edits.sort_by_key(|e| (e.range.start, e.range.end));
    if edits.windows(2).any(|w| w[0].range.end > w[1].range.start) {
        return None;
    }
    let mut out = String::with_capacity(source.len());
    let mut at = 0;
    for e in edits.iter() {
        out.push_str(&source[at..e.range.start]);
        out.push_str(&e.text);
        at = e.range.end;
    }
    out.push_str(&source[at..]);
    Some(out)
}

/// The plan for merging whole functions identical but for their names
/// (phase R1, within one file) by forwarding: the function at place `keep`
/// stays as it is, and every other copy's body becomes a call to it, with
/// that copy's own parameters. No caller changes, and public functions
/// keep their names. Each place must hold exactly one function.
pub fn plan_forward(
    parser: &'static dyn SourceParser,
    flow: &FlowKinds,
    places: &[DuplicatePlace],
    keep: usize,
) -> DuplicatePlan {
    let Some(forward) = flow.forward else {
        return DuplicatePlan::refused(
            "extract_failed",
            "merging by forwarding isn't written for this language yet".into(),
        );
    };
    if places.len() < 2 || keep >= places.len() {
        return DuplicatePlan::refused("extract_failed", "a merge needs two or more copies".into());
    }
    let source = &places[0].source;
    if places
        .iter()
        .any(|p| p.path != places[0].path || p.source != *source)
    {
        return DuplicatePlan::refused("multi_file", "the copies are in more than one file".into());
    }
    let tree = crate::syntax::parse_cached(parser, source);
    let functions = match place_functions(flow, tree.root(), source, places) {
        Ok(f) => f,
        Err(why) => return DuplicatePlan::refused("extract_failed", why),
    };
    fn name<'t>(f: Node<'t>) -> &'t str {
        f.child_by_field("name").map_or("", |n| n.text())
    }
    let kept = name(functions[keep]);
    // Same-named methods of two types (`impl A { fn total }`, `impl B {
    // fn total }`) or functions in two modules: a forward written as
    // `self.total()` or `total()` would call the copy itself, for ever.
    // Forwarding needs the copies side by side in one scope.
    let scope = |f: Node<'_>| f.parent().map(|p| p.id());
    if functions
        .iter()
        .any(|f| scope(*f) != scope(functions[keep]))
    {
        return DuplicatePlan::refused(
            "extract_failed",
            "the copies are in different types or modules: a forward would call itself".into(),
        );
    }
    // Identical but for the name, checked here again on the text.
    let shape = |f: Node<'_>| rename(f.text(), name(f), "\u{0}");
    if let Some(k) = functions
        .iter()
        .position(|f| shape(*f) != shape(functions[keep]))
    {
        return DuplicatePlan::refused(
            "signatures_differ",
            format!(
                "copy {} differs from copy {} in more than its name",
                k + 1,
                keep + 1
            ),
        );
    }
    let mut edits = Vec::new();
    let mut calls = Vec::new();
    for (k, f) in functions.iter().enumerate() {
        if k == keep {
            continue;
        }
        match forward(*f, kept, source) {
            Ok((range, body)) => {
                calls.push(format!("{}{}", &source[f.start()..range.start], body));
                edits.push(DuplicateEdit { range, text: body });
            }
            Err(why) => {
                return DuplicatePlan::refused("extract_failed", format!("copy {}: {why}", k + 1));
            }
        }
    }
    let Some(result) = apply_edits(source, &mut edits) else {
        return DuplicatePlan::refused("overlap", "the copies' edits overlap".into());
    };
    if crate::syntax::parse_cached(parser, &result)
        .root()
        .descendants()
        .any(|n| n.is_error() || n.is_missing())
    {
        return DuplicatePlan::refused(
            "not_syntactic",
            "the planned file has a syntax error".into(),
        );
    }
    DuplicatePlan {
        edits,
        function: functions[keep].text().to_string(),
        calls,
        result,
        refusal: None,
        files: Vec::new(),
        resolve: Vec::new(),
        scopes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedupe::RUST_FLOW;

    #[test]
    fn the_standard_librarys_module_paths_are_dropped_only_for_comparing() {
        assert_eq!(
            without_std_paths(
                "fn f(ids: std::collections::HashSet<String>, r: core::ops::Range<usize>)"
            ),
            "fn f(ids: HashSet<String>, r: Range<usize>)"
        );
        // Not part of another path, and not a crate of that name's items.
        assert_eq!(
            without_std_paths("mystd::x::Y, a::std::Z"),
            "mystd::x::Y, a::std::Z"
        );
        assert_eq!(without_std_paths("std::io::Error::new"), "Error::new");
    }

    #[test]
    fn borrowed_vecs_and_strings_in_a_signature_become_slices() {
        let f = "fn f(nodes: &Vec<Vec<u8>>, name: &String, s: &StringBuf) -> Vec<u8> {\n    let v: &Vec<u8> = &nodes[0];\n    v.clone()\n}";
        assert_eq!(
            slices_for_borrowed_owners(f),
            "fn f(nodes: &[Vec<u8>], name: &str, s: &StringBuf) -> Vec<u8> {\n    let v: &Vec<u8> = &nodes[0];\n    v.clone()\n}"
        );
        // A capacity needs the Vec.
        let cap = "fn f(v: &Vec<u8>) -> usize {\n    v.capacity()\n}";
        assert_eq!(slices_for_borrowed_owners(cap), cap);
    }

    const SOURCE: &str = "pub fn a(items: &[Item], rate: u64) {
    let total: u64 = items.iter().map(|i| i.price).sum();
    let tax = total * rate / 100;
    send(total + tax);
}

pub fn b(items: &[Item], rate: u64) {
    let total: u64 = items.iter().map(|i| i.price).sum();
    let tax = total * rate / 100;
    send(total + tax);
}
";

    const FUNCTION: &str = "fn fun_name(items: &[Item], rate: u64) {
    let total: u64 = items.iter().map(|i| i.price).sum();
    let tax = total * rate / 100;
    send(total + tax);
}";

    /// What rust-analyzer's "Extract into function" makes of the copy in
    /// function `which`: the call in place, the function after the
    /// enclosing one.
    fn extracted(which: &str, function: &str) -> String {
        let (a, b) = SOURCE.split_once("\n\npub fn b").unwrap();
        let b = format!("pub fn b{b}");
        let call = "    fun_name(items, rate);\n";
        let body = |f: &str| {
            let open = f.find("{\n").unwrap() + 2;
            let close = f.rfind('}').unwrap();
            format!("{}{call}{}", &f[..open], &f[close..])
        };
        if which == "a" {
            format!("{}\n\n{function}\n\n{b}", body(a).trim_end())
        } else {
            format!("{a}\n\n{}\n\n{function}\n", body(&b).trim_end())
        }
    }

    fn places() -> Vec<DuplicatePlace> {
        [(2, 4), (8, 10)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: SOURCE.into(),
                start_line,
                end_line,
            })
            .collect()
    }

    fn plan_rust(extracted: &[String], name: &str) -> DuplicatePlan {
        plan(
            &colab_parse_rust::PARSER,
            &RUST_FLOW,
            &places(),
            extracted,
            name,
        )
    }

    #[test]
    fn each_copy_becomes_its_call_and_the_function_is_added_once() {
        let p = plan_rust(
            &[extracted("a", FUNCTION), extracted("b", FUNCTION)],
            "order_total",
        );
        assert!(p.refusal.is_none(), "{p:#?}");
        assert_eq!(p.calls, ["    order_total(items, rate);"; 2]);
        assert!(
            p.function
                .starts_with("fn order_total(items: &[Item], rate: u64) {")
        );
        let expected = "pub fn a(items: &[Item], rate: u64) {
    order_total(items, rate);
}

fn order_total(items: &[Item], rate: u64) {
    let total: u64 = items.iter().map(|i| i.price).sum();
    let tax = total * rate / 100;
    send(total + tax);
}

pub fn b(items: &[Item], rate: u64) {
    order_total(items, rate);
}
";
        assert_eq!(p.result, expected);
        assert_eq!(p.edits.len(), 3);
    }

    #[test]
    fn different_signatures_are_refused() {
        let other = FUNCTION.replace("rate: u64", "rate: u32");
        let p = plan_rust(
            &[extracted("a", FUNCTION), extracted("b", &other)],
            "order_total",
        );
        assert_eq!(p.refusal.unwrap().reason, "signatures_differ");
    }

    #[test]
    fn an_extract_that_added_no_function_or_a_taken_name_is_refused() {
        let p = plan_rust(
            &[SOURCE.to_string(), extracted("b", FUNCTION)],
            "order_total",
        );
        let r = p.refusal.unwrap();
        assert_eq!(r.reason, "extract_failed");
        assert!(r.detail.contains("copy 1"), "{}", r.detail);
        let p = plan_rust(&[extracted("a", FUNCTION), extracted("b", FUNCTION)], "a");
        assert_eq!(p.refusal.unwrap().reason, "extract_failed");
    }

    #[test]
    fn copies_in_two_files_are_for_a_later_step() {
        let mut ps = places();
        ps[1].path = "src/other.rs".into();
        let p = plan(
            &colab_parse_rust::PARSER,
            &RUST_FLOW,
            &ps,
            &[extracted("a", FUNCTION), extracted("b", FUNCTION)],
            "order_total",
        );
        assert_eq!(p.refusal.unwrap().reason, "multi_file");
    }

    /// rust-analyzer's real extract at each copy (`fixtures/dedupe/`).
    #[test]
    fn rust_analyzers_own_extracts_make_one_function_and_two_calls() {
        let source = include_str!("../fixtures/dedupe/source.rs.txt");
        let extracted = [
            include_str!("../fixtures/dedupe/extract-a.rs.txt").to_string(),
            include_str!("../fixtures/dedupe/extract-b.rs.txt").to_string(),
        ];
        let places: Vec<DuplicatePlace> = [(8, 13), (17, 22)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.into(),
                start_line,
                end_line,
            })
            .collect();
        let p = plan(
            &colab_parse_rust::PARSER,
            &RUST_FLOW,
            &places,
            &extracted,
            "order_total",
        );
        assert!(p.refusal.is_none(), "{p:#?}");
        assert_eq!(p.calls, ["    order_total(items, rate);"; 2]);
        // The function once, after `a`; both bodies are calls.
        assert_eq!(p.result.matches("fn order_total(").count(), 1);
        assert_eq!(p.result.matches("order_total(items, rate);").count(), 2);
        // The copied statements once, in the function.
        assert_eq!(p.result.matches("let tax").count(), 1);
        let a = p.result.find("pub fn a(").unwrap();
        let f = p.result.find("fn order_total(").unwrap();
        let b = p.result.find("pub fn b(").unwrap();
        assert!(a < f && f < b, "{}", p.result);
    }

    /// Two functions `first` and `second` in one file, each a place.
    fn merge(first: &str, second: &str, prelude: &str, close: &str) -> DuplicatePlan {
        let source = format!("{prelude}{first}\n\n{second}\n{close}");
        let at = |f: &str| {
            let start = source.find(f).unwrap();
            let line = |b: usize| u32::try_from(source[..b].matches('\n').count()).unwrap_or(0) + 1;
            (line(start), line(start + f.len()))
        };
        let places: Vec<DuplicatePlace> = [at(first), at(second)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        plan_forward(&colab_parse_rust::PARSER, &RUST_FLOW, &places, 0)
    }

    #[test]
    fn a_free_functions_copy_forwards_to_the_kept_one() {
        let f = |n: &str| {
            format!(
                "pub fn {n}(text: &str, mut limit: usize) -> usize {{\n    let parts = text.split(',');\n    limit -= 1;\n    parts.count().min(limit)\n}}"
            )
        };
        let p = merge(&f("one"), &f("two"), "", "");
        assert!(p.refusal.is_none(), "{p:#?}");
        assert!(
            p.result.contains(
                "pub fn two(text: &str, mut limit: usize) -> usize {\n    one(text, limit)\n}"
            ),
            "{}",
            p.result
        );
        // The kept one is untouched.
        assert!(p.result.starts_with(&f("one")));
    }

    #[test]
    fn a_method_forwards_through_self_and_an_async_one_awaits() {
        let m = |n: &str| {
            format!(
                "    pub fn {n}(&self, k: u8) -> u8 {{\n        let a = self.base;\n        a + k\n    }}"
            )
        };
        let p = merge(&m("one"), &m("two"), "impl T {\n", "}\n");
        assert!(p.refusal.is_none(), "{p:#?}");
        assert!(
            p.result
                .contains("    pub fn two(&self, k: u8) -> u8 {\n        self.one(k)\n    }"),
            "{}",
            p.result
        );

        let a = |n: &str| {
            format!(
                "    async fn {n}(k: u8) -> u8 {{\n        let a = k * 2;\n        a + k\n    }}"
            )
        };
        let p = merge(&a("one"), &a("two"), "impl T {\n", "}\n");
        assert!(
            p.result.contains("        Self::one(k).await\n"),
            "{}",
            p.result
        );
    }

    #[test]
    fn same_named_methods_of_two_types_never_forward_to_themselves() {
        let m =
            "    fn total(&self, k: u8) -> u8 {\n        let a = self.base;\n        a + k\n    }";
        let source = format!("impl A {{\n{m}\n}}\n\nimpl B {{\n{m}\n}}\n");
        let places: Vec<DuplicatePlace> = [(2, 5), (9, 12)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        let p = plan_forward(&colab_parse_rust::PARSER, &RUST_FLOW, &places, 0);
        let r = p
            .refusal
            .unwrap_or_else(|| panic!("forwarded to itself:\n{}", p.result));
        assert!(r.detail.contains("call itself"), "{}", r.detail);
    }

    #[test]
    fn a_pattern_parameter_or_different_bodies_refuse() {
        let f = |n: &str, op: &str| {
            format!("fn {n}((a, b): (u8, u8)) -> u8 {{\n    let s = a {op} b;\n    s\n}}")
        };
        let p = merge(&f("one", "+"), &f("two", "+"), "", "");
        assert!(p.refusal.unwrap().detail.contains("pattern"));
        let g = |n: &str, op: &str| {
            format!("fn {n}(a: u8, b: u8) -> u8 {{\n    let s = a {op} b;\n    s\n}}")
        };
        let p = merge(&g("one", "+"), &g("two", "-"), "", "");
        assert_eq!(p.refusal.unwrap().reason, "signatures_differ");
    }

    #[test]
    fn whole_words_only_are_renamed() {
        assert_eq!(
            rename("fun_name(x); fun_name2(); my_fun_name", "fun_name", "go"),
            "go(x); fun_name2(); my_fun_name"
        );
    }
}
