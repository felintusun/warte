//! Pure sans-IO horizontal strip geometry for side-by-side session slots, modeled after niri's
//! scrolling strip.

use crate::ids::PaneId;

/// The width presets `Ctrl+Alt+R` cycles through: a third, a half, two thirds of the viewport.
pub const PRESETS: [f32; 3] = [1.0 / 3.0, 0.5, 2.0 / 3.0];

/// Default viewport share when a new slot opens beside others.
pub const DEFAULT_VIEWPORT_SHARE: f32 = 0.5;

/// Bounds for the maximum open slots setting.
pub const SLOT_CAP_RANGE: std::ops::RangeInclusive<usize> = 2..=16;

/// Default maximum number of open slots before opening another asks to close the oldest one.
pub const DEFAULT_SLOT_CAP: usize = 10;

/// How wide a slot asks to be relative to the viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SlotWidth {
    /// A fraction of the viewport width (presets: 1/3, 1/2, 2/3), clamped to `[min_slot_px, viewport]`.
    ViewportShare(f32),
    /// A fixed width in logical pixels (from dragging a gap), clamped to `[min_slot_px, viewport]`.
    LogicalPx(f32),
}

impl Default for SlotWidth {
    fn default() -> Self {
        Self::ViewportShare(DEFAULT_VIEWPORT_SHARE)
    }
}

/// Pure geometric constants for the horizontal strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StripConfig {
    /// Horizontal gap between neighbouring slots, in logical pixels.
    pub gap_px: f32,
    /// Minimum readable slot width, in logical pixels (~30rem).
    pub min_slot_px: f32,
    /// Maximum number of open slots before opening another asks to close the oldest one.
    pub max_slots: usize,
    /// Number of off-screen adjacent slots kept near each edge of the viewport.
    pub adjacent_buffer: usize,
    /// When only one slot is open, expand it to fill the full viewport width.
    pub expand_single: bool,
}

impl Default for StripConfig {
    fn default() -> Self {
        Self {
            gap_px: 8.0,
            min_slot_px: 360.0,
            max_slots: DEFAULT_SLOT_CAP,
            adjacent_buffer: 1,
            expand_single: true,
        }
    }
}

/// Pure spatial visibility of a slot relative to the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    /// At least partially inside the viewport (or holding focus).
    InView,
    /// Within `adjacent_buffer` slots of the viewport.
    Adjacent,
    /// Farther from the viewport than `adjacent_buffer`.
    Distant,
}

/// One slot's layout state on the strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub id: PaneId,
    pub width: SlotWidth,
    /// Full-viewport width toggle (`Ctrl+Alt+F`); toggling off restores `width`.
    pub maximized: bool,
    /// Monotonic focus sequence number for deterministic oldest-slot selection.
    pub last_focused_seq: u64,
}

/// Pure input operations on a [`Strip`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StripOp {
    /// Inserts `id` immediately to the right of the focused slot (or at 0 if empty) and focuses it.
    OpenRightOfFocus { id: PaneId, width: SlotWidth },
    /// Removes `id` from the strip, focusing a neighbour if `id` held focus.
    Close(PaneId),
    /// Focuses `id` and scrolls minimally to bring it into view.
    Focus(PaneId),
    /// Moves focus left (`-1`) or right (`+1`) by `delta` slots.
    FocusDelta(isize),
    /// Focuses the first slot.
    FocusFirst,
    /// Focuses the last slot.
    FocusLast,
    /// Moves the focused slot left (`-1`) or right (`+1`) by one position.
    MoveDelta(isize),
    /// Cycles the focused slot's width through [`PRESETS`].
    CyclePreset,
    /// Toggles full-viewport width on the focused slot, preserving its prior [`SlotWidth`].
    ToggleMaximize,
    /// Sets `id`'s fixed width in logical pixels (dragging the gap to its right).
    SetFixedWidth { id: PaneId, width_px: f32 },
    /// Scrolls the viewport horizontally by `delta_px` without changing focus.
    ScrollBy(f32),
    /// Updates the viewport width in logical pixels when the window resizes.
    SetViewportWidth(f32),
}

/// Pure spatial geometry resolved for one slot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlotGeometry {
    pub id: PaneId,
    pub index: usize,
    pub x_px: f32,
    pub width_px: f32,
    pub focused: bool,
    pub maximized: bool,
    pub visibility: Visibility,
}

/// Pure spatial geometry of the strip for a single frame, derived solely from [`Strip`].
#[derive(Debug, Clone, PartialEq)]
pub struct StripGeometry {
    pub slots: Vec<SlotGeometry>,
    pub scroll_x: f32,
    pub total_width_px: f32,
    pub viewport_width_px: f32,
    /// Slots wholly to the left of the viewport (`x + width <= scroll_x`).
    pub offscreen_left: Vec<PaneId>,
    /// Slots wholly to the right of the viewport (`x >= scroll_x + viewport_width`).
    pub offscreen_right: Vec<PaneId>,
}

/// Pure sans-IO horizontal strip of session slots.
///
/// `view_pos` is the viewport's left edge **relative to the focused slot's left edge**:
/// `view_pos == 0.0` aligns the focused slot flush with the left edge of the viewport, and
/// negative values place it to the right inside the viewport. Anchoring to the focused slot
/// keeps the pane you are reading visually still whenever slots to its left open, close,
/// or resize.
#[derive(Debug, Clone, PartialEq)]
pub struct Strip {
    slots: Vec<Slot>,
    focused: Option<usize>,
    view_pos: f32,
    viewport_width: f32,
    focus_seq: u64,
    config: StripConfig,
}

impl Strip {
    /// Creates an empty strip with `viewport_width` and `config`.
    pub fn new(viewport_width: f32, config: StripConfig) -> Self {
        Self {
            slots: Vec::new(),
            focused: None,
            view_pos: 0.0,
            viewport_width: sanitize_positive(viewport_width, config.min_slot_px),
            focus_seq: 0,
            config,
        }
    }

    pub fn config(&self) -> StripConfig {
        self.config
    }

    pub fn set_max_slots(&mut self, cap: usize) {
        self.config.max_slots = cap.clamp(*SLOT_CAP_RANGE.start(), *SLOT_CAP_RANGE.end());
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn at_cap(&self) -> bool {
        self.slots.len() >= self.config.max_slots
    }

    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    /// Replaces the strip's slots from a persisted snapshot `(id, width, maximized)` and focuses
    /// `focused` (clamped to the last slot when non-empty).
    pub fn restore(&mut self, slots: Vec<(PaneId, SlotWidth, bool)>, focused: usize) {
        self.slots.clear();
        self.focused = None;
        self.view_pos = 0.0;
        self.focus_seq = 0;
        for (id, width, maximized) in slots {
            self.focus_seq += 1;
            self.slots.push(Slot {
                id,
                width,
                maximized,
                last_focused_seq: self.focus_seq,
            });
        }
        if !self.slots.is_empty() {
            let target = focused.min(self.slots.len() - 1);
            self.focus_index(target);
        }
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.focused
    }

    pub fn focused_id(&self) -> Option<PaneId> {
        self.focused
            .and_then(|idx| self.slots.get(idx))
            .map(|s| s.id)
    }

    pub fn index_of(&self, id: PaneId) -> Option<usize> {
        self.slots.iter().position(|slot| slot.id == id)
    }

    /// Returns the slot looked at longest ago (excluding the focused slot when others exist),
    /// for prompting when the slot limit is reached.
    pub fn oldest_unfocused(&self) -> Option<PaneId> {
        let focused = self.focused_id();
        self.slots
            .iter()
            .filter(|slot| self.slots.len() <= 1 || Some(slot.id) != focused)
            .min_by_key(|slot| slot.last_focused_seq)
            .map(|slot| slot.id)
    }

    /// Applies `op` deterministically to the strip.
    pub fn apply(&mut self, op: StripOp) {
        match op {
            StripOp::OpenRightOfFocus { id, width } => self.open_right_of_focus(id, width),
            StripOp::Close(id) => self.close(id),
            StripOp::Focus(id) => {
                if let Some(index) = self.index_of(id) {
                    self.focus_index(index);
                }
            }
            StripOp::FocusDelta(delta) => {
                if let Some(current) = self.focused
                    && !self.slots.is_empty()
                {
                    let target = current
                        .saturating_add_signed(delta)
                        .min(self.slots.len() - 1);
                    self.focus_index(target);
                }
            }
            StripOp::FocusFirst => {
                if !self.slots.is_empty() {
                    self.focus_index(0);
                }
            }
            StripOp::FocusLast => {
                if !self.slots.is_empty() {
                    self.focus_index(self.slots.len() - 1);
                }
            }
            StripOp::MoveDelta(delta) => self.move_focused(delta),
            StripOp::CyclePreset => self.cycle_preset(),
            StripOp::ToggleMaximize => self.toggle_maximize(),
            StripOp::SetFixedWidth { id, width_px } => self.set_fixed_width(id, width_px),
            StripOp::ScrollBy(delta_px) => self.scroll_by(delta_px),
            StripOp::SetViewportWidth(width_px) => {
                self.viewport_width = sanitize_positive(width_px, self.config.min_slot_px);
                self.clamp_view_pos();
            }
        }
    }

    /// Computes pure spatial geometry: rectangles, scroll offset, off-screen slots, and visibility.
    pub fn geometry(&self) -> StripGeometry {
        let rects = self.rects();
        let total_width_px = rects.last().map_or(0.0, |&(x, w)| x + w);
        let scroll_x = self.scroll_x_for(&rects, total_width_px);
        let view_right = scroll_x + self.viewport_width;

        let mut first_visible: Option<usize> = None;
        let mut last_visible: Option<usize> = None;
        for (index, &(x, w)) in rects.iter().enumerate() {
            if x + w > scroll_x && x < view_right {
                if first_visible.is_none() {
                    first_visible = Some(index);
                }
                last_visible = Some(index);
            }
        }

        let buf_start = first_visible.map(|i| i.saturating_sub(self.config.adjacent_buffer));
        let buf_end = last_visible.map(|i| i.saturating_add(self.config.adjacent_buffer));

        let mut offscreen_left = Vec::new();
        let mut offscreen_right = Vec::new();
        let mut slots = Vec::with_capacity(self.slots.len());

        for (index, (slot, &(x_px, width_px))) in self.slots.iter().zip(&rects).enumerate() {
            let in_view = x_px + width_px > scroll_x && x_px < view_right;
            if x_px + width_px <= scroll_x {
                offscreen_left.push(slot.id);
            } else if x_px >= view_right {
                offscreen_right.push(slot.id);
            }
            let visibility = if in_view || self.focused == Some(index) {
                Visibility::InView
            } else if let (Some(lo), Some(hi)) = (buf_start, buf_end)
                && index >= lo
                && index <= hi
            {
                Visibility::Adjacent
            } else {
                Visibility::Distant
            };
            slots.push(SlotGeometry {
                id: slot.id,
                index,
                x_px,
                width_px,
                focused: self.focused == Some(index),
                maximized: slot.maximized,
                visibility,
            });
        }

        StripGeometry {
            slots,
            scroll_x,
            total_width_px,
            viewport_width_px: self.viewport_width,
            offscreen_left,
            offscreen_right,
        }
    }

    fn next_focus_seq(&mut self) -> u64 {
        self.focus_seq = self.focus_seq.saturating_add(1);
        self.focus_seq
    }

    fn open_right_of_focus(&mut self, id: PaneId, width: SlotWidth) {
        // Re-opening an already present slot simply focuses it.
        if let Some(existing) = self.index_of(id) {
            self.focus_index(existing);
            return;
        }
        let prev_scroll = self.current_scroll_x();
        let insert_at = self.focused.map_or(0, |idx| idx + 1);
        let seq = self.next_focus_seq();
        self.slots.insert(
            insert_at,
            Slot {
                id,
                width,
                maximized: false,
                last_focused_seq: seq,
            },
        );
        self.focused = Some(insert_at);
        self.ensure_focused_visible_from(prev_scroll);
    }

    fn close(&mut self, id: PaneId) {
        let Some(removed) = self.index_of(id) else {
            return;
        };
        let prev_scroll = self.current_scroll_x();
        let was_focused = self.focused == Some(removed);
        self.slots.remove(removed);
        if self.slots.is_empty() {
            self.focused = None;
            self.view_pos = 0.0;
            return;
        }
        if was_focused {
            let next = removed.min(self.slots.len() - 1);
            let seq = self.next_focus_seq();
            self.focused = Some(next);
            if let Some(slot) = self.slots.get_mut(next) {
                slot.last_focused_seq = seq;
            }
            self.ensure_focused_visible_from(prev_scroll);
        } else if let Some(focused) = self.focused {
            if removed < focused {
                self.focused = Some(focused - 1);
            }
            // Anchored to the focused slot: keep its viewport position stable, clamping only
            // if the strip is now narrower than the viewport or shorter than the scroll offset.
            self.clamp_view_pos();
        }
    }

    fn focus_index(&mut self, index: usize) {
        if index >= self.slots.len() {
            return;
        }
        let prev_scroll = self.current_scroll_x();
        let seq = self.next_focus_seq();
        self.focused = Some(index);
        if let Some(slot) = self.slots.get_mut(index) {
            slot.last_focused_seq = seq;
        }
        self.ensure_focused_visible_from(prev_scroll);
    }

    fn move_focused(&mut self, delta: isize) {
        let Some(current) = self.focused else {
            return;
        };
        if self.slots.len() < 2 || delta == 0 {
            return;
        }
        let step = if delta < 0 { -1 } else { 1 };
        let target = current
            .saturating_add_signed(step)
            .min(self.slots.len() - 1);
        if target == current {
            return;
        }
        let prev_scroll = self.current_scroll_x();
        self.slots.swap(current, target);
        self.focused = Some(target);
        self.ensure_focused_visible_from(prev_scroll);
    }

    fn cycle_preset(&mut self) {
        let Some(focused) = self.focused else {
            return;
        };
        let prev_scroll = self.current_scroll_x();
        let viewport = self.viewport_width;
        if let Some(slot) = self.slots.get_mut(focused) {
            slot.maximized = false;
            let first_preset = PRESETS.first().copied().unwrap_or(DEFAULT_VIEWPORT_SHARE);
            let next = match slot.width {
                SlotWidth::ViewportShare(current) => {
                    let matched = PRESETS.iter().position(|&p| (p - current).abs() < 0.01);
                    match matched {
                        Some(idx) => PRESETS
                            .get((idx + 1) % PRESETS.len())
                            .copied()
                            .unwrap_or(first_preset),
                        None => PRESETS
                            .iter()
                            .copied()
                            .find(|&p| p > current + 0.01)
                            .unwrap_or(first_preset),
                    }
                }
                SlotWidth::LogicalPx(px) => {
                    let ratio = px / viewport.max(1.0);
                    PRESETS
                        .iter()
                        .copied()
                        .find(|&p| p > ratio + 0.01)
                        .unwrap_or(first_preset)
                }
            };
            slot.width = SlotWidth::ViewportShare(next);
        }
        self.ensure_focused_visible_from(prev_scroll);
    }

    fn toggle_maximize(&mut self) {
        let Some(focused) = self.focused else {
            return;
        };
        let prev_scroll = self.current_scroll_x();
        if let Some(slot) = self.slots.get_mut(focused) {
            slot.maximized = !slot.maximized;
        }
        self.ensure_focused_visible_from(prev_scroll);
    }

    fn set_fixed_width(&mut self, id: PaneId, width_px: f32) {
        let Some(index) = self.index_of(id) else {
            return;
        };
        let prev_scroll = self.current_scroll_x();
        let clamped = width_px.clamp(
            self.config.min_slot_px,
            self.viewport_width.max(self.config.min_slot_px),
        );
        if let Some(slot) = self.slots.get_mut(index) {
            slot.maximized = false;
            slot.width = SlotWidth::LogicalPx(clamped);
        }
        if self.focused == Some(index) {
            self.ensure_focused_visible_from(prev_scroll);
        } else {
            // Keep the focused slot visually stationary while a neighbour resizes.
            self.clamp_view_pos();
        }
    }

    fn scroll_by(&mut self, delta_px: f32) {
        if !delta_px.is_finite() || self.slots.is_empty() {
            return;
        }
        let rects = self.rects();
        let total = rects.last().map_or(0.0, |&(x, w)| x + w);
        let max_scroll = (total - self.viewport_width).max(0.0);
        let current = self.scroll_x_for(&rects, total);
        let target = (current + delta_px).clamp(0.0, max_scroll);
        if let Some(active) = self.focused.and_then(|idx| rects.get(idx)) {
            self.view_pos = target - active.0;
        }
    }

    /// Resolves `(x_px, width_px)` for each slot in order.
    fn rects(&self) -> Vec<(f32, f32)> {
        let single_fills = self.config.expand_single && self.slots.len() == 1;
        let mut x = 0.0_f32;
        let mut rects = Vec::with_capacity(self.slots.len());
        for (index, slot) in self.slots.iter().enumerate() {
            if index > 0 {
                x += self.config.gap_px;
            }
            let width = if single_fills || slot.maximized {
                self.viewport_width
            } else {
                self.resolve_width(slot.width)
            };
            rects.push((x, width));
            x += width;
        }
        rects
    }

    fn resolve_width(&self, width: SlotWidth) -> f32 {
        let max_w = self.viewport_width.max(self.config.min_slot_px);
        let raw = match width {
            SlotWidth::ViewportShare(share) => {
                // Leave room for one gap between proportional slots so two 0.5 slots fit
                // cleanly side by side without triggering an 8px horizontal scroll.
                let usable = (self.viewport_width - self.config.gap_px).max(0.0);
                let share = share.clamp(0.1, 1.0);
                if (share - 0.5).abs() < 0.001 {
                    usable * 0.5
                } else {
                    self.viewport_width * share - self.config.gap_px * (1.0 - share)
                }
            }
            SlotWidth::LogicalPx(px) => px,
        };
        raw.clamp(self.config.min_slot_px.min(self.viewport_width), max_w)
    }

    fn current_scroll_x(&self) -> f32 {
        let rects = self.rects();
        let total = rects.last().map_or(0.0, |&(x, w)| x + w);
        self.scroll_x_for(&rects, total)
    }

    fn scroll_x_for(&self, rects: &[(f32, f32)], total_width: f32) -> f32 {
        let max_scroll = (total_width - self.viewport_width).max(0.0);
        if max_scroll <= 0.0 {
            return 0.0;
        }
        let Some(&(active_x, _)) = self.focused.and_then(|idx| rects.get(idx)) else {
            return 0.0;
        };
        (active_x + self.view_pos).clamp(0.0, max_scroll)
    }

    /// Adjusts `view_pos` minimally from `prev_scroll` so the focused slot is wholly in view.
    fn ensure_focused_visible_from(&mut self, prev_scroll: f32) {
        let rects = self.rects();
        let total = rects.last().map_or(0.0, |&(x, w)| x + w);
        let max_scroll = (total - self.viewport_width).max(0.0);
        let Some(&(active_x, active_w)) = self.focused.and_then(|idx| rects.get(idx)) else {
            self.view_pos = 0.0;
            return;
        };
        let target_scroll = if max_scroll <= 0.0 {
            0.0
        } else if active_w >= self.viewport_width || active_x < prev_scroll {
            active_x
        } else if active_x + active_w > prev_scroll + self.viewport_width {
            active_x + active_w - self.viewport_width
        } else {
            prev_scroll
        };
        let clamped = target_scroll.clamp(0.0, max_scroll);
        self.view_pos = clamped - active_x;
    }

    fn clamp_view_pos(&mut self) {
        let rects = self.rects();
        let total = rects.last().map_or(0.0, |&(x, w)| x + w);
        let clamped = self.scroll_x_for(&rects, total);
        if let Some(&(active_x, _)) = self.focused.and_then(|idx| rects.get(idx)) {
            self.view_pos = clamped - active_x;
        } else {
            self.view_pos = 0.0;
        }
    }
}

fn sanitize_positive(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> PaneId {
        let mut id = PaneId::FIRST;
        for _ in 1..n {
            id = id.next();
        }
        id
    }

    fn strip_with(viewport: f32, count: u64) -> Strip {
        let mut strip = Strip::new(viewport, StripConfig::default());
        for n in 1..=count {
            strip.apply(StripOp::OpenRightOfFocus {
                id: id(n),
                width: SlotWidth::default(),
            });
        }
        strip
    }

    #[test]
    fn single_slot_fills_viewport_and_two_halves_fit_without_scrolling() {
        let mut strip = strip_with(1208.0, 1);
        let one = strip.geometry();
        assert_eq!(one.slots.len(), 1);
        assert!((one.slots.first().expect("slot 0").width_px - 1208.0).abs() < 0.01);
        assert_eq!(one.scroll_x, 0.0);

        strip.apply(StripOp::OpenRightOfFocus {
            id: id(2),
            width: SlotWidth::default(),
        });
        let two = strip.geometry();
        assert_eq!(two.slots.len(), 2);
        assert!((two.slots.first().expect("slot 0").width_px - 600.0).abs() < 0.01);
        assert!((two.slots.get(1).expect("slot 1").width_px - 600.0).abs() < 0.01);
        assert!((two.slots.get(1).expect("slot 1").x_px - 608.0).abs() < 0.01);
        assert!((two.total_width_px - 1208.0).abs() < 0.01);
        assert_eq!(two.scroll_x, 0.0);
        assert!(two.offscreen_left.is_empty());
        assert!(two.offscreen_right.is_empty());
    }

    #[test]
    fn opening_third_slot_scrolls_minimally_without_shrinking_earlier_slots() {
        let strip = strip_with(1208.0, 3);
        let geometry = strip.geometry();
        assert_eq!(strip.focused_id(), Some(id(3)));
        for slot in &geometry.slots {
            assert!((slot.width_px - 600.0).abs() < 0.01);
        }
        // Slot 1 is now off screen to the left; slots 2 and 3 fill the viewport.
        assert!((geometry.scroll_x - 608.0).abs() < 0.01);
        assert_eq!(geometry.offscreen_left, vec![id(1)]);
        assert!(geometry.offscreen_right.is_empty());
    }

    #[test]
    fn resizing_left_slot_keeps_focused_slot_visually_stationary() {
        let mut strip = strip_with(1208.0, 4);
        // Focus slot 3 (index 2).
        strip.apply(StripOp::Focus(id(3)));
        let before = strip.geometry();
        let screen_x_before = before.slots.get(2).expect("slot 2").x_px - before.scroll_x;

        // Drag slot 1 (index 0, to the left of focused slot 3) wider by 150px.
        strip.apply(StripOp::SetFixedWidth {
            id: id(1),
            width_px: 750.0,
        });
        let after = strip.geometry();
        let screen_x_after = after.slots.get(2).expect("slot 2").x_px - after.scroll_x;

        assert!(
            (screen_x_before - screen_x_after).abs() < 0.01,
            "focused slot jumped from {screen_x_before} to {screen_x_after}"
        );
    }

    #[test]
    fn presets_cycle_and_maximize_restores_prior_width() {
        let [third, _half, two_thirds] = PRESETS;
        let mut strip = strip_with(1208.0, 2);
        // Default is 1/2 -> CyclePreset moves to 2/3 -> 1/3 -> 1/2.
        strip.apply(StripOp::CyclePreset);
        assert_eq!(
            strip.slots().get(1).expect("slot 1").width,
            SlotWidth::ViewportShare(two_thirds)
        );
        strip.apply(StripOp::CyclePreset);
        assert_eq!(
            strip.slots().get(1).expect("slot 1").width,
            SlotWidth::ViewportShare(third)
        );

        // Fullscreen toggle expands to full viewport and restores 1/3 on second toggle.
        strip.apply(StripOp::ToggleMaximize);
        assert!((strip.geometry().slots.get(1).expect("slot 1").width_px - 1208.0).abs() < 0.01);
        strip.apply(StripOp::ToggleMaximize);
        assert_eq!(
            strip.slots().get(1).expect("slot 1").width,
            SlotWidth::ViewportShare(third)
        );
        assert!(!strip.slots().get(1).expect("slot 1").maximized);
    }

    #[test]
    fn visibility_marks_in_view_adjacent_and_distant() {
        // 6 slots of 600px on a 1208px viewport; focus slot 4 (index 3), so slots 3 & 4
        // (indices 2, 3) are visible, indices 1 and 4 are Adjacent, indices 0 and 5 are Distant.
        let mut strip = strip_with(1208.0, 6);
        strip.apply(StripOp::Focus(id(3)));
        strip.apply(StripOp::Focus(id(4)));
        let geometry = strip.geometry();
        let visibilities: Vec<Visibility> = geometry.slots.iter().map(|s| s.visibility).collect();
        assert_eq!(
            visibilities,
            vec![
                Visibility::Distant,
                Visibility::Adjacent,
                Visibility::InView,
                Visibility::InView,
                Visibility::Adjacent,
                Visibility::Distant,
            ]
        );
        assert_eq!(geometry.offscreen_left, vec![id(1), id(2)]);
        assert_eq!(geometry.offscreen_right, vec![id(5), id(6)]);
    }

    #[test]
    fn oldest_unfocused_tracks_deterministic_lru() {
        let mut strip = strip_with(1208.0, 3);
        // Opened 1 -> 2 -> 3, so 1 is oldest.
        assert_eq!(strip.oldest_unfocused(), Some(id(1)));
        // Visit 1, now 2 is oldest.
        strip.apply(StripOp::Focus(id(1)));
        assert_eq!(strip.oldest_unfocused(), Some(id(2)));
    }

    #[test]
    fn moving_and_closing_slots_preserve_focus_and_order() {
        let mut strip = strip_with(1208.0, 3);
        // Focused is id(3) at index 2; move it left to index 1.
        strip.apply(StripOp::MoveDelta(-1));
        let order: Vec<PaneId> = strip.slots().iter().map(|s| s.id).collect();
        assert_eq!(order, vec![id(1), id(3), id(2)]);
        assert_eq!(strip.focused_id(), Some(id(3)));

        // Closing focused id(3) focuses its right neighbour id(2).
        strip.apply(StripOp::Close(id(3)));
        let order: Vec<PaneId> = strip.slots().iter().map(|s| s.id).collect();
        assert_eq!(order, vec![id(1), id(2)]);
        assert_eq!(strip.focused_id(), Some(id(2)));
    }
}
