//! Duplicate analysis (`colab dedupe`, [`colab_core::duplicates`]): can a
//! set of duplicated code be extracted into one shared function, and if
//! not, why not.
//!
//! On colab's own syntax trees, for each set:
//!
//! 1. each place's lines become a byte range, and the range is **snapped**
//!    inward to the whole statements of one block, or the whole items of
//!    one module, that it holds;
//! 2. the places are **compared strictly**, token by token with only
//!    whitespace and comments skipped: no case folding, nothing dropped;
//! 3. where they differ (**anti-unification** against the first place,
//!    outermost difference kept, lifted to the node a lone token stands
//!    for), a value (a literal, a variable, an expression) becomes a
//!    parameter; anything else (a name, an operator, a type, a statement)
//!    refuses the set, with both texts;
//! 4. the run's **free variables** become parameters too, the locals it
//!    declares and the code after it reads become its return values, and
//!    what a planner without data flow can't move (an early exit, an
//!    outer variable assigned) is listed.
//!
//! Names stay names, as in [`crate::generalize`]: a callee, a field, a
//! type sits in a [`NAME_FIELDS`] field or is a name node, and never
//! becomes a parameter. What is language-specific is one table,
//! [`FlowKinds`], per language, in the parser's own kind names.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use colab_core::{
    DuplicateAnalysis, DuplicateEvidence, DuplicateFinding, DuplicateMark, DuplicateMarkKind,
    DuplicateParameter, DuplicatePlace, DuplicateVerdict,
};
use colab_syntax::{Node, SourceParser, Tree};

use crate::generalize::NAME_FIELDS;

/// The node kinds the analysis needs to know about, for one language, as
/// its parser names them.
#[derive(Debug)]
pub struct FlowKinds {
    /// Nodes whose children are statements: a block's statement list.
    pub statement_containers: &'static [&'static str],
    /// Nodes whose children are items: a file, a module or impl body.
    pub item_containers: &'static [&'static str],
    /// Always leave the run: `return`, `?`.
    pub returns: &'static [&'static str],
    /// Leave the run unless a loop inside it holds them.
    pub loop_exits: &'static [&'static str],
    pub loops: &'static [&'static str],
    /// Bodies of their own (closures, nested functions): not looked into
    /// for exits or writes.
    pub nested_bodies: &'static [&'static str],
    /// Kinds that start with a keyword deciding what they are: `return` or
    /// `throw` (an exit), `break` or `continue` (a loop exit). Swift's
    /// `control_transfer_statement`.
    pub keyword_exits: &'static [&'static str],
    /// Assignments: one of these kinds holding an operator token in
    /// `assign_ops` assigns its first `assign_targets` field.
    pub binary: &'static [&'static str],
    pub assign_ops: &'static [&'static str],
    pub assign_targets: &'static [&'static str],
    /// `x++`, `x--`: these kinds write their first named child.
    pub increments: &'static [&'static str],
    /// A `&mut x`: this kind, holding a `mutable_marker` token.
    pub references: &'static [&'static str],
    pub mutable_marker: &'static str,
    /// Fields under which identifiers are declared (`let` patterns,
    /// closure and function parameters): `field`, or `kind.field` when
    /// the field means a declaration only in that kind (Go's
    /// `short_var_declaration.left`, where an assignment's `left` writes).
    pub binding_fields: &'static [&'static str],
    /// A variable read: Rust's path of one segment, or an identifier.
    pub value_paths: &'static [&'static str],
    /// Kinds that are values though they aren't `*_literal` or
    /// `*_expression`: `nil`, `true`, Python's `integer`, TS's `number`.
    pub values: &'static [&'static str],
    /// Nodes that are names (a declaration's, a method's, a field's):
    /// never a parameter.
    pub name_kinds: &'static [&'static str],
    pub identifier: &'static str,
    /// Macro calls: a run may not start or end inside one.
    pub macros: &'static [&'static str],
    /// The token tree inside a macro call: identifiers there are reads,
    /// except one after `.` (a field).
    pub token_trees: &'static [&'static str],
    pub functions: &'static [&'static str],
    /// Types whose methods count as one scope (`impl`, `trait`).
    pub types: &'static [&'static str],
    /// An attribute on an item, and the texts in one that mark tests.
    pub attribute: &'static str,
    pub test_markers: &'static [&'static str],
    /// Whether a file, by its name, holds tests (`_test.go`).
    pub test_file: fn(&str) -> bool,
    /// Merging whole functions by forwarding: for a copy (a function node)
    /// and the kept function's name, the range of its body and the body
    /// that calls the kept one instead, or why it can't. `None`: not
    /// written for this language yet.
    pub forward: Option<Forward>,
}

/// See [`FlowKinds::forward`]: `(function, kept name, source)` to `(body
/// range, new body)`.
pub type Forward = fn(Node<'_>, &str, &str) -> Result<(Range<usize>, String), String>;

/// The assignment operators the C family shares.
const ASSIGN_OPS: &[&str] = &[
    "=", "+=", "-=", "*=", "/=", "%=", "<<=", ">>=", "&=", "|=", "^=", "&^=", "**=", "//=", "@=",
    "??=", "||=", "&&=", ">>>=",
];

/// Rust, on rust-analyzer's parser (colab's own trees for Rust).
pub static RUST_FLOW: FlowKinds = FlowKinds {
    statement_containers: &["stmt_list"],
    item_containers: &["source_file", "item_list", "assoc_item_list"],
    returns: &["return_expr", "try_expr"],
    loop_exits: &["break_expr", "continue_expr"],
    loops: &["loop_expr", "while_expr", "for_expr"],
    nested_bodies: &["closure_expr", "fn"],
    keyword_exits: &[],
    binary: &["bin_expr"],
    assign_ops: ASSIGN_OPS,
    assign_targets: &["left"],
    increments: &[],
    references: &["ref_expr"],
    mutable_marker: "mut_kw",
    binding_fields: &["pattern", "parameters"],
    value_paths: &["path_expr"],
    values: &[],
    name_kinds: &["name", "name_ref"],
    identifier: "ident",
    macros: &["macro_call"],
    token_trees: &["token_tree"],
    functions: &["fn"],
    types: &["impl", "trait"],
    attribute: "attr",
    test_markers: &["cfg(test)", "#[test]", "tokio::test"],
    test_file: |_| false,
    forward: Some(crate::dedupe_plan::rust_forward),
};

/// Go, on colab's Go parser.
pub static GO_FLOW: FlowKinds = FlowKinds {
    statement_containers: &["statement_list"],
    item_containers: &["source_file"],
    returns: &["return_statement"],
    loop_exits: &["break_statement", "continue_statement"],
    loops: &["for_statement"],
    nested_bodies: &["func_literal", "function_declaration", "method_declaration"],
    keyword_exits: &[],
    binary: &["assignment_statement"],
    assign_ops: ASSIGN_OPS,
    assign_targets: &["left"],
    increments: &["inc_statement", "dec_statement"],
    references: &[],
    mutable_marker: "",
    binding_fields: &[
        "short_var_declaration.left",
        "range_clause.left",
        "var_spec.name",
        "const_spec.name",
        "parameters",
        "receiver",
    ],
    value_paths: &["identifier"],
    values: &["nil", "true", "false", "iota"],
    name_kinds: &["field_identifier", "type_identifier", "package_identifier"],
    identifier: "identifier",
    macros: &[],
    token_trees: &[],
    functions: &["function_declaration", "method_declaration"],
    types: &[],
    attribute: "",
    test_markers: &[],
    test_file: |name| name.ends_with("_test.go"),
    forward: None,
};

/// Python, on colab's Python parser. An assignment declares (Python has
/// no separate declaration); `+=` writes.
pub static PYTHON_FLOW: FlowKinds = FlowKinds {
    statement_containers: &["block", "module"],
    item_containers: &[],
    returns: &["return_statement"],
    loop_exits: &["break_statement", "continue_statement"],
    loops: &["for_statement", "while_statement"],
    nested_bodies: &["lambda", "function_definition", "class_definition"],
    keyword_exits: &[],
    binary: &["augmented_assignment"],
    assign_ops: ASSIGN_OPS,
    assign_targets: &["left"],
    increments: &[],
    references: &[],
    mutable_marker: "",
    binding_fields: &["assignment.left", "for_statement.left", "parameters"],
    value_paths: &["identifier"],
    values: &[
        "integer",
        "float",
        "string",
        "true",
        "false",
        "none",
        "concatenated_string",
    ],
    name_kinds: &[],
    identifier: "identifier",
    macros: &[],
    token_trees: &[],
    functions: &["function_definition"],
    types: &["class_definition"],
    attribute: "decorator",
    test_markers: &["pytest"],
    test_file: |name| {
        name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
    },
    forward: None,
};

/// Swift, on colab's Swift parser.
pub static SWIFT_FLOW: FlowKinds = FlowKinds {
    statement_containers: &["statements"],
    item_containers: &["source_file", "class_body"],
    // `try` propagates an error out of the run, as Rust's `?` does.
    returns: &["try_expression"],
    loop_exits: &[],
    loops: &["for_statement", "while_statement", "repeat_while_statement"],
    nested_bodies: &["lambda_literal", "function_declaration"],
    keyword_exits: &["control_transfer_statement"],
    binary: &["assignment"],
    assign_ops: ASSIGN_OPS,
    assign_targets: &["target"],
    increments: &[],
    references: &[],
    mutable_marker: "",
    binding_fields: &[
        "bound_identifier",
        "lambda_parameter.name",
        "parameter.name",
    ],
    value_paths: &["simple_identifier"],
    values: &["nil"],
    name_kinds: &["type_identifier", "user_type"],
    identifier: "simple_identifier",
    macros: &[],
    token_trees: &[],
    functions: &["function_declaration"],
    types: &["class_declaration", "protocol_declaration"],
    attribute: "attribute",
    test_markers: &["@Test", "@Suite"],
    test_file: |name| name.ends_with("Tests.swift") || name.ends_with("Test.swift"),
    forward: None,
};

/// JavaScript and TypeScript (and their JSX), on colab's JS parser.
pub static JS_FLOW: FlowKinds = FlowKinds {
    statement_containers: &["statement_block", "program"],
    item_containers: &["class_body"],
    returns: &["return_statement"],
    loop_exits: &["break_statement", "continue_statement"],
    loops: &[
        "for_statement",
        "for_in_statement",
        "while_statement",
        "do_statement",
    ],
    nested_bodies: &[
        "arrow_function",
        "function_declaration",
        "function_expression",
        "method_definition",
        "generator_function_declaration",
    ],
    keyword_exits: &[],
    binary: &["assignment_expression", "augmented_assignment_expression"],
    assign_ops: ASSIGN_OPS,
    assign_targets: &["left"],
    increments: &["update_expression"],
    references: &[],
    mutable_marker: "",
    binding_fields: &[
        "variable_declarator.name",
        "for_in_statement.left",
        "pattern",
        "parameters",
    ],
    value_paths: &["identifier"],
    values: &[
        "number",
        "string",
        "true",
        "false",
        "null",
        "undefined",
        "this",
        "template_string",
        "regex",
    ],
    name_kinds: &["property_identifier", "type_identifier"],
    identifier: "identifier",
    macros: &[],
    token_trees: &[],
    functions: &["function_declaration", "method_definition"],
    types: &["class_declaration"],
    attribute: "decorator",
    test_markers: &[],
    test_file: |name| name.contains(".test.") || name.contains(".spec."),
    forward: None,
};

/// Text shown as evidence is cut to this many characters.
const EVIDENCE_CHARS: usize = 60;

/// One place, parsed.
struct Parsed<'p> {
    place: &'p DuplicatePlace,
    tree: Rc<Tree>,
    /// Byte offset of each line's start.
    lines: Vec<usize>,
}

impl Parsed<'_> {
    fn line_col(&self, offset: usize) -> (u32, u32) {
        let line = self.lines.partition_point(|&s| s <= offset).max(1) - 1;
        let column = self.place.source[self.lines[line]..offset].chars().count();
        (
            u32::try_from(line).unwrap_or(u32::MAX) + 1,
            u32::try_from(column).unwrap_or(u32::MAX) + 1,
        )
    }

    fn evidence(&self, index: usize, range: Range<usize>) -> DuplicateEvidence {
        let (line, column) = self.line_col(range.start);
        let text: String = self.place.source[range]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let text = if text.chars().count() > EVIDENCE_CHARS {
            text.chars().take(EVIDENCE_CHARS - 1).collect::<String>() + "…"
        } else {
            text
        };
        DuplicateEvidence {
            place: index,
            line,
            column,
            text,
        }
    }

    /// Lines `start..=end` (1-based) as bytes, leading and trailing
    /// whitespace (and a `\r`) left out. `None`: past the end of the file.
    fn range_of_lines(&self, start: u32, end: u32) -> Option<Range<usize>> {
        let (start, end) = (start.max(1) as usize - 1, end.max(start) as usize - 1);
        if end >= self.lines.len() {
            return None;
        }
        let from = self.lines[start];
        let to = self
            .lines
            .get(end + 1)
            .copied()
            .unwrap_or(self.place.source.len());
        let text = &self.place.source[from..to];
        let lead = text.len() - text.trim_start().len();
        let trail = text.len() - text.trim_end().len();
        (from + lead <= to - trail).then(|| from + lead..to - trail)
    }
}

/// A place snapped to whole nodes.
struct Snapped<'t> {
    container: Node<'t>,
    nodes: Vec<Node<'t>>,
    range: Range<usize>,
    statements: bool,
}

fn finding(
    reason: &'static str,
    detail: String,
    evidence: Vec<DuplicateEvidence>,
) -> DuplicateFinding {
    DuplicateFinding {
        reason,
        detail,
        evidence,
    }
}

/// The analysis of one set, on `parser`'s trees (a language's own
/// parser: [`crate::SourceLanguage::analyse_duplicates`]). `places` must
/// hold two or more.
pub fn analyse(
    parser: &'static dyn SourceParser,
    flow: &FlowKinds,
    places: &[DuplicatePlace],
    threshold: u32,
) -> DuplicateAnalysis {
    let parsed: Vec<Parsed<'_>> = places
        .iter()
        .map(|place| {
            let mut lines = vec![0];
            lines.extend(
                place
                    .source
                    .match_indices('\n')
                    .map(|(i, _)| i + 1)
                    .filter(|&i| i < place.source.len()),
            );
            Parsed {
                place,
                tree: crate::syntax::parse_cached(parser, &place.source),
                lines,
            }
        })
        .collect();
    let mut out = DuplicateAnalysis::refused(DuplicateVerdict::Blocked, "", String::new());
    out.refusal = None;
    match analyse_parsed(flow, &parsed, threshold, &mut out) {
        Ok(()) => out.verdict = DuplicateVerdict::Candidate,
        Err((verdict, f)) => {
            out.verdict = verdict;
            out.refusal = Some(f);
        }
    }
    out
}

type Refusal = (DuplicateVerdict, DuplicateFinding);

fn blocked(f: DuplicateFinding) -> Refusal {
    (DuplicateVerdict::Blocked, f)
}

fn analyse_parsed(
    flow: &FlowKinds,
    parsed: &[Parsed<'_>],
    threshold: u32,
    out: &mut DuplicateAnalysis,
) -> Result<(), Refusal> {
    // The file-level scope first, so a set refused before snapping still
    // says whether its copies share a file; snapping narrows it.
    out.scope = if parsed.iter().all(|p| p.place.path == parsed[0].place.path) {
        "same_file"
    } else {
        "multi_file"
    };
    // 1. Snap.
    let mut snapped: Vec<Snapped<'_>> = Vec::new();
    for (i, p) in parsed.iter().enumerate() {
        let Some(range) = p.range_of_lines(p.place.start_line, p.place.end_line) else {
            return Err(blocked(finding(
                "stale",
                format!(
                    "{} has no lines {}–{}",
                    p.place.path.display(),
                    p.place.start_line,
                    p.place.end_line
                ),
                Vec::new(),
            )));
        };
        let s = snap(flow, p, i, range)?;
        let (from, _) = p.line_col(s.range.start);
        let (to, _) = p.line_col(s.range.end.saturating_sub(1).max(s.range.start));
        out.snapped.push((from, to));
        out.anchors
            .push(s.nodes.iter().map(|n| p.line_col(n.start()).0).collect());
        snapped.push(s);
    }
    out.enclosing = snapped
        .iter()
        .map(|s| enclosing(flow, s.nodes[0]))
        .collect();
    out.scope = scope(flow, parsed, &snapped);
    let statements = snapped[0].statements;
    out.shape = Some(if statements { "statements" } else { "items" });

    // Two places in one file sharing lines: a run matched against itself,
    // shifted (a long list of similar lines does that).
    for (i, (p, s)) in parsed.iter().zip(&snapped).enumerate() {
        for (k, (q, t)) in parsed.iter().zip(&snapped).enumerate().skip(i + 1) {
            if p.place.path == q.place.path
                && s.range.start < t.range.end
                && t.range.start < s.range.end
            {
                return Err(blocked(finding(
                    "overlap",
                    format!(
                        "places {} and {} share lines: the run repeats itself, shifted",
                        i + 1,
                        k + 1
                    ),
                    vec![
                        p.evidence(i, s.range.clone()),
                        q.evidence(k, t.range.clone()),
                    ],
                )));
            }
        }
    }

    // Lists of declarations (`mod x;`, `use`, imports) repeat without being
    // code that could be shared.
    if !statements
        && snapped
            .iter()
            .all(|s| s.nodes.iter().all(|n| declaration_only(*n)))
    {
        return Err((
            DuplicateVerdict::NavigateOnly,
            finding(
                "declarations",
                "the copies are lists of declarations (modules, imports), not code".into(),
                vec![parsed[0].evidence(0, snapped[0].range.clone())],
            ),
        ));
    }

    // Too little left once snapped.
    for (i, (p, s)) in parsed.iter().zip(&snapped).enumerate() {
        let lines = u32::try_from(
            p.place.source[s.range.clone()]
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count(),
        )
        .unwrap_or(u32::MAX);
        if lines < threshold {
            return Err(blocked(finding(
                "too_small",
                format!(
                    "trimmed to whole statements, {lines} lines are left (at least {threshold})"
                ),
                vec![p.evidence(i, s.range.clone())],
            )));
        }
    }

    // Tests and code mixed.
    let tests: Vec<bool> = parsed
        .iter()
        .zip(&snapped)
        .map(|(p, s)| in_test(flow, p, s.nodes[0]))
        .collect();
    out.in_tests = tests.iter().all(|&t| t);
    if tests.iter().any(|&t| t) && !out.in_tests {
        return Err((
            DuplicateVerdict::NavigateOnly,
            finding(
                "test_and_production",
                "some places are tests and some aren't".into(),
                Vec::new(),
            ),
        ));
    }

    // The same shape everywhere.
    let first = &snapped[0];
    for (i, s) in snapped.iter().enumerate().skip(1) {
        let same_kinds = s.nodes.len() == first.nodes.len()
            && s.nodes
                .iter()
                .zip(&first.nodes)
                .all(|(a, b)| a.kind_name() == b.kind_name());
        if s.statements != statements || !same_kinds {
            return Err(blocked(finding(
                "not_syntactic",
                format!(
                    "trimmed to whole statements, place 1 holds {} and place {} holds {}",
                    describe(first),
                    i + 1,
                    describe(s)
                ),
                vec![
                    parsed[0].evidence(0, first.range.clone()),
                    parsed[i].evidence(i, s.range.clone()),
                ],
            )));
        }
    }

    // 2–3. Compare and anti-unify against the first place.
    let mut holes: HashSet<usize> = HashSet::new();
    let mut corr: Vec<HashMap<usize, Node<'_>>> = vec![HashMap::new(); parsed.len()];
    for k in 1..parsed.len() {
        for (a, b) in first.nodes.iter().zip(&snapped[k].nodes) {
            walk(*a, *b, &mut holes, &mut corr[k]);
        }
    }
    // Each difference lifted to the node its lone token stands for (an
    // identifier to its variable read, a number to its literal).
    let tops: HashSet<usize> = first.nodes.iter().map(colab_syntax::Node::id).collect();
    let lifted: HashSet<usize> = first
        .nodes
        .iter()
        .flat_map(colab_syntax::Node::descendants)
        .filter(|n| holes.contains(&n.id()))
        .map(|n| lift(n, &tops).id())
        .collect();
    let mut outer: Vec<Node<'_>> = Vec::new();
    for n in first.nodes.iter().flat_map(colab_syntax::Node::descendants) {
        if lifted.contains(&n.id()) && !outer.iter().any(|o| contains(*o, n)) {
            outer.push(n);
        }
    }
    let mut params: Vec<DuplicateParameter> = Vec::new();
    // The first difference that blocks is the refusal; every difference
    // is marked, so the copies can be shown with all of them.
    let mut refusal: Option<DuplicateFinding> = None;
    let mark = |out: &mut DuplicateAnalysis, nodes: &[Node<'_>], kind, label: &str| {
        for (place, n) in nodes.iter().enumerate() {
            out.marks.push(DuplicateMark {
                place,
                range: n.range(),
                kind,
                label: label.to_string(),
            });
        }
    };
    for hole in &outer {
        let mut nodes: Vec<Node<'_>> = vec![*hole];
        nodes.extend((1..parsed.len()).map(|k| corr[k][&hole.id()]));
        // An item's own name, when whole items repeat: the merge keeps one.
        if !statements
            && first
                .nodes
                .iter()
                .any(|item| item.child_by_field("name") == Some(nodes[0]))
        {
            out.item_names = nodes.iter().map(|n| n.text().to_string()).collect();
            continue;
        }
        // Whole declarations are merged by keeping one: a value that
        // differs would be lost.
        let why = if statements {
            blocking(flow, &nodes)
        } else {
            Some("the declarations differ in a value: keeping one would lose the other's".into())
        };
        if let Some(why) = why {
            mark(out, &nodes, DuplicateMarkKind::Blocking, &why);
            if refusal.is_none() {
                let evidence = nodes
                    .iter()
                    .enumerate()
                    .map(|(i, n)| parsed[i].evidence(i, n.range()))
                    .collect();
                refusal = Some(finding("differs", why, evidence));
            }
            continue;
        }
        let values: Vec<String> = nodes.iter().map(|n| n.text().to_string()).collect();
        // The same values in two holes are one parameter, marked twice.
        let name = match params.iter().find(|p| p.values == values) {
            Some(p) => p.name.clone(),
            None => {
                let name = format!("p{}", params.len() + 1);
                params.push(DuplicateParameter {
                    name: name.clone(),
                    values,
                });
                name
            }
        };
        mark(out, &nodes, DuplicateMarkKind::Parameter, &name);
    }
    if let Some(f) = refusal {
        return Err(blocked(f));
    }

    // 4. Free variables, outputs, what the fallback can't move.
    if statements {
        // Only names the enclosing function declares (parameters, earlier
        // locals) are its variables; a package, module or file-level name
        // is reachable from the shared function too.
        let locals = function_locals(flow, first);
        for read in free_reads(flow, &first.nodes, &outer, &locals) {
            let name = free_name(flow, read, &locals)
                .unwrap_or_default()
                .to_string();
            if !locals.contains(&name) {
                continue;
            }
            // The same read in every place, through the comparison's map.
            let mut nodes = vec![read];
            nodes.extend((1..parsed.len()).filter_map(|k| corr[k].get(&read.id()).copied()));
            if nodes.len() == parsed.len() {
                mark(out, &nodes, DuplicateMarkKind::Free, &name);
            }
            if !params.iter().any(|p| p.name == name) {
                params.push(DuplicateParameter {
                    values: vec![name.clone(); parsed.len()],
                    name,
                });
            }
        }
        out.returns = outputs(flow, first);
        if out.returns.len() > 1 {
            out.fallback_blockers.push(finding(
                "too_many_outputs",
                format!("the run declares {} used after it", out.returns.join(", ")),
                Vec::new(),
            ));
        }
        for (i, (p, s)) in parsed.iter().zip(&snapped).enumerate() {
            let own = declared(flow, &s.nodes);
            for f in flow_findings(flow, p, i, s, &own) {
                if !out.fallback_blockers.iter().any(|b| b.reason == f.reason) {
                    out.fallback_blockers.push(f);
                }
            }
        }
    }
    out.parameters = params;
    Ok(())
}

/// Snap `range` inward to the whole children of the nearest container.
/// Detectors in Simian's manner skip lines holding only closing brackets,
/// so a whole function's run ends before its `}`, and they report code,
/// not the doc comments and attributes a parser counts as part of the
/// item. If the run snaps to nothing as given, it's tried again through
/// the closing brackets and blank lines after it, and from the start of
/// the declaration it begins in, if only comments and attributes come
/// before the run there.
fn snap<'t>(
    flow: &FlowKinds,
    p: &'t Parsed<'_>,
    index: usize,
    range: Range<usize>,
) -> Result<Snapped<'t>, Refusal> {
    let first = snap_once(flow, p, index, range.clone());
    if first.is_ok() {
        return first;
    }
    let text = p.tree.text().as_bytes();
    let mut end = range.end;
    while end < text.len() && (text[end].is_ascii_whitespace() || b"})];,".contains(&text[end])) {
        end += 1;
    }
    // Up to the last bracket: a node covering the run ends there.
    while end > range.end && text[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let mut start = range.start;
    let declaration = p.tree.root().covering(start..end).filter(|n| {
        let kind = n.kind_name();
        flow.functions.contains(&kind) || flow.types.contains(&kind)
    });
    if let Some(d) = declaration {
        let preamble = |c: &Node<'_>| {
            c.is_extra()
                || c.is_trivia()
                || c.kind_name() == "doc_comment"
                || c.kind_name() == flow.attribute
        };
        let code = d
            .children()
            .find(|c| !preamble(c))
            .map_or(d.start(), |c| c.start());
        if d.start() < start
            && code >= start
            && text[d.start()..start]
                .iter()
                .any(|b| !b.is_ascii_whitespace())
        {
            start = d.start();
        }
    }
    let widened = if (start, end) == (range.start, range.end) {
        first
    } else {
        snap_once(flow, p, index, start..end).or(first)
    };
    // Still nothing: the run spans parts of declarations or statements
    // (a function's signature and the start of its body; the end of one
    // function and the start of the next). Snap the part holding the
    // most code. Measured over Graham's portfolio (2026-12-07): 23 more
    // candidates, each keeping most of its run.
    if widened.is_err()
        && let Some(s) = descend(flow, p, index, range, 0)
    {
        return Ok(s);
    }
    widened
}

/// The run clipped to each child of the node covering it, the largest
/// overlap first, snapped there, or deeper (a few levels at most).
fn descend<'t>(
    flow: &FlowKinds,
    p: &'t Parsed<'_>,
    index: usize,
    range: Range<usize>,
    depth: usize,
) -> Option<Snapped<'t>> {
    if depth > 6 {
        return None;
    }
    let node = p.tree.root().covering(range.clone())?;
    let mut parts: Vec<Range<usize>> = node
        .named_children()
        .filter(|c| !c.is_extra() && !c.is_trivia())
        .map(|c| c.start().max(range.start)..c.end().min(range.end))
        .filter(|r| r.start < r.end && *r != range)
        .collect();
    parts.sort_by_key(|r| std::cmp::Reverse(r.end - r.start));
    for r in parts {
        if let Ok(s) = snap_once(flow, p, index, r.clone()) {
            return Some(s);
        }
        if let Some(s) = descend(flow, p, index, r, depth + 1) {
            return Some(s);
        }
    }
    None
}

fn snap_once<'t>(
    flow: &FlowKinds,
    p: &'t Parsed<'_>,
    index: usize,
    range: Range<usize>,
) -> Result<Snapped<'t>, Refusal> {
    let root = p.tree.root();
    let Some(mut node) = root.covering(range.clone()) else {
        return Err(blocked(finding(
            "stale",
            "the lines lie outside the file".into(),
            Vec::new(),
        )));
    };
    let holds = |n: Node<'_>| range.start <= n.start() && n.end() <= range.end;
    loop {
        let kind = node.kind_name();
        if flow.macros.contains(&kind) && !holds(node) {
            return Err(blocked(finding(
                "macro_boundary",
                "the run starts or ends inside a macro call".into(),
                vec![p.evidence(index, node.range())],
            )));
        }
        if flow.statement_containers.contains(&kind) || flow.item_containers.contains(&kind) {
            break;
        }
        match node.parent() {
            Some(parent) => node = parent,
            None => break,
        }
    }
    let nodes: Vec<Node<'t>> = node
        .named_children()
        .filter(|c| !c.is_extra() && !c.is_trivia() && holds(*c))
        .collect();
    let (Some(first), Some(last)) = (nodes.first(), nodes.last()) else {
        // Most often the run lies inside one statement: part of a method
        // chain, a struct literal, a match.
        let inside = node
            .named_children()
            .find(|c| c.start() <= range.start && range.end <= c.end());
        let detail = match inside {
            Some(stmt) => format!(
                "the run lies inside one `{}`, not across whole statements",
                stmt.kind_name()
            ),
            None => "the run holds no whole statement or declaration".into(),
        };
        return Err(blocked(finding(
            "not_syntactic",
            detail,
            vec![p.evidence(index, range)],
        )));
    };
    let span = first.start()..last.end();
    if nodes
        .iter()
        .any(|n| n.descendants().any(|d| d.is_error() || d.is_missing()))
    {
        return Err(blocked(finding(
            "not_syntactic",
            "the run has a syntax error".into(),
            vec![p.evidence(index, span)],
        )));
    }
    // Whole functions or types at a file's top level are declarations, even
    // where that level also holds statements (a Python module).
    let declarations = nodes.iter().all(|n| {
        let kind = n.kind_name();
        flow.functions.contains(&kind) || flow.types.contains(&kind)
    });
    Ok(Snapped {
        statements: flow.statement_containers.contains(&node.kind_name()) && !declarations,
        container: node,
        nodes,
        range: span,
    })
}

/// A declaration that only names something defined elsewhere: a module
/// declared without its body, an import.
fn declaration_only(n: Node<'_>) -> bool {
    match n.kind_name() {
        "module" => n.child_by_field("body").is_none(),
        "use"
        | "extern_crate"
        | "import_declaration"
        | "import_statement"
        | "import_from_statement"
        | "future_import_statement"
        | "package_clause" => true,
        _ => false,
    }
}

fn describe(s: &Snapped<'_>) -> String {
    let kinds: Vec<&str> = s.nodes.iter().map(colab_syntax::Node::kind_name).collect();
    format!("{} ({})", kinds.len(), kinds.join(", "))
}

/// The significant children: tokens and nodes, comments left out (doc
/// comments too, which Rust's parser makes children of their item).
fn significant<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    n.children()
        .filter(|c| !c.is_extra() && !c.is_trivia() && c.kind_name() != "doc_comment")
        .collect()
}

/// Walk `a` (the first place) and `b` together, recording where they
/// differ and which node of `b` stands for each node of `a`.
fn walk<'t>(
    a: Node<'t>,
    b: Node<'t>,
    holes: &mut HashSet<usize>,
    corr: &mut HashMap<usize, Node<'t>>,
) {
    corr.insert(a.id(), b);
    if a.kind() != b.kind() {
        holes.insert(a.id());
        return;
    }
    let (ca, cb) = (significant(a), significant(b));
    if ca.is_empty() && cb.is_empty() {
        if a.text() != b.text() {
            holes.insert(a.id());
        }
        return;
    }
    if ca.len() != cb.len() {
        holes.insert(a.id());
        return;
    }
    for (x, y) in ca.into_iter().zip(cb) {
        walk(x, y, holes, corr);
    }
}

/// `n` lifted while it is its parent's only significant child, up to a
/// statement of the run: `x` to the variable read `x`, `10` to its
/// literal.
fn lift<'t>(n: Node<'t>, tops: &HashSet<usize>) -> Node<'t> {
    let mut n = n;
    while !tops.contains(&n.id()) {
        match n.parent() {
            // A string's contents stand for the string, quotes and all.
            Some(p) if significant(p).len() == 1 || is_string(p) => n = p,
            _ => break,
        }
    }
    n
}

/// A string or other literal whose contents sit between delimiters.
fn is_string(n: Node<'_>) -> bool {
    let kind = n.kind_name();
    kind.ends_with("literal") || kind.contains("string")
}

/// Whether `n` sits in a field that declares (`flow.binding_fields`).
fn is_binding(flow: &FlowKinds, n: Node<'_>) -> bool {
    let Some(field) = n.field_name() else {
        return false;
    };
    flow.binding_fields.iter().any(|b| match b.split_once('.') {
        Some((kind, f)) => f == field && n.parent().is_some_and(|p| p.kind_name() == kind),
        None => *b == field,
    })
}

/// The node an assignment or increment writes.
fn write_target<'t>(flow: &FlowKinds, n: Node<'t>) -> Option<Node<'t>> {
    if flow.increments.contains(&n.kind_name()) {
        return n.named_children().find(|c| !c.is_extra() && !c.is_trivia());
    }
    if !is_assignment(flow, n) {
        return None;
    }
    flow.assign_targets.iter().find_map(|f| n.child_by_field(f))
}

/// What a keyword-led statement does, by its keyword: `return`, `throw`,
/// `break`, `continue`.
fn keyword(flow: &FlowKinds, n: Node<'_>) -> Option<&'static str> {
    if !flow.keyword_exits.contains(&n.kind_name()) {
        return None;
    }
    let first = n.children().find(|c| !c.is_extra() && !c.is_trivia())?;
    ["return", "throw", "break", "continue"]
        .into_iter()
        .find(|k| first.text() == *k)
}

fn contains(outer: Node<'_>, inner: Node<'_>) -> bool {
    outer.start() <= inner.start() && inner.end() <= outer.end()
}

/// Whether `n` is an assignment (`=`, `+=`, …).
fn is_assignment(flow: &FlowKinds, n: Node<'_>) -> bool {
    flow.binary.contains(&n.kind_name())
        && n.children()
            .any(|c| !c.is_named() && flow.assign_ops.contains(&c.text()))
}

/// Why a difference can't be a parameter, if it can't.
fn blocking(flow: &FlowKinds, nodes: &[Node<'_>]) -> Option<String> {
    for n in nodes {
        if is_binding(flow, *n) {
            return Some("the copies declare different names".into());
        }
        if let Some(field) = n.field_name() {
            if NAME_FIELDS.contains(&field) {
                return Some(format!("a name differs (its `{field}`)"));
            }
            if n.parent()
                .and_then(|p| write_target(flow, p))
                .is_some_and(|t| t.id() == n.id())
            {
                return Some("the copies assign different variables".into());
            }
        }
        if !n.is_named() {
            return Some(format!("an operator or keyword differs (`{}`)", n.text()));
        }
        let kind = n.kind_name();
        if flow.name_kinds.contains(&kind) {
            return Some("a name differs".into());
        }
        if n.parent()
            .is_some_and(|p| flow.token_trees.contains(&p.kind_name()))
        {
            return Some("a macro call's arguments differ".into());
        }
        let value = kind == flow.identifier
            || flow.values.contains(&kind)
            || kind == "literal"
            || kind.ends_with("_literal")
            || kind.ends_with("_expr")
            || kind.ends_with("_expression");
        if !value {
            return Some(format!("a `{kind}` differs, not a value"));
        }
    }
    None
}

/// The identifiers the run declares.
fn declared(flow: &FlowKinds, nodes: &[Node<'_>]) -> HashSet<String> {
    let mut out = HashSet::new();
    for n in nodes.iter().flat_map(colab_syntax::Node::descendants) {
        if is_binding(flow, n) {
            for d in n.descendants() {
                if d.kind_name() == flow.identifier {
                    out.insert(d.text().to_string());
                }
            }
        }
    }
    out
}

/// The variable `n` reads, if it is a read by name: a one-segment path
/// (not a callee, a type or a module path), or an identifier in a macro's
/// tokens (not one after `.`).
fn read_name<'t>(flow: &FlowKinds, n: Node<'t>) -> Option<&'t str> {
    let kind = n.kind_name();
    let name = if flow.value_paths.contains(&kind) {
        if n.field_name().is_some_and(|f| NAME_FIELDS.contains(&f)) {
            return None;
        }
        n.text()
    } else if kind == flow.identifier
        && n.parent()
            .is_some_and(|p| flow.token_trees.contains(&p.kind_name()))
    {
        // In a macro's tokens, a read is an identifier that isn't a field
        // (`.y`), a path's segment (`a::b`, `a::`), a call (`f(`) or a
        // macro (`m!`).
        let step = |t: Node<'t>, back: bool| {
            if back {
                t.prev_sibling()
            } else {
                t.next_sibling()
            }
        };
        let token = |from: Node<'t>, back: bool| {
            let mut s = step(from, back);
            while let Some(t) = s.filter(|t| t.is_trivia() || t.is_extra()) {
                s = step(t, back);
            }
            s
        };
        let text = |t: Option<Node<'t>>| t.map_or("", |t| t.text());
        // `::` may come as one token or as two `:`.
        let path_sep = |back: bool| {
            let first = token(n, back);
            text(first) == "::"
                || text(first) == ":" && text(first.and_then(|f| token(f, back))) == ":"
        };
        let (before, after) = (text(token(n, true)), text(token(n, false)));
        if before == "."
            || after == "!"
            || after.starts_with('(')
            || path_sep(true)
            || path_sep(false)
        {
            return None;
        }
        n.text()
    } else {
        return None;
    };
    // A plain lowercase name: not `a::b`, not an enum variant or constant.
    let plain = !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_uppercase() || c.is_ascii_digit());
    (plain && name != "self").then_some(name)
}

/// The names declared in the function (or closure) around the run, outside
/// the run: its parameters and locals. Empty at file level: a file's own
/// names (imports, globals) are reachable from a function in that file.
fn function_locals(flow: &FlowKinds, s: &Snapped<'_>) -> HashSet<String> {
    let mut up = s.nodes[0].parent();
    let function = loop {
        let Some(p) = up else {
            return HashSet::new();
        };
        let kind = p.kind_name();
        if flow.functions.contains(&kind) || flow.nested_bodies.contains(&kind) {
            break p;
        }
        up = p.parent();
    };
    let mut out = HashSet::new();
    for n in function.descendants() {
        if is_binding(flow, n) && !(s.range.start <= n.start() && n.end() <= s.range.end) {
            for d in n.descendants() {
                if d.kind_name() == flow.identifier {
                    out.insert(d.text().to_string());
                }
            }
        }
    }
    out
}

/// Every read of a variable no declaration in the run is in force for,
/// outside the holes, in order: one parameter per name, each read marked.
fn free_reads<'t>(
    flow: &FlowKinds,
    nodes: &[Node<'t>],
    holes: &[Node<'t>],
    locals: &HashSet<String>,
) -> Vec<Node<'t>> {
    // The run's own declarations, each with the node that declares it.
    let mut bindings: Vec<(&str, Node<'t>)> = Vec::new();
    for b in nodes.iter().flat_map(colab_syntax::Node::descendants) {
        if is_binding(flow, b) {
            for d in b.descendants() {
                if d.kind_name() == flow.identifier {
                    bindings.push((d.text(), b));
                }
            }
        }
    }
    nodes
        .iter()
        .flat_map(colab_syntax::Node::descendants)
        .filter(|n| {
            free_name(flow, *n, locals).is_some_and(|name| {
                !bindings
                    .iter()
                    .any(|(declared, b)| *declared == name && binds(flow, *b, *n))
            }) && !holes.iter().any(|h| contains(*h, *n))
        })
        .collect()
}

/// Whether declaration `b` is in force where `read` is: it comes first,
/// and the read isn't in its own declaration's value (Rust's
/// `let total = total * 2` and Python's `x = x + 1` read the outer
/// variable). A loop's variable or a closure's parameter is in force in
/// its body.
fn binds(flow: &FlowKinds, b: Node<'_>, read: Node<'_>) -> bool {
    if b.end() > read.start() {
        return false;
    }
    // The statement declaring it: the ancestor that sits in a block.
    let mut stmt = b;
    let mut scoped = false;
    while let Some(p) = stmt.parent() {
        let kind = stmt.kind_name();
        scoped |= flow.loops.contains(&kind)
            || flow.nested_bodies.contains(&kind)
            || flow.functions.contains(&kind);
        if flow.statement_containers.contains(&p.kind_name()) {
            break;
        }
        stmt = p;
    }
    scoped || !contains(stmt, read)
}

/// The variable `n` reads: a read by name, or a callee that is one of the
/// function's own locals (Go's `row(rows.Scan)` where `row` is a
/// parameter holding a function).
fn free_name<'t>(flow: &FlowKinds, n: Node<'t>, locals: &HashSet<String>) -> Option<&'t str> {
    read_name(flow, n).or_else(|| {
        (flow.value_paths.contains(&n.kind_name())
            && n.field_name() == Some("function")
            && locals.contains(n.text()))
        .then(|| n.text())
    })
}

/// Locals the run's own statements declare that the rest of the block
/// reads.
fn outputs(flow: &FlowKinds, s: &Snapped<'_>) -> Vec<String> {
    let mut own: Vec<String> = Vec::new();
    // A statement's own declarations: Rust's `let` pattern is its child,
    // Python's assignment target and TS's declarator lie deeper, but never
    // inside a nested block or body (those are scoped to it).
    fn bindings<'t>(flow: &FlowKinds, n: Node<'t>, out: &mut Vec<Node<'t>>) {
        for c in n.children() {
            let kind = c.kind_name();
            if flow.statement_containers.contains(&kind) || flow.nested_bodies.contains(&kind) {
                continue;
            }
            if is_binding(flow, c) {
                out.push(c);
            } else {
                bindings(flow, c, out);
            }
        }
    }
    for n in &s.nodes {
        let mut found = Vec::new();
        bindings(flow, *n, &mut found);
        for d in found.iter().flat_map(colab_syntax::Node::descendants) {
            if d.kind_name() == flow.identifier && !own.iter().any(|o| o == d.text()) {
                own.push(d.text().to_string());
            }
        }
    }
    let after: HashSet<&str> = s
        .container
        .descendants()
        .filter(|d| d.start() >= s.range.end && d.kind_name() == flow.identifier)
        .map(|d| d.text())
        .collect();
    own.into_iter()
        .filter(|n| after.contains(n.as_str()))
        .collect()
}

/// Early exits and outer variables assigned, in one place.
fn flow_findings(
    flow: &FlowKinds,
    p: &Parsed<'_>,
    index: usize,
    s: &Snapped<'_>,
    declared: &HashSet<String>,
) -> Vec<DuplicateFinding> {
    let mut exits = Vec::new();
    let mut writes = Vec::new();
    let outer = |target: Option<Node<'_>>| {
        target
            .and_then(|t| root_name(flow, t))
            .is_some_and(|name| !declared.contains(name))
    };
    for top in &s.nodes {
        visit(flow, *top, &mut |n| {
            let kind = n.kind_name();
            let word = keyword(flow, n);
            let loop_exit =
                flow.loop_exits.contains(&kind) || matches!(word, Some("break" | "continue"));
            if flow.returns.contains(&kind)
                || matches!(word, Some("return" | "throw"))
                || loop_exit && !inside_loop(flow, n, *top)
            {
                exits.push(p.evidence(index, n.range()));
            } else if outer(write_target(flow, n))
                || flow.references.contains(&kind)
                    && n.children().any(|c| c.kind_name() == flow.mutable_marker)
                    && outer(n.child_by_field("value"))
            {
                writes.push(p.evidence(index, n.range()));
            }
        });
    }
    let mut out = Vec::new();
    if !exits.is_empty() {
        out.push(finding(
            "early_exit",
            format!("{} exit(s) leave the run", exits.len()),
            exits,
        ));
    }
    if !writes.is_empty() {
        out.push(finding(
            "mutates_outer",
            format!(
                "{} write(s) to variables declared before the run",
                writes.len()
            ),
            writes,
        ));
    }
    out
}

/// Every node under `n`, not looking into nested bodies.
fn visit<'t>(flow: &FlowKinds, n: Node<'t>, f: &mut impl FnMut(Node<'t>)) {
    f(n);
    for c in n.children() {
        if !flow.nested_bodies.contains(&c.kind_name()) {
            visit(flow, c, f);
        }
    }
}

/// Whether a loop between `n` and the run's statement `top` holds `n`.
fn inside_loop(flow: &FlowKinds, n: Node<'_>, top: Node<'_>) -> bool {
    let mut up = n.parent();
    while let Some(p) = up {
        if flow.loops.contains(&p.kind_name()) {
            return true;
        }
        if p.id() == top.id() {
            return false;
        }
        up = p.parent();
    }
    false
}

/// The variable an assignment target or `&mut` operand starts from:
/// `x` in `x`, `x.y`, `x[i]`, `*x`.
fn root_name<'t>(flow: &FlowKinds, n: Node<'t>) -> Option<&'t str> {
    if let Some(name) = read_name(flow, n) {
        return Some(name);
    }
    let next = n
        .child_by_field("value")
        .or_else(|| n.named_children().find(|c| !c.is_extra() && !c.is_trivia()))?;
    root_name(flow, next)
}

/// `impl Foo / fn bar`: the declarations around `n`, outermost first.
fn enclosing(flow: &FlowKinds, n: Node<'_>) -> Option<String> {
    let mut names = Vec::new();
    let mut up = n.parent();
    while let Some(p) = up {
        let kind = p.kind_name();
        if flow.functions.contains(&kind) {
            if let Some(name) = p.child_by_field("name") {
                names.push(format!("fn {}", name.text()));
            }
        } else if flow.types.contains(&kind)
            && let Some(name) = p
                .child_by_field("type")
                .or_else(|| p.child_by_field("name"))
        {
            names.push(format!("impl {}", name.text()));
        }
        up = p.parent();
    }
    names.reverse();
    (!names.is_empty()).then(|| names.join(" / "))
}

/// The nearest declaration of one of `kinds` around `n`, by its range.
fn nearest(kinds: &[&str], n: Node<'_>) -> Option<Range<usize>> {
    let mut up = n.parent();
    while let Some(p) = up {
        if kinds.contains(&p.kind_name()) {
            return Some(p.range());
        }
        up = p.parent();
    }
    None
}

fn scope(flow: &FlowKinds, parsed: &[Parsed<'_>], snapped: &[Snapped<'_>]) -> &'static str {
    if parsed.iter().any(|p| p.place.path != parsed[0].place.path) {
        return "multi_file";
    }
    let same = |kinds: &[&str]| {
        let first = nearest(kinds, snapped[0].nodes[0]);
        first.is_some() && snapped.iter().all(|s| nearest(kinds, s.nodes[0]) == first)
    };
    if same(flow.functions) {
        "same_function"
    } else if same(flow.types) {
        "same_type"
    } else {
        "same_file"
    }
}

/// Whether `n` is test code: in a `tests` folder or a test file by name
/// (`_test.go`), or in an item carrying a test attribute (its own child or
/// grandchild, as Swift's sit in its modifiers, or a sibling just before
/// it).
fn in_test(flow: &FlowKinds, p: &Parsed<'_>, n: Node<'_>) -> bool {
    if p.place
        .path
        .components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case("tests"))
        || p.place
            .path
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(flow.test_file)
    {
        return true;
    }
    let marks = |a: Node<'_>| {
        !flow.attribute.is_empty()
            && a.kind_name() == flow.attribute
            && flow.test_markers.iter().any(|m| a.text().contains(m))
    };
    let mut up = Some(n);
    while let Some(item) = up {
        if item
            .children()
            .any(|c| marks(c) || c.kind_name() == "modifiers" && c.children().any(marks))
        {
            return true;
        }
        let mut before = item.prev_sibling();
        while let Some(b) = before {
            if b.is_extra() || b.is_trivia() {
                before = b.prev_sibling();
                continue;
            }
            if b.kind_name() != flow.attribute {
                break;
            }
            if marks(b) {
                return true;
            }
            before = b.prev_sibling();
        }
        up = item.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two copies of a body (each a function body's statements), in
    /// functions `a` and `b` of one file, as places.
    fn set(first: &str, second: &str) -> Vec<DuplicatePlace> {
        // The variables the bodies read are the functions' parameters.
        let params = "items: &[Item], lsp: &mut Lsp, x: X";
        let source = format!("fn a({params}) {{\n{first}\n}}\n\nfn b({params}) {{\n{second}\n}}\n");
        let lines = |body: &str, at: u32| {
            (
                at,
                at + u32::try_from(body.lines().count()).unwrap_or(u32::MAX) - 1,
            )
        };
        let (s1, e1) = lines(first, 2);
        let (s2, e2) = lines(second, e1 + 4);
        [(s1, e1), (s2, e2)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect()
    }

    fn analyse_rust(places: &[DuplicatePlace], threshold: u32) -> DuplicateAnalysis {
        analyse(&colab_parse_rust::PARSER, &RUST_FLOW, places, threshold)
    }

    fn reasons(a: &DuplicateAnalysis) -> Vec<&'static str> {
        a.fallback_blockers.iter().map(|f| f.reason).collect()
    }

    const BODY: &str = "    let total = items.iter().map(|i| i.price).sum::<u64>();
    let tax = total * 10 / 100;
    let shipping = if total > 5000 { 0 } else { 495 };
    let grand = total + tax + shipping;
    log::info!(\"order {}\", grand);
    send(grand);";

    #[test]
    fn identical_copies_are_a_candidate_with_their_free_variables() {
        let a = analyse_rust(&set(BODY, BODY), 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.scope, "same_file");
        assert_eq!(a.shape, Some("statements"));
        assert_eq!(
            a.enclosing,
            [Some("fn a".to_string()), Some("fn b".to_string())]
        );
        let names: Vec<&str> = a.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["items"], "{a:#?}");
        assert!(a.fallback_blockers.is_empty(), "{a:#?}");
    }

    #[test]
    fn in_a_macro_only_variables_are_read_not_calls_paths_or_fields() {
        let body = format!(
            "{BODY}\n    assert!(pump(&mut lsp, std::time::Duration::from_millis(400), x.y).is_none());"
        );
        let a = analyse_rust(&set(&body, &body), 6);
        let names: Vec<&str> = a.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["items", "lsp", "x"], "{a:#?}");
    }

    /// Each mark of `kind` as (place, text).
    fn marked(
        a: &DuplicateAnalysis,
        places: &[DuplicatePlace],
        kind: DuplicateMarkKind,
    ) -> Vec<(usize, String, String)> {
        a.marks
            .iter()
            .filter(|m| m.kind == kind)
            .map(|m| {
                (
                    m.place,
                    places[m.place].source[m.range.clone()].to_string(),
                    m.label.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn values_and_free_variables_are_marked_in_every_place() {
        let other = BODY.replace("total * 10", "total * 20");
        let places = set(BODY, &other);
        let a = analyse_rust(&places, 6);
        assert_eq!(
            marked(&a, &places, DuplicateMarkKind::Parameter),
            [(0, "10".into(), "p1".into()), (1, "20".into(), "p1".into())]
        );
        assert_eq!(
            marked(&a, &places, DuplicateMarkKind::Free),
            [
                (0, "items".into(), "items".into()),
                (1, "items".into(), "items".into())
            ]
        );
        // Every statement starts a line: six anchors in each place.
        assert_eq!(a.anchors[0], (2..=7).collect::<Vec<u32>>());
        assert_eq!(a.anchors[1], (11..=16).collect::<Vec<u32>>());
    }

    #[test]
    fn every_difference_is_marked_though_the_first_blocks() {
        let other = BODY
            .replace("send(grand)", "Send(grand)")
            .replace("total + tax", "total - tax");
        let places = set(BODY, &other);
        let a = analyse_rust(&places, 6);
        assert_eq!(a.refusal.as_ref().unwrap().reason, "differs");
        let texts: Vec<String> = marked(&a, &places, DuplicateMarkKind::Blocking)
            .into_iter()
            .map(|(_, t, _)| t)
            .collect();
        assert_eq!(texts, ["+", "-", "send", "Send"], "{a:#?}");
    }

    #[test]
    fn copies_wrapped_differently_are_the_same_and_anchor_per_statement() {
        let wrapped = BODY.replace(
            "let tax = total * 10 / 100;",
            "let tax =\n        total * 10 / 100;",
        );
        let a = analyse_rust(&set(BODY, &wrapped), 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.anchors[0], [2, 3, 4, 5, 6, 7]);
        // The second copy's statements after the wrapped one start a line later.
        assert_eq!(a.anchors[1], [11, 12, 14, 15, 16, 17]);
    }

    #[test]
    fn a_literal_that_differs_is_one_parameter() {
        let other = BODY.replace("total * 10", "total * 20");
        let a = analyse_rust(&set(BODY, &other), 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.parameters[0].name, "p1");
        assert_eq!(a.parameters[0].values, ["10", "20"]);
    }

    #[test]
    fn a_variable_that_differs_is_a_parameter_too() {
        let other = BODY.replace("items.iter()", "orders.iter()");
        let a = analyse_rust(&set(BODY, &other), 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.parameters[0].values, ["items", "orders"]);
    }

    #[test]
    fn a_callee_differing_only_in_case_blocks_with_both_texts() {
        // mimeo's default ignores identifier case: `send` and `Send` match.
        let other = BODY.replace("send(grand)", "Send(grand)");
        let a = analyse_rust(&set(BODY, &other), 6);
        assert_eq!(a.verdict, DuplicateVerdict::Blocked, "{a:#?}");
        let r = a.refusal.unwrap();
        assert_eq!(r.reason, "differs");
        let texts: Vec<&str> = r.evidence.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["send", "Send"]);
    }

    #[test]
    fn a_method_name_that_differs_blocks() {
        let other = BODY.replace(".sum::<u64>()", ".product::<u64>()");
        let a = analyse_rust(&set(BODY, &other), 6);
        assert_eq!(a.refusal.as_ref().unwrap().reason, "differs", "{a:#?}");
    }

    #[test]
    fn an_operator_that_differs_blocks() {
        let other = BODY.replace("total + tax", "total - tax");
        let a = analyse_rust(&set(BODY, &other), 6);
        assert_eq!(a.refusal.unwrap().reason, "differs");
    }

    #[test]
    fn a_run_cut_mid_statement_snaps_to_whole_statements() {
        // Starts on the second line of a two-line statement.
        let body = format!("    let first = compute(\n        items);\n{BODY}");
        let mut places = set(&body, &body);
        for p in &mut places {
            p.start_line += 1;
        }
        let a = analyse_rust(&places, 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.snapped[0], (places[0].start_line + 1, places[0].end_line));
        let short = analyse_rust(&places, 7);
        assert_eq!(short.refusal.unwrap().reason, "too_small");
    }

    #[test]
    fn a_return_is_an_early_exit_for_the_fallback() {
        let body = BODY.replace(
            "send(grand);",
            "if grand == 0 { return; }\n    send(grand);",
        );
        let a = analyse_rust(&set(&body, &body), 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(reasons(&a), ["early_exit"]);
    }

    #[test]
    fn a_break_inside_its_own_loop_is_not_an_exit_but_an_outer_write_is() {
        let body = format!(
            "{BODY}\n    for i in items {{ if i.price == 0 {{ break; }} }}\n    count += 1;"
        );
        let a = analyse_rust(&set(&body, &body), 6);
        assert_eq!(reasons(&a), ["mutates_outer"], "{a:#?}");
    }

    #[test]
    fn a_local_read_after_the_run_is_returned() {
        let body = format!("{BODY}\n    let extra = 1;\n    done(grand);");
        let mut places = set(&body, &body);
        for place in &mut places {
            place.end_line -= 1;
        }
        let a = analyse_rust(&places, 6);
        assert_eq!(a.returns, ["grand"], "{a:#?}");
    }

    #[test]
    fn tests_and_code_are_navigation_only() {
        let source = format!(
            "fn a() {{\n{BODY}\n}}\n\n#[cfg(test)]\nmod tests {{\n    fn b() {{\n{BODY}\n    }}\n}}\n"
        );
        let n = u32::try_from(BODY.lines().count()).unwrap_or(u32::MAX);
        let places: Vec<DuplicatePlace> = [(2, n + 1), (n + 7, 2 * n + 6)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        let a = analyse_rust(&places, 6);
        assert_eq!(a.verdict, DuplicateVerdict::NavigateOnly, "{a:#?}");
        assert_eq!(a.refusal.unwrap().reason, "test_and_production");
    }

    #[test]
    fn lines_past_the_end_are_stale() {
        let mut places = set(BODY, BODY);
        places[1].end_line = 999;
        let a = analyse_rust(&places, 6);
        // Refused before snapping, it still knows the copies share a file.
        assert_eq!(a.scope, "same_file");
        assert_eq!(a.refusal.unwrap().reason, "stale");
    }

    #[test]
    fn whole_functions_differing_only_in_name_merge_but_not_in_a_value() {
        let item = |name: &str, body: &str| format!("fn {name}() {{\n{body}\n}}\n");
        let places = |second: &str| {
            let source = format!("{}\n{}", item("a", BODY), item("b", second));
            let n = u32::try_from(BODY.lines().count()).unwrap_or(u32::MAX);
            [(1, n + 2), (n + 4, 2 * n + 5)]
                .into_iter()
                .map(|(start_line, end_line)| DuplicatePlace {
                    path: "src/lib.rs".into(),
                    source: source.clone(),
                    start_line,
                    end_line,
                })
                .collect::<Vec<_>>()
        };
        let same = analyse_rust(&places(BODY), 6);
        assert_eq!(same.verdict, DuplicateVerdict::Candidate, "{same:#?}");
        assert_eq!(same.shape, Some("items"));
        assert_eq!(same.item_names, ["a", "b"]);
        let other = BODY.replace("total * 10", "total * 20");
        let differs = analyse_rust(&places(&other), 6);
        assert_eq!(differs.refusal.unwrap().reason, "differs");
    }

    #[test]
    fn a_run_over_parts_of_declarations_snaps_to_the_part_holding_the_most_code() {
        // Each run: a function's signature and its first three statements
        // (not its last, nor its brace), then into the next function.
        let item = |name: &str| {
            format!(
                "fn {name}(prices: &[u64]) -> u64 {{\n    let sum: u64 = prices.iter().sum();\n    let tax = sum / 10;\n    let total = sum + tax;\n    let fee = total / 100;\n    total + fee\n}}\n"
            )
        };
        let source = format!("{}\n{}", item("a"), item("b"));
        let places: Vec<DuplicatePlace> = [(1, 5), (9, 13)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        let a = analyse_rust(&places, 3);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.shape, Some("statements"));
        assert_eq!(a.snapped, [(2, 5), (10, 13)]);
    }

    #[test]
    fn module_lists_and_runs_overlapping_themselves_are_never_candidates() {
        let mods: String = (0..8)
            .map(|i| format!("#[cfg(feature = \"x\")]\npub mod m{i};\n"))
            .collect();
        let other: String = (0..8)
            .map(|i| format!("#[cfg(feature = \"x\")]\npub mod n{i};\n"))
            .collect();
        let place = |path: &str, source: &str, start, end| DuplicatePlace {
            path: path.into(),
            source: source.to_string(),
            start_line: start,
            end_line: end,
        };
        let lists = analyse_rust(
            &[place("a.rs", &mods, 1, 16), place("b.rs", &other, 1, 16)],
            6,
        );
        assert_eq!(lists.verdict, DuplicateVerdict::NavigateOnly, "{lists:#?}");
        assert_eq!(lists.refusal.unwrap().reason, "declarations");
        // The same list against itself, two lines down.
        let shifted = analyse_rust(
            &[place("a.rs", &mods, 1, 12), place("a.rs", &mods, 3, 14)],
            6,
        );
        assert_eq!(
            shifted.refusal.as_ref().unwrap().reason,
            "overlap",
            "{shifted:#?}"
        );
    }

    #[test]
    fn a_run_stopping_before_a_functions_closing_brace_is_the_whole_function() {
        // Simian and mimeo skip lines holding only `}`: the run reported
        // for a whole function ends on its last statement. And they report
        // code: b's run starts below its doc comment, which the parser
        // counts as part of the function (and which changes nothing).
        let item = |name: &str| format!("fn {name}() {{\n{BODY}\n}}\n");
        let source = format!("{}\n/// Doc.\n/// More.\n{}", item("a"), item("b"));
        let n = u32::try_from(BODY.lines().count()).unwrap_or(u32::MAX);
        let places: Vec<DuplicatePlace> = [(1, n + 1), (n + 6, 2 * n + 6)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "src/lib.rs".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        let a = analyse_rust(&places, 6);
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.shape, Some("items"));
        assert_eq!(a.snapped, [(1, n + 2), (n + 4, 2 * n + 7)]);
    }
}

/// The same behaviour in each language colab's own parsers read: one
/// table of copies per language, the same expectations for all.
#[cfg(test)]
mod languages {
    use super::*;

    struct Lang {
        parser: &'static dyn SourceParser,
        flow: &'static FlowKinds,
        path: &'static str,
        prelude: &'static str,
        /// The functions' first lines (`{}` is the name) and last line.
        open: &'static str,
        close: &'static str,
        /// Seven lines reading `items` and `rate`, declaring `total` and
        /// `tax`, using `log` (a package, not a variable) and calling `send`.
        body: &'static str,
        /// A line that returns early, and one that writes `count` (declared
        /// nowhere in the run).
        exit: &'static str,
        write: &'static str,
    }

    const GO: Lang = Lang {
        parser: &colab_parse_go::PARSER,
        flow: &GO_FLOW,
        path: "p/x.go",
        prelude: "package p\n\n",
        open: "func {}(items []Item, rate int, count int) {",
        close: "}",
        body: "\ttotal := 0\n\tfor _, i := range items {\n\t\ttotal += i.n * rate\n\t}\n\ttax := total / 100\n\tlog.Println(\"order\", tax)\n\tsend(total + tax)",
        exit: "\tif tax == 0 {\n\t\treturn\n\t}",
        write: "\tcount++",
    };
    const PYTHON: Lang = Lang {
        parser: &colab_parse_python::PARSER,
        flow: &PYTHON_FLOW,
        path: "p/x.py",
        prelude: "import log\n\n",
        open: "def {}(items, rate, count):",
        close: "",
        body: "    total = 0\n    for i in items:\n        total += i.n * rate\n    tax = total / 100\n    log.info(\"order\", tax)\n    x = tax\n    send(total + tax)",
        exit: "    if tax == 0:\n        return",
        write: "    count += 1",
    };
    const SWIFT: Lang = Lang {
        parser: &colab_parse_swift::PARSER,
        flow: &SWIFT_FLOW,
        path: "Sources/X.swift",
        prelude: "import Foundation\n\n",
        open: "func {}(items: [Item], rate: Int, count: Int) {",
        close: "}",
        body: "    var total = 0\n    for i in items {\n        total += i.n * rate\n    }\n    let tax = total / 100\n    log.info(\"order\", tax)\n    send(total + tax)",
        exit: "    if tax == 0 { return }",
        write: "    count += 1",
    };
    const TS: Lang = Lang {
        parser: &colab_parse_js::TS_PARSER,
        flow: &JS_FLOW,
        path: "src/x.ts",
        prelude: "import { log } from \"log\";\n\n",
        open: "function {}(items: Item[], rate: number, count: number) {",
        close: "}",
        body: "  let total = 0;\n  for (const i of items) {\n    total += i.n * rate;\n  }\n  const tax = total / 100;\n  log.info(\"order\", tax);\n  send(total + tax);",
        exit: "  if (tax === 0) { return; }",
        write: "  count++;",
    };
    const ALL: [(&str, Lang); 4] = [("go", GO), ("python", PYTHON), ("swift", SWIFT), ("ts", TS)];

    /// Two functions, `a` holding `first` and `b` holding `second`, as
    /// places at their bodies' lines.
    fn pair(l: &Lang, first: &str, second: &str) -> DuplicateAnalysis {
        let mut source = l.prelude.to_string();
        let mut spans = Vec::new();
        for (name, body) in [("a", first), ("b", second)] {
            source += &l.open.replace("{}", name);
            source.push('\n');
            let start = u32::try_from(source.lines().count()).unwrap_or(u32::MAX) + 1;
            source += body;
            source.push('\n');
            spans.push((
                start,
                start + u32::try_from(body.lines().count()).unwrap_or(u32::MAX) - 1,
            ));
            source += l.close;
            source += "\n\n";
        }
        let places: Vec<DuplicatePlace> = spans
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: l.path.into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        analyse(l.parser, l.flow, &places, 6)
    }

    #[test]
    fn identical_copies_are_candidates_whose_parameters_are_the_functions_own() {
        for (name, l) in ALL {
            let a = pair(&l, l.body, l.body);
            assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{name}: {a:#?}");
            assert_eq!(a.scope, "same_file", "{name}");
            let params: Vec<&str> = a.parameters.iter().map(|p| p.name.as_str()).collect();
            // `log` is a package or module, not a parameter.
            assert_eq!(params, ["items", "rate"], "{name}: {a:#?}");
            assert!(a.fallback_blockers.is_empty(), "{name}: {a:#?}");
        }
    }

    #[test]
    fn a_number_that_differs_is_a_parameter() {
        for (name, l) in ALL {
            let a = pair(&l, l.body, &l.body.replace("/ 100", "/ 200"));
            assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{name}: {a:#?}");
            assert_eq!(a.parameters[0].values, ["100", "200"], "{name}: {a:#?}");
        }
    }

    #[test]
    fn a_callee_differing_only_in_case_blocks() {
        for (name, l) in ALL {
            let a = pair(&l, l.body, &l.body.replace("send(", "Send("));
            let r = a
                .refusal
                .as_ref()
                .unwrap_or_else(|| panic!("{name}: {a:#?}"));
            assert_eq!(r.reason, "differs", "{name}");
            let texts: Vec<&str> = r.evidence.iter().map(|e| e.text.as_str()).collect();
            assert_eq!(texts, ["send", "Send"], "{name}");
        }
    }

    #[test]
    fn an_early_return_and_an_outer_write_need_a_language_server() {
        for (name, l) in ALL {
            let body = format!("{}\n{}\n{}", l.body, l.exit, l.write);
            let a = pair(&l, &body, &body);
            assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{name}: {a:#?}");
            let reasons: Vec<&str> = a.fallback_blockers.iter().map(|f| f.reason).collect();
            assert_eq!(reasons, ["early_exit", "mutates_outer"], "{name}: {a:#?}");
        }
    }

    /// A Python module's own two runs: `first` at lines 2.., `second` after.
    fn python_module(first: &str, second: &str) -> DuplicateAnalysis {
        let source = format!("import re\n{first}\n\n{second}\n");
        let n = u32::try_from(first.lines().count()).unwrap_or(u32::MAX);
        let m = u32::try_from(second.lines().count()).unwrap_or(u32::MAX);
        let places: Vec<DuplicatePlace> = [(2, n + 1), (n + 3, n + 2 + m)]
            .into_iter()
            .map(|(start_line, end_line)| DuplicatePlace {
                path: "p/x.py".into(),
                source: source.clone(),
                start_line,
                end_line,
            })
            .collect();
        analyse(&colab_parse_python::PARSER, &PYTHON_FLOW, &places, 6)
    }

    #[test]
    fn python_module_level_functions_are_declarations_and_its_names_no_parameters() {
        let def = |name: &str| {
            format!(
                "def {name}(text):\n    parts = re.split(\",\", text)\n    out = []\n    for p in parts:\n        out.append(p.strip())\n    return out"
            )
        };
        let a = python_module(&def("one"), &def("two"));
        assert_eq!(a.verdict, DuplicateVerdict::Candidate, "{a:#?}");
        assert_eq!(a.shape, Some("items"));
        assert_eq!(a.item_names, ["one", "two"]);

        // Statements at module level: `re` and `text` are the module's own.
        let run = "text = load()\nparts = re.split(\",\", text)\nout = []\nfor p in parts:\n    out.append(p.strip())\nsave(out)";
        let a = python_module(run, run);
        assert_eq!(a.shape, Some("statements"), "{a:#?}");
        assert!(a.parameters.is_empty(), "{a:#?}");
    }

    #[test]
    fn a_read_in_a_declarations_own_value_is_the_outer_variable() {
        // `x` is a parameter and the run redeclares it from itself: the read
        // on the right is the parameter, so it must be passed.
        let mut py = PYTHON;
        py.open = "def {}(items, rate, x):";
        let body = format!("    x = x + 1\n{}\n    send(x)", py.body);
        let a = pair(&py, &body, &body);
        let params: Vec<&str> = a.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(params, ["x", "items", "rate"], "python: {a:#?}");

        let rust = Lang {
            parser: &colab_parse_rust::PARSER,
            flow: &RUST_FLOW,
            path: "src/lib.rs",
            prelude: "",
            open: "fn {}(items: &[Item], rate: u64, total: u64) {",
            close: "}",
            body: "    let total = total * 2;\n    let mut sum = 0;\n    for i in items {\n        sum += i.n * rate;\n    }\n    send(sum + total);",
            exit: "",
            write: "",
        };
        let a = pair(&rust, rust.body, rust.body);
        let params: Vec<&str> = a.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(params, ["total", "items", "rate"], "rust: {a:#?}");
    }

    #[test]
    fn a_local_called_as_a_function_is_a_parameter_too() {
        let mut go = GO;
        go.open = "func {}(items []Item, rate int, each func(int)) {";
        let body = go.body.replace("send(", "each(");
        let a = pair(&go, &body, &body);
        let params: Vec<&str> = a.parameters.iter().map(|p| p.name.as_str()).collect();
        // `each` is the function's parameter; `send` (in GO's own body) isn't.
        assert_eq!(params, ["items", "rate", "each"], "{a:#?}");
    }

    #[test]
    fn test_files_are_known_by_name() {
        assert!((GO_FLOW.test_file)("x_test.go") && !(GO_FLOW.test_file)("x.go"));
        assert!((PYTHON_FLOW.test_file)("test_x.py") && (PYTHON_FLOW.test_file)("x_test.py"));
        assert!((SWIFT_FLOW.test_file)("XTests.swift") && !(SWIFT_FLOW.test_file)("X.swift"));
        assert!((JS_FLOW.test_file)("x.test.ts") && (JS_FLOW.test_file)("x.spec.js"));
        let mut go = GO;
        go.path = "p/x_test.go";
        assert!(pair(&go, go.body, go.body).in_tests);
    }
}
