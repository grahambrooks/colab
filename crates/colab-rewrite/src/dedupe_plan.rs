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
fn function_names(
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
fn rename(text: &str, from: &str, to: &str) -> String {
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

/// Bytes of lines `start..=end` (1-based), whole lines.
fn line_span(source: &str, start: u32, end: u32) -> Range<usize> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let at = |line: u32| starts.get(line as usize).copied().unwrap_or(source.len());
    at(start.saturating_sub(1))..at(end)
}

/// The function an extract added to `text`: its range and generated name.
fn added_function<'t>(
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
    if let Some(k) = functions.iter().position(|f| *f != functions[0]) {
        return DuplicatePlan::refused(
            "signatures_differ",
            format!(
                "the function extracted at copy 1 and at copy {} differ",
                k + 1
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedupe::RUST_FLOW;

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

    #[test]
    fn whole_words_only_are_renamed() {
        assert_eq!(
            rename("fun_name(x); fun_name2(); my_fun_name", "fun_name", "go"),
            "go(x); fun_name2(); my_fun_name"
        );
    }
}
