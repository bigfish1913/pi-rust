//! Mirrors `packages/agent/src/harness/tools/edit-diff.ts` — the diff/fuzzy/apply
//! engine backing the `edit` tool.
//!
//! Pipeline: `strip_bom` → match in LF and normalized views → validate the
//! entire batch → splice replacements into the original content, restoring
//! line endings only in new text → `generate_diff_string` + `generate_unified_patch`.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use similar::{DiffTag, TextDiff};
use tokio_util::sync::CancellationToken;
use unicode_normalization::char::{canonical_combining_class, compose, decompose_compatible};
use unicode_normalization::UnicodeNormalization;

use crate::env::check_cancel_file;
use crate::error::{FileError, FileErrorCode};

/// Time budget for the mutation preview's shared line search and rendering.
pub const DIFF_TIME_BUDGET: Duration = Duration::from_millis(250);

/// Combined byte limit for the two inputs to a mutation preview.
pub(super) const MAX_DIFF_INPUT_BYTES: usize = 2 * 1024 * 1024;

/// Combined UTF-8 size of the display diff and unified patch.
const MAX_DIFF_OUTPUT_BYTES: usize = 256 * 1024;

pub(super) fn diff_skipped(reason: &str) -> Value {
    json!({ "diff_skipped": reason })
}

/// Build optional details only after the mutation has succeeded. A failed,
/// oversized or cancelled preview leaves the successful write result intact.
pub(super) async fn mutation_diff_details(
    path: String,
    old: String,
    new: String,
    cancel: &CancellationToken,
) -> Value {
    if cancel.is_cancelled() {
        return diff_skipped("cancelled");
    }
    if old.len().saturating_add(new.len()) > MAX_DIFF_INPUT_BYTES {
        return diff_skipped("content_too_large");
    }

    if old == new {
        return json!({
            "diff": "",
            "patch": "",
            "first_changed_line": null,
            "line_changes": { "added": 0, "removed": 0 },
        });
    }

    let worker_cancel = cancel.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        render_mutation_preview(&path, &old, &new, &worker_cancel)
    });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            worker.abort();
            diff_skipped("cancelled")
        }
        result = &mut worker => match result {
            Ok(details) => details,
            Err(error) => {
                tracing::warn!(%error, "file mutation preview task failed");
                diff_skipped("diff_task_failed")
            }
        },
    }
}

fn render_mutation_preview(path: &str, old: &str, new: &str, cancel: &CancellationToken) -> Value {
    if cancel.is_cancelled() {
        return diff_skipped("cancelled");
    }
    let started = Instant::now();
    let deadline = started + DIFF_TIME_BUDGET;
    let parts = TextDiff::configure()
        .deadline(deadline)
        .diff_lines(old, new);
    if started.elapsed() > DIFF_TIME_BUDGET {
        return diff_skipped("timeout");
    }

    let mut added = 0;
    let mut removed = 0;
    for op in parts.ops() {
        if op.tag() != DiffTag::Equal {
            added += op.new_range().len();
            removed += op.old_range().len();
        }
    }
    let line_changes = json!({ "added": added, "removed": removed });
    let mut output = PreviewBuffer {
        text: String::new(),
        remaining: MAX_DIFF_OUTPUT_BYTES,
        started,
        cancel,
        failure: None,
    };
    let result = (|| -> Result<_, fmt::Error> {
        write_display_diff(&mut output, &parts, 4)?;
        let display = std::mem::take(&mut output.text);
        write_unified_patch(&mut output, path, old, new, &parts, Some(deadline))?;
        Ok((display, std::mem::take(&mut output.text)))
    })();
    match result {
        Ok((diff, patch)) => json!({
            "diff": diff,
            "patch": patch,
            "first_changed_line": first_changed_line(&parts),
            "line_changes": line_changes,
        }),
        Err(_) => json!({
            "diff_skipped": output.failure.unwrap_or("diff_task_failed"),
            "line_changes": line_changes,
        }),
    }
}

struct PreviewBuffer<'a> {
    text: String,
    remaining: usize,
    started: Instant,
    cancel: &'a CancellationToken,
    failure: Option<&'static str>,
}

impl fmt::Write for PreviewBuffer<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let failure = if self.cancel.is_cancelled() {
            Some("cancelled")
        } else if self.started.elapsed() > DIFF_TIME_BUDGET {
            Some("timeout")
        } else if text.len() > self.remaining {
            Some("output_too_large")
        } else {
            None
        };
        if let Some(reason) = failure {
            self.failure = Some(reason);
            return Err(fmt::Error);
        }
        self.remaining -= text.len();
        self.text.push_str(text);
        Ok(())
    }
}

/// Result of [`strip_bom`].
pub struct BomResult<'a> {
    pub bom: &'static str,
    pub text: &'a str,
}

/// Strip a leading U+FEFF BOM. Mirrors `stripBom` (returns the BOM string +
/// the text without it).
pub fn strip_bom(content: &str) -> BomResult<'_> {
    const BOM: &str = "\u{FEFF}";
    if let Some(rest) = content.strip_prefix(BOM) {
        BomResult {
            bom: BOM,
            text: rest,
        }
    } else {
        BomResult {
            bom: "",
            text: content,
        }
    }
}

/// Detect the dominant line ending: `\r\n` or `\n`. Mirrors `detectLineEnding`.
/// Lone `\r` is treated as `\n` (the normalizer maps both to `\n`).
pub fn detect_line_ending(content: &str) -> &'static str {
    let first_crlf = content.find("\r\n");
    let first_lf = content.find('\n');
    match (first_crlf, first_lf) {
        (None, None) => "\n",
        (Some(_), None) => "\n",
        (Some(crlf), Some(lf)) => {
            if crlf <= lf {
                "\r\n"
            } else {
                "\n"
            }
        }
        (None, Some(_)) => "\n",
    }
}

/// `\r\n` and lone `\r` → `\n`. Mirrors `normalizeToLF`.
pub fn normalize_to_lf(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_owned()
    }
}

/// `\n` → `ending`. Mirrors `restoreLineEndings`.
pub fn restore_line_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

/// NFKC + per-line trimEnd + smart-quote/dash/space normalization. Mirrors
/// `normalizeForFuzzyMatch`.
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().collect();
    let mut out = String::with_capacity(nfkc.len());
    for (index, line) in nfkc.split('\n').enumerate() {
        if index != 0 {
            out.push('\n');
        }
        for c in line.trim_end().chars() {
            out.push(fuzzy_char(c));
        }
    }
    out
}

fn fuzzy_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
        | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
        | '\u{3000}' => ' ',
        other => other,
    }
}

/// Result of [`fuzzy_find_text`].
#[derive(Clone)]
pub struct FuzzyMatchResult {
    pub found: bool,
    pub index: usize,
    pub match_length: usize,
    pub used_fuzzy_match: bool,
    /// The content to splice into (original when exact, normalized when fuzzy).
    pub content_for_replacement: String,
}

/// Find `old_text` in `content`: exact first, then fuzzy-normalized. Mirrors
/// `fuzzyFindText`.
pub fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatchResult {
    if let Some(idx) = content.find(old_text) {
        return FuzzyMatchResult {
            found: true,
            index: idx,
            match_length: old_text.len(),
            used_fuzzy_match: false,
            content_for_replacement: content.to_string(),
        };
    }
    let fuzzy_old = normalize_for_fuzzy_match(old_text);
    if !fuzzy_old.trim().is_empty() {
        let fuzzy_content = normalize_for_fuzzy_match(content);
        if let Some(idx) = fuzzy_content.find(&fuzzy_old) {
            return FuzzyMatchResult {
                found: true,
                index: idx,
                match_length: fuzzy_old.len(),
                used_fuzzy_match: true,
                content_for_replacement: fuzzy_content,
            };
        }
    }
    FuzzyMatchResult {
        found: false,
        index: usize::MAX,
        match_length: 0,
        used_fuzzy_match: false,
        content_for_replacement: content.to_string(),
    }
}

/// Count occurrences of `old_text` in `content` (both fuzzy-normalized). Mirrors
/// `countOccurrences`.
pub fn count_occurrences(content: &str, old_text: &str) -> usize {
    let fc = normalize_for_fuzzy_match(content);
    let fo = normalize_for_fuzzy_match(old_text);
    if fo.is_empty() {
        return 0;
    }
    fc.matches(&fo).count()
}

/// A single replacement `{ old_text, new_text }`.
#[derive(Clone)]
pub struct ReplaceEdit {
    pub old_text: String,
    pub new_text: String,
}

/// A matched replacement ready to apply.
struct MatchedEdit<'a> {
    edit_index: usize,
    match_index: usize,
    match_length: usize,
    new_text: &'a str,
}

struct NormalizedEdit {
    old_text: String,
    fuzzy_old_text: String,
    new_text: String,
    exact_match: Option<usize>,
}

/// Result of [`apply_edits_to_normalized_content`].
#[derive(Debug)]
pub struct ApplyResult {
    pub base_content: String,
    pub new_content: String,
    pub used_fuzzy_match: bool,
}

/// Empty-`old_text` / not-found / duplicate / overlap / no-change → `Err`.
/// Mirrors `applyEditsToNormalizedContent`.
pub fn apply_edits_to_normalized_content(
    normalized_content: &str,
    edits: &[ReplaceEdit],
    path: &str,
) -> Result<ApplyResult, FileError> {
    let (new_content, used_fuzzy_match) =
        apply_edits_with_cancel(normalized_content, edits, path, None)?;
    Ok(ApplyResult {
        base_content: normalized_content.to_owned(),
        new_content,
        used_fuzzy_match,
    })
}

pub(super) fn apply_edits_with_cancel(
    content: &str,
    edits: &[ReplaceEdit],
    path: &str,
    cancel: Option<&CancellationToken>,
) -> Result<(String, bool), FileError> {
    check_cancel_file(cancel, Some(path))?;
    let total = edits.len();
    let normalized_content = normalize_to_lf(content);
    check_cancel_file(cancel, Some(path))?;
    let fuzzy_content = normalize_for_fuzzy_match(&normalized_content);
    let mut matched_edits = Vec::with_capacity(total);
    let mut failures = EditFailures::default();
    let mut line_spans = None;
    let mut normalized_edits = Vec::with_capacity(total);
    for edit in edits {
        check_cancel_file(cancel, Some(path))?;
        let old_text = normalize_to_lf(&edit.old_text);
        normalized_edits.push(NormalizedEdit {
            fuzzy_old_text: normalize_for_fuzzy_match(&old_text),
            exact_match: normalized_content.find(&old_text),
            old_text,
            new_text: normalize_to_lf(&edit.new_text),
        });
    }
    // Preserve the native batch-wide matching view: one fuzzy hit switches
    // every edit to the normalized base, even those with literal hits in the
    // LF view. Selection happens before mapping any match to source bytes.
    let mut used_fuzzy_match = false;
    for edit in &normalized_edits {
        check_cancel_file(cancel, Some(path))?;
        if edit.exact_match.is_none()
            && !edit.fuzzy_old_text.trim().is_empty()
            && fuzzy_content.contains(&edit.fuzzy_old_text)
        {
            used_fuzzy_match = true;
            break;
        }
    }
    let replacement_base = if used_fuzzy_match {
        fuzzy_content.as_str()
    } else {
        normalized_content.as_str()
    };
    // Match the native duplicate-counting view too (normalization of the
    // chosen base, not a per-edit choice of exact versus normalized hits).
    let duplicate_base = if used_fuzzy_match {
        Cow::Owned(normalize_for_fuzzy_match(replacement_base))
    } else {
        Cow::Borrowed(fuzzy_content.as_str())
    };
    for (i, edit) in normalized_edits.iter().enumerate() {
        check_cancel_file(cancel, Some(path))?;
        if edit.old_text.is_empty() {
            failures.push(i, FileErrorCode::Invalid, || {
                empty_old_text_error(path, i, total)
            });
            continue;
        }
        let exact = if used_fuzzy_match {
            replacement_base.find(&edit.old_text)
        } else {
            edit.exact_match
        };
        let matched = exact.map(|idx| (idx, edit.old_text.len())).or_else(|| {
            if used_fuzzy_match && !edit.fuzzy_old_text.trim().is_empty() {
                replacement_base
                    .find(&edit.fuzzy_old_text)
                    .map(|idx| (idx, edit.fuzzy_old_text.len()))
            } else {
                None
            }
        });
        let Some((match_index, match_length)) = matched else {
            failures.push(i, FileErrorCode::NotFound, || {
                format!(
                    "{}{}",
                    not_found_error(path, i, total),
                    closest_match_context(&normalized_content, &edit.old_text, cancel),
                )
            });
            continue;
        };
        if !edit.fuzzy_old_text.is_empty() {
            let occurrences = duplicate_base.matches(&edit.fuzzy_old_text).count();
            if occurrences > 1 {
                failures.push(i, FileErrorCode::Invalid, || {
                    format!(
                        "{}{}",
                        duplicate_error(path, i, total, occurrences),
                        duplicate_match_context(
                            &normalized_content,
                            &fuzzy_content,
                            &edit.fuzzy_old_text
                        ),
                    )
                });
                continue;
            }
        }
        let hit = match_index..match_index + match_length;
        let span = if used_fuzzy_match {
            let (original_lines, fuzzy_lines) = line_spans.get_or_insert_with(|| {
                (
                    get_line_spans(&normalized_content),
                    get_line_spans(&fuzzy_content),
                )
            });
            let Some(span) = original_span(
                &normalized_content,
                &fuzzy_content,
                original_lines,
                fuzzy_lines,
                hit,
            ) else {
                failures.push(i, FileErrorCode::Invalid, || format!(
                    "edits[{i}].oldText does not map to a contiguous original span without splitting a normalized character in {path}. Read the original text and retry."
                ));
                continue;
            };
            span
        } else {
            hit
        };
        matched_edits.push(MatchedEdit {
            edit_index: i,
            match_index: span.start,
            match_length: span.len(),
            new_text: &edit.new_text,
        });
    }
    check_cancel_file(cancel, Some(path))?;
    matched_edits.sort_unstable_by_key(|m| (m.match_index, m.edit_index));
    let mut previous: Option<&MatchedEdit<'_>> = None;
    for cur in &matched_edits {
        if let Some(prev) = previous {
            if prev.match_index + prev.match_length > cur.match_index {
                failures
                    .indices
                    .push((prev.edit_index, FileErrorCode::Invalid));
                failures.push(cur.edit_index, FileErrorCode::Invalid, || format!(
                    "edits[{}] and edits[{}] overlap in {}. Merge them into one edit or target disjoint regions.",
                    prev.edit_index, cur.edit_index, path
                ));
            }
            if prev.match_index + prev.match_length >= cur.match_index + cur.match_length {
                continue;
            }
        }
        previous = Some(cur);
    }
    if failures.count > 0 {
        // All edits were checked against the pre-edit snapshot; never write on failure.
        return Err(failures.into_error(path));
    }
    check_cancel_file(cancel, Some(path))?;
    // Match in the LF view, but splice into the original file. CRLF is the
    // only line ending whose byte width changes in the LF view.
    let ending = detect_line_ending(content);
    let mut crlfs = content
        .match_indices("\r\n")
        .enumerate()
        .map(|(i, (pos, _))| pos - i)
        .peekable();
    let mut extra = 0;
    let mut raw_offset = |offset: usize| {
        while crlfs.peek().is_some_and(|&pos| pos < offset) {
            crlfs.next();
            extra += 1;
        }
        offset + extra
    };
    // Each chunk starts and ends at an LF-view boundary, never inside a
    // CRLF pair. A splice can put a lone CR directly before an independent
    // LF. Complete the CR with an extra LF so both logical breaks survive.
    let mut new_content = String::with_capacity(content.len());
    let mut append = |chunk: &str| {
        if new_content.ends_with('\r') && chunk.starts_with('\n') {
            new_content.push('\n');
        }
        new_content.push_str(chunk);
    };
    let mut cursor = 0;
    for edit in matched_edits {
        check_cancel_file(cancel, Some(path))?;
        let start = raw_offset(edit.match_index);
        let end = raw_offset(edit.match_index + edit.match_length);
        append(&content[cursor..start]);
        append(&restore_line_endings(edit.new_text, ending));
        cursor = end;
    }
    append(&content[cursor..]);
    check_cancel_file(cancel, Some(path))?;
    if normalized_content == normalize_to_lf(&new_content) {
        return Err(
            FileError::new(FileErrorCode::Invalid, no_change_error(path, total)).with_path(path),
        );
    }
    Ok((new_content, used_fuzzy_match))
}

/// `(start, end)` byte-offset spans per line. Mirrors `getLineSpans`.
fn get_line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    for line in content.split_inclusive('\n') {
        let end = start + line.len();
        spans.push((start, end));
        start = end;
    }
    spans
}

/// Map a normalized hit to the original LF-view byte span. NFKC can both
/// compose across scalar boundaries (including halfwidth Hangul) and reorder
/// combining marks. In particular, grapheme boundaries are not NFKC boundaries.
fn original_span(
    content: &str,
    fuzzy: &str,
    original_lines: &[(usize, usize)],
    fuzzy_lines: &[(usize, usize)],
    span: Range<usize>,
) -> Option<Range<usize>> {
    let first = fuzzy_lines.partition_point(|&(_, end)| end <= span.start);
    let last = fuzzy_lines.partition_point(|&(_, end)| end < span.end);
    let map_line = |line: usize, start: usize, end: usize| {
        let &(fs, fe) = fuzzy_lines.get(line)?;
        let &(os, oe) = original_lines.get(line)?;
        let mapped = original_line_span(&content[os..oe], &fuzzy[fs..fe], start - fs..end - fs)?;
        Some(os + mapped.start..os + mapped.end)
    };
    if first == last {
        return map_line(first, span.start, span.end);
    }
    let start = map_line(first, span.start, fuzzy_lines[first].1)?;
    let end = map_line(last, fuzzy_lines[last].0, span.end)?;
    // A multiline hit includes the entire intervening source. Do not include
    // unrelated bytes if canonical reordering made an endpoint discontinuous.
    if start.end != original_lines[first].1 || end.start != original_lines[last].0 {
        return None;
    }
    Some(start.start..end.end)
}

#[derive(Clone)]
struct SourceChar {
    ch: char,
    span: Range<usize>,
}

/// Carry each scalar's source span through the same NFKC stages as the
/// normalization library: compatibility decomposition, stable canonical
/// ordering, and canonical composition. A composed scalar owns all of its
/// constituent source bytes, even when they were separate graphemes.
fn nfkc_with_sources(text: &str) -> Vec<SourceChar> {
    let mut decomposed = Vec::new();
    for (start, ch) in text.char_indices() {
        decompose_compatible(ch, |c| {
            decomposed.push(SourceChar {
                ch: c,
                span: start..start + ch.len_utf8(),
            })
        });
    }
    let mut run = 0;
    for i in 0..decomposed.len() {
        if canonical_combining_class(decomposed[i].ch) == 0 {
            decomposed[run..i].sort_by_key(|c| canonical_combining_class(c.ch));
            run = i + 1;
        }
    }
    decomposed[run..].sort_by_key(|c| canonical_combining_class(c.ch));

    let mut composed: Vec<SourceChar> = Vec::with_capacity(decomposed.len());
    let mut starter: Option<usize> = None;
    let mut last_class = 0;
    for token in decomposed {
        let class = canonical_combining_class(token.ch);
        if let Some(index) = starter {
            if last_class == 0 || last_class < class {
                let current = &mut composed[index];
                if let Some(ch) = compose(current.ch, token.ch) {
                    current.ch = ch;
                    current.span.start = current.span.start.min(token.span.start);
                    current.span.end = current.span.end.max(token.span.end);
                    continue;
                }
            }
        }
        if class == 0 {
            starter = Some(composed.len());
        }
        last_class = class;
        composed.push(token);
    }
    composed
}

fn original_line_span(original: &str, normalized: &str, hit: Range<usize>) -> Option<Range<usize>> {
    if original == normalized {
        return Some(hit);
    }
    let body = original.strip_suffix('\n').unwrap_or(original);
    let mut mapped = nfkc_with_sources(body);
    // Match the native per-line trim before punctuation normalization.
    while mapped.last().is_some_and(|c| c.ch.is_whitespace()) {
        mapped.pop();
    }
    for c in &mut mapped {
        c.ch = fuzzy_char(c.ch);
    }
    if original.ends_with('\n') {
        mapped.push(SourceChar {
            ch: '\n',
            span: body.len()..original.len(),
        });
    }
    // Guard against drift from the library's whole-line normalization.
    if !mapped.iter().map(|c| c.ch).eq(normalized.chars()) {
        return None;
    }
    let first = normalized[..hit.start].chars().count();
    let end = first + normalized[hit].chars().count();
    let selected = mapped.get(first..end)?;
    let start = selected.iter().map(|c| c.span.start).min()?;
    let end_byte = selected.iter().map(|c| c.span.end).max()?;
    // Compatibility expansions can share a source scalar; recomposition can
    // own nonadjacent bytes. Never remove bytes owned by an unselected output
    // scalar (e.g. matching only "f" in the ligature "ﬁ").
    if mapped[..first]
        .iter()
        .chain(&mapped[end..])
        .any(|c| c.span.start < end_byte && c.span.end > start)
    {
        return None;
    }
    Some(start..end_byte)
}

/// `{ diff, first_changed_line }`. Mirrors `generateDiffString`.
pub struct DiffResult {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}

/// A display-oriented diff (NOT a unified patch) with line-number prefixes.
/// Mirrors `generateDiffString` with a 4-line context window.
pub fn generate_diff_string(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> DiffResult {
    let parts = TextDiff::from_lines(old_content, new_content);
    build_diff_result(&parts, context_lines)
}

/// Budgeted display diff: `None` when the Myers search does not finish inside
/// `budget` (similar stops at the deadline; the elapsed check turns that into
/// an explicit skip instead of a suboptimal diff).
pub fn generate_diff_string_budgeted(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
    budget: Duration,
) -> Option<DiffResult> {
    let started = Instant::now();
    let parts = TextDiff::configure()
        .timeout(budget)
        .diff_lines(old_content, new_content);
    if started.elapsed() > budget {
        return None;
    }
    Some(build_diff_result(&parts, context_lines))
}

fn build_diff_result(parts: &TextDiff<'_, '_, '_, str>, context_lines: usize) -> DiffResult {
    let mut diff = String::new();
    write_display_diff(&mut diff, parts, context_lines).expect("writing to a String cannot fail");
    DiffResult {
        diff,
        first_changed_line: first_changed_line(parts),
    }
}

fn first_changed_line(parts: &TextDiff<'_, '_, '_, str>) -> Option<usize> {
    parts
        .ops()
        .iter()
        .find(|op| op.tag() != DiffTag::Equal)
        .map(|op| op.new_range().start + 1)
}

fn write_display_diff(
    out: &mut impl fmt::Write,
    parts: &TextDiff<'_, '_, '_, str>,
    context_lines: usize,
) -> fmt::Result {
    let old = parts.old_slices();
    let new = parts.new_slices();
    // Preserve the existing gutter width for LF-terminated input.
    let gutter_lines = |lines: &[&str]| {
        lines.len() + usize::from(lines.last().is_some_and(|line| line.ends_with('\n')))
    };
    let width = gutter_lines(old).max(gutter_lines(new)).to_string().len();
    let mut separator = "";
    let ops = parts.ops();
    for (index, op) in ops.iter().enumerate() {
        let old_range = op.old_range();
        let new_range = op.new_range();
        if op.tag() == DiffTag::Equal {
            let after_change = index > 0 && ops[index - 1].tag() != DiffTag::Equal;
            let before_change = ops
                .get(index + 1)
                .is_some_and(|next| next.tag() != DiffTag::Equal);
            if !after_change && !before_change {
                continue;
            }
            let lines = &old[old_range.clone()];
            let head = if after_change {
                context_lines.min(lines.len())
            } else {
                0
            };
            let tail = if before_change {
                context_lines.min(lines.len() - head)
            } else {
                0
            };
            write_diff_rows(
                out,
                &mut separator,
                ' ',
                old_range.start,
                &lines[..head],
                width,
            )?;
            let skip_until = lines.len() - tail;
            if head < skip_until {
                write!(out, "{separator} {:>width$} ...", "")?;
                separator = "\n";
            }
            write_diff_rows(
                out,
                &mut separator,
                ' ',
                old_range.start + skip_until,
                &lines[skip_until..],
                width,
            )?;
        } else {
            write_diff_rows(
                out,
                &mut separator,
                '-',
                old_range.start,
                &old[old_range],
                width,
            )?;
            write_diff_rows(
                out,
                &mut separator,
                '+',
                new_range.start,
                &new[new_range],
                width,
            )?;
        }
    }
    Ok(())
}

fn write_diff_rows(
    out: &mut impl fmt::Write,
    separator: &mut &str,
    sign: char,
    offset: usize,
    lines: &[&str],
    width: usize,
) -> fmt::Result {
    for (index, line) in lines.iter().enumerate() {
        let number = offset + index + 1;
        // The tokenizer includes each row's delimiter, including CRLF and
        // lone CR. An empty body still represents a real line.
        let body = line.trim_end_matches(['\r', '\n']);
        write!(out, "{separator}{sign}{number:>width$} {body}")?;
        *separator = "\n";
    }
    Ok(())
}

/// A unified-diff patch with four lines of context and file headers.
pub fn generate_unified_patch(path: &str, old_content: &str, new_content: &str) -> String {
    let parts = TextDiff::from_lines(old_content, new_content);
    let mut patch = String::new();
    write_unified_patch(&mut patch, path, old_content, new_content, &parts, None)
        .expect("writing to a String cannot fail");
    patch
}

/// Budgeted unified patch: `None` when the diff exceeds `budget`.
pub fn generate_unified_patch_budgeted(
    path: &str,
    old_content: &str,
    new_content: &str,
    budget: Duration,
) -> Option<String> {
    let started = Instant::now();
    let deadline = started.checked_add(budget);
    let mut config = TextDiff::configure();
    if let Some(deadline) = deadline {
        config.deadline(deadline);
    }
    let parts = config.diff_lines(old_content, new_content);
    if started.elapsed() > budget {
        return None;
    }
    let mut patch = String::new();
    write_unified_patch(&mut patch, path, old_content, new_content, &parts, deadline)
        .expect("writing to a String cannot fail");
    (started.elapsed() <= budget).then_some(patch)
}

fn write_unified_patch<'a>(
    out: &mut impl fmt::Write,
    path: &str,
    old: &str,
    new: &str,
    logical: &TextDiff<'a, 'a, '_, str>,
    deadline: Option<Instant>,
) -> fmt::Result {
    if !logical
        .old_slices()
        .iter()
        .chain(logical.new_slices())
        .any(|line| line.ends_with('\r'))
    {
        return write_patch_hunks(out, path, logical);
    }

    // A bare CR delimits a display row but remains part of the physical
    // LF-delimited line in a unified patch. Preserve those bytes and mark
    // a missing final LF explicitly.
    let old_lines: Vec<_> = old.split_inclusive('\n').collect();
    let new_lines: Vec<_> = new.split_inclusive('\n').collect();
    let mut config = TextDiff::configure();
    if let Some(deadline) = deadline {
        config.deadline(deadline);
    }
    let physical = config.diff_slices(&old_lines, &new_lines);
    write_patch_hunks(out, path, &physical)
}

fn write_patch_hunks<'a>(
    out: &mut impl fmt::Write,
    path: &str,
    parts: &TextDiff<'a, 'a, '_, str>,
) -> fmt::Result {
    let mut patch = parts.unified_diff();
    patch.context_radius(4);
    let mut hunks = patch.iter_hunks().peekable();
    if hunks.peek().is_some() {
        writeln!(out, "--- {path}\n+++ {path}")?;
    }
    for hunk in hunks {
        writeln!(out, "{}", hunk.header())?;
        for change in hunk.iter_changes() {
            let line = change.value();
            write!(out, "{}{line}", change.tag())?;
            if !line.ends_with('\n') {
                writeln!(out, "\n\\ No newline at end of file")?;
            }
        }
    }
    Ok(())
}

// --- error-message builders (mirror the TS single-vs-multi variants) ---

fn empty_old_text_error(path: &str, i: usize, total: usize) -> String {
    if total == 1 {
        format!("oldText must not be empty in {path}.")
    } else {
        format!("edits[{i}].oldText must not be empty in {path}.")
    }
}

fn not_found_error(path: &str, i: usize, total: usize) -> String {
    if total == 1 {
        format!(
            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
        )
    } else {
        format!(
            "Could not find edits[{i}] in {path}. The old text must match exactly including all whitespace and newlines."
        )
    }
}

fn duplicate_error(path: &str, i: usize, total: usize, occurrences: usize) -> String {
    if total == 1 {
        format!(
            "Found {occurrences} occurrences of the text in {path}. The text must be unique — include more surrounding context to disambiguate."
        )
    } else {
        format!(
            "Found {occurrences} occurrences of edits[{i}] in {path}. The text must be unique — include more surrounding context to disambiguate."
        )
    }
}

// Cap both expensive hints and the complete displayed diagnostic, including
// the path and the failure-index summary. Keep ordinary native errors intact.
const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const MAX_FAILURE_HINTS: usize = 4;
const MAX_FAILURE_RANGES: usize = 64;

#[derive(Default)]
struct EditFailures {
    first_code: Option<FileErrorCode>,
    count: usize,
    indices: Vec<(usize, FileErrorCode)>,
    details: Vec<String>,
    details_bytes: usize,
    details_omitted: bool,
}

impl EditFailures {
    fn push(&mut self, index: usize, code: FileErrorCode, message: impl FnOnce() -> String) {
        self.first_code.get_or_insert(code);
        self.count += 1;
        self.indices.push((index, code));
        if self.count <= MAX_FAILURE_HINTS && self.details_bytes < MAX_DIAGNOSTIC_BYTES {
            let message = message();
            let bytes = message.len() + usize::from(!self.details.is_empty());
            if self.details_bytes + bytes <= MAX_DIAGNOSTIC_BYTES {
                self.details_bytes += bytes;
                self.details.push(message);
                return;
            }
        }
        self.details_omitted = true;
    }

    fn into_error(mut self, path: &str) -> FileError {
        let path = if path.len() > 4096 {
            format!("{} [path truncated]", prefix_bytes(path, 4079))
        } else {
            path.to_owned()
        };
        // Reserve the FileError and AgentError display wrappers as well.
        let budget = MAX_DIAGNOSTIC_BYTES - path.len() - 64;
        const OMITTED: &str = " Additional details omitted; inspect the file before retrying.";
        let mut summary = String::new();
        if self.indices.len() > 1
            || self.details_omitted
            || self.details_bytes + OMITTED.len() > budget
        {
            self.indices
                .sort_unstable_by_key(|&(index, code)| (code.as_str(), index));
            self.indices.dedup();
            let total = self.indices.len();
            let mut shown = 0;
            summary.push_str("\nFailed edit indices: ");
            let mut ranges = self.indices.into_iter().peekable();
            let mut previous_code = None;
            for _ in 0..MAX_FAILURE_RANGES {
                let Some((start, code)) = ranges.next() else {
                    break;
                };
                if previous_code != Some(code) {
                    summary.push_str(code.as_str());
                    summary.push_str(": ");
                    previous_code = Some(code);
                }
                let mut end = start;
                while ranges
                    .peek()
                    .is_some_and(|&(i, c)| i == end + 1 && c == code)
                {
                    end = ranges.next().unwrap().0;
                }
                shown += end - start + 1;
                summary.push_str(&format!("edits[{start}]"));
                if start != end {
                    summary.push_str(&format!("..=edits[{end}]"));
                }
                if let Some(&(_, next_code)) = ranges.peek() {
                    summary.push_str(if next_code == code { ", " } else { "; " });
                }
            }
            if shown < total {
                summary.push_str(&format!("... and {} more", total - shown));
            }
            summary.push_str(". No edits applied.");
        }
        // Drop whole diagnostic blocks, never truncate an apparently copyable
        // original-text excerpt. The compact summary is independently bounded.
        while self.details_bytes + summary.len() + OMITTED.len() > budget {
            let Some(detail) = self.details.pop() else {
                break;
            };
            self.details_bytes -= detail.len() + usize::from(!self.details.is_empty());
            self.details_omitted = true;
        }
        let mut message = self.details.join("\n");
        message.push_str(&summary);
        if self.details_omitted {
            message.push_str(OMITTED);
        }
        debug_assert!(message.len() <= budget);
        FileError::new(self.first_code.unwrap_or(FileErrorCode::Invalid), message).with_path(path)
    }
}

const MAX_HINT_LINES: usize = 8;
const MAX_HINT_LINE_BYTES: usize = 256;
const MAX_SEARCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_LINES: usize = 20_000;
const MAX_CANDIDATES: usize = 2;
const MAX_SCORED_STARTS: usize = 64;

fn prefix_bytes(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

// Cheap line similarity for ranking only. Trim indentation, then compare
// common prefixes and suffixes. Never use this score for replacement.
fn line_similarity(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a == b {
        return if a.is_empty() { 30 } else { 100 };
    }
    let prefix = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (prefix + suffix) * 100 / a.len().max(b.len())
}

// Align at most eight lines, with a penalty for an inserted/deleted line.
// This lets a mostly matching block with one missing line outrank unrelated text.
fn window_scores(old: &[&str], file: &[&str]) -> [isize; MAX_HINT_LINES + 2] {
    let mut row = [0isize; MAX_HINT_LINES + 2];
    for (j, value) in row.iter_mut().enumerate().take(file.len() + 1) {
        *value = -(j as isize) * 15;
    }
    for (i, a) in old.iter().enumerate() {
        let mut next = [0isize; MAX_HINT_LINES + 2];
        next[0] = -((i + 1) as isize) * 15;
        for (j, b) in file.iter().enumerate() {
            next[j + 1] = (row[j] + line_similarity(a, b) as isize - 25)
                .max(row[j + 1] - 15)
                .max(next[j] - 15);
        }
        row = next;
    }
    row
}

// A bounded, cheap prefilter: exact trimmed anchor lines score highest;
// otherwise compare at most 16 bytes at either end. This is deliberately
// much cheaper than full line alignment. Check nearby last-line positions
// to account for a missing or additional line in the candidate block.
fn anchor_score(a: &str, b: &str) -> usize {
    if a == b {
        return 100;
    }
    let a = a.as_bytes();
    let b = b.as_bytes();
    let prefix = a.iter().zip(b).take(16).take_while(|(a, b)| a == b).count();
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(16)
        .take_while(|(a, b)| a == b)
        .count();
    prefix + suffix
}

fn candidate_starts(old: &[&str], file: &[&str], cancel: Option<&CancellationToken>) -> Vec<usize> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    if file.len() <= MAX_SCORED_STARTS {
        return (0..file.len()).collect();
    }
    // A min-heap retains just the best starts. Prefer earlier starts on ties,
    // and use a fixed work budget rather than machine-dependent timing.
    let mut best = BinaryHeap::with_capacity(MAX_SCORED_STARTS + 1);
    // Precompute which interior oldText lines exactly match each bounded,
    // trimmed file line. A bit mask avoids repeatedly hashing/comparing text
    // in overlapping windows. Count the agreement across the candidate (with
    // one extra line allowed), so repeated opening/closing tags do not hide
    // the only block with matching interior details.
    let interior = if old.len() > 2 {
        &old[1..old.len() - 1]
    } else {
        &[]
    };
    let agreements: Vec<u8> = if interior.is_empty() {
        Vec::new()
    } else {
        file.iter()
            .map(|line| {
                interior.iter().enumerate().fold(0, |mask, (i, old_line)| {
                    mask | if line == old_line { 1 << i } else { 0 }
                })
            })
            .collect()
    };
    for (start, line) in file.iter().enumerate() {
        if start % 256 == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Vec::new();
        }
        let first = anchor_score(old[0], line);
        let last = if old.len() > 1 {
            let expected = start + old.len() - 1;
            (expected.saturating_sub(1)..=expected + 1)
                .filter_map(|i| file.get(i))
                .map(|line| anchor_score(old[old.len() - 1], line))
                .max()
                .unwrap_or(0)
        } else {
            0
        };
        let interior_score = if agreements.is_empty() {
            0
        } else {
            agreements[start..(start + old.len() + 1).min(file.len())]
                .iter()
                .fold(0u8, |mask, line| mask | line)
                .count_ones() as usize
                * 100
        };
        let key = Reverse((first + last + interior_score, Reverse(start)));
        if best.len() < MAX_SCORED_STARTS {
            best.push(key);
        } else if best.peek().is_some_and(|worst| key < *worst) {
            best.pop();
            best.push(key);
        }
    }
    let mut starts: Vec<_> = best
        .into_iter()
        .map(|Reverse((_, Reverse(start)))| start)
        .collect();
    starts.sort_unstable();
    starts
}

fn closest_match_context(
    content: &str,
    old_text: &str,
    cancel: Option<&CancellationToken>,
) -> String {
    use fmt::Write as _;
    let old: Vec<_> = old_text.lines().take(MAX_HINT_LINES).collect();
    let search = prefix_bytes(content, MAX_SEARCH_BYTES);
    let file: Vec<_> = search.lines().take(MAX_SEARCH_LINES).collect();
    if old.is_empty() || file.is_empty() {
        return "\nNo nearby nonempty region to show. Read the file before retrying.".into();
    }
    let old_rank: Vec<_> = old
        .iter()
        .map(|s| prefix_bytes(s.trim(), MAX_HINT_LINE_BYTES))
        .collect();
    let file_rank: Vec<_> = file
        .iter()
        .map(|s| prefix_bytes(s.trim(), MAX_HINT_LINE_BYTES))
        .collect();
    let starts = candidate_starts(&old_rank, &file_rank, cancel);
    let mut candidates: Vec<(isize, usize, usize)> = Vec::new();
    for start in starts {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return String::new();
        }
        let max_len = (old.len() + 1).min(file.len() - start);
        let scores = window_scores(&old_rank, &file_rank[start..start + max_len]);
        for len in old.len().saturating_sub(1).max(1)..=max_len {
            let end = start + len;
            let score = scores[len];
            let item = (score, start, end);
            if candidates
                .iter()
                .any(|&(other_score, a, b)| start < b && a < end && other_score >= score)
            {
                continue;
            }
            candidates.retain(|&(_, a, b)| start >= b || a >= end);
            candidates.push(item);
            candidates.sort_by_key(|&(score, start, _)| (std::cmp::Reverse(score), start));
            candidates.truncate(MAX_CANDIDATES);
        }
    }
    let mut out = String::new();
    if candidates.is_empty() {
        out.push_str("\nNo close region found; read the current file before retrying.");
    }
    // A weak match is still useful as context, but do not imply that it is
    // safe to use blindly. Show only the best weak candidate.
    if candidates.first().is_some_and(|&(score, _, _)| score < 0) {
        candidates.truncate(1);
        out.push_str(
            "\nNo close match found; the nearest region is a weak hint. Read before retrying.",
        );
    } else {
        candidates.retain(|&(score, _, _)| score >= 0);
    }
    for (_, start, end) in candidates {
        let region = &file[start..end];
        let _ = write!(
            out,
            "\n  --> lines {}-{}: possible nearby match (verify the intended target)",
            start + 1,
            end
        );
        if old.len() == region.len() && old.iter().zip(region).all(|(a, b)| a.trim() == b.trim()) {
            out.push_str("\n  Difference: whitespace/indentation differs.");
        } else if old.len() > region.len() {
            out.push_str("\n  Difference: possible missing line in file.");
        } else if old.len() < region.len() {
            out.push_str("\n  Difference: possible extra line in file.");
        } else {
            out.push_str("\n  Difference: line text differs.");
        }
        // Render a line-level diff of the bounded excerpts, preserving the
        // original indentation in the displayed lines.
        let old_short: Vec<_> = old
            .iter()
            .map(|s| prefix_bytes(s, MAX_HINT_LINE_BYTES))
            .collect();
        let file_short: Vec<_> = region
            .iter()
            .map(|s| prefix_bytes(s, MAX_HINT_LINE_BYTES))
            .collect();
        let diff = TextDiff::from_slices(&old_short, &file_short);
        let mut changes = diff
            .iter_all_changes()
            .filter(|c| c.tag() != similar::ChangeTag::Equal);
        for change in changes.by_ref().take(8) {
            let (label, number) = if let Some(index) = change.old_index() {
                ("- oldText", index + 1)
            } else {
                ("+ file", start + change.new_index().unwrap() + 1)
            };
            let _ = write!(out, "\n    {label} {number}: {}", change.value());
        }
        if changes.next().is_some() {
            out.push_str("\n    [more differing lines omitted]");
        }
        let truncated = region.iter().any(|s| s.len() > MAX_HINT_LINE_BYTES)
            || old_text.lines().nth(MAX_HINT_LINES).is_some()
            || old.iter().any(|s| s.len() > MAX_HINT_LINE_BYTES)
            || (search.len() < content.len() && end == file.len());
        if truncated {
            out.push_str("\n  Original excerpt (truncated; read before using as oldText):");
        } else {
            out.push_str("\n  Original text (copy without the | prefix):");
        }
        for line in region {
            let _ = write!(out, "\n  | {}", prefix_bytes(line, MAX_HINT_LINE_BYTES));
            if line.len() > MAX_HINT_LINE_BYTES {
                out.push_str(" [line truncated]");
            }
        }
    }
    if search.len() < content.len() || file.len() == MAX_SEARCH_LINES {
        out.push_str("\n  Search limited to the beginning of the file; read for other regions.");
    }
    if file.len() > MAX_SCORED_STARTS {
        out.push_str("\n  Candidate scoring limited; read to inspect other regions.");
    }
    out
}

/// Show bounded diagnostics using the same normalization as duplicate detection.
/// Line numbers refer to the original file, and snippets preserve its characters.
fn duplicate_match_context(content: &str, normalized: &str, needle: &str) -> String {
    const MAX_MATCHES: usize = 5;
    const MAX_LINE_CHARS: usize = 200;
    let mut line_starts = vec![0];
    line_starts.extend(normalized.match_indices('\n').map(|(index, _)| index + 1));
    let original_lines: Vec<&str> = content.split('\n').collect();
    let mut out = String::from(
        "\nMatching locations (line labels are diagnostic; do not include them in oldText):\n",
    );
    for (number, (offset, _)) in normalized.match_indices(needle).enumerate() {
        if number == MAX_MATCHES {
            out.push_str("[More matches omitted; use read to inspect the intended region.]\n");
            break;
        }
        let line = line_starts.partition_point(|start| *start <= offset) - 1;
        out.push_str(&format!("Match {} at line {}:\n", number + 1, line + 1));
        let start = line.saturating_sub(1);
        let end = (line + 2).min(original_lines.len());
        for (index, text) in original_lines.iter().enumerate().take(end).skip(start) {
            let snippet: String = text.chars().take(MAX_LINE_CHARS).collect();
            let suffix = if text.chars().nth(MAX_LINE_CHARS).is_some() {
                " [line truncated]"
            } else {
                ""
            };
            out.push_str(&format!("{}: {snippet}{suffix}\n", index + 1));
        }
    }
    out.push_str("Read the intended region and include enough surrounding text to make oldText unique before retrying.");
    out
}

fn no_change_error(path: &str, total: usize) -> String {
    if total == 1 {
        format!(
            "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        )
    } else {
        format!("No changes made to {path}. The replacements produced identical content.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    #[test]
    fn normalize_to_lf_collapses_crlf_and_cr() {
        assert_eq!(normalize_to_lf("a\r\nb\rc\n"), "a\nb\nc\n");
    }

    #[test]
    fn detect_line_ending_prefers_crlf_when_first() {
        assert_eq!(detect_line_ending("a\r\nb\nc"), "\r\n");
        assert_eq!(detect_line_ending("a\nb\r\nc"), "\n");
        assert_eq!(detect_line_ending("noslash"), "\n");
    }

    #[test]
    fn preview_writer_stops_without_appending_after_cancellation() {
        let cancel = CancellationToken::new();
        let mut output = PreviewBuffer {
            text: String::new(),
            remaining: 100,
            started: Instant::now(),
            cancel: &cancel,
            failure: None,
        };
        output.write_str("existing").unwrap();
        cancel.cancel();
        assert!(output.write_str(" late").is_err());
        assert_eq!(output.text, "existing");
        assert_eq!(output.failure, Some("cancelled"));
    }

    #[test]
    fn diff_string_shows_replaced_lines_old_then_new() {
        let old = "keep\nold one\nold two\nkeep\n";
        let new = "keep\nnew\nkeep\n";
        let diff = generate_diff_string(old, new, 4).diff;
        assert_eq!(diff, " 1 keep\n-2 old one\n-3 old two\n+2 new\n 4 keep");
    }

    #[test]
    fn strip_bom_removes_prefix() {
        let r = strip_bom("\u{FEFF}hello");
        assert_eq!(r.bom, "\u{FEFF}");
        assert_eq!(r.text, "hello");
        let r2 = strip_bom("hello");
        assert_eq!(r2.bom, "");
        assert_eq!(r2.text, "hello");
    }

    #[test]
    fn fuzzy_find_exact_then_smart_quotes() {
        let content = "it's a test";
        let m = fuzzy_find_text(content, "it's a test");
        assert!(m.found);
        assert!(!m.used_fuzzy_match);
        // Smart-quote variant.
        let m2 = fuzzy_find_text(content, "it\u{2019}s a test");
        assert!(m2.found);
        assert!(m2.used_fuzzy_match);
    }

    #[test]
    fn apply_edits_single_replacement() {
        let content = "line1\nline2\nline3\n";
        let edits = vec![ReplaceEdit {
            old_text: "line2".to_string(),
            new_text: "LINE2".to_string(),
        }];
        let r = apply_edits_to_normalized_content(content, &edits, "/x").unwrap();
        assert!(r.new_content.contains("LINE2"));
        assert!(!r.new_content.contains("line2"));
    }

    #[test]
    fn normalized_match_preserves_other_bytes_on_same_line() {
        let content = "x=“a”; y=“b”   \n";
        let edits = vec![ReplaceEdit {
            old_text: "x=\"a\"".into(),
            new_text: "x=\"c\"".into(),
        }];
        let result = apply_edits_to_normalized_content(content, &edits, "/x").unwrap();
        assert_eq!(result.new_content, "x=\"c\"; y=“b”   \n");
    }

    #[test]
    fn normalized_span_mapping_handles_expansion_composition_and_mixed_endings() {
        let content = "before   \r\nﬁ=cafe\u{301}; keep=“x”   \nend\r";
        let edits = vec![ReplaceEdit {
            old_text: "fi=café".into(),
            new_text: "result".into(),
        }];
        let result = apply_edits_with_cancel(content, &edits, "/x", None).unwrap();
        assert_eq!(result.0, "before   \r\nresult; keep=“x”   \nend\r");
        assert!(result.1);
        let edits = vec![ReplaceEdit {
            old_text: "f".into(),
            new_text: "bad".into(),
        }];
        assert!(apply_edits_with_cancel("ﬁ", &edits, "/x", None).is_err());
    }

    #[test]
    fn normalized_match_after_halfwidth_hangul_preserves_unrelated_bytes() {
        let original = "ﾡￂ “quoted”   \n";
        let old = "\"quoted\"";
        let baseline = fuzzy_find_text(original, old);
        assert!(baseline.found && baseline.used_fuzzy_match);
        let edit = [ReplaceEdit {
            old_text: old.into(),
            new_text: "updated".into(),
        }];
        let applied = apply_edits_to_normalized_content(original, &edit, "/x").unwrap();
        assert_eq!(applied.new_content, "ﾡￂ updated   \n");
        // The composed Hangul itself is also a valid normalized match.
        let edit = [ReplaceEdit {
            old_text: "가".into(),
            new_text: "K".into(),
        }];
        let applied = apply_edits_to_normalized_content(original, &edit, "/x").unwrap();
        assert_eq!(applied.new_content, "K “quoted”   \n");
    }

    #[test]
    fn normalized_span_mapping_mixed_alphabet_properties() {
        // Fixed seed and no random dependency. The reference matcher is the
        // unchanged native exact/whole-NFKC fallback. The independent byte
        // oracle constructs source spans before normalization.
        let alphabet = [
            "a",
            "Z",
            "1",
            " ",
            "“",
            "”",
            "’",
            "\u{a0}",
            "Ａ",
            "９",
            "ﾡ",
            "ￂ",
            "ﾊ",
            "ﾞ",
            "ﬁ",
            "é",
            "e",
            "\u{301}",
            "\u{315}",
            "\u{327}",
            "👩",
            "\u{200d}",
            "💻",
            "👩‍💻",
            "ᄀ",
            "ᅡ",
        ];
        let mut state = 0x6d2b_79f5_u32;
        let mut sample = |n: usize| {
            (0..n)
                .map(|_| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    alphabet[(state as usize) % alphabet.len()]
                })
                .collect::<String>()
        };
        let mut arbitrary_spans = 0;
        for iteration in 0..500 {
            let prefix = sample(10);
            let target = format!("§{}¶", sample(8));
            let suffix = sample(10);
            let original = format!("{prefix}{target}{suffix};");
            // Provenance normalization must exactly reproduce the library's
            // whole-line NFKC, even across reordered combining marks.
            let reference: String = original.nfkc().collect();
            assert!(
                nfkc_with_sources(&original)
                    .iter()
                    .map(|c| c.ch)
                    .eq(reference.chars()),
                "{original:?}"
            );
            let old = normalize_for_fuzzy_match(&target);
            let baseline = fuzzy_find_text(&original, &old);
            assert!(baseline.found, "{original:?} / {old:?}");
            let edit = [ReplaceEdit {
                old_text: old,
                new_text: "REPLACED".into(),
            }];
            let applied = apply_edits_to_normalized_content(&original, &edit, "/x")
                .unwrap_or_else(|err| panic!("{original:?}: {err}"));
            assert_eq!(applied.new_content, format!("{prefix}REPLACED{suffix};"));

            // Also choose arbitrary scalar boundaries without sentinel delimiters.
            // Independently require that normalization is separable at them,
            // that no trailing source whitespace was discarded, and that the
            // baseline finds this unique target (rather than another occurrence).
            let original = sample(24);
            let mut boundaries = original.char_indices().map(|(i, _)| i).collect::<Vec<_>>();
            boundaries.push(original.len());
            let start_index = iteration % (boundaries.len() - 1);
            let end_index = start_index + 1 + iteration % (boundaries.len() - 1 - start_index);
            let (start, end) = (boundaries[start_index], boundaries[end_index]);
            let (prefix, target, suffix) =
                (&original[..start], &original[start..end], &original[end..]);
            let (left, old, right) = (
                normalize_for_fuzzy_match(prefix),
                normalize_for_fuzzy_match(target),
                normalize_for_fuzzy_match(suffix),
            );
            if old.is_empty()
                || old.trim().is_empty()
                || old != target.nfkc().map(fuzzy_char).collect::<String>()
                || format!("{left}{old}{right}") != normalize_for_fuzzy_match(&original)
                || count_occurrences(&original, &old) != 1
            {
                continue;
            }
            let baseline = fuzzy_find_text(&original, &old);
            if !baseline.found
                || if baseline.used_fuzzy_match {
                    baseline.index != left.len()
                } else {
                    baseline.index != start || old != target
                }
            {
                continue;
            }
            let edit = [ReplaceEdit {
                old_text: old,
                new_text: "REPLACED".into(),
            }];
            let applied = apply_edits_to_normalized_content(&original, &edit, "/x")
                .unwrap_or_else(|err| panic!("{original:?} [{start}..{end}]: {err}"));
            assert_eq!(applied.new_content, format!("{prefix}REPLACED{suffix}"));
            arbitrary_spans += 1;
        }
        assert!(
            arbitrary_spans >= 100,
            "only {arbitrary_spans} valid arbitrary spans"
        );
    }

    #[test]
    fn normalized_reordering_maps_contiguous_spans_but_refuses_noncontiguous() {
        let original = "q\u{315}\u{300}“keep”";
        let edit = [ReplaceEdit {
            old_text: "\u{300}\u{315}".into(),
            new_text: "X".into(),
        }];
        assert_eq!(
            apply_edits_to_normalized_content(original, &edit, "/x")
                .unwrap()
                .new_content,
            "qX“keep”"
        );
        // á composes across a cedilla which remains separately present in the
        // normalized view. Removing it would change unselected source bytes.
        let edit = [ReplaceEdit {
            old_text: "á".into(),
            new_text: "X".into(),
        }];
        assert!(apply_edits_to_normalized_content("a\u{327}\u{301}", &edit, "/x").is_err());
    }

    #[test]
    fn mixed_batch_uses_the_native_normalized_view_for_every_edit() {
        let content = "a\u{301} ａ\n";
        let edits = [
            ReplaceEdit {
                old_text: "a".into(),
                new_text: "R0".into(),
            },
            ReplaceEdit {
                old_text: "á".into(),
                new_text: "R1".into(),
            },
        ];
        let result = apply_edits_to_normalized_content(content, &edits, "/x").unwrap();
        assert!(result.used_fuzzy_match);
        assert_eq!(result.new_content, "R1 R0\n");

        let content = "a\u{301} ａ “quoted”\n";
        let edits = [
            ReplaceEdit {
                old_text: "a".into(),
                new_text: "R0".into(),
            },
            ReplaceEdit {
                old_text: "\"quoted\"".into(),
                new_text: "R1".into(),
            },
        ];
        let result = apply_edits_to_normalized_content(content, &edits, "/x").unwrap();
        assert!(result.used_fuzzy_match);
        // The baseline picks the fullwidth a, not the literal a in a+acute.
        // Keep the unrelated decomposed bytes rather than the baseline's NFC.
        assert_eq!(result.new_content, "a\u{301} R0 R1\n");
    }

    #[test]
    fn mixed_batches_select_the_same_spans_as_the_legacy_matcher() {
        // Independent reference for the v1.1.1 selection loop, using its
        // unchanged fuzzy_find_text/normalization primitives. The oracle
        // constructs the original source spans *before* normalization.
        fn legacy_selected_spans(
            content: &str,
            edits: &[ReplaceEdit],
        ) -> (bool, Vec<Range<usize>>) {
            let old: Vec<_> = edits.iter().map(|e| normalize_to_lf(&e.old_text)).collect();
            let fuzzy = normalize_for_fuzzy_match(content);
            let uses_fuzzy = old
                .iter()
                .any(|old| fuzzy_find_text(content, old).used_fuzzy_match);
            let base = if uses_fuzzy { fuzzy.as_str() } else { content };
            let spans = old
                .iter()
                .map(|old| {
                    assert!(count_occurrences(base, old) <= 1);
                    if let Some(index) = base.find(old) {
                        index..index + old.len()
                    } else {
                        assert!(uses_fuzzy);
                        let needle = normalize_for_fuzzy_match(old);
                        let index = base.find(&needle).unwrap();
                        index..index + needle.len()
                    }
                })
                .collect();
            (uses_fuzzy, spans)
        }
        // Vary decomposed letters, fullwidth equivalents, unrelated source
        // text, batch ordering, and whether the composed target also changes.
        for (base, mark, full, composed) in [
            ("a", "\u{301}", "ａ", "á"),
            ("e", "\u{301}", "ｅ", "é"),
            ("o", "\u{308}", "ｏ", "ö"),
            ("A", "\u{30a}", "Ａ", "Å"),
            ("n", "\u{303}", "ｎ", "ñ"),
            ("u", "\u{300}", "ｕ", "ù"),
        ] {
            for i in 0..32 {
                let decomposed = format!("{base}{mark}");
                let quoted = format!("“#{i}”");
                let tail = "; “!!!”  \n";
                let original = format!("{decomposed} {full} {quoted}{tail}");
                let mut edits = vec![
                    ReplaceEdit {
                        old_text: base.into(),
                        new_text: "R0".into(),
                    },
                    ReplaceEdit {
                        old_text: format!("\"#{i}\""),
                        new_text: "R1".into(),
                    },
                ];
                let change_composed = i % 2 == 0;
                if change_composed {
                    edits.push(ReplaceEdit {
                        old_text: composed.into(),
                        new_text: "R2".into(),
                    });
                }
                if i % 3 == 0 {
                    edits.reverse();
                }
                let (uses_fuzzy, selected) = legacy_selected_spans(&original, &edits);
                assert!(uses_fuzzy);
                let expected = format!(
                    "{} R0 R1{tail}",
                    if change_composed {
                        "R2"
                    } else {
                        decomposed.as_str()
                    }
                );
                // Compare selected normalized-view offsets with the independently
                // identified source ranges. Prefixes use whole NFKC without trim.
                let source = [
                    decomposed.len() + 1..decomposed.len() + 1 + full.len(),
                    decomposed.len() + full.len() + 2
                        ..decomposed.len() + full.len() + 2 + quoted.len(),
                    0..decomposed.len(),
                ];
                for (edit, hit) in edits.iter().zip(selected) {
                    let span = &source[edit.new_text.as_bytes()[1] as usize - b'0' as usize];
                    let start = original[..span.start]
                        .nfkc()
                        .map(fuzzy_char)
                        .collect::<String>()
                        .len();
                    let len = original[span.clone()]
                        .nfkc()
                        .map(fuzzy_char)
                        .collect::<String>()
                        .len();
                    assert_eq!(hit, start..start + len);
                }
                let result = apply_edits_to_normalized_content(&original, &edits, "/x").unwrap();
                assert!(result.used_fuzzy_match);
                assert_eq!(result.new_content, expected, "{original:?}");
            }
        }
    }

    #[test]
    fn normalized_batch_preserves_exact_spans_that_include_whitespace() {
        let edits = vec![
            ReplaceEdit {
                old_text: "key   ".into(),
                new_text: "key   ".into(),
            },
            ReplaceEdit {
                old_text: "x=\"a\"".into(),
                new_text: "x=\"c\"".into(),
            },
        ];
        let result = apply_edits_to_normalized_content("key   ; x=“a”   \n", &edits, "/x").unwrap();
        assert_eq!(result.new_content, "key   ; x=\"c\"   \n");
    }

    #[test]
    fn closest_context_displays_indentation_and_missing_line() {
        let hint = closest_match_context("first\n\tstart()  \nlast\n", "    start()", None);
        assert!(hint.contains("lines 2-2"), "{hint}");
        assert!(hint.contains("whitespace/indentation"), "{hint}");
        assert!(hint.contains("| \tstart()  "), "{hint}");
        let hint =
            closest_match_context("first\nalpha\nomega\nlast\n", "alpha\nmissing\nomega", None);
        assert!(hint.contains("lines 2-3"), "{hint}");
        assert!(hint.contains("missing line"), "{hint}");
        assert!(hint.contains("- oldText 2: missing"), "{hint}");
        assert!(hint.contains("| alpha\n  | omega"), "{hint}");
    }

    #[test]
    fn diagnostics_cap_file_text_and_keep_all_failure_indices() {
        let content = format!("key={}\n", "界".repeat(1000)).repeat(24);
        let hint = closest_match_context(&content, "key=other", None);
        assert!(hint.len() < 12_000);
        assert!(hint.matches("possible nearby match").count() <= MAX_CANDIDATES);
        assert!(hint.contains("[line truncated]"), "{hint}");
        assert!(!hint.contains("Original text (copy"), "{hint}");
        let edits = (0..50)
            .map(|i| ReplaceEdit {
                old_text: format!("key=other{i}"),
                new_text: "changed".into(),
            })
            .collect::<Vec<_>>();
        let error = apply_edits_to_normalized_content(&content, &edits, "/x").unwrap_err();
        assert!(error.to_string().len() <= MAX_DIAGNOSTIC_BYTES);
        assert!(error.message.contains("edits[0]..=edits[49]"), "{error}");
        assert!(
            error.message.contains("Additional details omitted"),
            "{error}"
        );
        assert_eq!(error.code, FileErrorCode::NotFound);
    }

    #[test]
    fn diagnostic_total_cap_includes_sparse_failure_summary() {
        // Actual batch: alternating valid disjoint edits and missing targets.
        let content = (0..1000)
            .map(|i| format!("key-{i:04}=1\n"))
            .collect::<String>();
        let edits = (0..1000)
            .flat_map(|i| {
                [
                    ReplaceEdit {
                        old_text: format!("key-{i:04}=1\n"),
                        new_text: "updated\n".into(),
                    },
                    ReplaceEdit {
                        old_text: format!("missing-{i:04}"),
                        new_text: "updated".into(),
                    },
                ]
            })
            .collect::<Vec<_>>();
        let error = apply_edits_to_normalized_content(&content, &edits, "/x").unwrap_err();
        assert!(error.to_string().len() <= MAX_DIAGNOSTIC_BYTES);
        assert!(error.message.contains("edits[1]"), "{error}");
        assert!(error.message.contains("edits[127]"), "{error}");
        assert!(error.message.contains("... and 936 more"), "{error}");
        assert!(!error.message.contains("edits[1999]"), "{error}");
        // Also cover UTF-8 path bounds for a client-routed virtual file.
        let path = "界".repeat(10000);
        let error = apply_edits_to_normalized_content(
            "one",
            &[ReplaceEdit {
                old_text: "missing".into(),
                new_text: "changed".into(),
            }],
            &path,
        )
        .unwrap_err();
        assert!(error.to_string().len() <= MAX_DIAGNOSTIC_BYTES);
        assert!(error.message.contains("edits[0]"));
    }

    #[test]
    fn interior_agreement_finds_the_intended_card_among_shared_anchors() {
        fn card(id: usize, price: usize) -> String {
            format!("<article class=\"card\">\n  <h2>Product {id}</h2>\n  <img src=\"item{id}.png\"/>\n  <p>Description {id}</p>\n  <span class=\"price\">${price}</span>\n  <button data-id=\"{id}\">Buy</button>\n  <footer>SKU-{id}</footer>\n</article>\n")
        }
        let file = (0..150).map(|id| card(id, 20 + id)).collect::<String>();
        let old = card(100, 999);
        let hint = closest_match_context(&file, &old, None);
        assert!(hint.contains("lines 801-808"), "{hint}");
        assert!(
            hint.contains("|   <span class=\"price\">$120</span>"),
            "{hint}"
        );
        assert!(hint.contains("Candidate scoring limited"), "{hint}");
    }

    #[test]
    fn candidate_scoring_has_a_fixed_work_limit() {
        let old = ["first", "middle", "last"];
        let mut file = vec!["unrelated"; MAX_SEARCH_LINES];
        file[10000..10003].copy_from_slice(&old);
        let starts = candidate_starts(&old, &file, None);
        assert_eq!(starts.len(), MAX_SCORED_STARTS);
        assert!(starts.contains(&10000));
        let token = CancellationToken::new();
        token.cancel();
        assert!(candidate_starts(&old, &file, Some(&token)).is_empty());
    }

    #[test]
    fn closest_context_marks_search_limit() {
        let content = "a\n".repeat(MAX_SEARCH_LINES + 1);
        let hint = closest_match_context(&content, "missing", None);
        assert!(hint.contains("Search limited to the beginning"), "{hint}");
        assert!(hint.len() < 1024, "{hint}");
    }

    #[test]
    fn reports_missing_duplicate_and_overlap_in_one_batch() {
        let edits = ["missing", "dup", "one\ntwo", "two\nthree"].map(|old| ReplaceEdit {
            old_text: old.into(),
            new_text: "changed".into(),
        });
        let error = apply_edits_to_normalized_content("dup\ndup\none\ntwo\nthree\n", &edits, "/x")
            .unwrap_err()
            .to_string();
        assert!(error.contains("Could not find edits[0]"), "{error}");
        assert!(error.contains("2 occurrences of edits[1]"), "{error}");
        assert!(error.contains("edits[2] and edits[3] overlap"), "{error}");
    }

    #[test]
    fn apply_edits_not_found_errors() {
        let content = "line1\nline2\n";
        let edits = vec![ReplaceEdit {
            old_text: "nope".to_string(),
            new_text: "yep".to_string(),
        }];
        let r = apply_edits_to_normalized_content(content, &edits, "/x");
        assert!(r.is_err());
        assert_eq!(r.unwrap_err().code, crate::error::FileErrorCode::NotFound);
    }

    #[test]
    fn apply_edits_duplicate_errors() {
        let content = "dup\nmid\ndup\n";
        let edits = vec![ReplaceEdit {
            old_text: "dup".to_string(),
            new_text: "x".to_string(),
        }];
        let r = apply_edits_to_normalized_content(content, &edits, "/x");
        assert!(r.is_err());
        let error = r.unwrap_err();
        assert_eq!(error.code, crate::error::FileErrorCode::Invalid);
        let message = error.to_string();
        assert!(message.contains("Match 1 at line 1"));
        assert!(message.contains("Match 2 at line 3"));
        assert!(message.contains("2: mid"));
    }

    #[test]
    fn duplicate_diagnostics_preserve_original_unicode_and_batch_index() {
        let edits = vec![
            ReplaceEdit {
                old_text: "heading".into(),
                new_text: "title".into(),
            },
            ReplaceEdit {
                old_text: "it's".into(),
                new_text: "changed".into(),
            },
        ];
        let error = apply_edits_to_normalized_content(
            "heading\n第一处 it’s\n中间\n第二处 it's\n",
            &edits,
            "/x",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("2 occurrences of edits[1]"));
        assert!(error.contains("Match 1 at line 2"));
        assert!(error.contains("Match 2 at line 4"));
        assert!(error.contains("2: 第一处 it’s"));
    }

    #[test]
    fn duplicate_diagnostics_bound_matches_and_long_unicode_lines() {
        let content = format!("{} repeated\n", "界".repeat(1000)).repeat(20);
        let normalized = normalize_for_fuzzy_match(&content);
        let context = duplicate_match_context(&content, &normalized, "repeated");
        assert!(context.contains("Match 5 at line 5"));
        assert!(!context.contains("Match 6"));
        assert!(context.contains("More matches omitted"));
        assert!(context.contains("[line truncated]"));
        assert!(context.len() < 12_000);
    }

    #[test]
    fn apply_edits_overlap_errors() {
        let content = "overlap region here\n";
        let edits = vec![
            ReplaceEdit {
                old_text: "overlap region".to_string(),
                new_text: "A".to_string(),
            },
            ReplaceEdit {
                old_text: "region here".to_string(),
                new_text: "B".to_string(),
            },
        ];
        let r = apply_edits_to_normalized_content(content, &edits, "/x");
        assert!(r.is_err());
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("overlap"));
    }

    #[test]
    fn apply_edits_no_change_errors() {
        let content = "same\n";
        let edits = vec![ReplaceEdit {
            old_text: "same".to_string(),
            new_text: "same".to_string(),
        }];
        let r = apply_edits_to_normalized_content(content, &edits, "/x");
        assert!(r.is_err());
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("No changes"));
    }

    #[test]
    fn generate_unified_patch_has_headers() {
        let patch = generate_unified_patch("/x", "a\nb\n", "a\nB\n");
        assert!(patch.contains("--- /x"));
        assert!(patch.contains("+++ /x"));
        assert!(patch.contains("-b"));
        assert!(patch.contains("+B"));
    }
}
