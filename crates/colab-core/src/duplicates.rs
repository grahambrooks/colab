//! What [`LanguageBackend::analyse_duplicates`](crate::LanguageBackend::analyse_duplicates)
//! makes of one set of duplicated code: can it be extracted into one
//! shared function, and if not, why not.
//!
//! A detector (mimeo, Simian, a user's selection) finds runs of lines
//! that look alike. Its match is lenient: it ignores case, modifiers and
//! braces, and its runs ignore syntax. The analysis replaces that with an
//! exact comparison on the syntax trees, so every set ends with a verdict
//! and, when it can't be extracted, a reason from one fixed vocabulary
//! with the evidence (the places' own text where they differ).
//!
//! The analysis is syntactic. It says whether the copies are the same code
//! up to values that become parameters, and what a planner without data
//! flow analysis could not move (`fallback_blockers`). Whether a language
//! server's extract applies, and where the shared code goes, are the
//! caller's to decide: that is why a set that passes is a `candidate`,
//! not "ready".

use std::path::PathBuf;

/// One place of a duplicate set, with its file's whole text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicatePlace {
    pub path: PathBuf,
    /// The file's text as it is now (an open buffer's, if it has one).
    pub source: String,
    /// 1-based, inclusive.
    pub start_line: u32,
    pub end_line: u32,
}

/// The analysis's verdict for one set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateVerdict {
    /// The copies are the same code up to parameters: extraction can be
    /// planned (by a language server, or by the fallback if
    /// `fallback_blockers` is empty).
    Candidate,
    /// It can't be extracted as the code stands: see `refusal`.
    Blocked,
    /// Out of scope for extraction (tests mixed with code, an unsupported
    /// language): see `refusal`.
    NavigateOnly,
}

impl DuplicateVerdict {
    /// The wire name, `snake_case`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Blocked => "blocked",
            Self::NavigateOnly => "navigate_only",
        }
    }
}

/// Where in one place a finding points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateEvidence {
    /// Index into the set's places.
    pub place: usize,
    /// 1-based.
    pub line: u32,
    /// 1-based, in characters.
    pub column: u32,
    /// The text there, shortened.
    pub text: String,
}

/// A reason, from the fixed vocabulary, with what it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateFinding {
    /// `stale`, `not_syntactic`, `too_small`, `macro_boundary`, `differs`,
    /// `test_and_production`, `unsupported_language`, `early_exit`,
    /// `mutates_outer`, `too_many_outputs`.
    pub reason: &'static str,
    /// One sentence about this case.
    pub detail: String,
    pub evidence: Vec<DuplicateEvidence>,
}

/// One parameter the shared code would take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateParameter {
    /// A free variable's own name, or `p1`, `p2`, … for a value that
    /// differs between the places.
    pub name: String,
    /// Its value at each place, in the places' order.
    pub values: Vec<String>,
}

/// The analysis of one set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateAnalysis {
    pub verdict: DuplicateVerdict,
    /// Why it is blocked or navigation only.
    pub refusal: Option<DuplicateFinding>,
    /// `same_function`, `same_type`, `same_file` or `multi_file`, from the
    /// places' paths and enclosing declarations.
    pub scope: &'static str,
    /// `statements` (a run inside one block) or `items` (whole
    /// declarations), once the places are snapped.
    pub shape: Option<&'static str>,
    /// Each place snapped inward to whole syntax nodes: 1-based lines.
    pub snapped: Vec<(u32, u32)>,
    /// Each place's enclosing declarations, outermost first
    /// (`impl Foo / fn bar`), if any.
    pub enclosing: Vec<Option<String>>,
    /// Every place is test code: the shared code belongs in a test helper.
    pub in_tests: bool,
    /// Values that differ, then free variables.
    pub parameters: Vec<DuplicateParameter>,
    /// Locals the run declares and the code after it uses: what the shared
    /// function would return.
    pub returns: Vec<String>,
    /// For `items`: each place's item name, when they differ (the merge
    /// keeps one).
    pub item_names: Vec<String>,
    /// What a planner without data flow analysis can't move: `early_exit`,
    /// `mutates_outer`, `too_many_outputs`. A language server's extract
    /// may still handle them.
    pub fallback_blockers: Vec<DuplicateFinding>,
    /// Where each difference and each free variable is in each place, for
    /// showing the copies side by side. Every difference found, even past
    /// the first that blocks.
    pub marks: Vec<DuplicateMark>,
    /// For each place, the 1-based line each snapped statement (or item)
    /// starts on: copies laid out differently align at these.
    pub anchors: Vec<Vec<u32>>,
}

impl DuplicateAnalysis {
    /// A set refused before any comparison: no places snapped, no marks.
    pub fn refused(verdict: DuplicateVerdict, reason: &'static str, detail: String) -> Self {
        Self {
            verdict,
            refusal: Some(DuplicateFinding {
                reason,
                detail,
                evidence: Vec::new(),
            }),
            scope: "multi_file",
            shape: None,
            snapped: Vec::new(),
            enclosing: Vec::new(),
            in_tests: false,
            parameters: Vec::new(),
            returns: Vec::new(),
            item_names: Vec::new(),
            fallback_blockers: Vec::new(),
            marks: Vec::new(),
            anchors: Vec::new(),
        }
    }
}

/// What a mark is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateMarkKind {
    /// A value that differs between the places: a parameter.
    Parameter,
    /// A variable the run reads but doesn't declare: a parameter too, the
    /// same in every place.
    Free,
    /// A difference that can't be a parameter.
    Blocking,
}

impl DuplicateMarkKind {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parameter => "parameter",
            Self::Free => "free",
            Self::Blocking => "blocking",
        }
    }
}

/// One marked span in one place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMark {
    /// Index into the set's places.
    pub place: usize,
    /// Bytes of that place's source.
    pub range: std::ops::Range<usize>,
    pub kind: DuplicateMarkKind,
    /// The parameter's name, or why the difference blocks.
    pub label: String,
}

/// One edit to the set's file: bytes of its text as it was, and what
/// replaces them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateEdit {
    pub range: std::ops::Range<usize>,
    pub text: String,
}

/// The plan for extracting one set (phase R1, within one file): each place
/// becomes a call, and the shared function is added once. Built from a
/// language server's own extract at every place
/// ([`LanguageBackend::plan_duplicate_extract`](crate::LanguageBackend::plan_duplicate_extract)),
/// so the server decides the signature, borrows and returns; the plan
/// checks every place agrees on them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicatePlan {
    /// Against the file's text as it was, in order, not overlapping.
    pub edits: Vec<DuplicateEdit>,
    /// The shared function as it will read, named as asked.
    pub function: String,
    /// Each place's call as it will read, its whole lines, in the places'
    /// order.
    pub calls: Vec<String>,
    /// The whole file after the edits.
    pub result: String,
    /// Why it can't be planned: `multi_file`, `extract_failed`,
    /// `signatures_differ`, `overlap`, `not_syntactic`. With a refusal the
    /// other fields are empty.
    pub refusal: Option<DuplicateFinding>,
    /// A plan across files (a merge by re-export): each file's edits and
    /// text after them; `edits` and `result` stay empty then.
    pub files: Vec<DuplicateFileEdits>,
    /// For each place, the byte ranges in its file of every name its copy
    /// refers to (callees, paths, types, macros, methods), in the same
    /// order for every place: the caller asks a language server where each
    /// resolves and refuses if copies resolve the same text differently.
    pub resolve: Vec<Vec<std::ops::Range<usize>>>,
    /// For statements, each place's enclosing function (bytes): a name
    /// defined there but outside the copy is a local that becomes a
    /// parameter, the same in every copy by its name, not its place.
    /// Empty for whole items.
    pub scopes: Vec<std::ops::Range<usize>>,
}

/// One file's part of a plan across files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateFileEdits {
    pub path: PathBuf,
    /// Against the file's text as it was, in order, not overlapping.
    pub edits: Vec<DuplicateEdit>,
    /// The whole file after the edits.
    pub result: String,
}

impl DuplicatePlan {
    /// A plan refused, with the reason and one sentence.
    pub fn refused(reason: &'static str, detail: String) -> Self {
        Self {
            edits: Vec::new(),
            function: String::new(),
            calls: Vec::new(),
            result: String::new(),
            refusal: Some(DuplicateFinding {
                reason,
                detail,
                evidence: Vec::new(),
            }),
            files: Vec::new(),
            resolve: Vec::new(),
            scopes: Vec::new(),
        }
    }
}

/// The fixed hint for a reason: what would have to change for the set to
/// be extracted. Never written per case.
pub fn unblock_hint(reason: &str) -> &'static str {
    match reason {
        "stale" => "the file changed since the search: run the search again",
        "not_syntactic" => {
            "the copies don't cover the same whole statements or declarations: \
             select the shared statements by hand"
        }
        "too_small" => {
            "once trimmed to whole statements, too little is left to be worth a function"
        }
        "macro_boundary" => "a copy starts or ends inside a macro call",
        "differs" => {
            "the copies differ in more than values (a name, an operator, a type or a statement): \
             they are similar code, not the same code"
        }
        "test_and_production" => "some copies are tests and some aren't: extract within one side",
        "unsupported_language" => "colab can't analyse this language's duplicates yet",
        "cross_language" => "the copies are in different languages: no one function can serve both",
        "multi_file" => {
            "extracting across files comes later: this step plans copies within one file"
        }
        "extract_failed" => {
            "the language server's extract didn't add exactly one function at a copy: \
             try that copy's extract by hand"
        }
        "signatures_differ" => {
            "the language server gives the copies different functions (a type, a borrow or a \
             return differs): they need different signatures"
        }
        "overlap" => "the copies share lines, or their edits overlap: nothing can be planned",
        "cannot_move" => {
            "a method moves into a free function only when it doesn't depend on its type (no \
             `self`, `Self` or impl generics), takes plain parameters, and its name is free at \
             the top of the file"
        }
        "declarations" => "lists of module declarations or imports aren't code to share",
        "rule" => {
            "the change would break a tropism rule or close a dependency cycle: keep the other \
             copy instead, or change the rule"
        }
        "resolves_differently" => {
            "the copies' text names different items in their files (a helper, a type, a \
             trait): they look the same but aren't"
        }
        "early_exit" => {
            "a `return`, `?`, `break` or `continue` leaves the run: only a language server's \
             extract can move it"
        }
        "mutates_outer" => {
            "the run assigns a variable declared before it: only a language server's extract \
             can pass it by reference"
        }
        "too_many_outputs" => "the run declares several variables used after it",
        _ => "",
    }
}
