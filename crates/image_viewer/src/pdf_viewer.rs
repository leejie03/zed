mod pdf_document;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use gpui::{
    AppContext as _, Bounds, ClipboardItem, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent,
    Pixels, Point, RenderImage, ScrollDelta, ScrollEvent, ScrollHandle, Size, Subscription, Task,
    actions, img, point, size,
};
use hayro::RenderCache;
use hayro::kurbo::Point as PagePoint;
use parking_lot::{Condvar, Mutex};
use project::{Project, ProjectEntryId, ProjectPath};
use ui::{Button, Scrollbars, WithScrollbar as _, prelude::*};
use util::ResultExt as _;
use workspace::{Item, Pane, ProjectItem, item::TabContentParams};

use pdf_document::{PageSize, PageText, PdfDocument};

const MAX_PDF_BYTES: u64 = 128 * 1024 * 1024;

pub struct PdfItem {
    path: ProjectPath,
    name: SharedString,
    entry_id: Option<ProjectEntryId>,
    document: Arc<PdfDocument>,
    reload: Option<Task<()>>,
}

enum PdfItemEvent {
    Reloaded,
    PathChanged,
}

impl EventEmitter<PdfItemEvent> for PdfItem {}

impl PdfItem {
    fn changed(
        &mut self,
        worktree: &Entity<worktree::Worktree>,
        event: &worktree::Event,
        fs: Arc<dyn fs::Fs>,
        cx: &mut Context<Self>,
    ) {
        let worktree::Event::UpdatedEntries(changes) = event else {
            return;
        };
        if !changes
            .iter()
            .any(|(path, id, _)| *path == self.path.path || Some(*id) == self.entry_id)
        {
            return;
        }
        let worktree = worktree.read(cx);
        let snapshot = worktree.snapshot();
        let entry = self
            .entry_id
            .and_then(|id| snapshot.entry_for_id(id))
            .or_else(|| snapshot.entry_for_path(&self.path.path));
        let mut path_changed = false;
        if let Some(entry) = entry {
            self.entry_id = Some(entry.id);
            if self.path.path != entry.path {
                self.path.path = entry.path.clone();
                if let Some(name) = entry.path.file_name() {
                    self.name = name.to_owned().into();
                }
                path_changed = true;
            }
        }

        let absolute_path = worktree.absolutize(&self.path.path);
        if path_changed {
            cx.emit(PdfItemEvent::PathChanged);
        }
        self.reload = Some(cx.spawn(async move |item, cx| {
            // Compilers may briefly leave an incomplete PDF on disk. Keep the last good copy.
            let document = load_document(fs.as_ref(), &absolute_path, cx)
                .await
                .with_context(|| format!("Reloading PDF {}", absolute_path.display()))
                .log_err();
            if let Some(document) = document
                && let Err(error) = item.update(cx, |item, cx| {
                    item.document = document;
                    cx.emit(PdfItemEvent::Reloaded);
                })
            {
                log::trace!("PDF tab closed before reloading finished: {error}");
            }
        }));
    }
}

async fn load_document(
    fs: &dyn fs::Fs,
    path: &Path,
    cx: &gpui::AsyncApp,
) -> Result<Arc<PdfDocument>> {
    let file = fs.open_sync(path).await?;
    cx.background_spawn(async move {
        let mut bytes = Vec::new();
        file.take(MAX_PDF_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_PDF_BYTES,
            "PDF preview supports files up to 128 MiB"
        );
        PdfDocument::parse(bytes).map(Arc::new)
    })
    .await
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let project = project.read(cx);
        let worktree = project.worktree_for_id(path.worktree_id, cx)?;
        if !worktree.read(cx).is_local() {
            return None;
        }
        let absolute_path = worktree.read(cx).absolutize(&path.path);
        if !absolute_path.extension()?.eq_ignore_ascii_case("pdf") {
            return None;
        }
        let name = absolute_path
            .file_name()?
            .to_string_lossy()
            .into_owned()
            .into();
        let entry_id = project.entry_for_path(path, cx).map(|entry| entry.id);
        let path = path.clone();
        let fs = project.fs().clone();

        Some(cx.spawn(async move |cx| {
            let document = load_document(fs.as_ref(), &absolute_path, cx).await?;
            Ok(cx.new(|cx: &mut Context<Self>| {
                cx.subscribe(&worktree, move |item, worktree, event, cx| {
                    item.changed(&worktree, event, fs.clone(), cx);
                })
                .detach();
                Self {
                    path,
                    name,
                    entry_id,
                    document,
                    reload: None,
                }
            }))
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

actions!(
    pdf_viewer,
    [
        /// Zoom in the PDF.
        ZoomIn,
        /// Zoom out the PDF.
        ZoomOut,
        /// Reset the zoom so pages fit the width of the view.
        ResetZoom,
        /// Fit the pages to the width of the view.
        FitToView,
        /// Zoom to the actual size of the pages (100%).
        ZoomToActualSize,
        /// Copy the selected text.
        Copy,
        /// Select the text of the whole document.
        SelectAll,
    ]
);

/// A zoom of 1.0 shows one PDF point as one logical pixel.
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.1;
const SCROLL_ZOOM_SENSITIVITY: f32 = 0.01;
const SCROLL_LINE_HEIGHT: f32 = 20.0;
const KEY_SCROLL_STEP: Pixels = px(40.0);
const PAGE_GAP: Pixels = px(16.0);
const PAGE_MARGIN: Pixels = px(24.0);
/// Pages kept rendered above and below the visible ones, so short scrolls show no blank pages.
const BUFFER_PAGES: usize = 1;
/// Caps the memory of one rendered page at 16 MiB. A page larger than this at the current zoom
/// is rendered at a lower resolution and scaled up.
const MAX_PAGE_PIXELS: f32 = 2048.0 * 2048.0;
/// While the zoom changes, pages keep their old rendering and are re-rendered after this delay.
const RENDER_DEBOUNCE: Duration = Duration::from_millis(150);
/// hayro interprets nested content streams recursively, which can exceed the default stack size
/// of GPUI's background threads.
const WORKER_STACK_SIZE: usize = 8 * 1024 * 1024;
const SELECTION_COLOR: u32 = 0x3584e44d;

pub struct PdfView {
    pdf_item: Entity<PdfItem>,
    document: Arc<PdfDocument>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    zoom: f32,
    fit_width: bool,
    zoom_settling: bool,
    current_page: usize,
    kept_pages: Range<usize>,
    rendered_pages: HashMap<usize, RenderedPage>,
    requested_renders: HashMap<usize, f32>,
    failed_pages: HashSet<usize>,
    page_texts: HashMap<usize, PageText>,
    requested_texts: HashSet<usize>,
    selection: Option<Selection>,
    is_selecting: bool,
    worker: Worker,
    _render_debounce: Task<()>,
    _receive_responses: Task<()>,
    _item_subscription: Subscription,
}

struct RenderedPage {
    scale: f32,
    image: Arc<RenderImage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TextPosition {
    page: usize,
    caret: usize,
}

#[derive(Clone, Copy, Debug)]
struct Selection {
    anchor: TextPosition,
    head: TextPosition,
}

impl Selection {
    fn ordered(&self) -> (TextPosition, TextPosition) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// The selected caret range on `page`, or `None` when the selection does not reach it.
    fn range_on_page(&self, page: usize) -> Option<Range<usize>> {
        let (start, end) = self.ordered();
        if self.is_empty() || page < start.page || page > end.page {
            return None;
        }
        let range_start = if page == start.page { start.caret } else { 0 };
        let range_end = if page == end.page {
            end.caret
        } else {
            usize::MAX
        };
        Some(range_start..range_end)
    }
}

pub enum PdfViewEvent {
    TitleChanged,
}

impl PdfView {
    pub fn new(pdf_item: Entity<PdfItem>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let document = pdf_item.read(cx).document.clone();
        let (worker, receive_responses) = Self::spawn_worker(document.clone(), window, cx);
        let item_subscription = cx.subscribe_in(&pdf_item, window, Self::on_pdf_item_event);
        cx.on_release_in(window, |this, window, _| {
            for (_, page) in this.rendered_pages.drain() {
                window.drop_image(page.image).log_err();
            }
        })
        .detach();

        Self {
            pdf_item,
            document,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            zoom: 1.0,
            fit_width: true,
            zoom_settling: false,
            current_page: 0,
            kept_pages: 0..0,
            rendered_pages: HashMap::default(),
            requested_renders: HashMap::default(),
            failed_pages: HashSet::default(),
            page_texts: HashMap::default(),
            requested_texts: HashSet::default(),
            selection: None,
            is_selecting: false,
            worker,
            _render_debounce: Task::ready(()),
            _receive_responses: receive_responses,
            _item_subscription: item_subscription,
        }
    }

    fn on_pdf_item_event(
        &mut self,
        pdf_item: &Entity<PdfItem>,
        event: &PdfItemEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PdfItemEvent::Reloaded => {
                let document = pdf_item.read(cx).document.clone();
                let (worker, receive_responses) = Self::spawn_worker(document.clone(), window, cx);
                self.worker = worker;
                self._receive_responses = receive_responses;
                self.document = document;
                for (_, page) in self.rendered_pages.drain() {
                    window.drop_image(page.image).log_err();
                }
                self.requested_renders.clear();
                self.failed_pages.clear();
                self.page_texts.clear();
                self.requested_texts.clear();
                self.selection = None;
                self.is_selecting = false;
                cx.notify();
            }
            PdfItemEvent::PathChanged => {
                cx.emit(PdfViewEvent::TitleChanged);
                cx.notify();
            }
        }
    }

    fn spawn_worker(
        document: Arc<PdfDocument>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Worker, Task<()>) {
        let (worker, responses) = Worker::spawn(document);
        let receive_responses = cx.spawn_in(window, async move |this, cx| {
            while let Ok(response) = responses.recv().await {
                if this
                    .update_in(cx, |this, window, cx| {
                        this.handle_worker_response(response, window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        (worker, receive_responses)
    }

    fn handle_worker_response(
        &mut self,
        response: WorkerResponse,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match response {
            WorkerResponse::Rendered { page, scale, image } => {
                if self.requested_renders.get(&page) != Some(&scale) {
                    return;
                }
                self.requested_renders.remove(&page);
                if self.kept_pages.contains(&page) {
                    if let Some(previous) = self
                        .rendered_pages
                        .insert(page, RenderedPage { scale, image })
                    {
                        window.drop_image(previous.image).log_err();
                    }
                    cx.notify();
                }
            }
            WorkerResponse::Text { page, text } => {
                self.requested_texts.remove(&page);
                if self.kept_pages.contains(&page) {
                    self.page_texts.insert(page, text);
                    cx.notify();
                }
            }
            WorkerResponse::Copied { text } => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            WorkerResponse::Failed { page, scale, error } => {
                if self.requested_renders.get(&page) != Some(&scale) {
                    return;
                }
                log::error!("Failed to render page {} of PDF: {error:#}", page + 1);
                self.requested_renders.remove(&page);
                self.failed_pages.insert(page);
                cx.notify();
            }
        }
    }

    fn layout(&self, viewport_width: Pixels) -> DocumentLayout {
        DocumentLayout::new(self.document.page_sizes(), self.zoom, viewport_width)
    }

    fn fit_width_zoom(&self, viewport_width: Pixels) -> f32 {
        let widest_page = self
            .document
            .page_sizes()
            .iter()
            .map(|page| page.width)
            .fold(0.0, f32::max);
        if widest_page <= 0.0 {
            return 1.0;
        }
        (f32::from(viewport_width - PAGE_MARGIN * 2.0) / widest_page).clamp(MIN_ZOOM, MAX_ZOOM)
    }

    /// Changes the zoom and keeps the document point under `anchor` (window coordinates) in
    /// place. Without an anchor, the center of the view stays in place.
    fn set_zoom(&mut self, zoom: f32, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.fit_width = false;
        if (zoom - self.zoom).abs() < f32::EPSILON {
            return;
        }

        let viewport = self.scroll_handle.bounds();
        if viewport.size.width > Pixels::ZERO {
            let anchor = anchor.unwrap_or_else(|| viewport.center()) - viewport.origin;
            let content_point = anchor - self.scroll_handle.offset();
            let (page, page_point) = self
                .layout(viewport.size.width)
                .document_point(content_point, self.zoom);
            self.zoom = zoom;
            let new_content_point = self
                .layout(viewport.size.width)
                .content_point(page, page_point, self.zoom);
            let offset = anchor - new_content_point;
            self.scroll_handle.set_offset(point(
                offset.x.min(Pixels::ZERO),
                offset.y.min(Pixels::ZERO),
            ));
        } else {
            self.zoom = zoom;
        }

        self.start_render_debounce(cx);
        self.failed_pages.clear();
        cx.notify();
    }

    fn start_render_debounce(&mut self, cx: &mut Context<Self>) {
        self.zoom_settling = true;
        self._render_debounce = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RENDER_DEBOUNCE).await;
            if let Err(error) = this.update(cx, |this, cx| {
                this.zoom_settling = false;
                cx.notify();
            }) {
                log::trace!("PDF tab closed before zoom settled: {error}");
            }
        });
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom * ZOOM_STEP, None, cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom / ZOOM_STEP, None, cx);
    }

    fn reset_zoom(&mut self, _: &ResetZoom, window: &mut Window, cx: &mut Context<Self>) {
        self.fit_to_view(&FitToView, window, cx);
    }

    fn fit_to_view(&mut self, _: &FitToView, _: &mut Window, cx: &mut Context<Self>) {
        let viewport_width = self.scroll_handle.bounds().size.width;
        if viewport_width > Pixels::ZERO {
            self.set_zoom(self.fit_width_zoom(viewport_width), None, cx);
        }
        self.fit_width = true;
        cx.notify();
    }

    fn zoom_to_actual_size(
        &mut self,
        _: &ZoomToActualSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_zoom(1.0, None, cx);
    }

    fn go_to_page(&self, page: usize, cx: &mut Context<Self>) {
        let viewport = self.scroll_handle.bounds();
        let layout = self.layout(viewport.size.width);
        if let Some(bounds) = layout.page_bounds.get(page) {
            self.scroll_handle.set_offset(point(
                self.scroll_handle.offset().x,
                -(bounds.top() - PAGE_GAP),
            ));
            cx.notify();
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, _: &mut Context<Self>) {
        if let Some(selection) = self.selection.filter(|selection| !selection.is_empty()) {
            let (start, end) = selection.ordered();
            self.worker.copy_text(start, end);
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selection = Some(Selection {
            anchor: TextPosition { page: 0, caret: 0 },
            head: TextPosition {
                page: self.document.page_count() - 1,
                caret: usize::MAX,
            },
        });
        cx.notify();
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !(event.modifiers.control || event.modifiers.platform) {
            return;
        }
        cx.stop_propagation();
        let delta = match event.delta {
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
            ScrollDelta::Lines(lines) => lines.y * SCROLL_LINE_HEIGHT,
        };
        let factor = 1.0 + delta.abs() * SCROLL_ZOOM_SENSITIVITY;
        let zoom = if delta > 0.0 {
            self.zoom * factor
        } else {
            self.zoom / factor
        };
        self.set_zoom(zoom, Some(event.position), cx);
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom * (1.0 + event.delta), Some(event.position), cx);
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let modifiers = &event.keystroke.modifiers;
        if modifiers.control || modifiers.platform || modifiers.alt {
            return;
        }
        let viewport = self.scroll_handle.bounds().size;
        let page_step = viewport.height * 0.9;
        let offset = self.scroll_handle.offset();
        let max_offset = self.scroll_handle.max_offset();
        let new_y = match (event.keystroke.key.as_str(), modifiers.shift) {
            ("up", _) => offset.y + KEY_SCROLL_STEP,
            ("down", _) => offset.y - KEY_SCROLL_STEP,
            ("pageup", _) | ("space", true) => offset.y + page_step,
            ("pagedown", _) | ("space", false) => offset.y - page_step,
            ("home", _) => Pixels::ZERO,
            ("end", _) => -max_offset.y,
            _ => return,
        };
        cx.stop_propagation();
        self.scroll_handle
            .set_offset(point(offset.x, new_y.clamp(-max_offset.y, Pixels::ZERO)));
        cx.notify();
    }

    /// Maps a window position to a caret in the page text nearest to it. Returns `None` when the
    /// text of that page is not extracted yet.
    fn text_position_at(&self, position: Point<Pixels>) -> Option<TextPosition> {
        let viewport = self.scroll_handle.bounds();
        if viewport.size.width <= Pixels::ZERO {
            return None;
        }
        let content_point = position - viewport.origin - self.scroll_handle.offset();
        let (page, page_point) = self
            .layout(viewport.size.width)
            .document_point(content_point, self.zoom);
        let caret = self.page_texts.get(&page)?.caret_at(page_point)?;
        Some(TextPosition { page, caret })
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        self.selection = self
            .text_position_at(event.position)
            .map(|position| Selection {
                anchor: position,
                head: position,
            });
        self.is_selecting = self.selection.is_some();
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.is_selecting = false;
            return;
        }
        if let Some(position) = self.text_position_at(event.position)
            && let Some(selection) = self.selection.as_mut()
            && selection.head != position
        {
            selection.head = position;
            cx.notify();
        }
    }

    fn handle_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = false;
        if self.selection.is_some_and(|selection| selection.is_empty()) {
            self.selection = None;
            cx.notify();
        }
    }

    /// Requests renders and text for the pages around the visible ones, and frees the rest.
    fn update_page_cache(&mut self, visible: Range<usize>, window: &mut Window) {
        let page_count = self.document.page_count();
        let kept = visible.start.saturating_sub(BUFFER_PAGES)
            ..(visible.end + BUFFER_PAGES).min(page_count);
        self.kept_pages = kept.clone();

        self.rendered_pages.retain(|page, rendered| {
            let keep = kept.contains(page);
            if !keep {
                window.drop_image(rendered.image.clone()).log_err();
            }
            keep
        });
        self.page_texts.retain(|page, _| kept.contains(page));
        self.requested_renders.retain(|page, _| kept.contains(page));
        self.requested_texts.retain(|page| kept.contains(page));

        let device_scale = self.zoom * window.scale_factor();
        let mut new_renders = Vec::new();
        let render_order = visible
            .clone()
            .chain(kept.start..visible.start)
            .chain(visible.end..kept.end);
        for page in render_order {
            if self.failed_pages.contains(&page) {
                continue;
            }
            let page_size = self.document.page_sizes()[page];
            let max_scale =
                (MAX_PAGE_PIXELS / (page_size.width * page_size.height).max(1.0)).sqrt();
            let scale = device_scale.min(max_scale);
            let is_close = |other: f32| (other - scale).abs() <= scale * 0.01;
            if self
                .rendered_pages
                .get(&page)
                .is_some_and(|rendered| self.zoom_settling || is_close(rendered.scale))
            {
                self.requested_renders.remove(&page);
                continue;
            }
            if self
                .requested_renders
                .get(&page)
                .is_some_and(|requested| is_close(*requested))
            {
                continue;
            }
            self.requested_renders.insert(page, scale);
            new_renders.push((page, scale));
        }

        let mut new_texts = Vec::new();
        for page in visible {
            if !self.page_texts.contains_key(&page) && self.requested_texts.insert(page) {
                new_texts.push(page);
            }
        }
        self.worker
            .sync(&self.requested_renders, new_renders, kept, new_texts);
    }

    fn render_page(&self, page: usize, bounds: Bounds<Pixels>) -> AnyElement {
        let highlight_color = Hsla::from(gpui::rgba(SELECTION_COLOR));
        let highlights = self
            .selection
            .and_then(|selection| selection.range_on_page(page))
            .zip(self.page_texts.get(&page))
            .map(|(range, text)| text.selection_rects(range))
            .unwrap_or_default()
            .into_iter()
            .map(|rect| {
                div()
                    .absolute()
                    .left(px(rect.x0 as f32 * self.zoom))
                    .top(px(rect.y0 as f32 * self.zoom))
                    .w(px(rect.width() as f32 * self.zoom))
                    .h(px(rect.height() as f32 * self.zoom))
                    .bg(highlight_color)
            });

        div()
            .absolute()
            .left(bounds.origin.x)
            .top(bounds.origin.y)
            .w(bounds.size.width)
            .h(bounds.size.height)
            .bg(gpui::white())
            .shadow_sm()
            .when_some(self.rendered_pages.get(&page), |this, rendered| {
                this.child(
                    img(rendered.image.clone())
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
            })
            .when(self.failed_pages.contains(&page), |this| {
                this.flex().items_center().justify_center().child(
                    Label::new(format!("Page {} could not be rendered", page + 1))
                        .color(Color::Error),
                )
            })
            .children(highlights)
            .into_any_element()
    }
}

/// Positions of all pages in the scrollable content, in logical pixels.
struct DocumentLayout {
    page_bounds: Vec<Bounds<Pixels>>,
    content_size: Size<Pixels>,
}

impl DocumentLayout {
    fn new(page_sizes: &[PageSize], zoom: f32, viewport_width: Pixels) -> Self {
        let widest_page = page_sizes.iter().map(|page| page.width).fold(0.0, f32::max);
        let content_width = (px(widest_page * zoom) + PAGE_MARGIN * 2.0).max(viewport_width);
        let mut top = PAGE_GAP;
        let page_bounds = page_sizes
            .iter()
            .map(|page| {
                let page_size = size(px(page.width * zoom), px(page.height * zoom));
                let bounds = Bounds::new(
                    point((content_width - page_size.width) / 2.0, top),
                    page_size,
                );
                top += page_size.height + PAGE_GAP;
                bounds
            })
            .collect();
        Self {
            page_bounds,
            content_size: size(content_width, top),
        }
    }

    fn pages_in(&self, top: Pixels, bottom: Pixels) -> Range<usize> {
        let start = self
            .page_bounds
            .partition_point(|bounds| bounds.bottom() <= top);
        let end = self
            .page_bounds
            .partition_point(|bounds| bounds.top() < bottom);
        start..end.max(start)
    }

    /// The page nearest to `content_point` and the point on it in PDF points.
    fn document_point(&self, content_point: Point<Pixels>, zoom: f32) -> (usize, PagePoint) {
        let page = self
            .page_bounds
            .partition_point(|bounds| bounds.bottom() + PAGE_GAP / 2.0 <= content_point.y)
            .min(self.page_bounds.len().saturating_sub(1));
        let local = content_point - self.page_bounds[page].origin;
        let page_point = PagePoint::new(
            f64::from(f32::from(local.x) / zoom),
            f64::from(f32::from(local.y) / zoom),
        );
        (page, page_point)
    }

    fn content_point(&self, page: usize, page_point: PagePoint, zoom: f32) -> Point<Pixels> {
        let origin = self.page_bounds[page].origin;
        origin
            + point(
                px(page_point.x as f32 * zoom),
                px(page_point.y as f32 * zoom),
            )
    }
}

impl EventEmitter<PdfViewEvent> for PdfView {}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = self.scroll_handle.bounds();
        let content = if viewport.size.width > Pixels::ZERO {
            if self.fit_width {
                let zoom = self.fit_width_zoom(viewport.size.width);
                if (zoom - self.zoom).abs() > f32::EPSILON {
                    self.zoom = zoom;
                    self.start_render_debounce(cx);
                }
            }
            let layout = self.layout(viewport.size.width);
            // A scroll event moves the offset before layout clamps it to the content, so an
            // overscroll past the last page would otherwise render no pages.
            let max_scroll = (layout.content_size.height - viewport.size.height).max(Pixels::ZERO);
            let view_top = (-self.scroll_handle.offset().y)
                .max(Pixels::ZERO)
                .min(max_scroll);
            let view_bottom = view_top + viewport.size.height;
            let visible = layout.pages_in(view_top, view_bottom);
            self.current_page = layout
                .pages_in(
                    view_top + viewport.size.height / 2.0,
                    view_top + viewport.size.height / 2.0 + px(1.0),
                )
                .start
                .min(self.document.page_count() - 1);
            self.update_page_cache(visible.clone(), window);

            div()
                .relative()
                .w(layout.content_size.width)
                .h(layout.content_size.height)
                .children(visible.map(|page| self.render_page(page, layout.page_bounds[page])))
                .into_any_element()
        } else {
            // The viewport size is known after the first layout; fit the pages to it then.
            window.request_animation_frame();
            div().into_any_element()
        };

        let page_count = self.document.page_count();
        v_flex()
            .key_context("PdfViewer")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::fit_to_view))
            .on_action(cx.listener(Self::zoom_to_actual_size))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        Button::new("previous-page", "Previous")
                            .disabled(self.current_page == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go_to_page(this.current_page.saturating_sub(1), cx);
                            })),
                    )
                    .child(Label::new(format!(
                        "Page {} of {page_count}",
                        self.current_page + 1
                    )))
                    .child(
                        Button::new("next-page", "Next")
                            .disabled(self.current_page + 1 >= page_count)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go_to_page(this.current_page + 1, cx);
                            })),
                    )
                    .child(Button::new("zoom-out", "Zoom out").on_click(
                        cx.listener(|this, _, window, cx| this.zoom_out(&ZoomOut, window, cx)),
                    ))
                    .child(Button::new("zoom-in", "Zoom in").on_click(
                        cx.listener(|this, _, window, cx| this.zoom_in(&ZoomIn, window, cx)),
                    ))
                    .child(Button::new("fit-width", "Fit width").on_click(
                        cx.listener(|this, _, window, cx| this.fit_to_view(&FitToView, window, cx)),
                    ))
                    .child(
                        Button::new("copy", "Copy selection")
                            .disabled(self.selection.is_none_or(|selection| selection.is_empty()))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.copy(&Copy, window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .id("pdf-pages")
                    .min_h_0()
                    .flex_1()
                    .w_full()
                    .overflow_scroll()
                    .track_scroll(&self.scroll_handle)
                    .cursor(gpui::CursorStyle::IBeam)
                    .on_scroll(cx.listener(Self::handle_scroll))
                    .on_pinch(cx.listener(Self::handle_pinch))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
                    .on_mouse_move(cx.listener(Self::handle_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
                    .child(content)
                    .custom_scrollbars(
                        Scrollbars::new(ui::ScrollAxes::Both)
                            .tracked_scroll_handle(&self.scroll_handle)
                            .id("pdf-scrollbars"),
                        window,
                        cx,
                    ),
            )
    }
}

impl Item for PdfView {
    type Event = PdfViewEvent;

    fn to_item_events(_: &Self::Event, callback: &mut dyn FnMut(workspace::item::ItemEvent)) {
        callback(workspace::item::ItemEvent::UpdateTab);
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf_item.read(cx).name.clone()
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        callback: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        callback(self.pdf_item.entity_id(), self.pdf_item.read(cx));
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        _: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<PdfItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, window, cx)
    }
}

enum WorkerResponse {
    Rendered {
        page: usize,
        scale: f32,
        image: Arc<RenderImage>,
    },
    Text {
        page: usize,
        text: PageText,
    },
    Copied {
        text: String,
    },
    Failed {
        page: usize,
        scale: f32,
        error: anyhow::Error,
    },
}

#[derive(Default)]
struct WorkQueue {
    renders: VecDeque<(usize, f32)>,
    texts: VecDeque<usize>,
    copy: Option<(TextPosition, TextPosition)>,
    closed: bool,
}

enum Job {
    Render {
        page: usize,
        scale: f32,
    },
    ExtractText {
        page: usize,
    },
    CopyText {
        start: TextPosition,
        end: TextPosition,
    },
}

/// A thread that renders pages and extracts text for one view. Requests replace each other, so
/// pages scrolled past before their turn are never rendered.
struct Worker {
    queue: Arc<(Mutex<WorkQueue>, Condvar)>,
}

impl Worker {
    fn spawn(document: Arc<PdfDocument>) -> (Self, async_channel::Receiver<WorkerResponse>) {
        let queue = Arc::new((Mutex::new(WorkQueue::default()), Condvar::new()));
        let (responses_tx, responses_rx) = async_channel::bounded(8);
        let thread_queue = queue.clone();
        std::thread::Builder::new()
            .name("pdf-viewer".into())
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || run_worker(&document, &thread_queue, &responses_tx))
            .context("spawning PDF render thread")
            .log_err();
        (Self { queue }, responses_rx)
    }

    fn update(&self, f: impl FnOnce(&mut WorkQueue)) {
        let (queue, ready) = &*self.queue;
        f(&mut queue.lock());
        ready.notify_one();
    }

    /// Drops queued jobs the view no longer wants and queues new ones.
    fn sync(
        &self,
        wanted_renders: &HashMap<usize, f32>,
        new_renders: Vec<(usize, f32)>,
        kept_pages: Range<usize>,
        new_texts: Vec<usize>,
    ) {
        let (queue, ready) = &*self.queue;
        let mut queue = queue.lock();
        queue
            .renders
            .retain(|(page, scale)| wanted_renders.get(page) == Some(scale));
        queue.texts.retain(|page| kept_pages.contains(page));
        if new_renders.is_empty() && new_texts.is_empty() {
            return;
        }
        queue.renders.extend(new_renders);
        queue.texts.extend(new_texts);
        ready.notify_one();
    }

    fn copy_text(&self, start: TextPosition, end: TextPosition) {
        self.update(|queue| queue.copy = Some((start, end)));
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.update(|queue| queue.closed = true);
    }
}

fn run_worker<'a>(
    document: &'a PdfDocument,
    queue: &(Mutex<WorkQueue>, Condvar),
    responses: &async_channel::Sender<WorkerResponse>,
) {
    // Reused across pages so glyph and outline caches survive; hayro's cache is not
    // thread-safe, which is why the worker is single-threaded.
    let render_cache = RenderCache::<'a>::new();
    loop {
        let job = {
            let (queue, ready) = queue;
            let mut queue = queue.lock();
            loop {
                if queue.closed {
                    return;
                }
                if let Some((start, end)) = queue.copy.take() {
                    break Job::CopyText { start, end };
                }
                if let Some((page, scale)) = queue.renders.pop_front() {
                    break Job::Render { page, scale };
                }
                if let Some(page) = queue.texts.pop_front() {
                    break Job::ExtractText { page };
                }
                ready.wait(&mut queue);
            }
        };

        let response = match job {
            Job::Render { page, scale } => {
                match render_page_image(document, page, scale, &render_cache) {
                    Ok(image) => WorkerResponse::Rendered { page, scale, image },
                    Err(error) => WorkerResponse::Failed { page, scale, error },
                }
            }
            Job::ExtractText { page } => match document.extract_text(page) {
                Ok(text) => WorkerResponse::Text { page, text },
                Err(error) => {
                    log::error!("Failed to extract text of PDF page {}: {error:#}", page + 1);
                    WorkerResponse::Text {
                        page,
                        text: PageText::default(),
                    }
                }
            },
            Job::CopyText { start, end } => {
                let mut text = String::new();
                for page in start.page..=end.page.min(document.page_count() - 1) {
                    if queue.0.lock().closed {
                        return;
                    }
                    let page_text = document.extract_text(page).log_err().unwrap_or_default();
                    let range_start = if page == start.page { start.caret } else { 0 };
                    let range_end = if page == end.page {
                        end.caret
                    } else {
                        usize::MAX
                    };
                    if page > start.page {
                        text.push('\n');
                    }
                    text.push_str(&page_text.text_in_range(range_start..range_end));
                }
                WorkerResponse::Copied { text }
            }
        };
        if responses.send_blocking(response).is_err() {
            return;
        }
    }
}

fn render_page_image<'a>(
    document: &'a PdfDocument,
    page: usize,
    scale: f32,
    render_cache: &RenderCache<'a>,
) -> Result<Arc<RenderImage>> {
    let pixels = document.render(page, scale, render_cache)?;
    let buffer = image::RgbaImage::from_raw(pixels.width, pixels.height, pixels.bgra)
        .context("rendered page has an unexpected size")?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

#[cfg(test)]
mod tests {
    use super::{pdf_document::tests::build_pdf, *};
    use fs::{FakeFs, Fs as _};
    use gpui::TestAppContext;
    use settings::SettingsStore;
    use util::{path, rel_path::rel_path};

    #[test]
    fn pdf_preview_virtualizes_pages_of_different_sizes() {
        let dimensions = [
            PageSize {
                width: 400.,
                height: 500.,
            },
            PageSize {
                width: 600.,
                height: 300.,
            },
            PageSize {
                width: 400.,
                height: 500.,
            },
        ];
        let layout = DocumentLayout::new(&dimensions, 1., px(700.));
        let second_page = layout.page_bounds[1];
        assert_eq!(
            layout.pages_in(second_page.top() - px(2.), second_page.bottom() + px(2.)),
            1..2
        );
        assert_eq!(
            layout.pages_in(second_page.bottom() - px(2.), layout.content_size.height),
            1..3
        );
        assert_eq!(layout.document_point(second_page.center(), 1.).0, 1);
    }

    #[gpui::test]
    async fn pdf_preview_reloads_a_rebuilt_document(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        let directory = Path::new(path!("/docs"));
        let path = directory.join("paper.PDF");
        fs.create_dir(directory).await.unwrap();
        fs.insert_file(&path, build_pdf(&[(72., 720., "Draft")]))
            .await;
        let project = Project::test(fs.clone(), [directory], cx).await;
        let item = cx
            .update(|cx| {
                let worktree = project.read(cx).worktrees(cx).next().unwrap();
                let project_path = ProjectPath {
                    worktree_id: worktree.read(cx).id(),
                    path: rel_path("paper.PDF").into(),
                };
                <PdfItem as project::ProjectItem>::try_open(&project, &project_path, cx)
                    .expect("uppercase PDF extension should be accepted")
            })
            .await
            .unwrap();

        let text = |cx: &mut TestAppContext| {
            item.read_with(cx, |item, _| {
                item.document
                    .extract_text(0)
                    .unwrap()
                    .text_in_range(0..usize::MAX)
            })
        };
        assert_eq!(text(cx), "Draft");
        fs.insert_file(&path, b"incomplete PDF".to_vec()).await;
        cx.run_until_parked();
        assert_eq!(text(cx), "Draft");
        fs.insert_file(&path, build_pdf(&[(72., 720., "Final")]))
            .await;
        cx.run_until_parked();
        assert_eq!(text(cx), "Final");
    }
}
