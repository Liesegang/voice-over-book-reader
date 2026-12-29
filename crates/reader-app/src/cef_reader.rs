//! Chromium draws book content into the same GPU device as the native controls.
use super::*;
use crate::cef_counter_policy::CounterPolicy;
use crate::cef_geometry::{ViewportGeometry, crop_uv, view_point};
use crate::cef_resources::BookOrigin;
use anyhow::{Context, Result};
use reader_renderer_cef::{
    Command as BookCommand, Flow, GpuBookSurface, LayoutOptions, NavigatorEvent, Revision, Runtime,
    SourceLocator, SourceRange, SurfaceEvent, SurfaceOptions, Writing,
};

pub(super) struct CefReader {
    render: eframe::egui_wgpu::RenderState,
    runtime: Option<Runtime<'static>>,
    origin: Option<BookOrigin>,
    book_key: String,
    layout_key: String,
    revision: u64,
    display_scale: f32,
    panes: [Option<Pane>; 2],
    next_pane: Option<Pane>,
    prewarm_failed: Option<(usize, u64)>,
    retiring: Vec<GpuBookSurface<'static>>,
    expected_panes: usize,
    auxiliary: Option<Pane>,
    counters: Vec<Counter>,
    counter_cursor: usize,
    counter_policy: CounterPolicy,
    count_plan: Option<Receiver<Result<CountPlanMessage, String>>>,
    count_plan_started: bool,
    count_plan_finished: bool,
    count_pending: std::collections::VecDeque<CountItem>,
    counter_url: String,
    font_css: String,
    counted: Vec<Option<Vec<Option<Locator>>>>,
    count_epoch: Arc<std::sync::atomic::AtomicU64>,
    cache_path: Option<PathBuf>,
    render_failed: bool,
    turn_pending: bool,
    follow_generation: u64,
    next_hit_id: u64,
    pending_hit: Option<PendingHit>,
    context_target: Option<(PendingHit, Option<Hit>)>,
    suppress_click_until: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitAction {
    Context,
    Dictionary,
    Speak,
}

#[derive(Clone, Copy)]
struct PendingHit {
    id: u64,
    action: HitAction,
    position: Pos2,
    revision: Revision,
    chapter: usize,
    page: usize,
}

impl PendingHit {
    fn matches(self, id: u64, revision: Revision, chapter: u32, page: u32) -> bool {
        self.id == id
            && self.revision == revision
            && self.chapter == chapter as usize
            && self.page == page as usize
    }
}
struct Counter {
    surface: GpuBookSurface<'static>,
    started: bool,
    ready: bool,
    enqueuing: bool,
    polling: bool,
    next_poll: Instant,
    in_flight: std::collections::BTreeSet<usize>,
}

fn take_count_batch(
    pending: &mut std::collections::VecDeque<CountItem>,
    counted: &[Option<Vec<Option<Locator>>>],
    assigned: &mut std::collections::BTreeSet<usize>,
    capacity: usize,
) -> Vec<CountItem> {
    let mut batch = Vec::new();
    while batch.len() < capacity {
        let Some(item) = pending.pop_front() else {
            break;
        };
        if counted.get(item.chapter).is_some_and(Option::is_none) && assigned.insert(item.chapter) {
            batch.push(item);
        }
    }
    batch
}
enum CountPlanMessage {
    Item(Box<CountItem>),
    Finished,
}

fn discover_count_items(
    existing: &[bool],
    epoch: &std::sync::atomic::AtomicU64,
    generation: u64,
    mut build: impl FnMut(usize) -> Result<CountItem>,
    mut emit: impl FnMut(CountPlanMessage) -> Result<()>,
) -> Result<()> {
    for (chapter, known) in existing.iter().enumerate() {
        anyhow::ensure!(
            epoch.load(std::sync::atomic::Ordering::Relaxed) == generation,
            "Page calculation superseded"
        );
        if *known {
            continue;
        }
        let item = build(chapter)?;
        anyhow::ensure!(
            epoch.load(std::sync::atomic::Ordering::Relaxed) == generation,
            "Page calculation superseded"
        );
        emit(CountPlanMessage::Item(Box::new(item)))?;
    }
    emit(CountPlanMessage::Finished)
}
fn document_bindings(source: &[reader_core::SourceNode]) -> Vec<reader_renderer_cef::NodeBinding> {
    source
        .iter()
        .map(|run| reader_renderer_cef::NodeBinding {
            node: run.id,
            path: run.path.clone(),
            tag: run.tag.clone(),
            ruby_base: run.ruby_base,
            text: run.text.clone(),
        })
        .collect()
}

#[derive(serde::Serialize)]
struct CountItem {
    chapter: usize,
    nodes: Vec<reader_renderer_cef::NodeBinding>,
    url: String,
    width: f32,
    height: f32,
    options: LayoutOptions,
    #[serde(skip)]
    known_starts: Option<Vec<Option<Locator>>>,
}
struct Pane {
    surface: GpuBookSurface<'static>,
    texture: Option<egui::TextureId>,
    chapter: usize,
    url: String,
    revision: Revision,
    options: LayoutOptions,
    size: [u32; 2],
    scale: f32,
    visible_rect: [u32; 4],
    texture_uv: Rect,
    ready: bool,
    writing_mode: Option<reader_core::WritingMode>,
    page: usize,
    requested_page: usize,
    starts: Arc<[Option<Locator>]>,
    source: Arc<[reader_core::SourceNode]>,
    source_bound: bool,
    starts_dirty: bool,
    waiting_paint: Option<u64>,
    frame_pending: DeferredFrame,
    page_flight: PageFlight,
    location_flight: LocationFlight,
    location_page_step: u32,
    displayed: bool,
    awaiting_location: bool,
    fragment_target: Option<String>,
    loaded: bool,
    settings_revision: u64,
    turns: std::collections::VecDeque<bool>,
    wheel: f32,
    annotations: Vec<SourceRange>,
    highlight: Option<(Locator, Locator)>,
    captured_buttons: u8,
    cursor: egui::CursorIcon,
    auxiliary_location: Option<Locator>,
    last_rect: Option<Rect>,
}

fn next_document_revision(current: Revision, settings_revision: u64) -> Revision {
    Revision(current.0.max(settings_revision) + 1)
}

#[derive(Clone, Copy)]
struct WarmPaneState {
    chapter: usize,
    loaded: bool,
    ready: bool,
    idle: bool,
    has_frame: bool,
}
impl WarmPaneState {
    fn can_promote(self, target: usize) -> bool {
        self.chapter == target && self.loaded && self.ready && self.idle && self.has_frame
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PrewarmAction {
    Retain,
    PollPending,
    Continue,
    Reuse,
    Create,
}

fn prewarm_action(existing: Option<WarmPaneState>, target: Option<usize>) -> PrewarmAction {
    let Some(target) = target else {
        return PrewarmAction::Retain;
    };
    match existing {
        Some(state) if state.chapter == target => PrewarmAction::Continue,
        Some(state) if !state.loaded => PrewarmAction::PollPending,
        Some(_) => PrewarmAction::Reuse,
        None => PrewarmAction::Create,
    }
}

fn pane_target(
    plan: crate::reading_surface::ChapterSpread,
    slot: usize,
    page: usize,
) -> (usize, usize) {
    if slot == 0 {
        (plan.first, page)
    } else if let Some(second) = plan.second {
        // An image spread contains two different source documents, each with
        // its own first page. The primary document's page is never inherited.
        (second, 0)
    } else {
        (plan.first, page.saturating_add(1))
    }
}

pub(super) fn navigator_event_is_current(
    event: &NavigatorEvent,
    current: Revision,
    chapter: usize,
) -> bool {
    let revision = match event {
        NavigatorEvent::Pagination { revision, .. }
        | NavigatorEvent::Position { revision, .. }
        | NavigatorEvent::Located { revision, .. }
        | NavigatorEvent::Invalidated { revision, .. }
        | NavigatorEvent::Hit { revision, .. }
        | NavigatorEvent::Rects { revision, .. }
        | NavigatorEvent::Selection { revision, .. }
        | NavigatorEvent::Pointer { revision, .. }
        | NavigatorEvent::Link { revision, .. }
        | NavigatorEvent::Error { revision, .. } => *revision,
    };
    revision == current
        && !matches!(
            event,
            NavigatorEvent::Pagination { chapter: source, .. }
                | NavigatorEvent::Position { chapter: source, .. }
                | NavigatorEvent::Located { chapter: source, .. }
                if *source as usize != chapter
        )
}

// Never expose intermediate page zero during reflow. A same-page Locate can
// paint before its reply; publish that texture when the reply finally arrives.
#[derive(Default)]
struct DeferredFrame(bool);

impl DeferredFrame {
    fn publish(&mut self, changed: bool, presentable: bool) -> bool {
        self.0 |= changed;
        presentable && std::mem::take(&mut self.0)
    }
}

#[derive(Default)]
struct PageFlight {
    target: Option<(Revision, usize)>,
    acknowledged: bool,
    last_position: Option<(Revision, usize)>,
    force_page_sync: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocationRequest {
    id: u64,
    location: Locator,
    follow: bool,
}

/// Word boundaries may arrive faster than the renderer replies. Keep one
/// source request in flight and retain only the newest playback target.
#[derive(Default)]
struct LocationFlight {
    next_id: u64,
    current: Option<LocationRequest>,
    pending_follow: Option<Locator>,
    completed: Option<Locator>,
    unresolved_restore: Option<Locator>,
}

impl LocationFlight {
    fn begin(&mut self, location: Locator, follow: bool) -> LocationRequest {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let request = LocationRequest {
            id: self.next_id,
            location,
            follow,
        };
        self.current = Some(request);
        request
    }

    fn queue_follow(&mut self, location: Locator) {
        self.pending_follow = if self.current.is_some_and(|r| r.location == location)
            || (self.current.is_none() && self.completed == Some(location))
        {
            None
        } else {
            Some(location)
        };
    }

    fn next_follow(&mut self) -> Option<LocationRequest> {
        if self.current.is_some() {
            return None;
        }
        let location = self.pending_follow.take()?;
        Some(self.begin(location, true))
    }

    fn complete(&mut self, id: u64, location: Locator) -> Option<LocationRequest> {
        let request = self
            .current
            .filter(|r| r.id == id && r.location == location)?;
        self.current = None;
        self.completed = Some(location);
        self.unresolved_restore = None;
        Some(request)
    }

    fn cancel(&mut self) {
        self.current = None;
        self.pending_follow = None;
        self.completed = None;
        self.unresolved_restore = None;
        // Preserve the sequence: an old response must never match a new seek.
    }

    fn reflow_target(&self, same_page: bool) -> Option<Locator> {
        self.current
            .filter(|request| !request.follow)
            .map(|request| request.location)
            .or(self.unresolved_restore.filter(|_| same_page))
            .or(self.completed.filter(|_| same_page))
    }

    fn stopped_target(&self) -> Option<Locator> {
        self.pending_follow.or_else(|| {
            self.current
                .filter(|request| request.follow)
                .map(|r| r.location)
        })
    }

    fn saveable(&self, awaiting: bool, painting: bool) -> Option<Locator> {
        if self.unresolved_restore.is_some()
            || painting
            || (awaiting && !self.current.is_some_and(|r| r.follow))
        {
            return None;
        }
        self.completed
    }

    fn cancel_follow(&mut self) -> bool {
        self.pending_follow = None;
        if self.current.is_some_and(|r| r.follow) {
            self.current = None;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PositionAck {
    Stale,
    Duplicate,
    Fresh,
}

impl PageFlight {
    fn begin(&mut self, revision: Revision, page: usize) {
        self.target = Some((revision, page));
        self.acknowledged = false;
        self.last_position = None;
        self.force_page_sync = false;
    }

    fn supersede(&mut self, revision: Revision, page: usize) -> bool {
        if self.target.is_none_or(|target| target == (revision, page)) {
            return false;
        }
        self.cancel();
        // The old command may already have changed the renderer. Returning to
        // the last host page still requires a new command and a fresh paint.
        self.force_page_sync = true;
        true
    }

    fn needs_page(&self, page: usize, requested_page: usize) -> bool {
        self.target.is_none() && (self.force_page_sync || page != requested_page)
    }

    fn position(
        &mut self,
        revision: Revision,
        page: usize,
        requested_page: usize,
        awaiting_location: bool,
    ) -> PositionAck {
        let position = (revision, page);
        if (!awaiting_location && page != requested_page)
            || self.target.is_some_and(|target| target != position)
        {
            return PositionAck::Stale;
        }
        if self.last_position == Some(position) {
            return PositionAck::Duplicate;
        }
        self.last_position = Some(position);
        self.acknowledged = true;
        PositionAck::Fresh
    }

    fn awaiting_position(&self) -> bool {
        self.target.is_some() && !self.acknowledged
    }

    fn finish_paint(&mut self, generation: u64, barrier: Option<u64>) -> bool {
        if self.awaiting_position() || !barrier.is_some_and(|barrier| generation > barrier) {
            return false;
        }
        self.target = None;
        self.acknowledged = false;
        true
    }

    fn cancel(&mut self) {
        *self = Self::default();
    }
}

impl Pane {
    fn paint_rect(&self, geometry: ViewportGeometry, available: Rect, slot: usize) -> Result<Rect> {
        let visible =
            if self.texture.is_some() && self.visible_rect[2] > 0 && self.visible_rect[3] > 0 {
                [self.visible_rect[2], self.visible_rect[3]]
            } else {
                geometry.physical
            };
        Ok(geometry.paint_rect(available, slot, visible)?)
    }

    fn warm_state(&self) -> WarmPaneState {
        WarmPaneState {
            chapter: self.chapter,
            loaded: self.loaded,
            ready: self.ready,
            idle: self.navigation_idle(),
            has_frame: self.surface.frame().is_some(),
        }
    }

    fn navigation_idle(&self) -> bool {
        self.page_flight.target.is_none()
            && !self.page_flight.force_page_sync
            && !self.awaiting_location
            && self.waiting_paint.is_none()
    }

    fn cancel_navigation(&mut self) {
        self.page_flight.cancel();
        self.location_flight.cancel();
        self.fragment_target = None;
        self.waiting_paint = None;
        self.awaiting_location = false;
    }

    fn set_requested_page(&mut self, page: usize) {
        if self.page_flight.supersede(self.revision, page) {
            self.waiting_paint = None;
            self.awaiting_location = false;
        }
        self.requested_page = page;
    }

    fn configure_document(&mut self) -> Result<()> {
        let fragment = self.fragment_target.take();
        self.cancel_navigation();
        self.fragment_target = fragment;
        self.ready = false;
        // Each DOM layout starts at zero, even when the requested page hasn't
        // changed. Never treat a previous revision's page as already painted.
        self.page = 0;
        if self.loaded {
            self.surface.command(&BookCommand::Configure {
                revision: self.revision,
                chapter: self.chapter as u32,
                nodes: if self.source_bound {
                    Vec::new()
                } else {
                    document_bindings(&self.source)
                },
                options: Box::new(self.options.clone()),
            })?;
            self.source_bound = true;
        }
        Ok(())
    }

    fn resize(&mut self, size: [u32; 2], scale: f32) -> Result<bool> {
        if self.size == size && (self.scale - scale).abs() <= f32::EPSILON {
            return Ok(false);
        }
        self.surface.resize(size, scale)?;
        self.size = size;
        self.scale = scale;
        Ok(true)
    }

    fn request_page(&mut self) -> Result<()> {
        if self.ready {
            // A queued numeric target can outlive repagination. Use this
            // document's confirmed range, never a prior/native page count.
            self.set_requested_page(confirmed_page(self.requested_page, self.starts.len()));
        }
        if !self.ready
            || self.awaiting_location
            || self.waiting_paint.is_some()
            || !self.page_flight.needs_page(self.page, self.requested_page)
        {
            return Ok(());
        }
        self.surface.command(&BookCommand::Page {
            revision: self.revision,
            index: self.requested_page as u32,
        })?;
        self.location_flight.cancel();
        self.page_flight.begin(self.revision, self.requested_page);
        // A natural paint can arrive before Position. Keep the command in
        // flight until its matching acknowledgement AND the post-ack paint.
        self.waiting_paint = Some(self.surface.frame_sequence());
        crate::latency::event("cef_page_sent", self.requested_page as u64);
        Ok(())
    }

    fn locate(&mut self, location: Locator) -> Result<()> {
        self.cancel_navigation();
        let request = self.location_flight.begin(location, false);
        self.send_location(request)
    }

    fn dispatch_follow(&mut self) -> Result<()> {
        if self.displayed
            && self.ready
            && self.navigation_idle()
            && let Some(request) = self.location_flight.next_follow()
        {
            self.send_location(request)?;
        }
        Ok(())
    }

    fn send_location(&mut self, request: LocationRequest) -> Result<()> {
        self.page_flight.cancel();
        self.waiting_paint = None;
        self.awaiting_location = true;
        self.surface.command(&BookCommand::Locate {
            revision: self.revision,
            location: to_source(request.location),
            request_id: request.id,
            fallback_page: confirmed_page(
                if request.follow {
                    self.page
                } else {
                    self.requested_page
                },
                self.starts.len(),
            ) as u32,
            page_step: self.location_page_step,
        })?;
        Ok(())
    }

    fn fragment(&mut self, fragment: String) -> Result<()> {
        self.cancel_navigation();
        self.surface.command(&BookCommand::Fragment {
            revision: self.revision,
            fragment: fragment.clone(),
        })?;
        self.awaiting_location = true;
        self.fragment_target = Some(fragment);
        Ok(())
    }
}

fn confirmed_page(requested: usize, pages: usize) -> usize {
    requested.min(pages.saturating_sub(1))
}

fn auxiliary_regions(ui: &mut Ui) -> (Rect, egui::Response, Ui) {
    // Reserve the window content once. A horizontal row otherwise contributes
    // its own minimum height to Window/Resize, which expands on every pass if
    // that row is even slightly taller than the reserved footer.
    let available = ui.available_size_before_wrap().max(vec2(1., 1.));
    let (bounds, _) = ui.allocate_exact_size(available, Sense::hover());
    let text_height = ui
        .text_style_height(&egui::TextStyle::Button)
        .max(ui.text_style_height(&egui::TextStyle::Body));
    let footer_height = ui
        .spacing()
        .interact_size
        .y
        .max(text_height + 2. * ui.spacing().button_padding.y)
        .min(bounds.height());
    let footer_rect = Rect::from_min_max(
        pos2(bounds.left(), bounds.bottom() - footer_height),
        bounds.max,
    );
    let rect = Rect::from_min_max(
        bounds.min,
        pos2(
            bounds.right(),
            (footer_rect.top() - ui.spacing().item_spacing.y).max(bounds.top() + 1.),
        ),
    );
    let response = ui.interact(
        rect,
        ui.scope_id().with("auxiliary-book-page"),
        Sense::click_and_drag(),
    );
    let mut footer = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("auxiliary-book-footer")
            .max_rect(footer_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    footer.set_clip_rect(ui.clip_rect().intersect(footer_rect));
    (rect, response, footer)
}

impl CefReader {
    pub(super) fn new(render: eframe::egui_wgpu::RenderState) -> Self {
        let args: Vec<_> = std::env::args().collect();
        let counter_policy = CounterPolicy::choose(
            std::thread::available_parallelism()
                .ok()
                .map(|cpus| cpus.get()),
            std::env::var("VOBR_DIAGNOSTIC_COUNTERS").ok().as_deref(),
            args.iter().any(|arg| arg == "--data-dir"),
            args.iter().any(|arg| arg == "--perf-output"),
        );
        Self {
            render,
            runtime: None,
            origin: None,
            book_key: String::new(),
            layout_key: String::new(),
            revision: 0,
            display_scale: 1.,
            panes: [None, None],
            next_pane: None,
            prewarm_failed: None,
            retiring: Vec::new(),
            expected_panes: 1,
            auxiliary: None,
            counters: Vec::new(),
            counter_cursor: 0,
            counter_policy,
            counted: Vec::new(),
            count_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cache_path: None,
            render_failed: false,
            count_plan: None,
            count_plan_started: false,
            count_plan_finished: true,
            count_pending: std::collections::VecDeque::new(),
            counter_url: String::new(),
            font_css: String::new(),
            turn_pending: false,
            follow_generation: 0,
            next_hit_id: 0,
            pending_hit: None,
            context_target: None,
            suppress_click_until: Instant::now(),
        }
    }
    pub(super) fn cancel_speech_hit(&mut self) {
        self.pending_hit
            .take_if(|hit| hit.action == HitAction::Speak);
    }
    pub(super) fn follow_pending(&self, chapter: usize) -> bool {
        self.panes[0]
            .as_ref()
            .filter(|pane| pane.chapter == chapter)
            .is_some_and(|pane| pane.location_flight.stopped_target().is_some())
    }
    pub(super) fn confirmed_location(&self, chapter: usize, page: usize) -> Option<Locator> {
        let pane = self.panes[0].as_ref()?;
        if !pane.ready
            || pane.chapter != chapter
            || pane.page != page
            || !pane.displayed
            || pane.location_flight.unresolved_restore.is_some()
        {
            return None;
        }
        pane.location_flight
            .saveable(pane.awaiting_location, pane.waiting_paint.is_some())
            .or_else(|| {
                pane.navigation_idle()
                    .then(|| pane.starts.get(page).copied().flatten())
                    .flatten()
            })
    }
    pub(super) fn turn_ready(&self) -> bool {
        !self.turn_pending && self.panes_ready()
    }
    fn panes_ready(&self) -> bool {
        self.panes.iter().flatten().count() == self.expected_panes
            && self
                .panes
                .iter()
                .flatten()
                .all(|p| p.ready && p.navigation_idle() && p.displayed)
    }
    pub(super) fn mark_turn(&mut self) {
        self.turn_pending = true;
    }
    pub(super) fn measurement_marker(&self) -> Option<[u8; 3]> {
        let pane = self.panes[0].as_ref()?;
        if !pane.options.measurement_marker || !pane.ready {
            return None;
        }
        Some([
            16 + ((pane.requested_page & 7) * 32) as u8,
            16 + (((pane.requested_page >> 3) & 7) * 32) as u8,
            128 + ((pane.revision.0 & 3) * 32) as u8,
        ])
    }
    pub(super) fn speech_snapshot(&self) -> Vec<crate::speech_smoke::PaneSample> {
        self.panes
            .iter()
            .flatten()
            .filter_map(|pane| {
                let rect = pane.last_rect?;
                let marker_unit = pane.scale.recip().max(1.);
                Some(crate::speech_smoke::PaneSample {
                    chapter: pane.chapter,
                    page: pane.page,
                    requested_page: pane.requested_page,
                    revision: pane.revision.0,
                    size: pane.size,
                    settled: pane.ready && pane.navigation_idle() && pane.displayed,
                    marker_xy: [
                        rect.right() - 4. * marker_unit,
                        rect.bottom() - 36. * marker_unit,
                    ],
                    marker: [
                        16 + ((pane.page & 7) * 32) as u8,
                        16 + (((pane.page >> 3) & 7) * 32) as u8,
                        128 + ((pane.revision.0 & 3) * 32) as u8,
                    ],
                })
            })
            .collect()
    }
    pub(super) fn speech_has_error(&self) -> bool {
        self.render_failed
    }
    fn release_pane(&mut self, pane: Option<Pane>) {
        if let Some(mut pane) = pane {
            if let Some(texture) = pane.texture.take() {
                self.render.renderer.write().free_texture(&texture);
            }
            let _ = pane.surface.close();
            self.retiring.push(pane.surface);
        }
    }
    fn retire_counter(&mut self) {
        for mut counter in self.counters.drain(..) {
            let _ = counter.surface.close();
            self.retiring.push(counter.surface);
        }
        self.counter_cursor = 0;
    }
    fn poll_retiring(&mut self) {
        for index in (0..self.retiring.len()).rev() {
            let surface = &mut self.retiring[index];
            let _ = surface.poll();
            while surface.event().is_some() {}
            if surface.is_closed() {
                // Drop no longer has to wait for Chromium on the UI thread.
                self.retiring.swap_remove(index);
            }
        }
    }
    fn reset(&mut self) {
        self.count_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let panes = std::mem::take(&mut self.panes);
        for pane in panes {
            self.release_pane(pane);
        }
        let next_pane = self.next_pane.take();
        self.release_pane(next_pane);
        self.prewarm_failed = None;
        let auxiliary = self.auxiliary.take();
        self.release_pane(auxiliary);
        self.retire_counter();
        self.count_plan = None;
        self.count_plan_started = false;
        self.count_plan_finished = true;
        self.count_pending.clear();
        if let Some(origin) = self.origin.take() {
            let _ = origin.unregister_global();
        }
        self.layout_key.clear();
        self.render_failed = false;
        self.book_key.clear();
        self.turn_pending = false;
        self.expected_panes = 1;
    }
    pub(super) fn close_book(&mut self) {
        self.reset();
    }
    pub(super) fn close_auxiliary(&mut self) {
        let pane = self.auxiliary.take();
        self.release_pane(pane);
    }
    pub(super) fn clear_selection(&mut self) {
        self.pending_hit = None;
        self.context_target = None;
        self.suppress_click_until = Instant::now() + Duration::from_millis(150);
        for pane in self
            .panes
            .iter_mut()
            .flatten()
            .chain(self.auxiliary.iter_mut())
            .filter(|pane| pane.ready)
        {
            if let Err(error) = pane.surface.command(&BookCommand::ClearSelection {
                revision: pane.revision,
            }) {
                tracing::warn!(%error, "Could not clear book selection");
            }
        }
    }
    fn bind_book(&mut self, app: &ReaderApp) -> Result<()> {
        let key = format!("{}:{}", app.book.id, app.book.content_identity());
        if self.book_key == key {
            return Ok(());
        }
        self.reset();
        let _load = crate::latency::span("chromium_book_bind", app.open_generation);
        let runtime = crate::bootstrap::runtime(app.store.data_dir())?;
        let mut origin = BookOrigin::new(app.book.clone())?;
        if let Some(types) = app
            .book
            .epub
            .as_ref()
            .and_then(|source| source.media_types())
        {
            origin.set_mime_types(types.clone())?;
        }
        let counter_path = format!("__vobr_{}/count.xhtml", origin.token());
        origin.add_control_document(counter_path.clone(),b"<?xml version='1.0'?><html xmlns='http://www.w3.org/1999/xhtml'><head><title>Pagination</title></head><body style='margin:0'/></html>".to_vec())?;
        self.font_css.clear();
        for (file, family, data, format) in [
            (
                "serif.otf",
                "Noto Serif CJK JP",
                crate::fonts::SERIF,
                "opentype",
            ),
            (
                "sans.otf",
                "Noto Sans CJK JP",
                crate::fonts::SANS,
                "opentype",
            ),
            ("mono.ttf", "JetBrains Mono", crate::fonts::MONO, "truetype"),
            ("math.otf", "STIX Two Math", crate::fonts::MATH, "opentype"),
        ] {
            let path = format!("__vobr_{}/{}", origin.token(), file);
            origin.add_static_resource(path.clone(), data)?;
            let url = serde_json::to_string(&origin.url(&path)?)?;
            self.font_css.push_str(&format!("@font-face{{font-family:'{family}';src:url({url}) format('{format}');font-display:block;}}"));
        }
        self.counter_url = origin.url(&counter_path)?;
        origin.register_global()?;
        self.runtime = Some(runtime);
        self.origin = Some(origin);
        self.book_key = key;
        Ok(())
    }
    fn make_pane(
        &self,
        app: &ReaderApp,
        chapter: usize,
        viewport: ViewportGeometry,
        scale: f32,
        p: Palette,
    ) -> Result<Pane> {
        self.make_document_pane(app, &app.book.chapters[chapter], viewport, scale, p)
    }
    fn make_document_pane(
        &self,
        app: &ReaderApp,
        chapter: &reader_core::Chapter,
        viewport: ViewportGeometry,
        scale: f32,
        p: Palette,
    ) -> Result<Pane> {
        let _create = crate::latency::span("chromium_pane_create", chapter.id as u64);
        let size = viewport.physical;
        let url = self
            .origin
            .as_ref()
            .context("Book origin unavailable")?
            .url(&chapter.href)?;
        let mut surface = GpuBookSurface::new(
            self.runtime.as_ref().context("Book runtime unavailable")?,
            self.render.device.clone(),
            self.render.queue.clone(),
            SurfaceOptions {
                initial_url: url.clone(),
                physical_size: size,
                scale_factor: scale,
                background: [p.paper.r(), p.paper.g(), p.paper.b()],
                profile: None,
            },
        )?;
        let ctx = app.worker_context.clone();
        surface.set_repaint_wake(Some(Arc::new(move || ctx.request_repaint())));
        Ok(Pane {
            surface,
            texture: None,
            chapter: chapter.id as usize,
            url,
            revision: Revision(self.revision),
            options: options(chapter, &app.settings, p, &self.font_css),
            size,
            scale,
            visible_rect: [0; 4],
            texture_uv: Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
            ready: false,
            writing_mode: None,
            page: 0,
            requested_page: 0,
            starts: Arc::default(),
            source: chapter.source_nodes.clone(),
            source_bound: false,
            starts_dirty: true,
            waiting_paint: None,
            frame_pending: DeferredFrame::default(),
            page_flight: PageFlight::default(),
            location_flight: LocationFlight::default(),
            location_page_step: 1,
            displayed: false,
            awaiting_location: false,
            fragment_target: None,
            loaded: false,
            settings_revision: self.revision,
            turns: Default::default(),
            wheel: 0.,
            annotations: Vec::new(),
            highlight: None,
            captured_buttons: 0,
            cursor: egui::CursorIcon::Default,
            auxiliary_location: None,
            last_rect: None,
        })
    }
    fn reuse_or_make_pane(
        &mut self,
        app: &ReaderApp,
        previous: Option<Pane>,
        chapter: usize,
        viewport: ViewportGeometry,
        scale: f32,
        p: Palette,
    ) -> Result<Pane> {
        if let Some(mut pane) = previous {
            // An active document already owns a live Chromium browser. Keep
            // that browser/GPU bridge across chapter boundaries instead of
            // waiting for its shutdown and starting another renderer.
            if pane.loaded && !pane.surface.is_closed() {
                let _retarget = crate::latency::span("chromium_chapter_retarget", chapter as u64);
                let url = self
                    .origin
                    .as_ref()
                    .context("Book origin unavailable")?
                    .url(&app.book.chapters[chapter].href)?;
                if let Err(error) = pane.surface.navigate(&url) {
                    self.release_pane(Some(pane));
                    return Err(error.into());
                }
                pane.cancel_navigation();
                pane.revision = next_document_revision(pane.revision, self.revision);
                pane.chapter = chapter;
                pane.url = url;
                pane.options = options(
                    &app.book.chapters[chapter],
                    &app.settings,
                    p,
                    &self.font_css,
                );
                pane.settings_revision = self.revision;
                pane.ready = false;
                pane.writing_mode = None;
                pane.loaded = false;
                pane.displayed = false;
                pane.frame_pending = DeferredFrame::default();
                pane.page = 0;
                pane.requested_page = 0;
                pane.starts = Arc::default();
                pane.source = app.book.chapters[chapter].source_nodes.clone();
                pane.source_bound = false;
                pane.starts_dirty = true;
                pane.annotations.clear();
                pane.highlight = None;
                pane.captured_buttons = 0;
                pane.cursor = egui::CursorIcon::Default;
                pane.auxiliary_location = None;
                pane.last_rect = None;
                pane.location_page_step = 1;
                pane.turns.clear();
                pane.wheel = 0.;
                return Ok(pane);
            }
            // A jump can supersede a browser before its initial creation has
            // completed. Retire it without blocking the native frame loop.
            self.release_pane(Some(pane));
        }
        self.make_pane(app, chapter, viewport, scale, p)
    }
    fn prewarm_next(&mut self, app: &ReaderApp, viewport: egui::Vec2, scale: f32, p: Palette) {
        let next = app.chapter + app.spread_plan.consumed();
        let target = (next < app.book.chapters.len()
            && app.book.chapters[next].loaded
            && self.prewarm_failed != Some((next, self.revision)))
        .then_some(next);
        let action = prewarm_action(self.next_pane.as_ref().map(Pane::warm_state), target);
        if matches!(action, PrewarmAction::Retain | PrewarmAction::PollPending) {
            if let Some(mut pane) = self.next_pane.take() {
                // A quick reversal may change the desired next chapter before
                // CEF creates this browser. Finish that creation instead of
                // repeatedly closing and spawning a cold renderer.
                let result = Self::poll_pane(&self.render, &mut pane, &mut Vec::new(), false);
                if let Err(error) = result {
                    self.prewarm_failed = Some((pane.chapter, self.revision));
                    self.release_pane(Some(pane));
                    tracing::debug!(%error, "Could not retain the prepared book document");
                    return;
                }
                if pane.surface.is_closed() {
                    self.release_pane(Some(pane));
                    return;
                }
                if action == PrewarmAction::Retain || !pane.loaded {
                    if pane.ready
                        && let Err(error) = pane.request_page()
                    {
                        self.prewarm_failed = Some((pane.chapter, self.revision));
                        self.release_pane(Some(pane));
                        tracing::debug!(%error, "Could not retain the prepared book page");
                        return;
                    }
                    self.next_pane = Some(pane);
                    return;
                }
                self.next_pane = Some(pane);
            }
            if action == PrewarmAction::Retain {
                return;
            }
        }
        let Some(next) = target else {
            return;
        };
        let plan = crate::reading_surface::chapter_spread(&app.book, next, viewport, &app.settings);
        let Ok(geometry) = ViewportGeometry::new(viewport, plan.columns, plan.gap, scale) else {
            return;
        };
        let previous = self.next_pane.take();
        let mut pane = match previous {
            Some(pane) if pane.chapter == next => pane,
            previous => match self.reuse_or_make_pane(app, previous, next, geometry, scale, p) {
                Ok(pane) => pane,
                Err(error) => {
                    self.prewarm_failed = Some((next, self.revision));
                    tracing::debug!(%error, "Could not prepare the next book document");
                    return;
                }
            },
        };
        let result = (|| -> Result<()> {
            let alignment = if matches!(pane.options.flow, Flow::Fixed) && plan.columns == 2 {
                if plan.first_slot == 0 { 1 } else { -1 }
            } else {
                0
            };
            let reconfigure = pane.settings_revision != self.revision
                || pane.options.fixed_horizontal_align != alignment;
            if reconfigure {
                pane.settings_revision = self.revision;
                pane.options = options(&app.book.chapters[next], &app.settings, p, &self.font_css);
                pane.options.fixed_horizontal_align = alignment;
                if alignment != 0 {
                    pane.options.margins[if plan.first_slot == 0 { 1 } else { 3 }] = 0.;
                }
            }
            if pane.resize(geometry.physical, scale)? || reconfigure {
                pane.revision = next_document_revision(pane.revision, self.revision);
                pane.configure_document()?;
            }
            pane.set_requested_page(0);
            Self::poll_pane(&self.render, &mut pane, &mut Vec::new(), false)?;
            if pane.ready {
                if pane.starts_dirty || self.counted[next].is_none() {
                    self.counted[next] = Some(pane.starts.to_vec());
                    pane.starts_dirty = false;
                }
                pane.request_page()?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.next_pane = Some(pane),
            Err(error) => {
                self.prewarm_failed = Some((next, self.revision));
                self.release_pane(Some(pane));
                tracing::debug!(%error, "Could not prepare the next book document");
            }
        }
    }
    fn poll_pane(
        render: &eframe::egui_wgpu::RenderState,
        pane: &mut Pane,
        events: &mut Vec<NavigatorEvent>,
        visible: bool,
    ) -> Result<()> {
        let changed = pane.surface.poll()?;
        while let Some(event) = pane.surface.event() {
            match event {
                SurfaceEvent::DocumentLoaded { url }
                    if url.split('#').next() == Some(pane.url.as_str()) =>
                {
                    crate::latency::event("cef_document_loaded", pane.chapter as u64);
                    pane.surface.install_navigator()?;
                    pane.source_bound = false;
                    pane.loaded = true;
                    pane.configure_document()?;
                }
                SurfaceEvent::Navigator(event) => {
                    if !navigator_event_is_current(&event, pane.revision, pane.chapter) {
                        continue;
                    }
                    match &event {
                        NavigatorEvent::Pagination {
                            page_starts,
                            writing_mode,
                            ..
                        } => {
                            pane.annotations.clear();
                            pane.highlight = None;
                            anyhow::ensure!(
                                !page_starts.is_empty(),
                                "Missing Chromium page starts"
                            );
                            pane.starts = page_starts.iter().map(|p| p.map(from_source)).collect();
                            pane.starts_dirty = true;
                            pane.ready = true;
                            pane.writing_mode = Some(if writing_mode.starts_with("vertical") {
                                reader_core::WritingMode::VerticalRl
                            } else {
                                reader_core::WritingMode::Horizontal
                            });
                        }
                        NavigatorEvent::Position { page, .. } => {
                            let page = *page as usize;
                            if !pane.ready {
                                continue;
                            }
                            // Initial/Page responses do not acknowledge a
                            // newer source request just because its revision matches.
                            if pane.location_flight.current.is_some() {
                                continue;
                            }
                            match pane.page_flight.position(
                                pane.revision,
                                page,
                                pane.requested_page,
                                pane.awaiting_location,
                            ) {
                                PositionAck::Stale => continue,
                                PositionAck::Duplicate => {}
                                PositionAck::Fresh => {
                                    crate::latency::event("cef_page_position", page as u64);
                                    pane.waiting_paint = Some(pane.surface.request_repaint()?);
                                    crate::latency::event("cef_page_freshpaint_armed", page as u64);
                                }
                            }
                            pane.page = page;
                            if pane.awaiting_location {
                                pane.fragment_target = None;
                            }
                        }
                        NavigatorEvent::Located {
                            request_id,
                            location,
                            page,
                            found,
                            start,
                            ..
                        } => {
                            if !pane.ready {
                                continue;
                            }
                            let Some(request) = pane
                                .location_flight
                                .complete(*request_id, from_source(*location))
                            else {
                                continue;
                            };
                            let old_page = pane.page;
                            pane.page = confirmed_page(*page as usize, pane.starts.len());
                            tracing::info!(target: "vobr_perf", phase="cef_location_confirmed",
                                chapter=pane.chapter, revision=pane.revision.0, page=pane.page,
                                node=location.node, offset=location.offset, found=*found);
                            if !*found {
                                // A fallback page is viewable, but cannot replace a
                                // legacy position on disk without a successful seek.
                                pane.location_flight.completed = start.map(from_source);
                                if !request.follow {
                                    pane.location_flight.unresolved_restore =
                                        Some(request.location);
                                }
                                crate::latency::event("cef_location_fallback", *request_id);
                            }
                            pane.requested_page = pane.page;
                            pane.awaiting_location = false;
                            // CSS highlights paint themselves. On macOS, forcing
                            // a CEF repaint also signals a resize; doing that for
                            // every word repeatedly invalidates the whole view.
                            if !request.follow || !pane.displayed || old_page != pane.page {
                                pane.waiting_paint = Some(pane.surface.request_repaint()?);
                            }
                        }
                        NavigatorEvent::Invalidated { reason, .. } => {
                            tracing::info!(target: "vobr_perf", phase="cef_layout_invalidated",
                                chapter=pane.chapter, revision=pane.revision.0, %reason);
                            // An earlier reply in this same drain must not move
                            // the native cursor after this revision is retired.
                            events.retain(|event| {
                                !matches!(
                                    event,
                                    NavigatorEvent::Pagination { .. }
                                        | NavigatorEvent::Position { .. }
                                        | NavigatorEvent::Located { .. }
                                )
                            });
                            pane.revision.0 += 1;
                            pane.configure_document()?;
                        }
                        NavigatorEvent::Error { message, .. } => {
                            pane.cancel_navigation();
                            anyhow::bail!("{message}");
                        }
                        _ => {}
                    }
                    if visible {
                        events.push(event);
                    }
                }
                SurfaceEvent::Cursor(shape) => {
                    use reader_renderer_cef::welding::CursorShape;
                    pane.cursor = match shape {
                        CursorShape::Pointer => egui::CursorIcon::PointingHand,
                        CursorShape::Text => egui::CursorIcon::Text,
                        CursorShape::Wait => egui::CursorIcon::Wait,
                        CursorShape::Crosshair => egui::CursorIcon::Crosshair,
                        CursorShape::Move | CursorShape::ResizeAll => egui::CursorIcon::Move,
                        CursorShape::NotAllowed => egui::CursorIcon::NotAllowed,
                        CursorShape::Help => egui::CursorIcon::Help,
                        CursorShape::Progress => egui::CursorIcon::Progress,
                        CursorShape::ResizeNs => egui::CursorIcon::ResizeVertical,
                        CursorShape::ResizeEw => egui::CursorIcon::ResizeHorizontal,
                        CursorShape::ResizeNeSw => egui::CursorIcon::ResizeNeSw,
                        CursorShape::ResizeNwSe => egui::CursorIcon::ResizeNwSe,
                        CursorShape::Grab => egui::CursorIcon::Grab,
                        CursorShape::Grabbing => egui::CursorIcon::Grabbing,
                        CursorShape::ZoomIn => egui::CursorIcon::ZoomIn,
                        CursorShape::ZoomOut => egui::CursorIcon::ZoomOut,
                        _ => egui::CursorIcon::Default,
                    };
                }
                SurfaceEvent::Error(error) => anyhow::bail!("{error}"),
                _ => {}
            }
        }
        if changed
            && pane
                .page_flight
                .finish_paint(pane.surface.frame_sequence(), pane.waiting_paint)
        {
            pane.waiting_paint = None;
        }
        let presentable = pane.ready && pane.navigation_idle() && pane.page == pane.requested_page;
        if pane
            .frame_pending
            .publish(changed || (visible && pane.texture.is_none()), presentable)
            && let Some(frame) = pane.surface.frame()
        {
            pane.visible_rect = frame.visible_rect;
            pane.texture_uv = crop_uv(
                [frame.size.width, frame.size.height],
                frame.visible_rect.map(|value| value as i32),
            )?;
            tracing::info!(target: "vobr_perf", phase="cef_frame_geometry", chapter=pane.chapter,
                coded_width=frame.size.width,coded_height=frame.size.height,
                visible_x=frame.visible_rect[0],visible_y=frame.visible_rect[1],
                visible_width=frame.visible_rect[2],visible_height=frame.visible_rect[3],
                requested_width=pane.size[0],requested_height=pane.size[1],scale=pane.scale);
            let mut renderer = render.renderer.write();
            if let Some(id) = pane.texture {
                renderer.update_egui_texture_from_wgpu_texture(
                    &render.device,
                    &frame.view,
                    eframe::wgpu::FilterMode::Linear,
                    id,
                );
            } else if visible {
                pane.texture = Some(renderer.register_native_texture(
                    &render.device,
                    &frame.view,
                    eframe::wgpu::FilterMode::Linear,
                ));
            }
        }
        Ok(())
    }
    fn configure(&mut self, app: &ReaderApp, extent: egui::Vec2, scale: f32, p: Palette) {
        self.display_scale = scale;
        let key = format!(
            "chromium-layout-9:{}:{}:{:?}:{}:{}:{}:{:?}",
            reader_core::default_reader_css_revision(),
            self.book_key,
            extent,
            scale,
            app.settings.horizontal_margin(),
            app.settings.vertical_margin(),
            (
                app.settings.reading_mode,
                app.settings.spread,
                app.settings.text_spread,
                app.settings.page_gap,
                app.settings.font_family.as_str(),
                app.settings.font_size,
                app.settings.letter_spacing,
                app.settings.line_spacing,
                app.settings.ruby_scale,
                app.settings.show_ruby,
                app.settings.adapt_monochrome_images,
                (
                    [p.paper.r(), p.paper.g(), p.paper.b()],
                    [p.ink.r(), p.ink.g(), p.ink.b()],
                    [p.accent.r(), p.accent.g(), p.accent.b()]
                )
            )
        );
        if key == self.layout_key {
            return;
        }
        self.revision += 1;
        self.count_epoch
            .store(self.revision, std::sync::atomic::Ordering::Relaxed);
        self.layout_key = key;
        self.retire_counter();
        self.count_plan = None;
        self.count_plan_started = false;
        self.count_plan_finished = false;
        self.count_pending.clear();
        self.counted = vec![None; app.book.chapters.len()];
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.layout_key.hash(&mut hash);
        let path = app
            .store
            .data_dir()
            .join("pagination-chromium-v1")
            .join(format!("{:016x}.json", hash.finish()));
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(index) = serde_json::from_slice::<crate::pagination::PageIndex>(&bytes)
            && index.starts.len() == self.counted.len()
            && index.restore_geometry(&app.book).is_ok()
        {
            self.counted = index.starts.into_iter().map(Some).collect();
        }
        for (chapter, counted) in app.book.chapters.iter().zip(&mut self.counted) {
            if counted.is_none() {
                *counted = crate::pagination::known_chromium_page_starts(chapter);
            }
        }
        self.cache_path = Some(path);
        self.count_plan_finished = self.counted.iter().all(Option::is_some);
    }

    // Called only after the first visible pane has settled. Expensive native
    // source parsing must not compete with that pane's initial document load.
    fn start_count_plan(&mut self, app: &ReaderApp, extent: egui::Vec2, p: Palette) {
        if self.count_plan_started || self.count_plan_finished {
            return;
        }
        self.count_plan_started = true;
        let mut metadata = app.book.clone();
        let settings = app.settings.clone();
        let origin = self.origin.as_ref().unwrap().clone();
        let existing: Vec<_> = self.counted.iter().map(Option::is_some).collect();
        let font_css = self.font_css.clone();
        let epoch = self.count_epoch.clone();
        let generation = self.revision;
        let scale = self.display_scale;
        let ctx = app.worker_context.clone();
        // Only the worker can wait for capacity. Dropping the receiver on a
        // book/layout change immediately releases an obsolete blocked sender.
        let (tx, rx) = mpsc::sync_channel(4);
        self.count_plan = Some(rx);
        std::thread::spawn(move || {
            let result = discover_count_items(
                &existing,
                &epoch,
                generation,
                |chapter| {
                    let _parse = crate::latency::span("chromium_count_source", chapter as u64);
                    let loaded = metadata.load_chapter(chapter)?;
                    // Keep one working metadata book instead of deep-cloning
                    // every chapter's strings/atoms for every item in a book.
                    let stub = std::mem::replace(&mut metadata.chapters[chapter], loaded);
                    let plan = crate::reading_surface::chapter_spread(
                        &metadata, chapter, extent, &settings,
                    );
                    let size =
                        ViewportGeometry::new(extent, plan.columns, plan.gap, scale)?.extent();
                    let source = &metadata.chapters[chapter];
                    let mut layout_options = options(source, &settings, p, &font_css);
                    layout_options.adapt_monochrome_images = false;
                    layout_options.measurement_marker = false;
                    let known_starts = crate::pagination::known_chromium_page_starts(source);
                    let item = CountItem {
                        chapter,
                        nodes: if known_starts.is_some() {
                            Vec::new()
                        } else {
                            document_bindings(&source.source_nodes)
                        },
                        url: origin.url(&source.href)?,
                        width: size.x,
                        height: size.y,
                        options: layout_options,
                        known_starts,
                    };
                    metadata.chapters[chapter] = stub;
                    Ok(item)
                },
                |message| {
                    tx.send(Ok(message))
                        .map_err(|_| anyhow::anyhow!("Page calculation receiver closed"))?;
                    ctx.request_repaint();
                    Ok(())
                },
            );
            if let Err(error) = result {
                let _ = tx.send(Err(error.to_string()));
            }
            ctx.request_repaint();
        });
    }
    fn count(
        &mut self,
        app: &ReaderApp,
        rect: Rect,
        p: Palette,
    ) -> Result<Option<crate::pagination::PageIndex>> {
        self.start_count_plan(app, rect.size(), p);
        // Bound UI work per frame even when discovery finishes a long image
        // book faster than the native shell can repaint its progress.
        for _ in 0..8 {
            if self.count_pending.len()
                >= self.counter_policy.capacity * self.counter_policy.surfaces
            {
                break;
            }
            let message = match self.count_plan.as_ref().map(Receiver::try_recv) {
                Some(Ok(message)) => message.map_err(anyhow::Error::msg)?,
                Some(Err(mpsc::TryRecvError::Disconnected)) => {
                    anyhow::bail!("Page calculation stopped before discovery completed");
                }
                _ => break,
            };
            match message {
                CountPlanMessage::Finished => {
                    self.count_plan_finished = true;
                    self.count_plan = None;
                    break;
                }
                CountPlanMessage::Item(mut item) => {
                    if self.counted[item.chapter].is_some() {
                        continue;
                    }
                    // Publish exact image-page classification immediately,
                    // without waiting for every other chapter to be parsed.
                    if let Some(starts) = item.known_starts.take() {
                        self.counted[item.chapter] = Some(starts);
                    } else {
                        self.count_pending.push_back(*item);
                    }
                }
            }
        }
        let admission_allowed = !self.turn_pending && self.panes_ready();
        let policy = self.counter_policy;
        let counted = &self.counted;
        self.count_pending
            .retain(|item| counted[item.chapter].is_none());
        let in_flight = self
            .counters
            .iter()
            .map(|counter| counter.in_flight.len())
            .sum();
        let needed = policy.needed(self.count_pending.len(), in_flight);
        // Start the first worker normally, then wait until it has admitted DOM
        // work before adding another browser to the native startup path.
        let can_create = self.counters.is_empty()
            || self
                .counters
                .first()
                .is_some_and(|first| policy.can_start_second(first.ready, first.in_flight.len()));
        if admission_allowed && self.counters.len() < needed && can_create {
            let mut surface = GpuBookSurface::new(
                self.runtime.as_ref().unwrap(),
                self.render.device.clone(),
                self.render.queue.clone(),
                SurfaceOptions {
                    initial_url: self.counter_url.clone(),
                    physical_size: [2, 2],
                    // Counter iframes must inherit the visible pane's density
                    // for resolution media queries and responsive image sources.
                    scale_factor: self.display_scale,
                    background: [250, 248, 242],
                    profile: None,
                },
            )?;
            let ctx = app.worker_context.clone();
            surface.set_repaint_wake(Some(Arc::new(move || ctx.request_repaint())));
            let slot = self.counters.len();
            self.counters.push(Counter {
                surface,
                started: false,
                ready: false,
                enqueuing: false,
                polling: false,
                next_poll: Instant::now(),
                in_flight: Default::default(),
            });
            tracing::info!(target:"vobr_perf",phase="chromium_counter_created",slot,
                pool_limit=policy.surfaces,capacity=policy.capacity);
        }
        for counter in &mut self.counters {
            counter.surface.poll()?;
            while let Some(event) = counter.surface.event() {
                match event {
                    SurfaceEvent::DocumentLoaded { .. } if !counter.started => {
                        counter.surface.install_navigator()?;
                        let script = format!(
                            "({})([],{})",
                            include_str!("cef_counter.js"),
                            policy.capacity
                        );
                        counter.surface.request_script_result(7000, &script)?;
                        counter.started = true;
                    }
                    SurfaceEvent::ScriptResult { id: 7000, result } => {
                        result.map_err(anyhow::Error::msg)?;
                        counter.ready = true;
                    }
                    SurfaceEvent::ScriptResult { id: 7002, result } => {
                        counter.enqueuing = false;
                        result.map_err(anyhow::Error::msg)?;
                    }
                    SurfaceEvent::ScriptResult { id: 7001, result } => {
                        counter.polling = false;
                        let value: serde_json::Value =
                            serde_json::from_str(&result.map_err(anyhow::Error::msg)?)?;
                        if let Some(error) =
                            value["errors"].as_array().and_then(|errors| errors.first())
                        {
                            anyhow::bail!("Page calculation: {error}");
                        }
                        if let Some(results) = value["results"].as_array() {
                            for result in results {
                                let chapter = result["chapter"]
                                    .as_u64()
                                    .context("Missing counted chapter")?
                                    as usize;
                                let starts: Vec<Option<SourceLocator>> =
                                    serde_json::from_value(result["starts"].clone())?;
                                anyhow::ensure!(
                                    chapter < self.counted.len()
                                        && counter.in_flight.remove(&chapter),
                                    "Unexpected counted chapter"
                                );
                                if self.counted[chapter].is_none() {
                                    self.counted[chapter] = Some(
                                        starts.into_iter().map(|p| p.map(from_source)).collect(),
                                    );
                                }
                            }
                        }
                    }
                    SurfaceEvent::Error(error) => anyhow::bail!("{error}"),
                    _ => {}
                }
            }
            if counter.ready && !counter.polling && Instant::now() >= counter.next_poll {
                counter.surface.request_script_result(7001,"({results:globalThis.__vobrCountResults?.splice(0)??[],errors:globalThis.__vobrCountErrors??[]})")?;
                counter.polling = true;
                counter.next_poll = Instant::now() + Duration::from_millis(8);
            }
        }
        if admission_allowed && !self.counters.is_empty() {
            let pool_len = self.counters.len();
            let first = self.counter_cursor % pool_len;
            let mut assigned: std::collections::BTreeSet<_> = self
                .counters
                .iter()
                .flat_map(|counter| counter.in_flight.iter().copied())
                .collect();
            for offset in 0..pool_len {
                let counter = &mut self.counters[(first + offset) % pool_len];
                if !counter.ready || counter.enqueuing {
                    continue;
                }
                let slots = policy.capacity.saturating_sub(counter.in_flight.len());
                let batch =
                    take_count_batch(&mut self.count_pending, &self.counted, &mut assigned, slots);
                if batch.is_empty() {
                    continue;
                }
                let serialized = serde_json::to_string(&batch)?;
                counter.surface.request_script_result(
                    7002,
                    &format!("globalThis.__vobrEnqueueCountItems({serialized})"),
                )?;
                counter
                    .in_flight
                    .extend(batch.iter().map(|item| item.chapter));
                counter.enqueuing = true;
            }
            self.counter_cursor = (first + 1) % pool_len;
        }
        if self.count_plan_finished && self.counted.iter().all(Option::is_some) {
            self.retire_counter();
            self.count_plan = None;
            self.count_pending.clear();
            let starts: Vec<_> = self.counted.iter().map(|p| p.clone().unwrap()).collect();
            let index = crate::pagination::PageIndex::new_with_starts(
                starts.iter().map(Vec::len).collect(),
                starts,
            )?
            .capture_geometry(&app.book);
            if let Some(path) = self.cache_path.take() {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
                if let Ok(bytes) = serde_json::to_vec(&index)
                    && std::fs::write(&temporary, bytes).is_ok()
                {
                    let _ = std::fs::rename(temporary, path);
                }
            }
            return Ok(Some(index));
        }
        Ok(None)
    }
}

fn options(
    chapter: &reader_core::Chapter,
    settings: &Settings,
    p: Palette,
    font_css: &str,
) -> LayoutOptions {
    let geometry = reader_core::page_document_geometry(chapter);
    LayoutOptions {
        flow: if geometry.is_some() {
            Flow::Fixed
        } else {
            Flow::Reflowable
        },
        writing: match settings.reading_mode {
            reader_library::ReadingMode::Auto => Writing::Author,
            reader_library::ReadingMode::Vertical => Writing::VerticalRl,
            _ => Writing::Horizontal,
        },
        margins: [
            settings.vertical_margin().max(READING_FOOTER_HEIGHT) as f64,
            settings.horizontal_margin() as f64,
            settings.vertical_margin().max(READING_FOOTER_HEIGHT) as f64,
            settings.horizontal_margin() as f64,
        ],
        font_family: Some(settings.font_family.clone()),
        font_size: Some(settings.font_size as f64),
        line_height: Some(settings.line_spacing as f64),
        letter_spacing: Some(settings.letter_spacing as f64),
        ruby_scale: Some(settings.ruby_scale as f64),
        show_ruby: settings.show_ruby,
        adapt_monochrome_images: settings.adapt_monochrome_images,
        fixed_viewport: geometry
            .and_then(|geometry| geometry.viewport)
            .map(|[w, h]| [w as f64, h as f64]),
        background: Some([p.paper.r(), p.paper.g(), p.paper.b()]),
        foreground: Some([p.ink.r(), p.ink.g(), p.ink.b()]),
        highlight_color: Some([p.accent.r(), p.accent.g(), p.accent.b()]),
        default_css: Some(format!("{font_css}\n{}", reader_core::DEFAULT_READER_CSS)),
        measurement_marker: std::env::args()
            .any(|a| a == "--perf-output" || a == "--speech-smoke-output"),
        ..Default::default()
    }
}
fn from_source(value: SourceLocator) -> Locator {
    Locator {
        chapter: value.chapter,
        node: value.node,
        offset: value.offset,
    }
}
fn to_source(value: Locator) -> SourceLocator {
    SourceLocator {
        chapter: value.chapter,
        node: value.node,
        offset: value.offset,
    }
}

impl ReaderApp {
    pub(crate) fn chromium_settings_preview(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        p: Palette,
    ) -> bool {
        if self.book.epub.is_none() {
            return false;
        }
        if self.cef_reader.is_some() {
            self.chromium_reader(ui, p, Some(rect));
        }
        true
    }
    pub(super) fn chromium_reader(&mut self, ui: &mut Ui, p: Palette, preview: Option<Rect>) {
        let mut reader = self.cef_reader.take().unwrap();
        let turning = reader.turn_pending;
        reader.poll_retiring();
        match self.chromium_reader_inner(&mut reader, ui, p, preview) {
            Err(error) => {
                reader.render_failed = true;
                self.notify_reader_error(format!("本文を表示できません: {error:#}"));
            }
            Ok(()) if reader.turn_ready() => reader.render_failed = false,
            Ok(()) => {}
        }
        let turned = turning && reader.turn_ready();
        self.cef_reader = Some(reader);
        if turned {
            self.persist_position();
        }
    }
    fn chromium_reader_inner(
        &mut self,
        reader: &mut CefReader,
        ui: &mut Ui,
        p: Palette,
        preview: Option<Rect>,
    ) -> Result<()> {
        // The settings preview scales the actual, full-sized book surface.
        // Never send controls' pointer events to the page behind the preview.
        let rect = if preview.is_some() {
            Rect::from_min_size(Pos2::ZERO, self.reading_extent.max(vec2(400., 300.)))
        } else {
            ui.available_rect_before_wrap()
        };
        let response = if preview.is_some() {
            ui.interact(Rect::NOTHING, Id::unique("book-preview"), Sense::hover())
        } else {
            ui.interact(
                Rect::from_min_max(
                    rect.min,
                    pos2(rect.right(), rect.bottom() - READING_FOOTER_HEIGHT),
                ),
                Id::unique("book-page"),
                Sense::click_and_drag(),
            )
        };
        let action = if response.secondary_clicked() {
            self.selected = None;
            Some(HitAction::Context)
        } else if self.point_tool && response.clicked() {
            Some(HitAction::Speak)
        } else if response.double_clicked() {
            Some(HitAction::Dictionary)
        } else {
            None
        };
        // Capture the page the user actually saw, before polling can replace
        // the pane or acknowledge an already submitted turn in this frame.
        let pressed = action.and_then(|action| {
            let position = response.interact_pointer_pos()?;
            let pane = reader.panes.iter().flatten().find(|pane| {
                pane.ready
                    && pane.displayed
                    && pane.waiting_paint.is_none()
                    && !pane.page_flight.force_page_sync
                    && pane.requested_page == pane.page
                    && pane
                        .last_rect
                        .is_some_and(|bounds| bounds.contains(position))
            })?;
            Some(PendingHit {
                id: reader.next_hit_id.wrapping_add(1),
                action,
                position,
                revision: pane.revision,
                chapter: pane.chapter,
                page: pane.page,
            })
        });
        if action.is_some() || response.clicked() || response.drag_started() {
            reader.pending_hit = None;
            reader.context_target = None;
        }
        if response.dragged() {
            reader.suppress_click_until = Instant::now() + Duration::from_millis(150);
            self.pending_center_tap = None;
            self.pending_page_turn = None;
        }
        if response.hovered() && self.wheel_capture_frame != ui.ctx().cumulative_frame_nr() {
            self.wheel_capture_frame = ui.ctx().cumulative_frame_nr();
            let wheel = ui.input(|input| {
                input
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        egui::Event::MouseWheel {
                            unit,
                            delta,
                            modifiers,
                            ..
                        } if !modifiers.command => Some((*unit, *delta)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            });
            self.queue_wheel_pages(&wheel);
        }
        self.reading_extent = rect.size();
        if self.opening || self.book.chapters.is_empty() {
            return Ok(());
        }
        if !self.book.chapters[self.chapter].loaded {
            self.request_chapter();
            // The requested chapter parses on its worker while the one-time
            // Chromium runtime initializes on the native UI thread.
            reader.bind_book(self)?;
            reader.runtime.as_ref().unwrap().pump();
            return Ok(());
        }
        reader.bind_book(self)?;
        reader.runtime.as_ref().unwrap().pump();
        let previous_key = reader.layout_key.clone();
        // Repeated resize steps must keep the exact original source, not the
        // first glyph of each intermediate page (which drifts backwards).
        let restoring = reader.panes[0]
            .as_ref()
            .filter(|pane| pane.chapter == self.chapter)
            .and_then(|pane| {
                pane.location_flight
                    .reflow_target(pane.page == self.page)
                    .or_else(|| {
                        (pane.ready && pane.page == self.page && pane.navigation_idle())
                            .then(|| pane.starts.get(self.page).copied().flatten())
                            .flatten()
                    })
            });
        let scale = ui.ctx().pixels_per_point();
        reader.configure(self, rect.size(), scale, p);
        if previous_key != reader.layout_key {
            if self.pending_page_index.is_none()
                && self.pending_page_fraction.is_none()
                && reader.panes[0]
                    .as_ref()
                    .is_none_or(|pane| pane.fragment_target.is_none())
            {
                self.pending_restore = self
                    .pending_restore
                    .or(restoring)
                    .or_else(|| self.current_book_locator());
            }
            self.pagination_index = None;
            self.pagination_pending = true;
            self.pagination_error = None;
            self.chromium_starts = Arc::default();
            self.layout_key.clear();
        }
        let plan = crate::reading_surface::chapter_spread(
            &self.book,
            self.chapter,
            rect.size(),
            &self.settings,
        );
        self.spread_plan = plan;
        self.spread_pages = plan.columns;
        self.cross_chapter_spread = plan.second.is_some();
        reader.expected_panes = plan.columns;
        let geometry = ViewportGeometry::new(rect.size(), plan.columns, plan.gap, scale)?;
        let mut events = Vec::new();
        for slot in 0..plan.columns {
            let (target, target_page) = pane_target(plan, slot, self.page);
            if slot > 0
                && target == self.chapter
                && !self.chromium_starts.is_empty()
                && target_page >= self.chromium_starts.len()
            {
                reader.expected_panes -= 1;
                let old = reader.panes[slot].take();
                reader.release_pane(old);
                continue;
            }
            let physical_slot = if slot == 0 {
                plan.first_slot
            } else {
                1 - plan.first_slot
            };
            if !self.book.chapters[target].loaded {
                let old = reader.panes[slot].take();
                reader.release_pane(old);
                continue;
            }
            let replace = reader.panes[slot]
                .as_ref()
                .is_none_or(|pane| pane.chapter != target);
            if replace {
                let old = reader.panes[slot].take();
                if let Some(mut warmed) = reader
                    .next_pane
                    .take_if(|pane| pane.warm_state().can_promote(target))
                {
                    warmed.displayed = false;
                    reader.panes[slot] = Some(warmed);
                    reader.next_pane = old.map(|mut pane| {
                        pane.cancel_navigation();
                        pane.captured_buttons = 0;
                        pane.page_flight.force_page_sync = true;
                        pane
                    });
                    crate::latency::event("cef_preloaded_chapter_promoted", target as u64);
                } else {
                    reader.panes[slot] = Some(reader.reuse_or_make_pane(
                        self,
                        old,
                        target,
                        geometry,
                        ui.ctx().pixels_per_point(),
                        p,
                    )?);
                }
            }
            let pane = reader.panes[slot].as_mut().unwrap();
            pane.location_page_step = if slot == 0 && plan.columns == 2 && plan.second.is_none() {
                2
            } else {
                1
            };
            if (self.chromium_follow_target(slot, pane.chapter).is_none()
                || reader.follow_generation != self.speech_generation)
                && pane.location_flight.cancel_follow()
            {
                pane.awaiting_location = false;
                pane.waiting_paint = None;
                pane.page_flight.cancel();
                pane.page_flight.force_page_sync = true;
            }
            let fixed_alignment = if matches!(pane.options.flow, Flow::Fixed) && plan.columns == 2 {
                if physical_slot == 0 { 1 } else { -1 }
            } else {
                0
            };
            let reconfigure = pane.settings_revision != reader.revision
                || pane.options.fixed_horizontal_align != fixed_alignment;
            if reconfigure {
                pane.settings_revision = reader.revision;
                pane.options = options(
                    &self.book.chapters[target],
                    &self.settings,
                    p,
                    &reader.font_css,
                );
                pane.options.fixed_horizontal_align = fixed_alignment;
                if fixed_alignment != 0 {
                    pane.options.margins[if physical_slot == 0 { 1 } else { 3 }] = 0.;
                }
            }
            // Resize first, then send just one Configure for this frame. A
            // DPI-only change may not generate any DOM resize event.
            if pane.resize(geometry.physical, scale)? || reconfigure {
                pane.revision = next_document_revision(pane.revision, reader.revision);
                pane.configure_document()?;
            }
            pane.set_requested_page(target_page);
            // CEF creates its browser asynchronously. Native page gestures are
            // already captured above; DOM input needs a live, loaded document.
            if preview.is_none() && pane.ready && !pane.surface.is_closed() {
                Self::poll_chromium_input(
                    ui,
                    pane.paint_rect(geometry, rect, physical_slot)?,
                    pane,
                    self.point_tool,
                )?;
            }
            let mut pane_events = Vec::new();
            let revision = pane.revision;
            CefReader::poll_pane(&reader.render, pane, &mut pane_events, true)?;
            if slot == 0 && pane.revision != revision {
                // Reissue interrupted source restores only after Pagination.
                // Numeric turns retain their requested page and paint fence.
                self.pending_restore = self.pending_restore.or(restoring);
            }
            let target_rect = pane.paint_rect(geometry, rect, physical_slot)?;
            if pane.last_rect != Some(target_rect) {
                tracing::info!(target: "vobr_perf", phase="cef_present_geometry",chapter=pane.chapter,
                    css_width=geometry.css[0],css_height=geometry.css[1],scale,
                    device_x=target_rect.left()*scale,device_y=target_rect.top()*scale,
                    device_width=target_rect.width()*scale,device_height=target_rect.height()*scale);
            }
            pane.last_rect = Some(target_rect);
            if slot > 0 && target == self.chapter && pane.ready && target_page >= pane.starts.len()
            {
                // The secondary document may finish repagination later than
                // the primary. An absent N+1 page leaves its slot empty; never
                // send it out of range or repeat the last page in both slots.
                reader.expected_panes -= 1;
                let old = reader.panes[slot].take();
                reader.release_pane(old);
                continue;
            }
            if preview.is_none() && ui.rect_contains_pointer(target_rect) {
                ui.ctx().set_cursor_icon(pane.cursor);
            }
            for mut event in pane_events {
                if slot > 0
                    && matches!(
                        event,
                        NavigatorEvent::Position { .. } | NavigatorEvent::Located { .. }
                    )
                {
                    // Only slot zero changes the book's native page, but a
                    // Locate acknowledgement also settles the secondary pane.
                    pane.awaiting_location = false;
                    continue;
                }
                match &mut event {
                    NavigatorEvent::Pointer { x, y, .. } | NavigatorEvent::Link { x, y, .. } => {
                        *x += (target_rect.left() - rect.left()) as f64;
                        *y += (target_rect.top() - rect.top()) as f64;
                    }
                    _ => {}
                }
                events.push(event);
            }
            if pane.ready {
                if let Some(writing_mode) = pane.writing_mode {
                    self.book.chapters[target].writing_mode = writing_mode;
                }
                if pane.starts_dirty || reader.counted[target].is_none() {
                    reader.counted[target] = Some(pane.starts.to_vec());
                    pane.starts_dirty = false;
                }
                if slot == 0 {
                    if !Arc::ptr_eq(&self.chromium_starts, &pane.starts) {
                        self.chromium_starts = pane.starts.clone();
                    }
                    self.layout_key.clone_from(&reader.layout_key);
                    self.page = self.page.min(pane.starts.len() - 1);
                    let numeric_seek =
                        self.pending_page_index.is_some() || self.pending_page_fraction.is_some();
                    if let Some(page) = self.pending_page_index.take() {
                        self.page = page.min(pane.starts.len() - 1);
                    }
                    if let Some(fraction) = self.pending_page_fraction.take() {
                        self.page = (fraction * pane.starts.len().saturating_sub(1) as f32).round()
                            as usize;
                    }
                    if numeric_seek {
                        self.pending_restore = None;
                        self.pending_fragment = None;
                        self.resume_locator = None;
                        pane.cancel_navigation();
                        pane.page_flight.force_page_sync = true;
                        events.retain(|event| {
                            !matches!(
                                event,
                                NavigatorEvent::Position { .. } | NavigatorEvent::Located { .. }
                            )
                        });
                    } else if let Some(location) = self.pending_restore.take() {
                        events.retain(|event| {
                            !matches!(
                                event,
                                NavigatorEvent::Position { .. } | NavigatorEvent::Located { .. }
                            )
                        });
                        pane.locate(location)?;
                    } else if let Some(fragment) = self.pending_fragment.take().or_else(|| {
                        if pane.awaiting_location {
                            None
                        } else {
                            pane.fragment_target.take()
                        }
                    }) {
                        events.retain(|event| {
                            !matches!(
                                event,
                                NavigatorEvent::Position { .. } | NavigatorEvent::Located { .. }
                            )
                        });
                        pane.fragment(fragment)?;
                    }
                    // A Locate changes the DOM page before chromium_event()
                    // runs. Never send the preceding native page back to CEF.
                    if events
                        .iter()
                        .any(|event| matches!(event, NavigatorEvent::Located { .. }))
                    {
                        self.page = pane.page;
                    }
                    pane.set_requested_page(self.page);
                }
                pane.request_page()?;
            }
            if let Some(texture) = pane.texture
                && (pane.displayed
                    || (pane.ready && !pane.awaiting_location && pane.waiting_paint.is_none()))
            {
                let destination = preview.map_or(target_rect, |dst| {
                    egui::emath::RectTransform::from_to(rect, dst).transform_rect(target_rect)
                });
                ui.painter().with_clip_rect(preview.unwrap_or(rect)).image(
                    texture,
                    destination,
                    pane.texture_uv,
                    Color32::WHITE,
                );
                pane.displayed = true;
            }
        }
        if plan.columns == 1 {
            let old = reader.panes[1].take();
            reader.release_pane(old);
        }
        // Letterbox areas of fixed pages may lie outside the author DOM.
        // Schedule the same native gesture; a DOM link response cancels it
        // before the double-click interval expires.
        if response.clicked()
            && !response.double_clicked()
            && !self.point_tool
            && Instant::now() >= reader.suppress_click_until
            && let Some(position) = response.interact_pointer_pos()
        {
            let x = position.x - rect.left();
            if x < rect.width() * 0.3 || x > rect.width() * 0.7 {
                self.pending_page_turn = Some((
                    Instant::now(),
                    (x < rect.width() * 0.5) == self.next_to_left(),
                ));
            } else {
                self.pending_center_tap = Some(Instant::now());
            }
        }
        for event in events {
            self.chromium_event(reader, ui, rect, event)?;
        }
        if reader.panes_ready()
            && reader.panes[0].as_ref().is_some_and(|pane| {
                pane.chapter == self.chapter
                    && pane.page == self.page
                    && pane.ready
                    && pane.navigation_idle()
                    && pane.displayed
            })
        {
            reader.turn_pending = false;
        }
        self.sync_chromium_speech(reader)?;
        if preview.is_some() {
            if !reader.turn_ready() {
                ui.ctx().request_repaint_after(Duration::from_millis(8));
            }
            return Ok(());
        }
        if let Some(request) = pressed {
            let PendingHit {
                action, position, ..
            } = request;
            // Query on release. A DOM contextmenu can arrive on press
            // (before egui opens the menu), on release, or not at all.
            self.pending_center_tap = None;
            self.pending_page_turn = None;
            if action == HitAction::Dictionary {
                reader.suppress_click_until = Instant::now() + Duration::from_millis(500);
            }
            for pane in reader.panes.iter_mut().flatten() {
                let Some(bounds) = pane.last_rect.filter(|r| r.contains(position)) else {
                    continue;
                };
                if !pane.ready
                    || !pane.displayed
                    || pane.requested_page != pane.page
                    || pane.waiting_paint.is_some()
                    || pane.page_flight.force_page_sync
                    || !request.matches(
                        request.id,
                        pane.revision,
                        pane.chapter as u32,
                        pane.page as u32,
                    )
                {
                    break;
                }
                reader.next_hit_id = request.id;
                let local = view_point(bounds, position);
                pane.surface.command(&BookCommand::HitTest {
                    revision: pane.revision,
                    request_id: reader.next_hit_id,
                    x: local.x as f64,
                    y: local.y as f64,
                })?;
                reader.pending_hit = Some(request);
                break;
            }
        }
        if response.drag_started()
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
        {
            let local = origin - rect.min;
            if local.x < self.settings.horizontal_margin()
                || local.x > rect.width() - self.settings.horizontal_margin()
                || local.y < self.settings.vertical_margin()
                || local.y > rect.height() - self.settings.vertical_margin()
            {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }
        let visible = |hit: PendingHit| {
            reader.panes.iter().flatten().any(|pane| {
                pane.ready
                    && pane.displayed
                    && pane.revision == hit.revision
                    && pane.chapter == hit.chapter
                    && pane.page == hit.page
                    && pane.requested_page == hit.page
            })
        };
        if reader
            .context_target
            .as_ref()
            .is_some_and(|(request, _)| !visible(*request))
        {
            reader.context_target = None;
        }
        let menu = response.context_menu(|ui| {
            // A delayed DOM selection event must never retarget an open menu.
            let target = reader
                .context_target
                .as_ref()
                .and_then(|(_, hit)| hit.as_ref());
            let has_text = target.is_some_and(|h| !h.text.trim().is_empty());
            let can_bookmark = has_text
                || reader.context_target.as_ref().is_some_and(|(request, _)| {
                    request.chapter == self.chapter
                        && request.page == self.page
                        && self.page_anchor(self.page).is_some()
                });
            if ui
                .add_enabled(has_text, egui::Button::new("ここから読み始める"))
                .clicked()
            {
                self.start_speech(target.cloned());
                ui.close();
            }
            if ui
                .add_enabled(has_text, egui::Button::new("辞書を引く"))
                .clicked()
            {
                if let Some(hit) = target {
                    self.lookup_dictionary(hit.text.clone(), hit.rect.min);
                }
                ui.close();
            }
            if ui
                .add_enabled(has_text, egui::Button::new("読みを登録"))
                .clicked()
            {
                if let Some(hit) = target {
                    self.open_pronunciation_editor(ui.ctx(), &hit.text);
                }
                ui.close();
            }
            if ui
                .add_enabled(can_bookmark, egui::Button::new("ブックマーク"))
                .clicked()
            {
                self.selected = target.cloned();
                self.add_bookmark();
                ui.close();
            }
            if ui
                .add_enabled(has_text, egui::Button::new("注釈を書く"))
                .clicked()
            {
                self.selected = target.cloned();
                self.note_open = true;
                self.note_text.clear();
                ui.close();
            }
            if ui
                .add_enabled(has_text, egui::Button::new("選択文字をコピー"))
                .clicked()
            {
                if let Some(hit) = target {
                    ui.ctx().copy_text(hit.text.clone());
                }
                ui.close();
            }
        });
        if menu.is_none() {
            reader.context_target = None;
        }
        if reader.pending_hit.is_some_and(|hit| {
            (hit.action == HitAction::Context && menu.is_none())
                || (hit.action == HitAction::Speak && !self.point_tool)
                || !visible(hit)
        }) {
            reader.pending_hit = None;
        }
        if self.pagination_index.is_none()
            && self.pagination_error.is_none()
            && (reader.count_plan_started
                || reader.panes[0]
                    .as_ref()
                    .is_some_and(|pane| pane.ready && pane.displayed && pane.navigation_idle()))
        {
            match reader.count(self, rect, p) {
                Ok(Some(index)) => {
                    self.pagination_index = Some(index);
                    self.pagination_pending = false;
                    crate::latency::event("chromium_total_pages_ready", self.open_generation);
                    if let Some(fraction) = self.pending_book_seek.take() {
                        self.seek_book(fraction);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    self.pagination_error = Some(error.to_string());
                    self.pagination_pending = false;
                    reader.retire_counter();
                    reader.count_plan = None;
                }
            }
        }
        if self.annotation_book != self.book.id
            || self
                .annotations_updated
                .is_none_or(|updated| updated.elapsed() >= Duration::from_secs(1))
        {
            self.annotations = Arc::new(self.store.annotations(&self.book.id).unwrap_or_default());
            self.annotation_book.clone_from(&self.book.id);
            self.annotations_updated = Some(Instant::now());
        }
        for pane in reader.panes.iter_mut().flatten().filter(|pane| pane.ready) {
            let annotations: Vec<_> = self
                .annotations
                .iter()
                .flat_map(|note| self.chromium_ranges(note.start, note.end, pane.chapter))
                .collect();
            if pane.annotations != annotations {
                pane.surface.command(&BookCommand::Annotations {
                    revision: pane.revision,
                    ranges: annotations.clone(),
                })?;
                pane.annotations = annotations;
            }
        }
        if reader.turn_ready() {
            self.maybe_prefetch_audio(ui.ctx());
            self.prefetch_next_chapter();
            // One additional browser at most. It is never an input target and
            // its events cannot change the active page, selection or speech.
            reader.prewarm_next(self, rect.size(), ui.ctx().pixels_per_point(), p);
        } else {
            self.invalidate_automatic_prefetch();
        }
        ui.ctx()
            .request_repaint_after(if reader.turn_ready() && !self.pagination_pending {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(8)
            });
        Ok(())
    }
    fn sync_chromium_speech(&self, reader: &mut CefReader) -> Result<()> {
        let generation_changed = reader.follow_generation != self.speech_generation;
        reader.follow_generation = self.speech_generation;
        for (slot, pane) in reader.panes.iter_mut().enumerate() {
            let Some(pane) = pane.as_mut().filter(|pane| pane.ready) else {
                continue;
            };
            if generation_changed || pane.highlight != self.spoken_range {
                let ranges = self
                    .spoken_range
                    .map(|(start, end)| self.chromium_ranges(start, end, pane.chapter))
                    .unwrap_or_default();
                pane.surface.command(&BookCommand::Highlight {
                    revision: pane.revision,
                    ranges,
                })?;
                pane.highlight = self.spoken_range;
                if let Some(start) = self.chromium_follow_target(slot, pane.chapter) {
                    pane.location_flight.queue_follow(start);
                }
            }
        }
        if let Some(pane) = reader.panes[0].as_mut() {
            pane.dispatch_follow()?;
        }
        Ok(())
    }
    pub(super) fn chromium_follow_target(
        &self,
        slot: usize,
        pane_chapter: usize,
    ) -> Option<Locator> {
        if slot != 0 || !self.settings.tts.auto_follow || !self.follow_playback {
            return None;
        }
        self.spoken_range
            .map(|(start, _)| start)
            .filter(|start| start.chapter as usize == pane_chapter)
    }
    pub(super) fn chromium_auxiliary_popup(
        &mut self,
        ctx: &egui::Context,
        p: Palette,
        document: &reader_core::LinkedDocument,
    ) {
        let Some(mut reader) = self.cef_reader.take() else {
            return;
        };
        let mut open = true;
        egui::Window::new(if document.chapter.title.is_empty() {
            "補足"
        } else {
            &document.chapter.title
        })
        .id(Id::unique("linked-auxiliary-document"))
        .default_size(vec2(620., 600.))
        .min_size(vec2(360., 260.))
        .constrain(true)
        .collapsible(false)
        .open(&mut open)
        .show(ctx, |ui| {
            if let Err(error) = self.chromium_auxiliary_content(&mut reader, ui, p, document) {
                ui.label(format!("補足を表示できません: {error}"));
            }
        });
        if !open {
            self.auxiliary_document = None;
            let pane = reader.auxiliary.take();
            reader.release_pane(pane);
        }
        self.cef_reader = Some(reader);
    }
    fn chromium_auxiliary_content(
        &mut self,
        reader: &mut CefReader,
        ui: &mut Ui,
        p: Palette,
        document: &reader_core::LinkedDocument,
    ) -> Result<()> {
        let (rect, response, mut footer) = auxiliary_regions(ui);
        let scale = ui.ctx().pixels_per_point();
        let geometry = ViewportGeometry::new(rect.size(), 1, 0., scale)?;
        let chapter = &document.chapter;
        if reader
            .auxiliary
            .as_ref()
            .is_none_or(|pane| pane.chapter != chapter.id as usize)
        {
            let old = reader.auxiliary.take();
            reader.release_pane(old);
            reader.auxiliary = Some(reader.make_document_pane(
                self,
                chapter,
                geometry,
                ui.ctx().pixels_per_point(),
                p,
            )?);
        }
        let pane = reader.auxiliary.as_mut().unwrap();
        pane.auxiliary_location.get_or_insert(document.locator);
        let mut layout_options = options(chapter, &self.settings, p, &reader.font_css);
        layout_options.measurement_marker = false;
        layout_options.margins = [20.; 4];
        let size = geometry.physical;
        if pane.size != size
            || (pane.scale - scale).abs() > f32::EPSILON
            || serde_json::to_string(&pane.options)? != serde_json::to_string(&layout_options)?
        {
            self.auxiliary_scroll_target = self
                .auxiliary_scroll_target
                .or(pane.auxiliary_location)
                .or_else(|| pane.starts.get(pane.page).copied().flatten());
            pane.requested_page = 0;
            pane.cancel_navigation();
            pane.surface.resize(size, scale)?;
            pane.size = size;
            pane.scale = scale;
            pane.options = layout_options;
            pane.revision.0 += 1;
            pane.configure_document()?;
        }
        Self::poll_chromium_input(ui, pane.paint_rect(geometry, rect, 0)?, pane, false)?;
        let mut events = Vec::new();
        let previous_revision = pane.revision;
        CefReader::poll_pane(&reader.render, pane, &mut events, true)?;
        let paint_rect = pane.paint_rect(geometry, rect, 0)?;
        pane.last_rect = Some(paint_rect);
        if pane.revision != previous_revision {
            // DOM/font invalidation also rebuilds pagination. Keep the original
            // source position instead of applying a page number from the old layout.
            self.auxiliary_scroll_target = self.auxiliary_scroll_target.or(pane.auxiliary_location);
            pane.requested_page = 0;
            pane.cancel_navigation();
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(pane.cursor);
        }
        if pane.ready
            && let Some(locator) = self.auxiliary_scroll_target.take()
        {
            pane.auxiliary_location = Some(locator);
            events.retain(|event| {
                !matches!(
                    event,
                    NavigatorEvent::Position { .. } | NavigatorEvent::Located { .. }
                )
            });
            pane.locate(locator)?;
        }
        for event in events {
            match event {
                NavigatorEvent::Position { page, start, .. } => {
                    pane.requested_page = page as usize;
                    if pane.awaiting_location {
                        pane.awaiting_location = false;
                    } else if self.auxiliary_scroll_target.is_none() {
                        pane.auxiliary_location =
                            start.map(from_source).or(pane.auxiliary_location);
                    }
                }
                NavigatorEvent::Located { page, start, .. } => {
                    pane.requested_page = page as usize;
                    pane.auxiliary_location = start.map(from_source).or(pane.auxiliary_location);
                }
                NavigatorEvent::Link { href, x, y, .. } => {
                    let anchor = paint_rect.min + vec2(x as f32, y as f32);
                    if let Some(origin) = reader.origin.as_ref()
                        && let Ok(path) = origin.path_from_url(&href)
                    {
                        let suffix = href
                            .split_once('#')
                            .map(|(_, fragment)| format!("#{fragment}"))
                            .unwrap_or_default();
                        self.request_book_link(
                            chapter.id,
                            format!("/{path}{suffix}"),
                            false,
                            anchor,
                            ui.ctx(),
                        );
                    } else if href.starts_with("https://")
                        || href.starts_with("http://")
                        || href.starts_with("mailto:")
                    {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(href));
                    }
                }
                NavigatorEvent::Selection {
                    start: Some(start),
                    end: Some(end),
                    text,
                    ..
                } => {
                    if let Some(mut hit) = self.chromium_hit(from_source(start), paint_rect.min) {
                        hit.end = from_source(end);
                        hit.text = text;
                        self.selected = Some(hit);
                    }
                }
                _ => {}
            }
        }
        if let Some(texture) = pane.texture
            && (pane.displayed
                || (pane.ready && !pane.awaiting_location && pane.waiting_paint.is_none()))
        {
            ui.painter().with_clip_rect(rect).image(
                texture,
                paint_rect,
                pane.texture_uv,
                Color32::WHITE,
            );
            pane.displayed = true;
        }
        if response.hovered() {
            for event in ui.input(|input| input.events.clone()) {
                if let egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } = event
                    && !modifiers.command
                {
                    pane.wheel += match unit {
                        egui::MouseWheelUnit::Point => -delta.y / 80.,
                        _ => -delta.y,
                    };
                    let count = pane.wheel.abs().floor().min(1024.) as usize;
                    let forward = pane.wheel > 0.;
                    pane.wheel -= count as f32 * pane.wheel.signum();
                    pane.turns.extend(std::iter::repeat_n(forward, count));
                }
            }
        }
        {
            let ui = &mut footer;
            if ui
                .add_enabled(pane.page > 0, egui::Button::new("前のページ"))
                .clicked()
            {
                pane.turns.push_back(false);
            }
            ui.label(format!("{} / {}", pane.page + 1, pane.starts.len().max(1)));
            if ui
                .add_enabled(
                    pane.page + 1 < pane.starts.len(),
                    egui::Button::new("次のページ"),
                )
                .clicked()
            {
                pane.turns.push_back(true);
            }
        }
        if pane.ready && pane.navigation_idle() {
            if let Some(forward) = pane.turns.pop_front() {
                let page = if forward {
                    (pane.page + 1).min(pane.starts.len().saturating_sub(1))
                } else {
                    pane.page.saturating_sub(1)
                };
                pane.set_requested_page(page);
            }
            pane.request_page()?;
        }
        if !pane.ready || !pane.navigation_idle() || !pane.turns.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(8));
        }
        Ok(())
    }
    fn poll_chromium_input(ui: &mut Ui, rect: Rect, pane: &mut Pane, picking: bool) -> Result<()> {
        if !pane.ready || pane.surface.is_closed() {
            return Ok(());
        }
        use reader_renderer_cef::welding::{EventModifiers, MouseAction, MouseButton, MouseEvent};
        let input = ui.input(|input| input.events.clone());
        let modifiers = ui.input(|input| input.modifiers);
        let flags = EventModifiers {
            shift: modifiers.shift,
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            meta: modifiers.mac_cmd,
            ..Default::default()
        };
        for event in input {
            let (position, action, button) = match event {
                egui::Event::PointerMoved(pos) => (pos, MouseAction::Moved, MouseButton::Left),
                // Native hit queries own secondary clicks and the point tool.
                // Forwarding these presses would collapse a selection, follow
                // a link or generate a second, uncorrelated click.
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    ..
                } if !picking || !pressed => (
                    pos,
                    if pressed {
                        MouseAction::Pressed
                    } else {
                        MouseAction::Released
                    },
                    MouseButton::Left,
                ),
                _ => continue,
            };
            let button_mask = match button {
                MouseButton::Left => 1,
                MouseButton::Right => 2,
                MouseButton::Middle => 4,
            };
            let inside =
                rect.contains(position) && ui.ctx().layer_id_at(position) == Some(ui.layer_id());
            match action {
                MouseAction::Pressed if inside => pane.captured_buttons |= button_mask,
                MouseAction::Pressed => continue,
                MouseAction::Released if pane.captured_buttons & button_mask != 0 => {
                    pane.captured_buttons &= !button_mask
                }
                MouseAction::Released => continue,
                MouseAction::Moved if inside || pane.captured_buttons != 0 => {}
                _ => continue,
            }
            let local = view_point(rect, position);
            pane.surface.send_mouse(MouseEvent {
                x: (local.x * pane.scale).round() as i32,
                y: (local.y * pane.scale).round() as i32,
                button,
                action,
                modifiers: EventModifiers {
                    left_mouse_button: pane.captured_buttons & 1 != 0,
                    ..flags
                },
            })?;
        }
        Ok(())
    }
    fn chromium_event(
        &mut self,
        reader: &mut CefReader,
        ui: &mut Ui,
        rect: Rect,
        event: NavigatorEvent,
    ) -> Result<()> {
        match event {
            NavigatorEvent::Located {
                chapter,
                page,
                start,
                location,
                found,
                ..
            } if chapter as usize == self.chapter => {
                self.page = page as usize;
                if self.follow_playback
                    && self.selected.as_ref().is_some_and(|hit| {
                        self.page_anchor(self.page)
                            .is_some_and(|start| hit.locator < start)
                            || self
                                .page_anchor(self.page + self.spread_pages.max(1))
                                .is_some_and(|end| hit.locator >= end)
                    })
                {
                    self.selected = None;
                    self.selection_anchor = None;
                }
                if !found && self.resume_locator == Some(from_source(location)) {
                    // Only use the fallback as an in-memory speech start.
                    self.resume_locator = start.map(from_source);
                }
            }
            NavigatorEvent::Position { chapter, page, .. } if chapter as usize == self.chapter => {
                if let Some(pane) = reader.panes[0].as_mut()
                    && (pane.awaiting_location || pane.requested_page == page as usize)
                {
                    self.page = page as usize;
                    pane.requested_page = self.page;
                    pane.awaiting_location = false;
                }
            }
            NavigatorEvent::Pagination {
                chapter,
                writing_mode,
                ..
            } => {
                if let Some(chapter) = self.book.chapters.get_mut(chapter as usize) {
                    chapter.writing_mode = if writing_mode.starts_with("vertical") {
                        reader_core::WritingMode::VerticalRl
                    } else {
                        reader_core::WritingMode::Horizontal
                    };
                }
                crate::latency::event("chromium_visible_pagination_ready", self.open_generation);
            }
            NavigatorEvent::Pointer {
                kind,
                x,
                y,
                location,
                selection_start,
                selection_end,
                text,
                ..
            } => {
                let position = rect.min + vec2(x as f32, y as f32);
                let hit = location
                    .and_then(|location| self.chromium_hit(from_source(location), position));
                if let (Some(start), Some(end)) = (selection_start, selection_end)
                    && !text.is_empty()
                    && let Some(mut selected) = self.chromium_hit(from_source(start), position)
                {
                    selected.end = from_source(end);
                    selected.text = text;
                    self.selected = Some(selected);
                }
                match kind.as_str() {
                    "double_click" => {
                        if let Some(hit) = hit {
                            self.lookup_chromium_hit(hit, position);
                        }
                    }
                    "click" if self.point_tool || Instant::now() < reader.suppress_click_until => {}
                    "click" => {
                        if self.dictionary_visible && !self.dictionary_pinned {
                            self.hide_dictionary();
                        }
                        self.dictionary_popup = None;
                        self.footnote = None;
                        self.selected = None;
                        if x < rect.width() as f64 * 0.3 || x > rect.width() as f64 * 0.7 {
                            let forward = (x < rect.width() as f64 * 0.5) == self.next_to_left();
                            if hit.is_some() {
                                self.pending_page_turn = Some((Instant::now(), forward));
                            } else if reader.turn_ready() {
                                reader.mark_turn();
                                self.turn_page(forward);
                            } else {
                                self.pending_wheel_turns.push_back(forward);
                            }
                        } else {
                            self.pending_center_tap = Some(Instant::now());
                        }
                    }
                    _ => {}
                }
            }
            NavigatorEvent::Selection {
                start: Some(start),
                end: Some(end),
                text,
                ..
            } => {
                if let Some(mut hit) = self.chromium_hit(from_source(start), rect.min) {
                    hit.end = from_source(end);
                    hit.text = text;
                    self.selected = Some(hit);
                }
            }
            NavigatorEvent::Hit {
                revision,
                request_id,
                chapter,
                page,
                location,
                selection_start,
                selection_end,
                text,
            } => {
                let Some(request) = reader.pending_hit.take_if(|hit| hit.id == request_id) else {
                    return Ok(());
                };
                if !request.matches(request_id, revision, chapter, page)
                    || !reader.panes.iter().flatten().any(|pane| {
                        pane.ready
                            && pane.chapter == request.chapter
                            && pane.revision == revision
                            && pane.page == request.page
                            && pane.requested_page == request.page
                    })
                {
                    return Ok(());
                }
                let pos = request.position;
                let hit = location.and_then(|loc| self.chromium_hit(from_source(loc), pos));
                tracing::info!(target:"vobr_perf", phase="cef_hit_result", action=?request.action, chapter, page, found=hit.is_some(), selection=!text.is_empty(), node=location.map(|loc|loc.node), offset=location.map(|loc|loc.offset));
                match request.action {
                    HitAction::Context => {
                        let target = if let (Some(start), Some(end)) =
                            (selection_start, selection_end)
                            && !text.trim().is_empty()
                            && let Some(mut selected) = self.chromium_hit(from_source(start), pos)
                        {
                            selected.end = from_source(end);
                            selected.text = text;
                            self.selected = Some(selected.clone());
                            Some(selected)
                        } else {
                            hit.map(|hit| {
                                layout::expand_word(&self.book.chapters[request.chapter], &hit)
                            })
                        };
                        reader.context_target = Some((request, target));
                    }
                    HitAction::Dictionary => {
                        if let Some(hit) = hit {
                            self.lookup_chromium_hit(hit, pos);
                        }
                    }
                    HitAction::Speak if self.point_tool => {
                        if let Some(hit) = hit {
                            self.point_tool = false;
                            self.start_speech(Some(hit));
                        } else {
                            self.notify("読み上げを始める本文の文字を選んでください");
                        }
                    }
                    HitAction::Speak => {}
                }
            }
            NavigatorEvent::Link {
                href,
                x,
                y,
                location,
                ..
            } => {
                self.pending_center_tap = None;
                self.pending_page_turn = None;
                let position = pos2(rect.left() + x as f32, rect.top() + y as f32);
                if self.point_tool {
                    return Ok(());
                }
                if let Some(hit) =
                    location.and_then(|loc| self.chromium_hit(from_source(loc), position))
                    && self.follow_link(&hit, position, ui.ctx())
                {
                    return Ok(());
                }
                if let Some(origin) = reader.origin.as_ref()
                    && let Ok(path) = origin.path_from_url(&href)
                {
                    let target = self
                        .book
                        .chapters
                        .iter()
                        .position(|chapter| chapter.href == path);
                    let fragment = href
                        .split_once('#')
                        .map(|(_, fragment)| fragment.to_owned());
                    if let Some(target) = target {
                        self.jump_to_chapter(target, fragment);
                    } else {
                        self.follow_chromium_aux_link(
                            &path,
                            fragment,
                            pos2(rect.left() + x as f32, rect.top() + y as f32),
                            ui.ctx(),
                        );
                    }
                } else if href.starts_with("https://") || href.starts_with("http://") {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(href));
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn lookup_chromium_hit(&mut self, hit: Hit, position: Pos2) {
        let Some(chapter) = self
            .book
            .chapters
            .iter()
            .find(|chapter| chapter.id == hit.locator.chapter)
        else {
            return;
        };
        let hit = layout::expand_word(chapter, &hit);
        let query = reader_core::word_at(chapter, hit.locator)
            .ok()
            .flatten()
            .and_then(|word| word.lemma)
            .unwrap_or_else(|| hit.text.clone());
        self.selected = Some(hit);
        self.lookup_dictionary(query, position);
    }
    pub(super) fn chromium_hit(&self, locator: Locator, position: Pos2) -> Option<Hit> {
        let chapter = self
            .book
            .chapters
            .iter()
            .find(|chapter| chapter.id == locator.chapter)
            .or_else(|| {
                self.auxiliary_document
                    .as_ref()
                    .map(|document| &document.chapter)
                    .filter(|chapter| chapter.id == locator.chapter)
            })?;
        for (index, atom) in chapter.atoms().into_iter().enumerate() {
            let mut preceding = 0;
            for span in &atom.sources {
                if span.node == locator.node
                    && locator.offset >= span.start
                    && locator.offset < span.end
                {
                    let offset = preceding + (locator.offset - span.start) as usize;
                    if !atom.text.is_char_boundary(offset) {
                        return None;
                    }
                    let count = atom.text[offset..].chars().next()?.len_utf8();
                    return Some(Hit {
                        // Popup anchor only. No native glyph bounds for EPUB.
                        rect: Rect::from_min_max(position, position),
                        locator,
                        end: atom.locator_at(offset + count)?,
                        unit_id: layout::unit_id(chapter.id, index),
                        offset,
                        text: atom.text[offset..offset + count].to_owned(),
                    });
                }
                preceding += span.len();
            }
        }
        None
    }
    fn chromium_ranges(&self, start: Locator, end: Locator, chapter: usize) -> Vec<SourceRange> {
        let Some(content) = self.book.chapters.get(chapter) else {
            return Vec::new();
        };
        content
            .atoms()
            .iter()
            .flat_map(|atom| atom.sources.iter())
            .filter_map(|span| {
                let a = span.start_locator().max(start);
                let b = span.end_locator().min(end);
                (a < b && a.node == b.node).then_some(SourceRange {
                    chapter: span.chapter,
                    node: span.node,
                    start: a.offset,
                    end: b.offset,
                })
            })
            .collect()
    }
    fn follow_chromium_aux_link(
        &mut self,
        path: &str,
        fragment: Option<String>,
        position: Pos2,
        ctx: &egui::Context,
    ) {
        let href = format!(
            "/{}{}",
            path,
            fragment.map(|f| format!("#{f}")).unwrap_or_default()
        );
        self.request_book_link(
            self.book.chapters[self.chapter].id,
            href,
            false,
            position,
            ctx,
        );
    }
}

impl Drop for CefReader {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod auxiliary_tests {
    use super::{
        CountItem, CountPlanMessage, DeferredFrame, HitAction, LocationFlight, Locator, PageFlight,
        PendingHit, PositionAck, PrewarmAction, Revision, WarmPaneState, auxiliary_regions,
        confirmed_page, discover_count_items, next_document_revision, options, pane_target,
        prewarm_action, take_count_batch,
    };
    use eframe::egui::{self, Id, Pos2, Rect, TextStyle, vec2};

    fn count_item(chapter: usize) -> CountItem {
        CountItem {
            chapter,
            nodes: Vec::new(),
            url: format!("vobr://test/{chapter}.xhtml"),
            width: 600.,
            height: 800.,
            options: reader_renderer_cef::LayoutOptions::default(),
            known_starts: None,
        }
    }

    #[test]
    fn counter_batches_bound_each_surface_and_never_assign_a_chapter_twice() {
        use std::collections::{BTreeSet, VecDeque};
        let counted = vec![Some(vec![None]), None, None, None, None, None];
        let mut pending: VecDeque<_> = [0, 1, 1, 2, 3, 4, 5].into_iter().map(count_item).collect();
        let mut assigned = BTreeSet::from([2]);
        let first = take_count_batch(&mut pending, &counted, &mut assigned, 2);
        assert_eq!(
            first.iter().map(|item| item.chapter).collect::<Vec<_>>(),
            vec![1, 3]
        );
        let second = take_count_batch(&mut pending, &counted, &mut assigned, 2);
        assert_eq!(
            second.iter().map(|item| item.chapter).collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(assigned, BTreeSet::from([1, 2, 3, 4, 5]));
        assert!(pending.is_empty());
        assert!(take_count_batch(&mut pending, &counted, &mut assigned, 2).is_empty());
        pending.push_back(count_item(1));
        assert!(take_count_batch(&mut pending, &counted, &mut assigned, 0).is_empty());
        assert_eq!(pending.len(), 1, "no capacity cannot consume pending work");
    }

    #[test]
    fn chapter_discovery_delivers_progress_before_later_parsing_finishes_or_fails() {
        use std::sync::{atomic::AtomicU64, mpsc};
        use std::time::Duration;
        let (tx, rx) = mpsc::sync_channel(4);
        let (resume, wait) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let epoch = AtomicU64::new(7);
            discover_count_items(
                &[true, false, false],
                &epoch,
                7,
                |chapter| {
                    if chapter == 2 {
                        wait.recv().unwrap();
                        anyhow::bail!("later chapter failed");
                    }
                    Ok(count_item(chapter))
                },
                |message| {
                    tx.send(message)?;
                    Ok(())
                },
            )
        });
        let CountPlanMessage::Item(first) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("discovery cannot finish before its remaining chapters")
        };
        assert_eq!(
            first.chapter, 1,
            "cached chapter zero needs no duplicate parse"
        );
        assert!(rx.try_recv().is_err(), "later parsing is still blocked");
        resume.send(()).unwrap();
        assert!(
            worker
                .join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("later chapter")
        );
        assert!(
            matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
            "a partial plan must never publish Finished after an error"
        );
    }

    #[test]
    fn replacing_a_book_unblocks_bounded_discovery_without_joining_on_the_ui() {
        use std::sync::{atomic::AtomicU64, mpsc};
        use std::time::Duration;
        let (tx, rx) = mpsc::sync_channel(4);
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = discover_count_items(
                &[false; 100],
                &AtomicU64::new(1),
                1,
                |chapter| Ok(count_item(chapter)),
                |message| {
                    tx.send(message)?;
                    Ok(())
                },
            );
            done.send(result.is_err()).unwrap();
        });
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(CountPlanMessage::Item(_))
        ));
        drop(rx);
        assert!(
            completed.recv_timeout(Duration::from_secs(5)).unwrap(),
            "dropping a cancelled layout's receiver releases its producer"
        );
        worker.join().unwrap();
    }

    #[test]
    fn cancelled_discovery_never_emits_a_just_parsed_stale_chapter_or_finished() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let epoch = AtomicU64::new(3);
        let mut emitted = Vec::new();
        let result = discover_count_items(
            &[false],
            &epoch,
            3,
            |chapter| {
                epoch.store(4, Ordering::Relaxed);
                Ok(count_item(chapter))
            },
            |message| {
                emitted.push(message);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(emitted.is_empty());
        discover_count_items(
            &[true, true],
            &epoch,
            4,
            |_| panic!("known source pages need no chapter loading"),
            |message| {
                emitted.push(message);
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(emitted.as_slice(), [CountPlanMessage::Finished]));
    }

    #[test]
    fn queued_pages_use_the_new_confirmed_range_after_pagination_shrinks() {
        let mut flight = PageFlight::default();
        flight.begin(Revision(2), 8);
        let target = confirmed_page(8, 3);
        assert_eq!(target, 2);
        assert!(flight.supersede(Revision(3), target));
        assert_eq!(
            flight.position(Revision(2), 8, target, false),
            PositionAck::Stale
        );
        assert_eq!(confirmed_page(usize::MAX, 1), 0);
        assert_eq!(confirmed_page(2, 4), 2, "valid page targets remain exact");
    }

    #[test]
    fn pending_warm_reversal_waits_for_the_existing_browser_and_end_retains_it() {
        let pending = WarmPaneState {
            chapter: 5,
            loaded: false,
            ready: false,
            idle: false,
            has_frame: false,
        };
        assert_eq!(
            prewarm_action(Some(pending), Some(5)),
            PrewarmAction::Continue
        );
        for target in [4, 3, 2, 1] {
            assert_eq!(
                prewarm_action(Some(pending), Some(target)),
                PrewarmAction::PollPending
            );
        }
        let loaded = WarmPaneState {
            loaded: true,
            ..pending
        };
        assert_eq!(prewarm_action(Some(loaded), Some(1)), PrewarmAction::Reuse);
        assert_eq!(prewarm_action(None, Some(1)), PrewarmAction::Create);
        for existing in [None, Some(pending), Some(loaded)] {
            assert_eq!(prewarm_action(existing, None), PrewarmAction::Retain);
        }
    }

    #[test]
    fn matching_warm_chapter_is_promoted_only_after_loaded_layout_and_paint_settle() {
        for flags in 0..16 {
            let state = WarmPaneState {
                chapter: 1,
                loaded: flags & 1 != 0,
                ready: flags & 2 != 0,
                idle: flags & 4 != 0,
                has_frame: flags & 8 != 0,
            };
            assert_eq!(state.can_promote(1), flags == 15);
            assert!(
                !state.can_promote(0),
                "a ready different chapter is never promoted"
            );
        }
    }

    #[test]
    fn legacy_image_display_and_counter_options_use_the_same_atomic_geometry() {
        let plate = reader_core::parse_html(
            "<html><body><div><img class='plate' src='page.jpeg'/></div></body></html>",
            0,
            "page.xhtml",
            ".plate{width:977px;height:1280px;margin:0}",
        )
        .unwrap();
        let settings = reader_library::Settings::default();
        let palette = crate::theme::Palette::for_settings(&settings);
        let layout = options(&plate, &settings, palette, "");
        assert!(matches!(layout.flow, reader_renderer_cef::Flow::Fixed));
        assert_eq!(layout.fixed_viewport, Some([977., 1280.]));
        assert_eq!(
            layout.fixed_horizontal_align, 0,
            "single artwork is centered"
        );
        assert_eq!(
            crate::pagination::known_chromium_page_starts(&plate)
                .unwrap()
                .len(),
            1
        );

        let glyph = reader_core::parse_html(
            "<html><body><img src='gaiji.png' width='24' height='24'/></body></html>",
            0,
            "glyph.xhtml",
            "",
        )
        .unwrap();
        let inline = options(&glyph, &settings, palette, "");
        assert!(matches!(inline.flow, reader_renderer_cef::Flow::Reflowable));
        assert!(inline.fixed_viewport.is_none());
    }

    #[test]
    fn reused_document_revisions_never_reuse_a_prior_chapter_or_dpi_revision() {
        let mut revision = Revision(9);
        for settings in [2, 2, 40, 3] {
            let previous = revision;
            revision = next_document_revision(revision, settings);
            assert!(revision.0 > previous.0);
            assert!(revision.0 > settings);
        }
    }

    #[test]
    fn image_spreads_keep_distinct_document_and_page_targets_in_both_directions() {
        for first_slot in [0, 1] {
            let image = crate::reading_surface::ChapterSpread {
                first: 12,
                second: Some(13),
                columns: 2,
                first_slot,
                gap: 0.,
            };
            assert_eq!(pane_target(image, 0, 7), (12, 7));
            assert_eq!(pane_target(image, 1, 7), (13, 0));
            let text = crate::reading_surface::ChapterSpread {
                second: None,
                ..image
            };
            assert_eq!(pane_target(text, 1, 7), (12, 8));
        }
    }

    #[test]
    fn delayed_hit_cannot_target_a_different_operation_page_or_chapter() {
        let request = PendingHit {
            id: 32,
            action: HitAction::Speak,
            position: Pos2::ZERO,
            revision: Revision(2),
            chapter: 5,
            page: 9,
        };
        assert!(request.matches(32, Revision(2), 5, 9));
        assert!(!request.matches(31, Revision(2), 5, 9));
        assert!(!request.matches(32, Revision(1), 5, 9));
        assert!(!request.matches(32, Revision(2), 6, 9));
        assert!(!request.matches(32, Revision(2), 5, 8));
    }

    #[test]
    fn playback_locations_serialize_and_keep_only_the_latest_word() {
        let at = |offset| Locator {
            chapter: 0,
            node: 12,
            offset,
        };
        let mut flight = LocationFlight::default();
        flight.queue_follow(at(0));
        let first = flight.next_follow().unwrap();
        for offset in (3..=300).step_by(3) {
            flight.queue_follow(at(offset));
            assert!(
                flight.next_follow().is_none(),
                "only one Locate may be in flight"
            );
            assert_eq!(flight.current, Some(first));
        }
        assert_eq!(flight.pending_follow, Some(at(300)));
        assert!(flight.complete(first.id + 99, first.location).is_none());
        assert_eq!(flight.complete(first.id, first.location), Some(first));
        let latest = flight.next_follow().unwrap();
        assert_eq!(latest.location, at(300));
        // A delayed response cannot settle the new word, even on the same page.
        assert!(flight.complete(first.id, first.location).is_none());
        assert_eq!(flight.current, Some(latest));
        assert_eq!(flight.complete(latest.id, latest.location), Some(latest));
        assert!(flight.complete(latest.id, latest.location).is_none());
        flight.queue_follow(latest.location);
        assert!(
            flight.next_follow().is_none(),
            "unchanged ranges must not navigate again"
        );
    }

    #[test]
    fn stop_during_delayed_follow_preserves_last_paint_and_seeks_the_latest_word() {
        let at = |offset| Locator {
            chapter: 3,
            node: 19,
            offset,
        };
        let mut flight = LocationFlight::default();
        let painted = flight.begin(at(0), true);
        flight.complete(painted.id, at(0)).unwrap();
        let late = flight.begin(at(3), true);
        assert_eq!(flight.saveable(true, false), Some(at(0)));
        assert_eq!(flight.stopped_target(), Some(at(3)));
        flight.queue_follow(at(9));
        let final_word = flight.stopped_target().unwrap();
        assert_eq!(final_word, at(9));
        flight.cancel_follow();
        let restore = flight.begin(final_word, false);
        assert!(flight.complete(late.id, at(3)).is_none());
        assert!(flight.saveable(true, false).is_none());
        flight.complete(restore.id, at(9)).unwrap();
        assert!(flight.saveable(false, true).is_none());
        assert_eq!(flight.saveable(false, false), Some(at(9)));
        assert!(flight.stopped_target().is_none());
    }

    #[test]
    fn manual_restore_and_reflow_never_reuse_an_old_location_acknowledgement() {
        let location = Locator {
            chapter: 2,
            node: 8,
            offset: 3,
        };
        let mut flight = LocationFlight::default();
        let old = flight.begin(location, true);
        flight.cancel();
        let restore = flight.begin(location, false);
        assert_ne!(old.id, restore.id);
        assert!(flight.complete(old.id, old.location).is_none());
        assert_eq!(flight.current, Some(restore));
        let later_word = Locator {
            offset: 9,
            ..location
        };
        flight.queue_follow(later_word);
        assert!(
            !flight.cancel_follow(),
            "turning follow off must preserve a manual restore"
        );
        assert_eq!(flight.current, Some(restore));
        assert!(flight.pending_follow.is_none());
        assert!(flight.complete(restore.id, restore.location).is_some());
        flight.queue_follow(later_word);
        let follow = flight.next_follow().unwrap();
        assert!(flight.cancel_follow());
        assert!(flight.complete(follow.id, follow.location).is_none());
    }

    #[test]
    fn repeated_reflows_keep_the_exact_source_until_numeric_navigation() {
        let source = Locator {
            chapter: 2,
            node: 110,
            offset: 9,
        };
        let mut flight = LocationFlight::default();
        for _ in 0..4 {
            let request = flight.begin(source, false);
            assert_eq!(flight.reflow_target(false), Some(source));
            flight.complete(request.id, source).unwrap();
            assert!(!flight.cancel_follow());
            assert_eq!(flight.reflow_target(true), Some(source));
            assert_eq!(flight.reflow_target(false), None);
            flight.cancel();
        }
        assert_eq!(flight.reflow_target(true), None);
    }

    #[test]
    fn returning_to_the_current_source_cancels_an_obsolete_pending_word() {
        let location = Locator {
            chapter: 0,
            node: 3,
            offset: 0,
        };
        let mut flight = LocationFlight::default();
        let current = flight.begin(location, true);
        flight.queue_follow(Locator {
            offset: 3,
            ..location
        });
        flight.queue_follow(location);
        assert!(flight.pending_follow.is_none());
        assert!(flight.complete(current.id, location).is_some());
        assert!(flight.next_follow().is_none());
    }

    #[test]
    fn delayed_paint_cannot_publish_page_zero_or_lose_a_same_page_highlight() {
        let mut frame = DeferredFrame::default();
        let mut flight = PageFlight::default();
        let revision = Revision(4);
        flight.begin(revision, 3);
        for generation in [7, 8, 9] {
            assert!(!flight.finish_paint(generation, Some(6)));
            assert!(!frame.publish(true, flight.target.is_none()));
        }
        assert_eq!(
            flight.position(Revision(3), 3, 3, false),
            PositionAck::Stale
        );
        assert_eq!(flight.position(revision, 3, 3, false), PositionAck::Fresh);
        assert!(!flight.finish_paint(9, Some(9)));
        assert!(!frame.publish(false, flight.target.is_none()));
        assert!(flight.finish_paint(10, Some(9)));
        assert!(frame.publish(true, flight.target.is_none()));
        assert!(!frame.publish(true, false));
        assert!(frame.publish(false, true));
        assert!(!frame.publish(false, true));
    }

    #[test]
    fn page_flight_waits_for_matching_position_and_a_post_ack_frame() {
        let revision = Revision(7);
        let mut flight = PageFlight::default();
        flight.begin(revision, 2);
        assert!(flight.awaiting_position());
        assert!(!flight.finish_paint(20, Some(10)));
        assert_eq!(flight.target, Some((revision, 2)));
        assert_eq!(flight.position(revision, 0, 2, false), PositionAck::Stale);
        assert_eq!(
            flight.position(Revision(6), 2, 2, false),
            PositionAck::Stale
        );
        assert!(flight.awaiting_position());
        assert_eq!(flight.position(revision, 2, 2, false), PositionAck::Fresh);
        assert!(!flight.awaiting_position());
        assert_eq!(flight.target, Some((revision, 2)));
        // The acknowledgement raises the barrier past natural paints that
        // were already imported; equality never releases the next turn.
        assert!(!flight.finish_paint(20, Some(20)));
        assert_eq!(
            flight.position(revision, 2, 2, false),
            PositionAck::Duplicate
        );
        assert!(flight.finish_paint(21, Some(20)));
        assert!(flight.target.is_none());
        assert_eq!(
            flight.position(revision, 2, 2, false),
            PositionAck::Duplicate
        );
        // A delayed drain containing the initial page must not roll back the
        // completed target or arm another paint while no Page is in flight.
        assert_eq!(flight.position(revision, 0, 2, false), PositionAck::Stale);
    }

    #[test]
    fn cancelled_page_flight_cannot_ack_a_new_revision_or_position_request() {
        let mut flight = PageFlight::default();
        flight.begin(Revision(7), 2);
        flight.cancel();
        flight.begin(Revision(8), 3);
        assert_eq!(
            flight.position(Revision(7), 2, 3, false),
            PositionAck::Stale
        );
        assert_eq!(
            flight.position(Revision(8), 3, 3, false),
            PositionAck::Fresh
        );
        flight.cancel();
        // Fragment cancels the numeric target, whose result page is not
        // known until Position arrives. Even the same page needs a fresh paint.
        assert_eq!(flight.position(Revision(8), 3, 0, true), PositionAck::Fresh);
        assert_eq!(
            flight.position(Revision(8), 3, 3, false),
            PositionAck::Duplicate
        );
        assert!(flight.finish_paint(11, Some(10)));
        flight.begin(Revision(8), 3);
        assert_eq!(
            flight.position(Revision(8), 3, 3, false),
            PositionAck::Fresh
        );
        assert_eq!(
            flight.position(Revision(8), 3, 3, false),
            PositionAck::Duplicate
        );
    }

    #[test]
    fn five_page_flights_each_arm_exactly_one_paint_despite_duplicate_replies() {
        let revision = Revision(4);
        let mut flight = PageFlight::default();
        let mut armed = Vec::new();
        for page in 1..=5 {
            flight.begin(revision, page);
            let barrier = page as u64 * 10;
            assert!(!flight.finish_paint(barrier, Some(barrier - 1)));
            for _ in 0..3 {
                if flight.position(revision, page, page, false) == PositionAck::Fresh {
                    armed.push(page);
                }
            }
            assert_eq!(flight.target, Some((revision, page)));
            assert!(!flight.finish_paint(barrier, Some(barrier)));
            assert!(flight.finish_paint(barrier + 1, Some(barrier)));
            assert_eq!(
                flight.position(revision, page, page, false),
                PositionAck::Duplicate
            );
        }
        assert_eq!(armed, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn main_and_auxiliary_reverse_to_the_host_page_still_send_a_superseding_page() {
        for pane in ["main", "auxiliary"] {
            let revision = Revision(9);
            let mut flight = PageFlight::default();
            assert_eq!(flight.position(revision, 0, 0, false), PositionAck::Fresh);
            assert!(flight.finish_paint(2, Some(1)));
            flight.begin(revision, 2);
            // Host still says zero while Page 2 can already be executing.
            assert!(flight.supersede(revision, 0), "{pane}");
            assert!(flight.needs_page(0, 0), "{pane} must send Page 0");
            assert_eq!(flight.position(revision, 2, 0, false), PositionAck::Stale);
            flight.begin(revision, 0);
            assert!(!flight.force_page_sync);
            assert!(!flight.needs_page(0, 0));
            assert!(!flight.finish_paint(10, Some(2)));
            assert_eq!(flight.position(revision, 0, 0, false), PositionAck::Fresh);
            assert_eq!(
                flight.position(revision, 0, 0, false),
                PositionAck::Duplicate
            );
            assert!(flight.finish_paint(11, Some(10)));
            assert!(!flight.needs_page(0, 0));
        }
    }

    #[test]
    fn non_numeric_navigation_cancels_forced_page_resynchronization() {
        for navigation in ["configure", "resize", "locate", "fragment"] {
            let mut flight = PageFlight::default();
            flight.begin(Revision(2), 2);
            assert!(flight.supersede(Revision(2), 0));
            assert!(flight.needs_page(0, 0));
            flight.cancel();
            assert!(!flight.force_page_sync, "{navigation}");
            assert!(!flight.needs_page(0, 0), "{navigation}");
        }
    }

    #[test]
    fn auxiliary_window_does_not_expand_between_frames() {
        for body_size in [14., 28.] {
            let ctx = egui::Context::default();
            ctx.global_style_mut(|style| {
                style.spacing.item_spacing = vec2(10., 10.);
                style.spacing.button_padding = vec2(12., 7.);
                style.text_styles.get_mut(&TextStyle::Body).unwrap().size = body_size;
                style.text_styles.get_mut(&TextStyle::Button).unwrap().size = 11.;
            });
            let mut initial = None;
            for frame in 0..60 {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1600., 1200.))),
                    time: Some(frame as f64 / 8.),
                    ..Default::default()
                };
                let mut window_size = None;
                ctx.run_ui(input, |_| {
                    let window = egui::Window::new("Supplement")
                        .id(Id::unique("linked-auxiliary-document"))
                        .default_size(vec2(620., 600.))
                        .min_size(vec2(360., 260.))
                        .constrain(true)
                        .collapsible(false)
                        .show(&ctx, |ui| {
                            let (page, _, mut footer) = auxiliary_regions(ui);
                            let footer_rect = footer.max_rect();
                            let _ = footer.button("Previous page");
                            footer.label("38 / 113");
                            let _ = footer.button("Next page");
                            assert!(page.bottom() < footer_rect.top());
                            assert!(ui.min_rect().bottom() <= footer_rect.bottom() + 0.1);
                            assert!(footer.min_rect().bottom() <= footer_rect.bottom() + 0.1);
                        })
                        .unwrap();
                    window_size = Some(window.response.rect.size());
                })
                .drop_without_applying_deltas();
                // Allow the initial sizing/font pass to settle, then check the
                // same interactive Window repeatedly without user resizing.
                if frame == 4 {
                    initial = window_size;
                } else if frame > 4 {
                    let size = window_size.unwrap();
                    assert!(
                        (size - initial.unwrap()).length() <= 0.1,
                        "window grew without user input: {:?} -> {size:?}",
                        initial.unwrap()
                    );
                }
            }
        }
    }
}
