//! The Slint window as a frontend: the presentation model set into its globals, and its
//! callbacks made the app's actions.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;

use slint::{
    ComponentHandle, Model, ModelExt, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString,
    VecModel,
};

use crate::app::{Event, WindowAction};
use crate::chat::ImageKey;
use crate::colourist::{
    self, Coloured, ColouredBlock, ColouredDiff, Colourist, DiffJob, Order, Orders, Place,
};
use crate::decode::Pixels;
use crate::generated::{self as slint_ui, AppWindow};
use crate::highlight::{DiffLineInput, DiffLineKind};
use crate::ids::PaneId;
use crate::present::model as present;
use crate::present::{
    Appearance, Command, EntriesChange, Frontend, Image, Look, Menu, PaneCommand, PresentedStrip,
    Styled,
};

mod callbacks;
mod images;
mod model;

pub(crate) use callbacks::wire;
use images::{Access, ImageCache};

/// What the presentation model's values are drawn with: the conversation's cached decoded
/// images, and code's colours, which a thread of their own makes (`colourist`). Code not
/// coloured yet is shown plain.
pub(crate) struct Drawing {
    /// Decoded images kept up to [`images::BUDGET_BYTES`], least recently asked for going first.
    images: ImageCache,
    /// Where code is sent to be coloured.
    orders: Orders,
    /// Counts the sets of rows and colours; a new session or new colours make a new one, and
    /// colours made for an older one are dropped.
    generation: u64,
    /// Coloured code by its text, with its language.
    coloured: HashMap<String, (String, slint::StyledText)>,
    /// The code last coloured at each place. A block streaming in grows a line at a time, so
    /// the next code coloured at a place replaces the last.
    placed: HashMap<Place, String>,
    /// Mermaid diagrams drawn, by their source; kept as their code's colours are.
    diagrams: HashMap<String, slint::Image>,
}

impl Drawing {
    fn new(orders: Orders) -> Self {
        Self {
            images: ImageCache::new(),
            orders,
            generation: 0,
            coloured: HashMap::new(),
            placed: HashMap::new(),
            diagrams: HashMap::new(),
        }
    }

    /// Returns the diagram `raw` in `lang` draws, or an empty image if it draws none (yet).
    fn diagram(&self, lang: &str, raw: &str) -> slint::Image {
        if !colourist::is_diagram(lang) {
            return slint::Image::default();
        }
        self.diagrams.get(raw).cloned().unwrap_or_default()
    }

    /// Returns `code` in `lang`'s colours if it is coloured yet, else plain.
    fn code(&self, lang: &str, code: &str) -> slint::StyledText {
        self.coloured_as(lang, code).unwrap_or_else(|| plain(code))
    }

    /// Returns `code` in `lang`'s colours, if it is coloured yet.
    fn coloured_as(&self, lang: &str, code: &str) -> Option<slint::StyledText> {
        match self.coloured.get(code) {
            Some((coloured_as, coloured)) if coloured_as == lang => Some(coloured.clone()),
            Some(_) | None => None,
        }
    }

    /// Sends `block` at `place` to be coloured, unless it is coloured already or isn't code to
    /// colour.
    fn order(&self, place: Place, block: &present::MdBlock) {
        if !is_coloured_code(block) || self.coloured_as(&block.lang, &block.raw).is_some() {
            return;
        }
        self.orders.send(Order::Colour(colourist::Job {
            generation: self.generation,
            place,
            lang: block.lang.clone(),
            raw: block.raw.clone(),
        }));
    }

    /// Starts a new generation for other rows or colours, dropping what was coloured and what
    /// is being coloured.
    fn renew(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.coloured.clear();
        self.placed.clear();
        self.diagrams.clear();
    }

    /// Keeps `done` for its code to show, if it is of this generation; returns whether it is.
    fn take(&mut self, done: &ColouredBlock) -> bool {
        let job = &done.job;
        if job.generation != self.generation {
            return false;
        }
        if let Some(replaced) = self.placed.insert(job.place, job.raw.clone())
            && replaced != job.raw
            // The same code may be shown at another place, which still draws it from here.
            && !self.placed.values().any(|shown| *shown == replaced)
        {
            self.coloured.remove(&replaced);
            self.diagrams.remove(&replaced);
        }
        self.coloured
            .insert(job.raw.clone(), (job.lang.clone(), done.text.clone()));
        if let Some(svg) = &done.diagram_svg {
            match slint::Image::load_from_svg_data(svg.as_bytes()) {
                Ok(image) => {
                    self.diagrams.insert(job.raw.clone(), image);
                }
                Err(error) => tracing::debug!(%error, "a diagram didn't load: its code shows"),
            }
        }
        true
    }

    /// Sends the code of a column's side panel, request bar's plan, and Markdown preview to be
    /// coloured.
    fn order_side(
        &self,
        column: PaneId,
        side: Option<&present::Side>,
        prompt: Option<&present::Prompt>,
        preview: Option<&present::MarkdownPreview>,
    ) {
        for (exchange, shown) in side
            .iter()
            .flat_map(|side| side.exchanges.iter().enumerate())
        {
            for (block, md) in shown.answer.iter().enumerate() {
                self.order(
                    Place::Side {
                        column,
                        exchange,
                        block,
                    },
                    md,
                );
            }
        }
        for (section, shown) in prompt
            .iter()
            .flat_map(|prompt| prompt.plan.iter().enumerate())
        {
            self.order(Place::Plan { column, section }, &shown.block);
        }
        for (section, shown) in preview
            .iter()
            .filter(|preview| preview.open)
            .flat_map(|preview| preview.sections.iter().enumerate())
        {
            self.order(Place::Preview { column, section }, &shown.block);
        }
    }
}

/// Sends the code of row `row` in `column` to be coloured where `new` differs from `old`, or
/// all of it if there is no `old`.
fn order_changed(
    drawing: &Drawing,
    column: PaneId,
    row: usize,
    old: Option<&present::Entry>,
    new: &present::Entry,
) {
    for (block, md) in new.blocks.iter().enumerate() {
        if old.and_then(|old| old.blocks.get(block)) != Some(md) {
            drawing.order(Place::Entry { column, row, block }, md);
        }
    }
}

/// Returns whether `block` is code to colour, which is code that names its language. Code that
/// names none is always shown plain.
fn is_coloured_code(block: &present::MdBlock) -> bool {
    block.kind == present::BlockKind::Code && !block.lang.trim().is_empty()
}

/// Returns whether code growing from `old` to `new` keeps showing its old colours until its
/// new ones come, rather than plain meanwhile; its newest lines show a moment late. Only code
/// to colour does, as for other code the new colours never come.
fn keeps_colours(old: &present::MdBlock, new: &present::MdBlock, drawing: &Drawing) -> bool {
    is_coloured_code(new)
        && old.kind == present::BlockKind::Code
        && old.lang == new.lang
        && new.raw.starts_with(old.raw.as_str())
        && drawing.coloured_as(&new.lang, &new.raw).is_none()
}

/// Returns whether `md`, shown now, is drawn with what `job` coloured: it is the same code, or
/// code grown from it whose own colours haven't come. The second case means a block streaming
/// in faster than its colours come is drawn as far as they go, rather than left as it was when
/// the first came (see [`keeps_colours`]).
fn draws(md: &present::MdBlock, job: &colourist::Job, drawing: &Drawing) -> bool {
    md.kind == present::BlockKind::Code
        && md.lang == job.lang
        && (md.raw == job.raw
            || (md.raw.starts_with(job.raw.as_str())
                && drawing.coloured_as(&md.lang, &md.raw).is_none()))
}

/// Returns a Markdown block's body as the Slint window draws it: text with the space between
/// paragraphs that Slint leaves out, and code in colour once it is coloured.
fn md_body(block: &present::MdBlock, drawing: &Drawing) -> slint::StyledText {
    match (block.kind, &block.body) {
        (present::BlockKind::Text, Styled::Markdown(text)) => {
            Styled::Markdown(crate::markdown::spaced_for_slint(text)).to_slint(drawing)
        }
        (present::BlockKind::Code, _) => drawing.code(&block.lang, &block.raw),
        _ => block.body.to_slint(drawing),
    }
}

/// Returns a rendered vector diagram for a Mermaid code block, or an empty image otherwise.
fn md_diagram(block: &present::MdBlock, drawing: &Drawing) -> slint::Image {
    if block.kind == present::BlockKind::Code {
        drawing.diagram(&block.lang, &block.raw)
    } else {
        slint::Image::default()
    }
}

fn diagram_palette_of(window: &AppWindow) -> crate::mermaid::DiagramPalette {
    let theme = window.global::<slint_ui::Theme>();
    crate::mermaid::DiagramPalette::from_slint(
        theme.get_dark(),
        theme.get_surface(),
        theme.get_card(),
        theme.get_text(),
        theme.get_text_secondary(),
        theme.get_accent(),
        theme.get_divider(),
    )
}

/// A value of the presentation model as Slint's.
pub(crate) trait ToSlint {
    type Slint: Clone + 'static;
    fn to_slint(&self, images: &Drawing) -> Self::Slint;
    /// Returns this value in place of `old`, shown as `shown`; lists in it keep their models.
    fn sync(&self, _old: &Self, _shown: Self::Slint, images: &Drawing) -> Self::Slint {
        self.to_slint(images)
    }
}

impl ToSlint for String {
    type Slint = SharedString;
    fn to_slint(&self, _: &Drawing) -> SharedString {
        self.as_str().into()
    }
}

impl ToSlint for bool {
    type Slint = Self;
    fn to_slint(&self, _: &Drawing) -> Self {
        *self
    }
}

impl ToSlint for i32 {
    type Slint = Self;
    fn to_slint(&self, _: &Drawing) -> Self {
        *self
    }
}

impl ToSlint for f32 {
    type Slint = Self;
    fn to_slint(&self, _: &Drawing) -> Self {
        *self
    }
}

impl ToSlint for Styled {
    type Slint = slint::StyledText;
    fn to_slint(&self, _: &Drawing) -> slint::StyledText {
        match self {
            Self::Empty => slint::StyledText::default(),
            Self::Plain(text) => plain(text),
            Self::Markdown(text) => styled(text),
        }
    }
}

impl ToSlint for Image {
    type Slint = slint::Image;
    fn to_slint(&self, _images: &Drawing) -> slint::Image {
        match self {
            Self::None => slint::Image::default(),
            Self::Pixels(pixels) => slint_image(pixels).unwrap_or_default(),
        }
    }
}

impl<T: ToSlint + PartialEq> ToSlint for Vec<T> {
    type Slint = ModelRc<T::Slint>;
    fn to_slint(&self, images: &Drawing) -> Self::Slint {
        let rows: Vec<T::Slint> = self.iter().map(|row| row.to_slint(images)).collect();
        ModelRc::new(VecModel::from(rows))
    }
    fn sync(&self, old: &Self, shown: Self::Slint, images: &Drawing) -> Self::Slint {
        resync(&shown, old, self, images).unwrap_or(shown)
    }
}

/// Brings `model`, showing `old`, in line with `new` row by row. A row that differs is synced
/// in place, so its own lists keep their models; rows are added or taken off at the end. A
/// model that isn't a `VecModel`, which none made here is, is replaced.
pub(crate) fn resync<T: ToSlint + PartialEq>(
    model: &ModelRc<T::Slint>,
    old: &[T],
    new: &[T],
    images: &Drawing,
) -> Option<ModelRc<T::Slint>> {
    let Some(rows) = model.as_any().downcast_ref::<VecModel<T::Slint>>() else {
        return Some(new.to_vec_slint(images));
    };
    if rows.row_count() != old.len() {
        // Not what was shown: anew.
        rows.set_vec(
            new.iter()
                .map(|row| row.to_slint(images))
                .collect::<Vec<_>>(),
        );
        return None;
    }
    for (index, row) in new.iter().enumerate() {
        match (old.get(index), rows.row_data(index)) {
            (Some(was), Some(_)) if was == row => {}
            (Some(was), Some(shown)) => rows.set_row_data(index, row.sync(was, shown, images)),
            (None, _) | (Some(_), None) => rows.push(row.to_slint(images)),
        }
    }
    while rows.row_count() > new.len() {
        rows.remove(rows.row_count() - 1);
    }
    None
}

trait ToVecSlint<T: ToSlint> {
    fn to_vec_slint(&self, images: &Drawing) -> ModelRc<T::Slint>;
}

impl<T: ToSlint> ToVecSlint<T> for [T] {
    fn to_vec_slint(&self, images: &Drawing) -> ModelRc<T::Slint> {
        let rows: Vec<T::Slint> = self.iter().map(|row| row.to_slint(images)).collect();
        ModelRc::new(VecModel::from(rows))
    }
}

/// Encodes a [`PaneId`] into Slint's non-interchangeable newtype struct.
fn slint_pane_id(id: PaneId) -> slint_ui::PaneId {
    slint_ui::PaneId {
        value: id.to_string().into(),
    }
}

/// Per-pane incremental models and highlighting cache owned by [`SlintFrontend`].
struct PaneUi {
    id: PaneId,
    /// Unfiltered rows of this pane's transcript; `PaneView.entries` holds its filtered view.
    entries: ModelRc<slint_ui::Entry>,
    shown: Vec<present::Entry>,
    prompt: Option<present::Prompt>,
    side: Option<present::Side>,
    changes: Option<present::Changes>,
    markdown_preview: Option<present::MarkdownPreview>,
    diff_coloured: Option<ColouredDiff>,
}

impl PaneUi {
    fn new(id: PaneId) -> (Self, slint_ui::PaneView) {
        let entries = ModelRc::new(VecModel::<slint_ui::Entry>::default());
        // The list gets only the rows it shows. Slint's list estimates the rows it hasn't built
        // from those it has, so a row that takes no room misleads it.
        let visible_entries = ModelRc::new(entries.clone().filter(|entry| !entry.hidden));
        let item = slint_ui::PaneView {
            id: slint_pane_id(id),
            focused: true,
            entries: visible_entries,
            ..slint_ui::PaneView::default()
        };
        let ui = Self {
            id,
            entries,
            shown: Vec::new(),
            prompt: None,
            side: None,
            changes: None,
            markdown_preview: None,
            diff_coloured: None,
        };
        (ui, item)
    }

    fn rows(&self) -> &VecModel<slint_ui::Entry> {
        self.entries
            .as_any()
            .downcast_ref()
            .expect("the pane's transcript model is a VecModel, made in PaneUi::new")
    }
}

/// The Slint window, as the presenter's frontend.
pub(crate) struct SlintFrontend {
    window: AppWindow,
    drawing: Drawing,
    /// Where `Shell.image-of` asks the app to decode a dropped image again.
    events: async_channel::Sender<Event>,
    /// Bounded telemetry of what `Shell.image-of` hit or missed, drained into
    /// `drawing.images` before eviction; excess samples under idle scroll are dropped.
    image_access_tx: mpsc::SyncSender<Access>,
    image_access_rx: mpsc::Receiver<Access>,
    /// The thread that colours code, which wakes the window when code is coloured.
    colourist: Colourist,
    /// Slint's model backing `Strip.panes`, kept in 1-to-1 order with `columns`.
    columns_model: ModelRc<slint_ui::PaneView>,
    /// Per-pane incremental state.
    columns: Vec<PaneUi>,
    /// Which pane holds focus (its `Session` is mirrored to `Strip.focused-session`).
    focused: PaneId,
    #[cfg(not(target_arch = "wasm32"))]
    desk: crate::seat::Desk,
    /// This process's windows, which this one pops sessions out into and says it closed to.
    #[cfg(not(target_arch = "wasm32"))]
    windows: crate::windows::Windows,
}

impl SlintFrontend {
    pub(crate) fn new(
        window: AppWindow,
        fonts: crate::appearance::Fonts,
        events: async_channel::Sender<crate::app::Event>,
        #[cfg(not(target_arch = "wasm32"))] windows: crate::windows::Windows,
    ) -> Self {
        if let Some(family) = fonts.sans {
            window.global::<slint_ui::Theme>().set_sans(family.into());
        }
        if let Some(family) = fonts.mono {
            set_monospace(&family);
            window.global::<slint_ui::Theme>().set_mono(family.into());
        }
        let (first_ui, first_item) = PaneUi::new(PaneId::FIRST);
        let columns_model = ModelRc::new(VecModel::from(vec![first_item]));
        let strip = window.global::<slint_ui::Strip>();
        strip.set_panes(columns_model.clone());
        strip.set_focused_index(0);
        strip.set_focused_id(slint_pane_id(PaneId::FIRST));
        #[cfg(not(target_arch = "wasm32"))]
        let desk = crate::seat::Desk::start(events.clone());
        let (orders, colourist) = colourist::spawn(
            &window.global::<slint_ui::Theme>().get_syntax(),
            diagram_palette_of(&window),
            events.clone(),
        );
        let (image_access_tx, image_access_rx) = mpsc::sync_channel(512);
        let mut frontend = Self {
            window,
            drawing: Drawing::new(orders),
            events,
            image_access_tx,
            image_access_rx,
            colourist,
            columns_model,
            columns: vec![first_ui],
            focused: PaneId::FIRST,
            #[cfg(not(target_arch = "wasm32"))]
            desk,
            #[cfg(not(target_arch = "wasm32"))]
            windows,
        };
        frontend.publish_images();
        frontend
    }

    fn columns_rows(&self) -> &VecModel<slint_ui::PaneView> {
        self.columns_model
            .as_any()
            .downcast_ref()
            .expect("Strip.panes is a VecModel, made in SlintFrontend::new")
    }

    fn column_index(&self, id: PaneId) -> Option<usize> {
        self.columns.iter().position(|col| col.id == id)
    }

    fn ensure_column(&mut self, id: PaneId) -> usize {
        if let Some(index) = self.column_index(id) {
            return index;
        }
        let (ui, item) = PaneUi::new(id);
        let index = self.columns.len();
        self.columns.push(ui);
        self.columns_rows().push(item);
        index
    }

    fn update_column(&self, index: usize, mutate: impl FnOnce(&mut slint_ui::PaneView)) {
        let rows = self.columns_rows();
        if let Some(mut item) = rows.row_data(index) {
            mutate(&mut item);
            rows.set_row_data(index, item);
        }
    }

    fn drain_image_accesses(&mut self) {
        while let Ok(access) = self.image_access_rx.try_recv() {
            self.drawing.images.record(access);
        }
    }

    /// Hands `Shell.image-of` the cached pictures and bumps `Shell.images-shown` so
    /// visible rows ask again. Replacing the callback drops handles to evicted pictures.
    fn publish_images(&mut self) {
        let snapshot = self.drawing.images.snapshot();
        let accesses = self.image_access_tx.clone();
        let events = self.events.clone();
        let shell = self.window.global::<slint_ui::Shell>();
        shell.on_image_of(move |key, shown| {
            let Ok(key) = key.parse::<ImageKey>() else {
                return slint::Image::default();
            };
            if let Some(image) = snapshot.cached.get(&key) {
                if accesses.try_send(Access::Hit { key, shown }).is_err() {
                    tracing::debug!("the image access channel is full or closed");
                }
                return image.clone();
            }
            if accesses.try_send(Access::Miss { key, shown }).is_err() {
                tracing::debug!("the image access channel is full or closed");
            }
            if !snapshot.in_flight.contains(&key)
                && events
                    .try_send(Event::Action(WindowAction::ImageWanted(key)))
                    .is_err()
            {
                tracing::debug!("an image request after the app stopped");
            }
            slint::Image::default()
        });
        let next = shell.get_images_shown().wrapping_add(1);
        shell.set_images_shown(next);
        self.drawing.images.note_published(next);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn close(&self) {
        self.windows.closed();
    }

    #[cfg(target_arch = "wasm32")]
    fn close(&self) {
        if let Err(error) = slint::quit_event_loop() {
            tracing::warn!(%error, "the window didn't close");
        }
    }

    /// Colours the code shown again, after the look or the desktop's dark or light changed. It
    /// keeps its colours and selection until the new colours come.
    fn recolour_code(&mut self) {
        self.drawing.renew();
        for col in &mut self.columns {
            col.diff_coloured = None;
        }
        self.drawing.orders.send(Order::Colours {
            generation: self.drawing.generation,
            colours: self.window.global::<slint_ui::Theme>().get_syntax(),
            palette: diagram_palette_of(&self.window),
        });
        self.order_all();
    }

    /// Sends all code shown across open columns to be coloured, transcripts from their end.
    fn order_all(&self) {
        for col in &self.columns {
            for (row, entry) in col.shown.iter().enumerate().rev() {
                order_changed(&self.drawing, col.id, row, None, entry);
            }
            self.drawing.order_side(
                col.id,
                col.side.as_ref(),
                col.prompt.as_ref(),
                col.markdown_preview.as_ref(),
            );
            if let Some(changes) = &col.changes {
                self.order_diff(col.id, changes);
            }
        }
    }

    /// Sends `column`'s open Changes diff to the colourist thread, if one is shown.
    fn order_diff(&self, column: PaneId, changes: &present::Changes) {
        if !changes.open || changes.file_path.is_empty() || changes.diff.is_empty() {
            return;
        }
        let lines = changes
            .diff
            .iter()
            .map(|row| DiffLineInput {
                kind: match row.kind {
                    present::DiffRowKind::Same => DiffLineKind::Same,
                    present::DiffRowKind::Removed => DiffLineKind::Removed,
                    present::DiffRowKind::Added => DiffLineKind::Added,
                    present::DiffRowKind::Gap => DiffLineKind::Gap,
                },
                text: row.text.clone(),
            })
            .collect();
        self.drawing.orders.send(Order::ColourDiff(DiffJob {
            generation: self.drawing.generation,
            column,
            path: changes.file_path.clone(),
            lines,
        }));
    }

    /// Applies syntax-coloured lines to `column`'s Changes diff model in place.
    fn apply_diff_colours(
        &self,
        column_index: usize,
        rows: &[slint::StyledText],
        only_changed: Option<&[bool]>,
    ) {
        let Some(item) = self.columns_rows().row_data(column_index) else {
            return;
        };
        let Some(diff) = item
            .changes
            .diff
            .as_any()
            .downcast_ref::<VecModel<slint_ui::DiffRow>>()
        else {
            return;
        };
        if diff.row_count() != rows.len() {
            return;
        }
        for (index, styled) in rows.iter().enumerate() {
            if let Some(mask) = only_changed
                && !mask.get(index).copied().unwrap_or(false)
            {
                continue;
            }
            if let Some(mut row) = diff.row_data(index)
                && row.kind != slint_ui::DiffRowKind::Gap
            {
                row.styled = styled.clone();
                diff.set_row_data(index, row);
            }
        }
    }

    /// Draws the code coloured since the last call, routed to each column.
    fn draw_coloured(&mut self) {
        let mut side_coloured = HashSet::new();
        let mut plan_coloured = HashSet::new();
        let mut preview_coloured = HashSet::new();
        for done in self.colourist.take() {
            match done {
                Coloured::Code(block) => {
                    if !self.drawing.take(&block) {
                        continue;
                    }
                    match block.job.place {
                        Place::Entry {
                            column,
                            row,
                            block: at,
                        } => self.draw_in_row(column, row, at, &block),
                        Place::Side { column, .. } => {
                            side_coloured.insert(column);
                        }
                        Place::Plan { column, .. } => {
                            plan_coloured.insert(column);
                        }
                        Place::Preview { column, .. } => {
                            preview_coloured.insert(column);
                        }
                    }
                }
                Coloured::Diff(diff) => {
                    if diff.generation != self.drawing.generation {
                        continue;
                    }
                    let Some(idx) = self.column_index(diff.column) else {
                        continue;
                    };
                    let matches = self
                        .columns
                        .get(idx)
                        .and_then(|col| col.changes.as_ref())
                        .is_some_and(|changes| {
                            changes.open
                                && changes.file_path == diff.path
                                && changes.diff.len() == diff.rows.len()
                        });
                    if matches {
                        self.apply_diff_colours(idx, &diff.rows, None);
                        if let Some(col) = self.columns.get_mut(idx) {
                            col.diff_coloured = Some(diff);
                        }
                    }
                }
            }
        }
        for column in side_coloured {
            if let Some(idx) = self.column_index(column)
                && let Some(side) = self.columns.get(idx).and_then(|col| col.side.as_ref())
            {
                let slint_side = side.to_slint(&self.drawing);
                self.update_column(idx, |item| item.side = slint_side);
                self.drawing.order_side(column, Some(side), None, None);
            }
        }
        for column in plan_coloured {
            if let Some(idx) = self.column_index(column)
                && let Some(prompt) = self.columns.get(idx).and_then(|col| col.prompt.as_ref())
            {
                let slint_prompt = prompt.to_slint(&self.drawing);
                self.update_column(idx, |item| item.prompt = slint_prompt);
                self.drawing.order_side(column, None, Some(prompt), None);
            }
        }
        for column in preview_coloured {
            if let Some(idx) = self.column_index(column)
                && let Some(preview) = self
                    .columns
                    .get(idx)
                    .and_then(|col| col.markdown_preview.as_ref())
            {
                let slint_preview = preview.to_slint(&self.drawing);
                self.update_column(idx, |item| item.markdown_preview = slint_preview);
                self.drawing.order_side(column, None, None, Some(preview));
            }
        }
    }

    /// Shows `done` as block `block` of row `row` in `column`, if that is the code it shows.
    fn draw_in_row(&self, column: PaneId, row: usize, block: usize, done: &ColouredBlock) {
        let Some(col) = self.columns.iter().find(|col| col.id == column) else {
            return;
        };
        let shows_it = col
            .shown
            .get(row)
            .and_then(|entry| entry.blocks.get(block))
            .is_some_and(|md| draws(md, &done.job, &self.drawing));
        if !shows_it {
            return;
        }
        let Some(entry) = col.rows().row_data(row) else {
            return;
        };
        let Some(blocks) = entry
            .blocks
            .as_any()
            .downcast_ref::<VecModel<slint_ui::MdBlock>>()
        else {
            return;
        };
        if let Some(mut md) = blocks.row_data(block) {
            md.body = done.text.clone();
            md.diagram = self.drawing.diagram(&done.job.lang, &done.job.raw);
            blocks.set_row_data(block, md);
        }
    }

    /// Brings row `index` in `column` in line with `entry` and orders changed code coloured.
    fn set_entry(&mut self, column: PaneId, index: usize, entry: present::Entry) {
        let col_idx = self.ensure_column(column);
        let Some(col) = self.columns.get_mut(col_idx) else {
            return;
        };
        order_changed(&self.drawing, column, index, col.shown.get(index), &entry);
        let synced = match (col.shown.get(index), col.rows().row_data(index)) {
            (Some(old), Some(shown)) => Some(entry.sync(old, shown, &self.drawing)),
            (None, _) | (Some(_), None) => None,
        };
        if let Some(synced) = synced {
            col.rows().set_row_data(index, synced);
        }
        if let Some(slot) = col.shown.get_mut(index) {
            *slot = entry;
        }
    }
}

impl Frontend for SlintFrontend {
    fn nav(&mut self, old: Option<&present::Nav>, nav: &present::Nav) {
        model::apply_nav(&self.window, old, nav, &self.drawing);
    }

    fn sessions(&mut self, old: Option<&present::Sessions>, sessions: &present::Sessions) {
        model::apply_sessions(&self.window, old, sessions, &self.drawing);
    }

    fn preferences(
        &mut self,
        old: Option<&present::Preferences>,
        preferences: &present::Preferences,
    ) {
        model::apply_preferences(&self.window, old, preferences, &self.drawing);
    }

    fn usage(&mut self, old: Option<&present::Usage>, usage: &present::Usage) {
        model::apply_usage(&self.window, old, usage, &self.drawing);
    }

    fn machines(&mut self, old: Option<&present::Machines>, machines: &present::Machines) {
        model::apply_machines(&self.window, old, machines, &self.drawing);
    }

    fn strip(&mut self, strip: &PresentedStrip) {
        // Reconcile `Strip.panes` incrementally in place so surviving `SessionPane` instances
        // (and their `ListView` scroll state, `TextInput` focus, and local `draft`) are never
        // destroyed and recreated on focus changes, resizes, scrolls, or waiting-marker updates.
        let rows = self.columns_model.clone();
        let Some(vec_rows) = rows.as_any().downcast_ref::<VecModel<slint_ui::PaneView>>() else {
            return;
        };

        // 1. Remove closed panes back-to-front so surviving indices stay valid.
        for idx in (0..self.columns.len()).rev() {
            let keep = self
                .columns
                .get(idx)
                .is_some_and(|ui| strip.slots.iter().any(|entry| entry.slot.id == ui.id));
            if !keep {
                self.columns.remove(idx);
                vec_rows.remove(idx);
            }
        }

        // 2. Insert new panes, move reordered ones, and update changed fields in place.
        let mut focused_index = 0_usize;
        let mut focused_session = None;
        for (target_idx, entry) in strip.slots.iter().enumerate() {
            let slot = entry.slot;
            if let Some(existing_idx) = self.columns.iter().position(|ui| ui.id == slot.id) {
                if existing_idx != target_idx {
                    let ui = self.columns.remove(existing_idx);
                    let item = vec_rows.remove(existing_idx);
                    self.columns.insert(target_idx, ui);
                    vec_rows.insert(target_idx, item);
                }
                if let Some(mut item) = vec_rows.row_data(target_idx) {
                    let changed = item.focused != slot.focused
                        || item.maximized != slot.maximized
                        || item.parked != entry.parked
                        || (item.x_px - slot.x_px).abs() > 0.01
                        || (item.width_px - slot.width_px).abs() > 0.01;
                    if changed {
                        item.focused = slot.focused;
                        item.maximized = slot.maximized;
                        item.parked = entry.parked;
                        item.x_px = slot.x_px;
                        item.width_px = slot.width_px;
                        vec_rows.set_row_data(target_idx, item.clone());
                    }
                    if slot.focused {
                        focused_index = target_idx;
                        self.focused = slot.id;
                        focused_session = Some(item.session);
                    }
                }
            } else {
                let (ui, mut item) = PaneUi::new(slot.id);
                item.focused = slot.focused;
                item.maximized = slot.maximized;
                item.parked = entry.parked;
                item.x_px = slot.x_px;
                item.width_px = slot.width_px;
                if slot.focused {
                    focused_index = target_idx;
                    self.focused = slot.id;
                    focused_session = Some(item.session.clone());
                }
                self.columns.insert(target_idx, ui);
                vec_rows.insert(target_idx, item);
            }
        }

        let strip_global = self.window.global::<slint_ui::Strip>();
        strip_global.set_focused_index(i32::try_from(focused_index).unwrap_or(0));
        strip_global.set_focused_id(slint_pane_id(self.focused));
        strip_global.set_scroll_x(strip.scroll_x);
        strip_global.set_total_width(strip.total_width_px);
        strip_global.set_multiple_open(strip.slots.len() > 1);
        let waiting_left: Vec<slint_ui::PaneId> = strip
            .waiting_left
            .iter()
            .map(|&id| slint_pane_id(id))
            .collect();
        let waiting_right: Vec<slint_ui::PaneId> = strip
            .waiting_right
            .iter()
            .map(|&id| slint_pane_id(id))
            .collect();
        strip_global.set_waiting_left(ModelRc::new(VecModel::from(waiting_left)));
        strip_global.set_waiting_right(ModelRc::new(VecModel::from(waiting_right)));
        if let Some(session) = focused_session {
            strip_global.set_focused_session(session);
        }
    }

    fn session(
        &mut self,
        column: PaneId,
        old: Option<&present::Session>,
        session: &present::Session,
    ) {
        let index = self.ensure_column(column);
        let mut synced_session = None;
        self.update_column(index, |item| {
            let next = match old {
                Some(old) => session.sync(old, item.session.clone(), &self.drawing),
                None => session.to_slint(&self.drawing),
            };
            synced_session = Some(next.clone());
            item.session = next;
        });
        if column == self.focused
            && let Some(shown) = synced_session
        {
            self.window
                .global::<slint_ui::Strip>()
                .set_focused_session(shown);
        }
    }

    fn composer(
        &mut self,
        column: PaneId,
        old: Option<&present::Composer>,
        composer: &present::Composer,
    ) {
        let index = self.ensure_column(column);
        self.update_column(index, |item| {
            item.composer = match old {
                Some(old) => composer.sync(old, item.composer.clone(), &self.drawing),
                None => composer.to_slint(&self.drawing),
            };
        });
    }

    fn prompt(&mut self, column: PaneId, old: Option<&present::Prompt>, prompt: &present::Prompt) {
        let index = self.ensure_column(column);
        self.update_column(index, |item| {
            item.prompt = match old {
                Some(old) => prompt.sync(old, item.prompt.clone(), &self.drawing),
                None => prompt.to_slint(&self.drawing),
            };
        });
        self.drawing.order_side(column, None, Some(prompt), None);
        if let Some(col) = self.columns.get_mut(index) {
            col.prompt = Some(prompt.clone());
        }
    }

    fn peek(&mut self, column: PaneId, old: Option<&present::Peek>, peek: &present::Peek) {
        let index = self.ensure_column(column);
        self.update_column(index, |item| {
            item.peek = match old {
                Some(old) => peek.sync(old, item.peek.clone(), &self.drawing),
                None => peek.to_slint(&self.drawing),
            };
        });
    }

    fn changes(
        &mut self,
        column: PaneId,
        old: Option<&present::Changes>,
        changes: &present::Changes,
    ) {
        let index = self.ensure_column(column);
        let same_diff = self
            .columns
            .get(index)
            .and_then(|col| col.changes.as_ref())
            .is_some_and(|prev| diff_signature_matches(prev, changes));
        let changed_rows: Option<Vec<bool>> = same_diff
            .then(|| {
                old.map(|old| {
                    changes
                        .diff
                        .iter()
                        .enumerate()
                        .map(|(i, row)| old.diff.get(i) != Some(row))
                        .collect()
                })
            })
            .flatten();
        self.update_column(index, |item| {
            item.changes = match old {
                Some(old) => changes.sync(old, item.changes.clone(), &self.drawing),
                None => changes.to_slint(&self.drawing),
            };
        });
        if !changes.open || changes.file_path.is_empty() || changes.diff.is_empty() {
            if let Some(col) = self.columns.get_mut(index) {
                col.diff_coloured = None;
            }
        } else if same_diff {
            let coloured = self
                .columns
                .get(index)
                .and_then(|col| col.diff_coloured.as_ref())
                .filter(|coloured| {
                    coloured.generation == self.drawing.generation
                        && coloured.path == changes.file_path
                })
                .map(|coloured| coloured.rows.clone());
            if let Some(rows) = coloured {
                self.apply_diff_colours(index, &rows, changed_rows.as_deref());
            }
        } else {
            if let Some(col) = self.columns.get_mut(index) {
                col.diff_coloured = None;
            }
            self.order_diff(column, changes);
        }
        if let Some(col) = self.columns.get_mut(index) {
            col.changes = Some(changes.clone());
        }
    }

    fn side(&mut self, column: PaneId, old: Option<&present::Side>, side: &present::Side) {
        let index = self.ensure_column(column);
        self.update_column(index, |item| {
            item.side = match old {
                Some(old) => side.sync(old, item.side.clone(), &self.drawing),
                None => side.to_slint(&self.drawing),
            };
        });
        self.drawing.order_side(column, Some(side), None, None);
        if let Some(col) = self.columns.get_mut(index) {
            col.side = Some(side.clone());
        }
    }

    fn transcript(
        &mut self,
        column: PaneId,
        old: Option<&present::Transcript>,
        transcript: &present::Transcript,
    ) {
        let index = self.ensure_column(column);
        self.update_column(index, |item| {
            item.transcript = match old {
                Some(old) => transcript.sync(old, item.transcript.clone(), &self.drawing),
                None => transcript.to_slint(&self.drawing),
            };
        });
    }

    fn markdown_preview(
        &mut self,
        column: PaneId,
        old: Option<&present::MarkdownPreview>,
        preview: &present::MarkdownPreview,
    ) {
        let index = self.ensure_column(column);
        self.update_column(index, |item| {
            item.markdown_preview = match old {
                Some(old) => preview.sync(old, item.markdown_preview.clone(), &self.drawing),
                None => preview.to_slint(&self.drawing),
            };
        });
        self.drawing.order_side(column, None, None, Some(preview));
        if let Some(col) = self.columns.get_mut(index) {
            col.markdown_preview = Some(preview.clone());
        }
    }

    fn entries(&mut self, column: PaneId, change: EntriesChange) {
        self.drain_image_accesses();
        match change {
            EntriesChange::Reset(entries) => {
                // Close any lightbox from the previous session if this is the only column.
                if self.columns.len() <= 1 {
                    self.window.global::<slint_ui::Lightbox>().invoke_close();
                }
                let col_idx = self.ensure_column(column);
                let rows: Vec<slint_ui::Entry> = entries
                    .iter()
                    .map(|entry| entry.to_slint(&self.drawing))
                    .collect();
                if let Some(col) = self.columns.get_mut(col_idx) {
                    col.rows().set_vec(rows);
                    col.shown = entries;
                    for (row, entry) in col.shown.iter().enumerate().rev() {
                        order_changed(&self.drawing, column, row, None, entry);
                    }
                }
            }
            EntriesChange::Push(entry) => {
                let col_idx = self.ensure_column(column);
                if let Some(col) = self.columns.get_mut(col_idx) {
                    order_changed(&self.drawing, column, col.shown.len(), None, &entry);
                    col.rows().push(entry.to_slint(&self.drawing));
                    col.shown.push(entry);
                }
            }
            EntriesChange::Set(index, entry) => self.set_entry(column, index, entry),
        }
    }

    fn show_image(&mut self, key: ImageKey, shown: Result<&Pixels, String>) {
        self.drain_image_accesses();
        match shown {
            Ok(pixels) => {
                if let Some(image) = slint_image(pixels) {
                    self.drawing.images.insert(key, image, pixels.byte_len());
                    self.publish_images();
                }
            }
            Err(_) => {
                self.drawing.images.mark_failed(key);
            }
        }
    }

    fn enlarge_image(&mut self, key: ImageKey, pixels: &Pixels) {
        self.drain_image_accesses();
        let lightbox = self.window.global::<slint_ui::Lightbox>();
        if lightbox.get_open()
            && lightbox.get_image_key().as_str() == key.to_string()
            && let Some(image) = slint_image(pixels)
        {
            lightbox.set_image(image);
        }
    }

    fn keep_images(&mut self, shown: &HashSet<ImageKey>) {
        self.drain_image_accesses();
        let lightbox = self.window.global::<slint_ui::Lightbox>();
        let keep_lightbox = lightbox
            .get_image_key()
            .as_str()
            .parse::<ImageKey>()
            .is_ok_and(|key| shown.contains(&key));
        if lightbox.get_open() && !keep_lightbox {
            lightbox.invoke_close();
        }
        if self.drawing.images.keep(shown) {
            self.publish_images();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn seat(&mut self, seat: crate::present::Seat) {
        self.desk.ask(seat);
    }

    // The browser demo has no desktop of its own to ask.
    #[cfg(target_arch = "wasm32")]
    fn seat(&mut self, seat: crate::present::Seat) {
        tracing::debug!(?seat, "the browser demo does nothing on the desktop");
    }

    fn command(&mut self, command: Command) {
        let window = &self.window;
        match command {
            Command::Copy(text) => window.invoke_copy_text(text.into()),
            Command::Pane(column, column_command) => {
                let idx = self.ensure_column(column);
                self.update_column(idx, |item| match column_command {
                    PaneCommand::SetDraft(text) => {
                        item.draft = text.into();
                        item.draft_serial = item.draft_serial.wrapping_add(1);
                    }
                    PaneCommand::FocusComposer => {
                        item.focus_composer_serial = item.focus_composer_serial.wrapping_add(1);
                    }
                    PaneCommand::FocusSide => {
                        item.side_focus_wanted = true;
                        item.focus_side_serial = item.focus_side_serial.wrapping_add(1);
                    }
                    PaneCommand::ScrollToEnd => {
                        item.scroll_to_end_serial = item.scroll_to_end_serial.wrapping_add(1);
                    }
                    PaneCommand::OpenAtEnd => {
                        item.opened_serial = item.opened_serial.wrapping_add(1);
                    }
                    PaneCommand::ShowTasks => {
                        item.tasks_wanted = item.tasks_wanted.wrapping_add(1);
                    }
                    PaneCommand::ModelIndex(index) => {
                        item.model_index = index;
                        item.menu_index_serial = item.menu_index_serial.wrapping_add(1);
                    }
                    PaneCommand::ModeIndex(index) => {
                        item.mode_index = index;
                        item.menu_index_serial = item.menu_index_serial.wrapping_add(1);
                    }
                    PaneCommand::EffortIndex(index) => {
                        item.effort_index = index;
                        item.menu_index_serial = item.menu_index_serial.wrapping_add(1);
                    }
                    PaneCommand::OpenMenu(Menu::Model) => {
                        item.model_menu_serial = item.model_menu_serial.wrapping_add(1);
                    }
                    PaneCommand::OpenMenu(Menu::Effort) => {
                        item.effort_menu_serial = item.effort_menu_serial.wrapping_add(1);
                    }
                    PaneCommand::AskRename => {
                        item.rename_serial = item.rename_serial.wrapping_add(1);
                    }
                    PaneCommand::Reviewing(reviewing) => {
                        item.reviewing = reviewing;
                        item.reviewing_serial = item.reviewing_serial.wrapping_add(1);
                    }
                });
            }
            Command::ClearSelection => {
                window
                    .global::<slint_ui::TextSelection>()
                    .set_owner(SharedString::default());
            }
            Command::ProjectsOpened => {
                let sessions = window.global::<slint_ui::Sessions>();
                sessions.set_opened_serial(sessions.get_opened_serial().wrapping_add(1));
            }
            Command::NewProjectCreated => {
                let nav = window.global::<slint_ui::Nav>();
                nav.set_created_serial(nav.get_created_serial().wrapping_add(1));
            }
            Command::FocusPage => {
                let nav = window.global::<slint_ui::Nav>();
                nav.set_page_focus_serial(nav.get_page_focus_serial().wrapping_add(1));
                let focus = window.global::<slint_ui::Focus>();
                focus.set_wanted(slint_ui::FocusArea::Page);
                focus.set_wanted_serial(focus.get_wanted_serial().wrapping_add(1));
                focus.set_pending(true);
            }
            Command::ToggleSwitcher => {
                let nav = window.global::<slint_ui::Nav>();
                nav.set_switcher_serial(nav.get_switcher_serial().wrapping_add(1));
            }
            Command::OpenNewProject => {
                let nav = window.global::<slint_ui::Nav>();
                nav.set_new_project_serial(nav.get_new_project_serial().wrapping_add(1));
            }
            Command::CloseOldestPrompt(prompt) => {
                let strip = window.global::<slint_ui::Strip>();
                match prompt {
                    Some((title, cap)) => {
                        strip.set_close_oldest_title(title.into());
                        strip.set_close_oldest_limit(i32::try_from(cap).unwrap_or(10));
                    }
                    None => {
                        strip.set_close_oldest_title("".into());
                    }
                }
            }
            Command::RequestAttention => request_attention(window.window()),
            Command::ComposerHeight(height_px) => {
                let shell = window.global::<slint_ui::Shell>();
                match height_px {
                    Some(height_px) => {
                        shell.set_chosen_composer_height(f32::from(height_px));
                        shell.set_composer_uses_chosen_height(true);
                    }
                    None => shell.set_composer_uses_chosen_height(false),
                }
            }
            Command::TextSize(pixels) => window.global::<slint_ui::Theme>().set_base_size(pixels),
            Command::Look(look) => window.global::<slint_ui::Theme>().set_look(match look {
                Look::Gruvbox => slint_ui::Look::Gruvbox,
                Look::Plain => slint_ui::Look::Plain,
                Look::Catppuccin => slint_ui::Look::Catppuccin,
                Look::TokyoNight => slint_ui::Look::TokyoNight,
                Look::RosePine => slint_ui::Look::RosePine,
                Look::Everforest => slint_ui::Look::Everforest,
                Look::Nord => slint_ui::Look::Nord,
                Look::Modus => slint_ui::Look::Modus,
                Look::ModusColorblind => slint_ui::Look::ModusColorblind,
                Look::BlueTui => slint_ui::Look::BlueTui,
                Look::AmberCrt => slint_ui::Look::AmberCrt,
                Look::Classic95 => slint_ui::Look::Classic95,
            }),
            Command::Appearance(appearance) => {
                window
                    .global::<slint_ui::Theme>()
                    .set_appearance(match appearance {
                        Appearance::Auto => slint_ui::Appearance::Auto,
                        Appearance::Dark => slint_ui::Appearance::Dark,
                        Appearance::Light => slint_ui::Appearance::Light,
                    });
            }
            Command::RecolourCode => self.recolour_code(),
            Command::DrawColouredCode => self.draw_coloured(),
            // A window of its own system's, ended and started again, would open it again.
            Command::SessionShown(_) => {}
            Command::Quit => self.close(),
            #[cfg(not(target_arch = "wasm32"))]
            Command::PopOut { folder, session } => self.windows.pop_out(folder, session),
            // The browser demo is one page: nothing pops out of it.
            #[cfg(target_arch = "wasm32")]
            Command::PopOut { session, .. } => {
                tracing::debug!(%session, "the browser demo has one window");
            }
            #[cfg(not(target_arch = "wasm32"))]
            Command::SwitchLocal => self.windows.switch(crate::windows::SwitchTarget::Local),
            #[cfg(target_arch = "wasm32")]
            Command::SwitchLocal => {
                tracing::debug!("the browser demo stays on its demo daemon");
            }
            #[cfg(not(target_arch = "wasm32"))]
            Command::SwitchServer(name) => {
                self.windows
                    .switch(crate::windows::SwitchTarget::Server(name));
            }
            #[cfg(target_arch = "wasm32")]
            Command::SwitchServer(name) => {
                tracing::debug!(%name, "the browser demo stays on its demo daemon");
            }
        }
    }
}

/// Sets Markdown's inline `code` in `family`, as code blocks are. Slint draws it in the generic
/// monospace family, which an application maps in Slint's font collection (as its maintainers
/// advise, slint-ui/slint#12953); fontconfig's monospace is another font.
fn set_monospace(family: &str) {
    use slint::fontique_013::fontique::GenericFamily;
    let mut collection = slint::fontique_013::shared_collection();
    if let Some(id) = collection.family_id(family) {
        collection.set_generic_families(GenericFamily::Monospace, std::iter::once(id));
    }
}

/// Makes a Slint image of validated `pixels`.
fn slint_image(pixels: &Pixels) -> Option<slint::Image> {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(pixels.width_px(), pixels.height_px());
    let bytes = buffer.make_mut_bytes();
    if bytes.len() != pixels.byte_len() {
        return None;
    }
    bytes.copy_from_slice(pixels.rgba());
    Some(slint::Image::from_rgba8(buffer))
}

/// Asks the desktop to mark `window` for your attention: Windows flashes its taskbar button until
/// you come to it, X11 and Wayland mark it urgent. Nothing while it has the focus.
#[cfg(not(target_arch = "wasm32"))]
fn request_attention(window: &slint::Window) {
    use slint::winit_031::{WinitWindowAccessor as _, winit};
    let asked = window.with_winit_window(|shown| {
        if !shown.has_focus() {
            shown.request_user_attention(Some(winit::window::UserAttentionType::Informational));
        }
    });
    if asked.is_none() {
        tracing::debug!("no winit window to mark for attention");
    }
}

/// A page in a browser has no taskbar button to mark.
#[cfg(target_arch = "wasm32")]
fn request_attention(_window: &slint::Window) {}

/// Makes Slint styled text of inline Markdown, or plain text if Slint's parser refuses it, as
/// it does an HTML tag it doesn't know, such as a stray `<T>` outside backticks.
fn styled(source: &str) -> slint::StyledText {
    let source = crate::markdown::sanitize(source);
    slint::StyledText::from_markdown(&source)
        .unwrap_or_else(|_| slint::StyledText::from_plain_text(&source))
}

/// Returns whether `a` and `b` display the same file's diff text (ignoring comments or review
/// state, which do not affect syntax highlighting).
fn diff_signature_matches(a: &present::Changes, b: &present::Changes) -> bool {
    a.open == b.open
        && a.file_path == b.file_path
        && a.diff.len() == b.diff.len()
        && a.diff
            .iter()
            .zip(&b.diff)
            .all(|(x, y)| x.kind == y.kind && x.text == y.text)
}

/// Makes styled text of text shown as it is, such as code or tool output, with tabs as spaces,
/// as Slint's text layout draws no tab stops.
pub(crate) fn plain(text: &str) -> slint::StyledText {
    slint::StyledText::from_plain_text(&crate::markdown::sanitize(text).replace('\t', "    "))
}

#[cfg(test)]
mod tests {
    use super::{Drawing, PaneId, Place, colourist, present};

    const AT: Place = Place::Entry {
        column: PaneId::FIRST,
        row: 0,
        block: 0,
    };

    fn drawing() -> (Drawing, colourist::Colourist) {
        let (events, _received) = async_channel::unbounded();
        let colours = crate::generated::SyntaxColours::default();
        let (orders, colourist) =
            colourist::spawn(&colours, crate::mermaid::DiagramPalette::default(), events);
        (Drawing::new(orders), colourist)
    }

    fn coloured(generation: u64, raw: &str) -> colourist::ColouredBlock {
        colourist::ColouredBlock {
            job: colourist::Job {
                generation,
                place: AT,
                lang: "rust".into(),
                raw: raw.into(),
            },
            text: slint::StyledText::from_plain_text(raw),
            diagram_svg: None,
        }
    }

    fn code(lang: &str, raw: &str) -> present::MdBlock {
        present::MdBlock {
            kind: present::BlockKind::Code,
            lang: lang.into(),
            raw: raw.into(),
            ..present::MdBlock::default()
        }
    }

    #[test]
    fn code_coloured_replaces_what_was_coloured_at_its_place() {
        let (mut drawing, _) = drawing();
        assert!(drawing.take(&coloured(0, "fn")));
        assert!(drawing.take(&coloured(0, "fn f")));
        assert!(drawing.coloured_as("rust", "fn").is_none());
        assert!(drawing.coloured_as("rust", "fn f").is_some());
        assert!(drawing.coloured_as("python", "fn f").is_none());
    }

    #[test]
    fn code_shown_at_another_place_keeps_its_colours() {
        let (mut drawing, _) = drawing();
        let elsewhere = colourist::ColouredBlock {
            job: colourist::Job {
                place: Place::Side {
                    column: PaneId::FIRST,
                    exchange: 0,
                    block: 0,
                },
                ..coloured(0, "fn").job
            },
            ..coloured(0, "fn")
        };
        assert!(drawing.take(&elsewhere));
        assert!(drawing.take(&coloured(0, "fn")));
        assert!(drawing.take(&coloured(0, "fn f")));
        assert!(drawing.coloured_as("rust", "fn").is_some());
        assert!(drawing.coloured_as("rust", "fn f").is_some());
    }

    #[test]
    fn a_diagram_drawn_shows_until_another_replaces_it_at_its_place() {
        const DIAGRAM: &str = "flowchart TD\n    Ask[Ask] --> Answer[Answer]";
        const GROWN: &str = "flowchart TD\n    Ask[Ask] --> Answer[Answer] --> Done[Done]";
        let drawn = |raw: &str| colourist::ColouredBlock {
            job: colourist::Job {
                lang: "mermaid".into(),
                ..coloured(0, raw).job
            },
            diagram_svg: crate::mermaid::render_svg_safe(
                raw,
                crate::mermaid::DiagramPalette::default(),
            ),
            ..coloured(0, raw)
        };
        let shows = |drawing: &Drawing, raw: &str| drawing.diagram("mermaid", raw).size().width > 0;
        let (mut drawing, _) = drawing();
        assert!(!shows(&drawing, DIAGRAM));
        assert!(drawing.take(&drawn(DIAGRAM)));
        assert!(shows(&drawing, DIAGRAM));
        assert_eq!(drawing.diagram("rust", DIAGRAM).size().width, 0);
        assert!(drawing.take(&drawn(GROWN)));
        assert!(shows(&drawing, GROWN));
        assert!(!shows(&drawing, DIAGRAM));
        drawing.renew();
        assert!(!shows(&drawing, GROWN));
    }

    #[test]
    fn code_coloured_for_rows_gone_is_dropped() {
        let (mut drawing, _) = drawing();
        drawing.renew();
        assert!(!drawing.take(&coloured(0, "fn")));
        assert!(drawing.coloured_as("rust", "fn").is_none());
    }

    #[test]
    fn growing_code_keeps_its_colours() {
        let (mut drawing, _) = drawing();
        let keeps = super::keeps_colours;
        assert!(keeps(&code("rust", "fn"), &code("rust", "fn f"), &drawing));
        assert!(!keeps(
            &code("rust", "fn"),
            &code("python", "fn f"),
            &drawing
        ));
        assert!(!keeps(&code("rust", "fn"), &code("rust", "let"), &drawing));
        assert!(drawing.take(&coloured(0, "fn f")));
        assert!(!keeps(&code("rust", "fn"), &code("rust", "fn f"), &drawing));
    }

    #[test]
    fn colours_for_code_since_grown_are_drawn_until_its_own_come() {
        let (mut drawing, _) = drawing();
        let older = coloured(0, "fn f");
        assert!(drawing.take(&older));
        let draws =
            |shown: &present::MdBlock, drawing: &Drawing| super::draws(shown, &older.job, drawing);
        assert!(draws(&code("rust", "fn f"), &drawing));
        assert!(draws(&code("rust", "fn f() {}"), &drawing));
        assert!(!draws(&code("rust", "fn"), &drawing));
        assert!(!draws(&code("python", "fn f() {}"), &drawing));
        assert!(drawing.take(&coloured(0, "fn f() {}")));
        assert!(!draws(&code("rust", "fn f() {}"), &drawing));
    }

    #[test]
    fn growing_code_of_no_language_is_drawn_as_it_grows() {
        use super::ToSlint as _;
        let (drawing, _) = drawing();
        let (old, new) = (code("", "fn"), code("", "fn f"));
        assert!(!super::keeps_colours(&old, &new, &drawing));
        let synced = new.sync(&old, old.to_slint(&drawing), &drawing);
        assert_eq!(
            format!("{:?}", synced.body),
            format!("{:?}", super::plain("fn f"))
        );
    }

    #[test]
    fn markdown_accepted_as_slint_accepts_it() {
        let samples = [
            "plain words",
            "*emphasis* and **strong** and ~~struck~~",
            "a [link](https://example.com) and `code`",
            "- one\n- two\n  - nested",
            "1. first\n2. second",
            "<u>under</u> and <font color=\"red\">red</font>",
            "A stray <T> here.",
            "===",
            "\n\n\\\nAfter a break",
            "# Heading",
            "> quoted",
            "```\ncode\n```",
            "| a | b |\n|---|---|\n| 1 | 2 |",
            "---",
            "![image](x.png)",
            "<div>block</div>",
            "line one\nline two  \nhard break",
            "*unclosed emphasis",
            "an email <me@example.com>",
            "<https://example.com>",
        ];
        for sample in samples {
            let ours = crate::markdown::accepted(sample);
            let slints =
                slint::StyledText::from_markdown(&crate::markdown::sanitize(sample)).is_ok();
            assert_eq!(ours, slints, "{sample:?}");
        }
    }
}
