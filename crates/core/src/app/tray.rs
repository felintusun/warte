//! The notes you leave on changes and in Markdown reviews, waiting for your next message.

use super::{App, changes};
use crate::present::Frontend;

impl<F: Frontend> App<F> {
    /// Returns how many notes go with your next message.
    pub(super) fn notes_waiting(&self) -> usize {
        let kept: usize = self
            .pane
            .kept_review_notes
            .iter()
            .map(|notes| notes.count)
            .sum();
        let open = self
            .pane
            .markdown_preview
            .as_ref()
            .map_or(0, |preview| preview.annotations.len());
        self.pane.line_comments.len() + kept + open
    }

    /// Takes the notes waiting, as the message gives them; `None` without any.
    pub(super) fn take_notes(&mut self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.pane.line_comments.is_empty() {
            parts.push(changes::message(
                &self.pane.line_comments,
                self.pane_folder(),
            ));
            self.pane.line_comments.clear();
            self.pane.dirty.changes = true;
        }
        let mut reviews = std::mem::take(&mut self.pane.kept_review_notes);
        reviews.extend(self.take_open_review_notes());
        for review in reviews {
            parts.push(review.sent(&mut self.pane.last_reviewed_markdown));
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// Drops the notes waiting, those of the open review with them.
    pub(super) fn discard_notes(&mut self) {
        if !self.pane.line_comments.is_empty() {
            self.pane.line_comments.clear();
            self.pane.dirty.changes = true;
        }
        self.pane.kept_review_notes.clear();
        self.clear_open_review_notes();
    }
}
