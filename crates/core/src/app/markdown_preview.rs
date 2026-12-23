//! Markdown review workbench for `.md` files and agent plans (`ExitPlanMode`): typed section &
//! multi-section range annotations (`Comment`, `Replace`, `Remove`, `Keep`), verbatim `Keep`
//! verification across revisions, Rendered / Source / Diff views, and a modal, docked or
//! full-window layout.

use std::path::Path;

use super::{App, Reading};
use crate::chat::Body;
use crate::ipc::{MarkdownUnread, Read};
use crate::plan::{self, AnnotationKind, MarkdownTarget, PlanPart, ReviewAnnotation};
use crate::present::Frontend;
use crate::present::model::{PreviewLayout, PreviewMode};

/// Snapshot of the last Markdown document sent for revision in the current session, used for
/// round-to-round diffs and verbatim `Keep` lock verification of the same document only.
#[derive(Debug, Clone)]
pub(super) struct ReviewedSnapshot {
    /// The document's path, as [`Preview::file_path`]; `None` for the session's plan.
    file_path: Option<String>,
    markdown: String,
    locked: Vec<String>,
}

impl ReviewedSnapshot {
    /// Returns the snapshot of `preview` as it is sent: its `Keep` sections are the locks, or,
    /// if it has none, those of `previous` when that is of the same document.
    fn of_sent(preview: &Preview, previous: Option<&Self>) -> Self {
        let new_locks: Vec<String> = preview
            .annotations
            .iter()
            .filter(|ann| ann.kind == AnnotationKind::Keep)
            .map(|ann| match ann.selection.as_deref().map(str::trim) {
                Some(selected) if !selected.is_empty() => selected,
                _ => plan::range_source(&preview.markdown, &preview.parts, ann.start, ann.end),
            })
            .filter(|src| !src.is_empty())
            .map(str::to_owned)
            .collect();
        let locked = if new_locks.is_empty() {
            previous
                .filter(|prev| prev.is_of(preview.file_path.as_deref()))
                .map_or_else(Vec::new, |prev| prev.locked.clone())
        } else {
            new_locks
        };
        Self {
            file_path: preview.file_path.clone(),
            markdown: preview.markdown.clone(),
            locked,
        }
    }

    fn is_of(&self, file_path: Option<&str>) -> bool {
        self.file_path.as_deref() == file_path
    }
}

/// A review's notes taken out of it, waiting to go with your next message.
#[derive(Debug, Clone)]
pub(super) struct ReviewNotes {
    /// The notes as the message gives them.
    pub message: String,
    pub count: usize,
    /// What the document is checked against once the notes are sent.
    snapshot: ReviewedSnapshot,
}

impl ReviewNotes {
    /// Returns the notes of `preview`; `None` if it has none.
    fn of(preview: &Preview, previous: Option<&ReviewedSnapshot>) -> Option<Self> {
        if preview.annotations.is_empty() {
            return None;
        }
        Some(Self {
            message: plan::review_feedback_for_doc(
                &preview.doc,
                &preview.parts,
                &preview.annotations,
                preview.file_path.as_deref(),
            ),
            count: preview.annotations.len(),
            snapshot: ReviewedSnapshot::of_sent(preview, previous),
        })
    }

    /// Returns the message, and keeps the snapshot as the one of the review last sent.
    pub(super) fn sent(self, last_reviewed: &mut Option<ReviewedSnapshot>) -> String {
        *last_reviewed = Some(self.snapshot);
        self.message
    }
}

/// Active annotation editor target inside the Markdown review workbench.
#[derive(Debug, Clone)]
enum Editing {
    New {
        start: usize,
        end: usize,
        kind: AnnotationKind,
        draft_text: String,
        selection: Option<String>,
    },
    Existing(usize),
}

/// Active Markdown review workbench state owned by [`App`].
#[derive(Debug, Clone)]
pub(crate) struct Preview {
    /// Display path when reviewing a `.md` file (e.g. `docs/design.md`), or `None` for a plan.
    pub file_path: Option<String>,
    pub markdown: String,
    pub doc: crate::markdown::Document,
    pub title: String,
    pub parts: Vec<PlanPart>,
    pub annotations: Vec<ReviewAnnotation>,
    pub mode: PreviewMode,
    pub layout: PreviewLayout,
    pub range_anchor: Option<usize>,
    pub range: Option<(usize, usize)>,
    editing: Option<Editing>,
    pub previous_markdown: Option<String>,
    pub lock_total: usize,
    pub lock_violations: Vec<String>,
}

impl Preview {
    fn from_markdown(
        file_path: Option<String>,
        markdown: String,
        previous: Option<&ReviewedSnapshot>,
        layout: PreviewLayout,
    ) -> Self {
        let doc = crate::markdown::Document::parse(&markdown);
        let title = file_path
            .clone()
            .or_else(|| doc.title().map(|t| crate::tools::truncate_chars(&t, 64)))
            .unwrap_or_else(|| "Plan review".to_owned());
        let parts = plan::document_parts_from(&doc);
        let previous = previous.filter(|prev| prev.is_of(file_path.as_deref()));
        let (previous_markdown, lock_total, lock_violations) = match previous {
            Some(prev) if prev.markdown != markdown => {
                let violations = plan::verify_locks(&markdown, &prev.locked);
                (Some(prev.markdown.clone()), prev.locked.len(), violations)
            }
            _ => (None, 0, Vec::new()),
        };
        Self {
            file_path,
            markdown,
            doc,
            title,
            parts,
            annotations: Vec::new(),
            mode: PreviewMode::Rendered,
            layout,
            range_anchor: None,
            range: None,
            editing: None,
            previous_markdown,
            lock_total,
            lock_violations,
        }
    }

    pub(crate) fn editing_existing(&self) -> Option<usize> {
        match self.editing {
            Some(Editing::Existing(index)) => Some(index),
            _ => None,
        }
    }

    pub(crate) fn editing_new(&self) -> Option<(usize, usize, AnnotationKind, &str, Option<&str>)> {
        match &self.editing {
            Some(Editing::New {
                start,
                end,
                kind,
                draft_text,
                selection,
            }) => Some((
                *start,
                *end,
                *kind,
                draft_text.as_str(),
                selection.as_deref(),
            )),
            _ => None,
        }
    }
}

fn display_relative(path: &Path, cwd: Option<&Path>) -> String {
    let shown = cwd
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    shown.display().to_string()
}

impl<F: Frontend> App<F> {
    /// Opens a `.md` file or agent Plan (`ExitPlanMode`) tool call at transcript entry `index`
    /// in the Markdown review workbench. Regular chat messages are not opened here.
    pub(super) fn open_markdown_preview(&mut self, index: usize) {
        let Some(entry) = self.pane.chat.entries.get(index) else {
            return;
        };
        let Body::Tool { tool, .. } = &entry.body else {
            return;
        };
        let Some(target) = plan::markdown_target(&tool.call) else {
            return;
        };
        match target {
            MarkdownTarget::Plan(plan) => {
                self.show_markdown_preview(None, &plan);
            }
            MarkdownTarget::File {
                path,
                inline_content,
            } => {
                let root = self
                    .pane_folder()
                    .map_or_default(std::path::Path::to_path_buf);
                let display_path = display_relative(
                    &path,
                    (!root.as_os_str().is_empty()).then_some(root.as_path()),
                );
                let pane = self.pane.id;
                self.read(
                    Read::MarkdownFile { root, path },
                    Reading::MarkdownFile {
                        pane,
                        display_path,
                        fallback: inline_content,
                    },
                );
            }
        }
    }

    /// Opens the currently selected `.md` file in the Changes panel in the Markdown review
    /// workbench.
    pub(super) fn preview_changed_markdown(&mut self) {
        let Some((root, path)) = self
            .pane
            .changes
            .as_ref()
            .and_then(|changes| changes.picked.as_ref())
            .filter(|picked| plan::is_markdown_path(&picked.path))
            .map(|picked| (picked.root.clone(), picked.path.clone()))
        else {
            return;
        };
        let display_path = path.display().to_string();
        self.close_changes();
        let pane = self.pane.id;
        self.read(
            Read::MarkdownFile { root, path },
            Reading::MarkdownFile {
                pane,
                display_path,
                fallback: None,
            },
        );
    }

    /// Handles the daemon's answer to [`Read::MarkdownFile`].
    pub(super) fn markdown_file_read(
        &mut self,
        display_path: String,
        fallback: Option<String>,
        result: Result<String, MarkdownUnread>,
    ) {
        let unread = match result {
            Ok(content) => return self.show_markdown_preview(Some(display_path), &content),
            Err(unread) => unread,
        };
        if let Some(inline) = fallback.filter(|text| !text.trim().is_empty()) {
            return self.show_markdown_preview(Some(display_path), &inline);
        }
        match unread {
            // A session may write outside its folder, as Claude Code does its memory; that is
            // no failure of the session's.
            MarkdownUnread::Outside(_) => self.pane.chat.info(unread.to_string()),
            MarkdownUnread::Failed(_) => self.fail(unread.to_string()),
        }
    }

    fn show_markdown_preview(&mut self, file_path: Option<String>, markdown: &str) {
        let trimmed = markdown.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let layout = self
            .pane
            .markdown_preview
            .as_ref()
            .map_or(PreviewLayout::Popout, |preview| preview.layout);
        if let Some(shown) = self.pane.markdown_preview.take() {
            self.keep_review_notes(&shown);
        }
        self.pane.markdown_preview = Some(Preview::from_markdown(
            file_path,
            trimmed,
            self.pane.last_reviewed_markdown.as_ref(),
            layout,
        ));
        self.sync_markdown_preview();
    }

    /// Closes the Markdown review workbench; its notes wait to go with your next message.
    pub(super) fn close_markdown_preview(&mut self) {
        if let Some(preview) = self.pane.markdown_preview.take() {
            self.view.clear_markdown_preview();
            self.keep_review_notes(&preview);
        }
    }

    /// Shows the open Markdown review workbench over the window, beside the chat, or over the
    /// whole window.
    pub(super) fn set_preview_layout(&mut self, layout: PreviewLayout) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        preview.layout = layout;
        self.sync_markdown_preview();
    }

    /// Switches between Rendered, Source, and Diff views.
    pub(super) fn set_preview_mode(&mut self, mode: PreviewMode) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if mode == PreviewMode::Diff && preview.previous_markdown.is_none() {
            return;
        }
        preview.mode = mode;
        self.sync_markdown_preview();
    }

    /// Selects a single section, or extends a contiguous section range when `extend` (Shift) is set.
    pub(super) fn select_preview_section(&mut self, index: usize, extend: bool) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if index >= preview.parts.len() {
            return;
        }
        if extend && let Some(anchor) = preview.range_anchor {
            preview.range = Some((anchor.min(index), anchor.max(index)));
        } else if preview.range == Some((index, index)) {
            preview.range_anchor = None;
            preview.range = None;
        } else {
            preview.range_anchor = Some(index);
            preview.range = Some((index, index));
        }
        self.sync_markdown_preview();
    }

    /// Selects an entire AST heading section (from the heading at `section_index` through all
    /// blocks before the next heading of equal or higher level).
    pub(super) fn select_preview_heading_section(&mut self, section_index: usize) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        let Some(part) = preview.parts.get(section_index) else {
            return;
        };
        let section_end_byte = preview
            .doc
            .headings()
            .into_iter()
            .find(|h| h.span.start == part.range.start)
            .map_or(part.range.end, |h| h.section_span.end);
        let end = preview
            .parts
            .iter()
            .enumerate()
            .skip(section_index)
            .take_while(|(_, p)| p.range.start < section_end_byte)
            .last()
            .map_or(section_index, |(idx, _)| idx);
        preview.range_anchor = Some(section_index);
        preview.range = Some((section_index, end));
        self.sync_markdown_preview();
    }

    /// Annotates an exact text selection captured from a rendered block in the Markdown preview.
    pub(super) fn annotate_preview_selection(
        &mut self,
        owner: &str,
        selected: &str,
        kind: AnnotationKind,
    ) {
        let trimmed = selected.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        let section_index = parse_preview_owner_index(owner)
            .filter(|&idx| idx < preview.parts.len())
            .unwrap_or(0);
        if preview.parts.is_empty() {
            return;
        }
        apply_selection_annotation(preview, section_index, section_index, trimmed, kind);
        self.sync_markdown_preview();
    }

    /// Annotates an exact UTF-8 byte selection from the Source view's `TextInput`.
    pub(super) fn annotate_preview_source_selection(
        &mut self,
        anchor: usize,
        cursor: usize,
        kind: AnnotationKind,
    ) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if preview.parts.is_empty() {
            return;
        }
        let len = preview.markdown.len();
        let lo = anchor.min(cursor).min(len);
        let hi = anchor.max(cursor).min(len);
        if lo >= hi
            || !preview.markdown.is_char_boundary(lo)
            || !preview.markdown.is_char_boundary(hi)
        {
            return;
        }
        let selected = preview.markdown.get(lo..hi).unwrap_or("").trim().to_owned();
        if selected.is_empty() {
            return;
        }
        let overlapping: Vec<usize> = preview
            .parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.range.end > lo && p.range.start < hi)
            .map(|(idx, _)| idx)
            .collect();
        let start = overlapping.first().copied().unwrap_or(0);
        let end = overlapping.last().copied().unwrap_or(start);
        apply_selection_annotation(preview, start, end, &selected, kind);
        self.sync_markdown_preview();
    }

    /// Clears any active multi-section selection range.
    pub(super) fn clear_preview_range(&mut self) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if preview.range.take().is_some() {
            preview.range_anchor = None;
            self.sync_markdown_preview();
        }
    }

    /// Starts adding a typed annotation on `section` (or the active range when `section` is `None`
    /// or inside the active range). `Remove` and `Keep` apply immediately in one click.
    pub(super) fn start_preview_annotation(
        &mut self,
        section: Option<usize>,
        kind: AnnotationKind,
    ) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        let target = match (section, preview.range) {
            (Some(idx), Some((lo, hi))) if idx >= lo && idx <= hi => (lo, hi),
            (Some(idx), _) if idx < preview.parts.len() => (idx, idx),
            (None, Some((lo, hi))) => (lo, hi),
            _ => return,
        };
        let (start, end) = target;
        // Remove and Keep work in one click with no typing required.
        if matches!(kind, AnnotationKind::Remove | AnnotationKind::Keep) {
            preview.annotations.push(ReviewAnnotation {
                start,
                end,
                kind,
                text: String::new(),
                selection: None,
            });
            preview.editing = None;
            preview.range = None;
            preview.range_anchor = None;
            self.sync_markdown_preview();
            return;
        }
        let draft_text = if kind == AnnotationKind::Replace {
            plan::range_source(&preview.markdown, &preview.parts, start, end).to_owned()
        } else {
            String::new()
        };
        preview.editing = Some(Editing::New {
            start,
            end,
            kind,
            draft_text,
            selection: None,
        });
        self.sync_markdown_preview();
    }

    /// Changes the intent of the new-annotation draft currently being composed.
    pub(super) fn set_preview_draft_kind(&mut self, kind: AnnotationKind) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if let Some(Editing::New {
            start,
            end,
            kind: current,
            draft_text,
            selection,
        }) = preview.editing.as_mut()
        {
            let was_empty = draft_text.trim().is_empty();
            *current = kind;
            if kind == AnnotationKind::Replace && was_empty {
                *draft_text = match selection.as_deref() {
                    Some(selected) => selected.to_owned(),
                    None => plan::range_source(&preview.markdown, &preview.parts, *start, *end)
                        .to_owned(),
                };
            }
            self.sync_markdown_preview();
        }
    }

    /// Commits the new annotation being composed in the review rail.
    pub(super) fn save_new_preview_annotation(&mut self, text: &str) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        let Some(Editing::New {
            start,
            end,
            kind,
            selection,
            ..
        }) = preview.editing.take()
        else {
            return;
        };
        let trimmed = text.trim();
        let needs_text = matches!(kind, AnnotationKind::Comment | AnnotationKind::Replace);
        if !needs_text || !trimmed.is_empty() {
            preview.annotations.push(ReviewAnnotation {
                start,
                end,
                kind,
                text: trimmed.to_owned(),
                selection,
            });
        }
        preview.range = None;
        preview.range_anchor = None;
        self.sync_markdown_preview();
    }

    /// Cancels whichever annotation editor (new or existing) is currently open.
    pub(super) fn cancel_preview_annotation(&mut self) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if preview.editing.take().is_some() {
            self.sync_markdown_preview();
        }
    }

    /// Opens inline editing on existing annotation `index` in the review rail.
    pub(super) fn edit_preview_annotation(&mut self, index: usize) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if index < preview.annotations.len() {
            preview.editing = Some(Editing::Existing(index));
            self.sync_markdown_preview();
        }
    }

    /// Updates an existing annotation's intent and text.
    pub(super) fn update_preview_annotation(
        &mut self,
        index: usize,
        kind: AnnotationKind,
        text: &str,
    ) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        let trimmed = text.trim();
        let needs_text = matches!(kind, AnnotationKind::Comment | AnnotationKind::Replace);
        if needs_text && trimmed.is_empty() {
            if index < preview.annotations.len() {
                preview.annotations.remove(index);
            }
        } else if let Some(ann) = preview.annotations.get_mut(index) {
            ann.kind = kind;
            ann.text = trimmed.to_owned();
        }
        preview.editing = None;
        self.sync_markdown_preview();
    }

    /// Removes annotation `index` from the review rail.
    pub(super) fn remove_preview_annotation(&mut self, index: usize) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        if index < preview.annotations.len() {
            preview.annotations.remove(index);
            preview.editing = None;
            self.sync_markdown_preview();
        }
    }

    /// Sends (or inserts into draft) a prompt listing every verbatim `Keep` section that was
    /// altered since the previous reviewed revision.
    pub(super) fn flag_preview_lock_violations(&mut self) {
        let Some(preview) = self.pane.markdown_preview.as_ref() else {
            return;
        };
        let feedback =
            plan::lock_violation_feedback(&preview.lock_violations, preview.file_path.as_deref());
        if feedback.is_empty() {
            return;
        }
        if matches!(self.location, super::Location::Workspace) {
            self.stop_speaking();
            self.send(&feedback);
        } else {
            self.append_draft(&feedback);
            self.view.focus_composer();
        }
    }

    /// Sends the notes waiting, this review's with them, and closes the review unless it is
    /// docked. Outside a session they go into the draft instead.
    pub(super) fn send_preview_comments(&mut self) {
        let Some(docked) = self
            .pane
            .markdown_preview
            .as_ref()
            .map(|preview| preview.layout == PreviewLayout::Docked)
        else {
            return;
        };
        if matches!(self.location, super::Location::Workspace) {
            self.stop_speaking();
            self.send_notes();
        } else if let Some(notes) = self.take_notes() {
            self.append_draft(&notes);
            self.view.focus_composer();
        }
        if !docked {
            self.close_markdown_preview();
        }
    }

    /// Takes the notes of the open review, which stays open; `None` without any.
    pub(super) fn take_open_review_notes(&mut self) -> Option<ReviewNotes> {
        let preview = self.pane.markdown_preview.as_ref()?;
        let notes = ReviewNotes::of(preview, self.pane.last_reviewed_markdown.as_ref())?;
        self.clear_open_review_notes();
        Some(notes)
    }

    /// Drops the notes of the open review, and the note or range you were at.
    pub(super) fn clear_open_review_notes(&mut self) {
        let Some(preview) = self.pane.markdown_preview.as_mut() else {
            return;
        };
        preview.annotations.clear();
        preview.editing = None;
        preview.range = None;
        preview.range_anchor = None;
        self.sync_markdown_preview();
    }

    /// Keeps the notes of a review that closes, to go with your next message.
    fn keep_review_notes(&mut self, preview: &Preview) {
        if let Some(notes) = ReviewNotes::of(preview, self.pane.last_reviewed_markdown.as_ref()) {
            self.pane.kept_review_notes.push(notes);
        }
    }

    fn sync_markdown_preview(&mut self) {
        if let Some(preview) = &self.pane.markdown_preview {
            self.view.set_markdown_preview(preview);
        }
    }
}

fn parse_preview_owner_index(owner: &str) -> Option<usize> {
    let rest = owner.strip_prefix("mdpreview:")?;
    let digits = rest.split(':').next()?;
    digits.parse::<usize>().ok()
}

fn apply_selection_annotation(
    preview: &mut Preview,
    start: usize,
    end: usize,
    selected: &str,
    kind: AnnotationKind,
) {
    if matches!(kind, AnnotationKind::Remove | AnnotationKind::Keep) {
        preview.annotations.push(ReviewAnnotation {
            start,
            end,
            kind,
            text: String::new(),
            selection: Some(selected.to_owned()),
        });
        preview.editing = None;
        preview.range = None;
        preview.range_anchor = None;
        return;
    }
    let draft_text = if kind == AnnotationKind::Replace {
        selected.to_owned()
    } else {
        String::new()
    };
    preview.editing = Some(Editing::New {
        start,
        end,
        kind,
        draft_text,
        selection: Some(selected.to_owned()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(
        file_path: Option<&str>,
        markdown: &str,
        previous: Option<&ReviewedSnapshot>,
    ) -> Preview {
        Preview::from_markdown(
            file_path.map(str::to_owned),
            markdown.to_owned(),
            previous,
            PreviewLayout::Popout,
        )
    }

    fn sent_keeping(
        preview: &mut Preview,
        kept: &str,
        previous: Option<&ReviewedSnapshot>,
    ) -> ReviewedSnapshot {
        preview.annotations.push(ReviewAnnotation {
            start: 0,
            end: 0,
            kind: AnnotationKind::Keep,
            text: String::new(),
            selection: Some(kept.to_owned()),
        });
        ReviewedSnapshot::of_sent(preview, previous)
    }

    #[test]
    fn a_revision_is_diffed_and_checked_against_the_same_document() {
        let mut design = opened(Some("docs/design.md"), "# Design\n\nKeep this.\n", None);
        let sent = sent_keeping(&mut design, "Keep this.", None);

        let revised = opened(
            Some("docs/design.md"),
            "# Design\n\nChanged.\n",
            Some(&sent),
        );
        assert_eq!(
            revised.previous_markdown.as_deref(),
            Some("# Design\n\nKeep this.\n")
        );
        assert_eq!(revised.lock_violations, ["Keep this."]);

        let other = opened(Some("README.md"), "# Readme\n", Some(&sent));
        assert_eq!(other.previous_markdown, None);
        assert_eq!(other.lock_total, 0);
        assert!(other.lock_violations.is_empty());

        let plan = opened(None, "# Plan\n", Some(&sent));
        assert_eq!(plan.previous_markdown, None);
        assert!(plan.lock_violations.is_empty());
    }

    #[test]
    fn locks_carry_over_only_within_one_document() {
        let mut design = opened(Some("docs/design.md"), "# Design\n\nKeep this.\n", None);
        let sent = sent_keeping(&mut design, "Keep this.", None);

        let again = opened(
            Some("docs/design.md"),
            "# Design\n\nKeep this.\nMore.\n",
            Some(&sent),
        );
        let carried = ReviewedSnapshot::of_sent(&again, Some(&sent));
        assert_eq!(carried.locked, ["Keep this."]);

        let other = opened(Some("README.md"), "# Readme\n", Some(&sent));
        let fresh = ReviewedSnapshot::of_sent(&other, Some(&sent));
        assert!(fresh.locked.is_empty());
    }
}
