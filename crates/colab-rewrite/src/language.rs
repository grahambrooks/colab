//! The common floor of every source backend, written once.
//!
//! Each of the twelve source backends offers `<lang>::symbol` (rename),
//! `<lang>::call` (`replace_call`) and `<lang>::pattern`, plus prose
//! ranges, declarations and `colab ast`. They differ only in data — a
//! grammar, the node kinds that count as an identifier, the shape of a
//! call — so a backend declares that data once, as a [`SourceLanguage`],
//! and gets the operations from here:
//!
//! ```ignore
//! pub(crate) static LANG: SourceLanguage = SourceLanguage {
//!     namespace: "c",
//!     extensions: &["c", "h"],
//!     file_names: &[],
//!     pattern: patterns::language,
//!     rename_kinds: &["identifier", "type_identifier", "field_identifier"],
//!     prose_kinds: &["comment", "string_content"],
//!     calls: CallShape::Fields("call_expression"),
//!     qualifiers: None,
//! };
//! ```
//!
//! and its `LanguageBackend::build_rule` keeps only its own modules,
//! ending in `(module, spec) => LANG.build_rule(self, module, spec)`.
//!
//! Before this module the three operations were twelve near-identical
//! copies each, differing in a namespace string and a kinds list: the
//! connascence of algorithm `colab-rewrite` exists to remove.

use std::fmt;
use std::ops::Range;
use std::path::Path;

use crate::pattern::{PatternAction, PatternLanguage, PatternRule, Qualifiers};
use colab_core::find::Located;
use colab_core::symbols::Declaration;
use colab_core::{
    ActionCapability, AstInput, Capability, Constraint, Error, LanguageBackend, Operation, Result,
    RuleSpec, SyntaxTree,
};

/// How `<lang>::call` finds a call and what it replaces, in the
/// language's tree.
#[derive(Clone, Copy)]
pub enum CallShape {
    /// One node kind with `function` and `arguments` fields (C, C++, C#,
    /// Go, JS, Python, Swift). The target is the `function` field's text;
    /// the call is replaced up to the end of its `arguments`, so what
    /// follows them in the call (Swift's trailing closures) survives.
    Fields(&'static str),
    /// Node kinds whose callee is their text before their `arguments`
    /// field, receiver and type arguments included (`Old.run`, `$o->run`,
    /// `Old::run`, `listOf<String>`): Java's `method_invocation`, PHP's
    /// four call kinds, Kotlin's `call_expression`. Replaced up to the
    /// arguments' end, so a trailing lambda survives; a call without
    /// `arguments` (a lambda only) is no call to rewrite.
    Prefixed(&'static [&'static str]),
}

/// What a language answers for the floor from its parser's typed view
/// rather than its tree's kinds and fields (Rust's, from rust-analyzer's
/// typed AST): its declarations and its calls.
pub trait OwnSyntax: Send + Sync {
    /// The file's declarations, as [`crate::declarations_in`] gives them.
    fn declarations(&self, source: &str) -> Vec<Declaration>;
    /// Every call in the file, outermost first.
    fn calls(&self, source: &str) -> Vec<Call>;
}

/// One call, as `<lang>::call` sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// What `replace_call` replaces.
    pub range: Range<usize>,
    /// The callee as a target spells it (`f`, `a::b`, `x.m`).
    pub callee: String,
    /// Each argument as written.
    pub arguments: Vec<String>,
}

/// Everything a source backend tells the common floor about its language.
pub struct SourceLanguage {
    /// The DSL namespace: `c`, `go`, `rust`, …
    pub namespace: &'static str,
    /// The file extensions the floor's operations run on.
    pub extensions: &'static [&'static str],
    /// Whole file names they also run on, for a language whose build
    /// files have no extension (none today).
    pub file_names: &'static [&'static str],
    /// The `<lang>::pattern` grammar, expando and contexts.
    pub pattern: fn() -> PatternLanguage,
    /// The node kinds `<lang>::symbol` renames.
    pub rename_kinds: &'static [&'static str],
    /// The node kinds that are prose: comments and string contents.
    pub prose_kinds: &'static [&'static str],
    /// How `<lang>::call` finds a call.
    pub calls: CallShape,
    /// The qualifier check for pattern templates (Go, Python, JS), whose
    /// imports bind the qualifier; `None` stays silent.
    pub qualifiers: Option<Qualifiers>,
    /// Declarations and calls from the parser's typed view; `None` reads
    /// them from the tree's kinds and fields.
    pub own: Option<&'static dyn OwnSyntax>,
}

impl fmt::Debug for SourceLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceLanguage")
            .field("namespace", &self.namespace)
            .finish_non_exhaustive()
    }
}

/// The actions every `<lang>::pattern` takes.
pub const PATTERN_ACTIONS: &[ActionCapability] = &[
    ActionCapability {
        name: "replace",
        description: "Replace each match with the template, substituting `$NAME` / `$$$NAME` bindings.",
    },
    ActionCapability {
        name: "delete",
        description: "Remove each match; a match alone on its line takes the line with it.",
    },
    ActionCapability {
        name: "create",
        description: "`create \"<path>\" '<template>'`: a new file from each match, at the path (relative to the matched file's directory) with the template's text, both filled from the bindings. The matched file is left as it is; a file already at the path with other text is a conflict.",
    },
];

/// The `pattern` row of a backend's capabilities; `description` names
/// the language and gives an example.
pub const fn pattern_capability(description: &'static str) -> Capability {
    Capability {
        module: "pattern",
        description,
        actions: PATTERN_ACTIONS,
    }
}

impl SourceLanguage {
    /// Whether the floor's operations run on `path`.
    pub fn is_source(&self, path: &Path) -> bool {
        if let Some(ext) = path.extension().and_then(|s| s.to_str())
            && self.extensions.contains(&ext)
        {
            return true;
        }
        !self.file_names.is_empty()
            && path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| self.file_names.contains(&name))
    }

    /// `source` as colab's tree, by the language's parser.
    pub fn tree(&self, source: &str) -> std::rc::Rc<colab_syntax::Tree> {
        crate::syntax::parse_cached((self.pattern)().syntax.parser(), source)
    }

    /// Every call in `source` by the language's [`CallShape`], outermost
    /// first.
    fn shaped_calls(&self, source: &str) -> Vec<Call> {
        let (kinds, prefixed): (&[&str], bool) = match &self.calls {
            CallShape::Fields(kind) => (std::slice::from_ref(kind), false),
            CallShape::Prefixed(kinds) => (kinds, true),
        };
        let tree = self.tree(source);
        tree.nodes()
            .filter(|n| !n.is_trivia() && kinds.contains(&n.kind_name()))
            .filter_map(|n| {
                let args = n.child_by_field("arguments")?;
                // Through the argument list, so what follows it in the
                // call (a trailing closure or lambda) survives; for most
                // languages the arguments end the call.
                let range = n.start()..args.end();
                let callee = if prefixed {
                    source.get(n.start()..args.start())?.trim_end().to_string()
                } else {
                    n.child_by_field("function")?.text().to_string()
                };
                Some(Call {
                    range,
                    callee,
                    arguments: args
                        .named_children()
                        .map(|a| a.text().to_string())
                        .collect(),
                })
            })
            .collect()
    }

    /// The calls in `source`: its [`OwnSyntax`]'s, or by its tree's
    /// [`CallShape`].
    fn calls_of(&self, source: &str) -> Vec<Call> {
        match self.own {
            Some(own) => own.calls(source),
            None => self.shaped_calls(source),
        }
    }

    /// The nodes of `tree` whose kind is one of `kinds`.
    fn of_kinds<'t>(
        tree: &'t colab_syntax::Tree,
        kinds: &'static [&'static str],
    ) -> impl Iterator<Item = colab_syntax::Node<'t>> + 't {
        tree.nodes()
            .filter(move |n| !n.is_trivia() && kinds.contains(&n.kind_name()))
    }

    /// `source` with every identifier `from` renamed to `to`
    /// (`<lang>::symbol`).
    ///
    /// Matching is on exact node text, never a substring, so `tokio` never
    /// matches `my_tokio`. There is no scope analysis: a local sharing a
    /// name with a type is renamed too, which is why the DSL offers
    /// `in "<glob>"` and `where inside`.
    pub fn rename(&self, from: &str, to: &str, source: &str) -> String {
        let tree = self.tree(source);
        let edits = Self::of_kinds(&tree, self.rename_kinds)
            .filter(|n| n.text() == from)
            .map(|n| crate::Edit::new(n.start(), n.end(), to))
            .collect();
        crate::apply_edits(source, edits)
    }

    /// The identifiers `<lang>::symbol` would rename, as written.
    fn identifiers(&self, source: &str) -> Vec<String> {
        let tree = self.tree(source);
        Self::of_kinds(&tree, self.rename_kinds)
            .map(|n| n.text().to_string())
            .collect()
    }

    /// The conflict renaming `from` to `to` in `source` would cause: `to`
    /// already occurs there as an identifier, so the rename would merge
    /// two names into one. `None` when it does not, or when `from` does
    /// not occur (the rename would not fire).
    fn rename_conflict(&self, from: &str, to: &str, source: &str) -> Option<String> {
        let tree = self.tree(source);
        let (mut has_from, mut lines) = (false, Vec::new());
        for node in Self::of_kinds(&tree, self.rename_kinds) {
            if node.text() == from {
                has_from = true;
            } else if node.text() == to {
                lines.push(source[..node.start()].matches('\n').count() + 1);
            }
        }
        if !has_from || lines.is_empty() {
            return None;
        }
        lines.dedup();
        let shown: Vec<String> = lines.iter().take(5).map(usize::to_string).collect();
        let more = if lines.len() > 5 { ", …" } else { "" };
        Some(format!(
            "`{to}` already occurs in this file (line {}{more}), so renaming `{from}` to it merges two names",
            shown.join(", ")
        ))
    }

    /// `source` with every call to `function` replaced by `template`
    /// (`<lang>::call`).
    pub fn rewrite_calls(&self, function: &str, template: &str, source: &str) -> String {
        let mut edits: Vec<crate::Edit> = Vec::new();
        for call in self.calls_of(source) {
            // An outer call already rewritten takes the ones inside it.
            if call.callee != function
                || edits
                    .iter()
                    .any(|e| e.start <= call.range.start && call.range.end <= e.end)
            {
                continue;
            }
            let args: Vec<&str> = call.arguments.iter().map(String::as_str).collect();
            edits.push(crate::Edit::new(
                call.range.start,
                call.range.end,
                colab_core::render_call_template(template, function, &args),
            ));
        }
        crate::apply_edits(source, edits)
    }

    /// Every callee in `source`, as a `<lang>::call` target would spell it.
    pub fn callees(&self, source: &str) -> Vec<String> {
        self.calls_of(source)
            .into_iter()
            .map(|c| c.callee)
            .collect()
    }

    /// A conflict for each function the change from `before` to `after`
    /// made call itself more often than it did: a rewrite to a new helper
    /// that also rewrote the call inside that helper (`unified_diff(…)` →
    /// `change_diff(…)` inside `fn change_diff`) recurses for ever. Judged
    /// by name, functions and methods only, so it is silent when unsure.
    pub fn new_self_calls(&self, before: &str, after: &str) -> Vec<String> {
        let was = self.self_calls(before);
        self.self_calls(after)
            .into_iter()
            .filter(|(name, n)| *n > was.get(name).copied().unwrap_or(0))
            .map(|(name, _)| {
                format!(
                    "the rewrite makes `{name}` call itself, which it did not before: a match \
                     inside `{name}` became a call to it. Narrow the rule with `where not inside` \
                     that function, or allow the conflict if the recursion is meant"
                )
            })
            .collect()
    }

    /// How many calls each function or method in `source` makes to its own
    /// name (the callee's last path segment), by name.
    fn self_calls(&self, source: &str) -> std::collections::BTreeMap<String, usize> {
        fn walk(
            lang: &SourceLanguage,
            source: &str,
            decls: &[colab_core::symbols::Declaration],
            out: &mut std::collections::BTreeMap<String, usize>,
        ) {
            for decl in decls {
                if decl.kind.contains("function") || decl.kind.contains("method") {
                    let body = &source[decl.range.clone()];
                    let own = lang
                        .callees(body)
                        .iter()
                        .filter(|callee| is_self_call(callee, &decl.name))
                        .count();
                    *out.entry(decl.name.clone()).or_default() += own;
                }
                walk(lang, source, &decl.children, out);
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(self, source, &self.declarations(source), &mut out);
        out
    }

    /// For `LanguageBackend::analyse_duplicates` (`colab dedupe`), with the
    /// language's [`crate::dedupe::FlowKinds`].
    pub fn analyse_duplicates(
        &self,
        flow: &crate::dedupe::FlowKinds,
        places: &[colab_core::DuplicatePlace],
        threshold: u32,
    ) -> Result<colab_core::DuplicateAnalysis> {
        if places.len() < 2 {
            return Err(Error::Config(
                "a duplicate set needs two or more places".into(),
            ));
        }
        Ok(crate::dedupe::analyse(
            (self.pattern)().syntax.parser(),
            flow,
            places,
            threshold,
        ))
    }

    /// For `LanguageBackend::plan_duplicate_forward`, with the language's
    /// [`crate::dedupe::FlowKinds`].
    pub fn plan_duplicate_forward(
        &self,
        flow: &crate::dedupe::FlowKinds,
        places: &[colab_core::DuplicatePlace],
        keep: usize,
    ) -> Result<colab_core::DuplicatePlan> {
        Ok(crate::dedupe_plan::plan_forward(
            (self.pattern)().syntax.parser(),
            flow,
            places,
            keep,
        ))
    }

    /// For `LanguageBackend::plan_duplicate_extract`, with the language's
    /// [`crate::dedupe::FlowKinds`].
    pub fn plan_duplicate_extract(
        &self,
        flow: &crate::dedupe::FlowKinds,
        places: &[colab_core::DuplicatePlace],
        extracted: &[String],
        name: &str,
    ) -> Result<colab_core::DuplicatePlan> {
        Ok(crate::dedupe_plan::plan(
            (self.pattern)().syntax.parser(),
            flow,
            places,
            extracted,
            name,
        ))
    }

    /// For `LanguageBackend::generalize` (`colab.generalize`).
    pub fn generalize(&self, before: &str, after: &str) -> Result<Vec<colab_core::Generalized>> {
        crate::generalize::generalize(&(self.pattern)(), before, after)
            .map_err(|e| Error::Config(format!("{}: {e}", self.namespace)))
    }

    /// For `LanguageBackend::prose_ranges`.
    pub fn prose_ranges(&self, source: &str) -> Option<Vec<Range<usize>>> {
        let tree = self.tree(source);
        Some(
            Self::of_kinds(&tree, self.prose_kinds)
                .map(|n| n.range())
                .collect(),
        )
    }

    /// For `LanguageBackend::declarations`.
    pub fn declarations(&self, source: &str) -> Vec<Declaration> {
        match self.own {
            Some(own) => own.declarations(source),
            None => crate::declarations_in(&self.tree(source)),
        }
    }

    /// For `LanguageBackend::syntax_tree` (`colab ast`).
    pub fn syntax_tree(&self, input: AstInput<'_>) -> Result<SyntaxTree> {
        let (text, is_pattern) = match input {
            AstInput::Source(text) => (text, false),
            AstInput::Pattern(text) => (text, true),
        };
        let report = crate::pattern::describe(&(self.pattern)(), text, is_pattern)
            .map_err(|e| self.pattern_error(&e))?;
        Ok(SyntaxTree {
            tree: report.tree,
            has_error: report.has_error,
            context: report.context,
            prefilter: report.prefilter,
        })
    }

    fn pattern_error(&self, e: &str) -> Error {
        Error::UnsupportedOperation(format!("{}::pattern: {e}", self.namespace))
    }

    /// A `<lang>::symbol "from" { replace "to" }` rule.
    pub fn symbol_rename(&'static self, from: &str, to: &str) -> SymbolRename {
        SymbolRename {
            lang: self,
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    /// A `<lang>::call "function" { replace_call "template" }` rule.
    pub fn call_replace(&'static self, function: &str, template: &str) -> CallReplace {
        CallReplace {
            lang: self,
            function: function.to_string(),
            template: template.to_string(),
        }
    }

    /// A `<lang>::pattern` rule.
    pub fn compile_pattern(
        &'static self,
        pattern: &str,
        action: PatternAction,
        constraints: &[Constraint],
    ) -> Result<PatternOp> {
        let rule = PatternRule::compile(&(self.pattern)(), pattern, action, constraints)
            .map_err(|e| self.pattern_error(&e))?;
        let rule = match self.qualifiers {
            Some(qualifiers) => rule.with_qualifiers(qualifiers),
            None => rule,
        };
        Ok(PatternOp { lang: self, rule })
    }

    /// The floor's half of `LanguageBackend::build_rule`: `symbol`,
    /// `call` and `pattern`, and the standard rejection of anything else.
    /// A backend matches its own modules first and hands the rest here.
    pub fn build_rule<B: LanguageBackend + ?Sized>(
        &'static self,
        backend: &B,
        module: &str,
        spec: RuleSpec,
    ) -> Result<Box<dyn Operation>> {
        match (module, spec) {
            (
                "symbol",
                RuleSpec::Replace {
                    target,
                    replacement,
                },
            ) => Ok(Box::new(self.symbol_rename(&target, &replacement))),
            ("call", RuleSpec::ReplaceCall { target, template }) => {
                Ok(Box::new(self.call_replace(&target, &template)))
            }
            (
                "pattern",
                RuleSpec::Replace {
                    target,
                    replacement,
                },
            ) => Ok(Box::new(self.compile_pattern(
                &target,
                PatternAction::Replace(replacement),
                &[],
            )?)),
            ("pattern", RuleSpec::Delete { target }) => Ok(Box::new(self.compile_pattern(
                &target,
                PatternAction::Delete,
                &[],
            )?)),
            (
                "pattern",
                RuleSpec::Create {
                    target,
                    path,
                    template,
                },
            ) => Ok(Box::new(self.compile_pattern(
                &target,
                PatternAction::Create { path, template },
                &[],
            )?)),
            (other, spec) => Err(backend.unsupported(other, &spec)),
        }
    }

    /// `LanguageBackend::build_rule_where` for a source backend: patterns
    /// take every constraint, `symbol` and `call` a syntactic scope
    /// ([`crate::pattern::build_rule_where`]).
    pub fn build_rule_where<B: LanguageBackend + ?Sized>(
        &'static self,
        backend: &B,
        module: &str,
        spec: RuleSpec,
        constraints: &[Constraint],
    ) -> Result<Box<dyn Operation>> {
        crate::pattern::build_rule_where(backend, module, spec, constraints, |p, a, c| {
            Ok(Box::new(self.compile_pattern(p, a, c)?))
        })
    }
}

/// `<lang>::symbol`: rename an identifier and its in-file usages.
///
/// Syntactic: every node of [`SourceLanguage::rename_kinds`] whose text
/// equals `from`, in each file processed. No scope analysis.
#[derive(Debug)]
pub struct SymbolRename {
    lang: &'static SourceLanguage,
    pub from: String,
    pub to: String,
}

impl fmt::Display for SymbolRename {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}::symbol \"{}\" -> \"{}\"",
            self.lang.namespace, self.from, self.to
        )
    }
}

impl Operation for SymbolRename {
    fn is_file_relevant(&self, path: &Path) -> bool {
        self.lang.is_source(path)
    }

    fn apply(&self, source_code: &str) -> String {
        self.lang.rename(&self.from, &self.to, source_code)
    }

    fn prefilter(&self) -> Option<&str> {
        Some(&self.from)
    }

    fn near_miss_target(&self) -> Option<&str> {
        Some(&self.from)
    }

    fn observed_targets(&self, source: &str) -> Vec<String> {
        self.lang.identifiers(source)
    }

    fn conflicts(&self, before: &str, _after: &str) -> Vec<String> {
        self.lang
            .rename_conflict(&self.from, &self.to, before)
            .into_iter()
            .collect()
    }
}

/// `<lang>::call`: rewrite each call to `function` with `template`.
///
/// Matching is exact equality on the callee text, so `old_fn` and
/// `ns_old_fn` are distinct. A template that keeps the function name
/// matches its own output and wraps again on the next pass: templates
/// must rename the function to be re-runnable.
#[derive(Debug)]
pub struct CallReplace {
    lang: &'static SourceLanguage,
    pub function: String,
    pub template: String,
}

impl fmt::Display for CallReplace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}::call \"{}\" -> replace_call \"{}\"",
            self.lang.namespace, self.function, self.template
        )
    }
}

impl Operation for CallReplace {
    fn is_file_relevant(&self, path: &Path) -> bool {
        self.lang.is_source(path)
    }

    fn apply(&self, source_code: &str) -> String {
        self.lang
            .rewrite_calls(&self.function, &self.template, source_code)
    }

    fn prefilter(&self) -> Option<&str> {
        Some(&self.function)
    }

    fn near_miss_target(&self) -> Option<&str> {
        Some(&self.function)
    }

    fn observed_targets(&self, source: &str) -> Vec<String> {
        self.lang.callees(source)
    }

    fn conflicts(&self, before: &str, after: &str) -> Vec<String> {
        self.lang.new_self_calls(before, after)
    }
}

/// `<lang>::pattern`: a [`PatternRule`] on the language's files.
#[derive(Debug)]
pub struct PatternOp {
    lang: &'static SourceLanguage,
    rule: PatternRule,
}

impl PatternOp {
    /// The compiled rule.
    pub fn rule(&self) -> &PatternRule {
        &self.rule
    }
}

impl fmt::Display for PatternOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::{}", self.lang.namespace, self.rule)
    }
}

impl Operation for PatternOp {
    fn is_file_relevant(&self, path: &Path) -> bool {
        self.lang.is_source(path)
    }

    fn apply(&self, source_code: &str) -> String {
        self.rule.apply(source_code)
    }

    fn prefilter(&self) -> Option<&str> {
        self.rule.prefilter()
    }

    fn locate(&self, source: &str) -> Option<Vec<Located>> {
        Some(
            self.rule
                .find(source)
                .into_iter()
                .map(|f| Located::at(source, f.start, f.end, f.captures))
                .collect(),
        )
    }

    fn conflicts(&self, before: &str, after: &str) -> Vec<String> {
        let mut found = self.rule.conflicts(before, after);
        found.extend(self.lang.new_self_calls(before, after));
        found
    }

    fn creates(&self, path: &Path, source: &str) -> Vec<colab_core::Creation> {
        let dir = path.parent().unwrap_or(Path::new(""));
        self.rule
            .creates(source)
            .into_iter()
            .map(|(relative, text, line)| colab_core::Creation {
                path: normalize(&dir.join(relative)),
                text,
                line,
            })
            .collect()
    }

    fn why_unchanged(&self, source: &str) -> Option<String> {
        self.rule.why_unchanged(source)
    }

    fn advice(&self) -> Vec<String> {
        self.rule.advice()
    }
}

/// Whether `callee` calls the function or method named `name` itself: bare
/// (`name`), or through the item's own receiver or type (`self.name`,
/// `Self::name`, `this.name`, `$this->name`). Another value's method of the
/// same name (`LANG.name`, `inner.name`) is a delegation, not recursion.
fn is_self_call(callee: &str, name: &str) -> bool {
    let callee: String = callee.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(qualifier) = callee.strip_suffix(name) else {
        return false;
    };
    matches!(
        qualifier,
        "" | "self." | "Self::" | "self::" | "this." | "$this->" | "self->" | "static::"
    )
}

/// `path` with `.` dropped and each `..` taking the segment before it
/// back, so `./src/../lib/x.rs` reads `lib/x.rs`; a leading `..` stays.
fn normalize(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}
