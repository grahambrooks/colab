//! `colab dedupe`: for each set of duplicated code a detector found, can
//! it be extracted into one shared function, and if not, why not
//! ([`colab_core::duplicates`]). Read-only.
//!
//! Input is JSON, either a list of sets as Atrium sends them
//! (`{"threshold": 6, "sets": [{"places": [{"path", "startLine",
//! "endLine"}]}]}`) or mimeo's own report (`mimeo -f json`: `schema`
//! `mimeo/1`, `sets[].blocks[]` with `path`, `start`, `end`, `subsumed`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use clap::Parser;
use colab_core::duplicates::unblock_hint;
use colab_core::{
    BackendRegistry, DuplicateAnalysis, DuplicateFinding, DuplicatePlace, DuplicateVerdict, Error,
    Result,
};
use serde_json::{Value, json};

use super::{FindFormat, default_backends, io_to_error, print_json};

/// Simian's and mimeo's default minimum run, in lines.
const DEFAULT_THRESHOLD: u32 = 6;

#[derive(Parser, Debug)]
pub(super) struct DedupeArgs {
    /// The sets, as JSON (`-` for stdin): Atrium's `{"sets": [{"places":
    /// [{"path", "startLine", "endLine"}]}]}` or mimeo's `-f json` report.
    pub(super) input: PathBuf,

    /// Minimum run in lines once snapped to whole statements; default:
    /// the input's `threshold` (mimeo's `options.threshold`), else 6.
    #[arg(long)]
    pub(super) threshold: Option<u32>,

    /// Directory that relative paths in the input resolve against.
    #[arg(short = 'C', long = "change-dir")]
    pub(super) change_dir: Option<PathBuf>,

    /// `human`: a line per set and a summary. `json`: one document.
    #[arg(long, value_enum, default_value_t = FindFormat::Human)]
    pub(super) format: FindFormat,
}

/// One set as read: its places' paths and 1-based lines.
struct InputSet {
    places: Vec<(PathBuf, u32, u32)>,
}

fn parse_input(value: &Value) -> Result<(Vec<InputSet>, Option<u32>)> {
    let bad = |what: &str| Error::Config(format!("`colab dedupe`: {what}"));
    let sets = value
        .get("sets")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("the input has no `sets` array"))?;
    let mimeo = value.get("schema").and_then(Value::as_str) == Some("mimeo/1");
    let threshold = if mimeo {
        value.pointer("/options/threshold")
    } else {
        value.get("threshold")
    }
    .and_then(Value::as_u64)
    .map(|t| u32::try_from(t).unwrap_or(u32::MAX));
    let (list, path, start, end) = if mimeo {
        ("blocks", "path", "start", "end")
    } else {
        ("places", "path", "startLine", "endLine")
    };
    let mut out = Vec::new();
    for set in sets {
        let mut places = Vec::new();
        for p in set
            .get(list)
            .and_then(Value::as_array)
            .ok_or_else(|| bad(&format!("a set has no `{list}` array")))?
        {
            if p.get("subsumed").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let field = |name: &str| {
                p.get(name)
                    .and_then(Value::as_u64)
                    .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                    .ok_or_else(|| bad(&format!("a place has no `{name}`")))
            };
            let file = p
                .get(path)
                .and_then(Value::as_str)
                .ok_or_else(|| bad("a place has no `path`"))?;
            places.push((PathBuf::from(file), field(start)?, field(end)?));
        }
        out.push(InputSet { places });
    }
    Ok((out, threshold))
}

/// The backend for `path`: the one whose fence names hold its extension.
fn backend_for<'r>(
    backends: &'r BackendRegistry,
    path: &Path,
) -> Option<&'r dyn colab_core::LanguageBackend> {
    let ext = path.extension()?.to_str()?;
    backends.languages().into_iter().find_map(|lang| {
        let b = backends.get(lang)?;
        (lang == ext || b.fence_names().contains(&ext)).then_some(b)
    })
}

/// A refusal made here, before any backend sees the set.
fn refused(verdict: DuplicateVerdict, reason: &'static str, detail: String) -> DuplicateAnalysis {
    DuplicateAnalysis {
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
    }
}

fn analyse_set(backends: &BackendRegistry, set: &InputSet, threshold: u32) -> DuplicateAnalysis {
    let langs: Vec<Option<&str>> = set
        .places
        .iter()
        .map(|(p, _, _)| backend_for(backends, p).map(colab_core::LanguageBackend::lang))
        .collect();
    if langs.iter().any(|l| *l != langs[0]) {
        return refused(
            DuplicateVerdict::NavigateOnly,
            "cross_language",
            "the places are in different languages".into(),
        );
    }
    let Some(backend) = backend_for(backends, &set.places[0].0) else {
        return refused(
            DuplicateVerdict::NavigateOnly,
            "unsupported_language",
            format!("no colab backend reads {}", set.places[0].0.display()),
        );
    };
    let mut places = Vec::new();
    for (path, start_line, end_line) in &set.places {
        match fs::read_to_string(path) {
            Ok(source) => places.push(DuplicatePlace {
                path: path.clone(),
                source,
                start_line: *start_line,
                end_line: *end_line,
            }),
            Err(e) => {
                return refused(
                    DuplicateVerdict::Blocked,
                    "stale",
                    format!("{}: {e}", path.display()),
                );
            }
        }
    }
    match backend.analyse_duplicates(&places, threshold) {
        Ok(a) => a,
        Err(Error::UnsupportedOperation(detail)) => refused(
            DuplicateVerdict::NavigateOnly,
            "unsupported_language",
            detail,
        ),
        Err(e) => refused(DuplicateVerdict::Blocked, "stale", e.to_string()),
    }
}

fn finding_json(f: &DuplicateFinding, set: &InputSet) -> Value {
    json!({
        "reason": f.reason,
        "detail": f.detail,
        "unblock": unblock_hint(f.reason),
        "evidence": f.evidence.iter().map(|e| json!({
            "path": set.places[e.place].0,
            "line": e.line,
            "column": e.column,
            "text": e.text,
        })).collect::<Vec<_>>(),
    })
}

fn analysis_json(index: usize, set: &InputSet, a: &DuplicateAnalysis) -> Value {
    json!({
        "set": index + 1,
        "verdict": a.verdict.as_str(),
        "scope": a.scope,
        "shape": a.shape,
        "refusal": a.refusal.as_ref().map(|f| finding_json(f, set)),
        "places": set.places.iter().enumerate().map(|(i, (path, start, end))| json!({
            "path": path,
            "startLine": start,
            "endLine": end,
            "snapped": a.snapped.get(i).map(|(s, e)| json!({"startLine": s, "endLine": e})),
            "enclosing": a.enclosing.get(i).cloned().flatten(),
        })).collect::<Vec<_>>(),
        "inTests": a.in_tests,
        "parameters": a.parameters.iter().map(|p| json!({"name": p.name, "values": p.values})).collect::<Vec<_>>(),
        "returns": a.returns,
        "itemNames": a.item_names,
        "fallbackBlockers": a.fallback_blockers.iter().map(|f| finding_json(f, set)).collect::<Vec<_>>(),
    })
}

/// Counts: candidates (and how many the fallback could plan), refusals by
/// reason.
fn summary(results: &[DuplicateAnalysis]) -> Value {
    let mut blocked: BTreeMap<&str, usize> = BTreeMap::new();
    let mut navigate: BTreeMap<&str, usize> = BTreeMap::new();
    let mut needs_server: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut candidates, mut fallback_ready) = (0, 0);
    for a in results {
        match (a.verdict, &a.refusal) {
            (DuplicateVerdict::Candidate, _) => {
                candidates += 1;
                if a.fallback_blockers.is_empty() {
                    fallback_ready += 1;
                }
                for f in &a.fallback_blockers {
                    *needs_server.entry(f.reason).or_default() += 1;
                }
            }
            (DuplicateVerdict::Blocked, Some(f)) => *blocked.entry(f.reason).or_default() += 1,
            (DuplicateVerdict::NavigateOnly, Some(f)) => {
                *navigate.entry(f.reason).or_default() += 1;
            }
            _ => {}
        }
    }
    json!({
        "sets": results.len(),
        "candidates": candidates,
        "fallbackReady": fallback_ready,
        "needsLanguageServer": needs_server,
        "blocked": blocked,
        "navigateOnly": navigate,
    })
}

fn counts(map: &Value) -> String {
    map.as_object().map_or_default(|m| {
        m.iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

fn total(map: &Value) -> u64 {
    map.as_object()
        .map_or(0, |m| m.values().filter_map(Value::as_u64).sum())
}

fn short(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn human_line(index: usize, set: &InputSet, a: &DuplicateAnalysis) -> String {
    let at: Vec<String> = set
        .places
        .iter()
        .enumerate()
        .map(|(i, (p, s, e))| {
            let (s, e) = a.snapped.get(i).copied().unwrap_or((*s, *e));
            format!("{}:{s}-{e}", short(p))
        })
        .collect();
    let mut line = format!("#{} {} {}", index + 1, a.verdict.as_str(), at.join(" "));
    match (&a.refusal, a.verdict) {
        (Some(f), _) => {
            let _ = write!(line, " — {}: {}", f.reason, f.detail);
            let ev: Vec<String> = f
                .evidence
                .iter()
                .map(|e| {
                    format!(
                        "{}:{}:{} \"{}\"",
                        short(&set.places[e.place].0),
                        e.line,
                        e.column,
                        e.text
                    )
                })
                .collect();
            if !ev.is_empty() {
                let _ = write!(line, " [{}]", ev.join(" vs "));
            }
        }
        (None, _) => {
            let _ = write!(line, " {} {}", a.scope, a.shape.unwrap_or(""));
            if a.in_tests {
                line += " (tests)";
            }
            let params: Vec<String> = a
                .parameters
                .iter()
                .map(|p| {
                    if p.values.iter().all(|v| *v == p.values[0]) {
                        p.name.clone()
                    } else {
                        format!("{}={}", p.name, p.values.join("|"))
                    }
                })
                .collect();
            let _ = write!(line, " params [{}]", params.join(", "));
            if !a.returns.is_empty() {
                let _ = write!(line, " returns [{}]", a.returns.join(", "));
            }
            if !a.item_names.is_empty() {
                let _ = write!(line, " names [{}]", a.item_names.join("|"));
            }
            if !a.fallback_blockers.is_empty() {
                let b: Vec<&str> = a.fallback_blockers.iter().map(|f| f.reason).collect();
                let _ = write!(line, " needs a language server ({})", b.join(", "));
            }
        }
    }
    line
}

pub(super) fn run_dedupe(args: DedupeArgs) -> Result<u8> {
    let text = if args.input.as_os_str() == "-" {
        let mut s = String::new();
        io::stdin().read_to_string(&mut s).map_err(io_to_error)?;
        s
    } else {
        fs::read_to_string(&args.input).map_err(|source| Error::Io {
            path: Some(args.input.clone()),
            source,
        })?
    };
    if let Some(dir) = &args.change_dir {
        std::env::set_current_dir(dir).map_err(|source| Error::Io {
            path: Some(dir.clone()),
            source,
        })?;
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| Error::Config(format!("`colab dedupe`: the input is not JSON: {e}")))?;
    let (sets, input_threshold) = parse_input(&value)?;
    let threshold = args
        .threshold
        .or(input_threshold)
        .unwrap_or(DEFAULT_THRESHOLD);
    let backends = default_backends();
    let sets: Vec<InputSet> = sets.into_iter().filter(|s| s.places.len() > 1).collect();
    let results: Vec<DuplicateAnalysis> = sets
        .iter()
        .map(|s| analyse_set(&backends, s, threshold))
        .collect();
    let summary = summary(&results);
    match args.format {
        FindFormat::Json => print_json(&json!({
            "threshold": threshold,
            "sets": sets.iter().zip(&results).enumerate()
                .map(|(i, (s, a))| analysis_json(i, s, a)).collect::<Vec<_>>(),
            "summary": summary,
        })),
        FindFormat::Human => {
            let mut out = io::stdout().lock();
            for (i, (s, a)) in sets.iter().zip(&results).enumerate() {
                writeln!(out, "{}", human_line(i, s, a)).map_err(io_to_error)?;
            }
            writeln!(
                out,
                "\n{} sets: {} candidates ({} the fallback can plan; need a language server: {}), \
                 {} blocked ({}), {} navigation only ({})",
                results.len(),
                summary["candidates"],
                summary["fallbackReady"],
                counts(&summary["needsLanguageServer"]),
                total(&summary["blocked"]),
                counts(&summary["blocked"]),
                total(&summary["navigateOnly"]),
                counts(&summary["navigateOnly"]),
            )
            .map_err(io_to_error)?;
            Ok(0)
        }
    }
}
