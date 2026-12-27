//! Shared rendering contracts for the five independent studio regions.
pub mod actions;
pub mod autofill;
pub mod charts_render;
pub mod chrome;
pub mod clipboard;
pub mod filter_sort;
pub mod find_names;
pub mod format_inspector;
pub mod formula_catalog;
pub mod formula_ux;
pub mod geom;
pub mod grid_pixel;
pub mod layout;
pub mod popovers;
pub mod print_preview;
pub mod review_drawer;
pub mod rules_ui;
pub mod text_ui;

pub const SLOT_TOP: usize = 0;
pub const SLOT_LEFT: usize = 1;
pub const SLOT_GRID: usize = 2;
pub const SLOT_SHEET_TABS: usize = 3;
pub const SLOT_STATUS: usize = 4;
pub const SLOT_KITTY_BASES: [u32; 5] = [15000, 15200, 4300, 15400, 15600];

/// Theme picker strings shared by the pixel and text cards.
const THEME_LABELS: ThemePickerLabels<'static> = ThemePickerLabels {
    title: "Theme",
    filter_placeholder: "/ Filter themes",
    footer: "↑↓ Preview · Enter Apply · Esc Cancel",
    light_tag: "Light",
    dark_tag: "Dark",
};

/// Reuse the shaping and glyph caches across regions and frames.
pub struct StudioFonts {
    pub fonts: cosmic_text::FontSystem,
    pub swash: cosmic_text::SwashCache,
    /// Shaped fixed chrome and header labels. Bump `font_gen` whenever `fonts` changes.
    pub text_cache: TextShapeCache,
    pub font_gen: u64,
    /// Shaped cell text, kept apart so scrolling cells do not evict the labels.
    pub cell_text_cache: TextShapeCache,
    /// What the text of the last grid frame is missing.
    pub glyphs: crate::fonts::FrameGlyphs,
}

/// The fixed-label shaping cache with the font generation its entries belong to.
pub type LabelCache<'a> = (&'a mut TextShapeCache, u64);

impl Default for StudioFonts {
    fn default() -> Self {
        Self {
            fonts: crate::fonts::system(),
            swash: cosmic_text::SwashCache::new(),
            text_cache: TextShapeCache::default(),
            font_gen: 0,
            cell_text_cache: TextShapeCache::default(),
            glyphs: Default::default(),
        }
    }
}

mod input;

use crate::{
    cli::{InteractiveLaunch, ProtocolArg, UiFlags},
    ops::{self, WorkbookSession},
};
use anyhow::Result;
use bitefoundry_media::{
    color_to_rgb, probe_terminal_graphics_caps_with_passthrough,
    refresh_cell_pixel_size_with_passthrough, PixelLayerTracker, TerminalGraphicsCaps,
    TerminalImageProtocol as Protocol,
};
use bitefoundry_pixel_ui::{
    paint_theme_picker_card_pixel, shadow_pad_rect, theme_picker_card_rect, DrawCtx,
    PixelCompositor, RegionSpec, StudioPalette, TextShapeCache, ThemePickerLabels, Toast,
    THEME_PICKER_SCRIM,
};
use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_serve::studio_bridge::GotoRequest;
use bitefoundry_theme::{builtin_theme, editorial_dark, SemanticStyles};
use bitefoundry_tui_chrome::{
    is_safe_terminal_area, refresh_cell_px_paused, write_chrome, Editor, EventReader, FramePacer,
    SyncGuard, TerminalGuard, TerminalOptions, ToastLevel, ToastQueue, BATCH_EVENT_CAP,
    BATCH_TIME_CAP, FRAME_MIN_INTERVAL,
};
use bitefoundry_tui_mouse::HitMap;
use geom::{GridGeom, ModalView, StudioFrameView, StudioHit, StudioUiState};
use layout::StudioLayout;
use ratatui::{
    buffer::Buffer,
    crossterm::{
        event::{Event, MouseEventKind},
        terminal,
    },
    layout::Rect,
    Frame,
};
use std::{
    io::{self, Write},
    path::Path,
    sync::mpsc::RecvTimeoutError,
    time::Instant,
};

fn chart_builder(
    book: &WorkbookSession,
) -> impl Fn(&bitefoundry_xlsx::ChartInfo, f32, f32) -> crate::export::scene::ChartScene + '_ {
    let id = book.position.active_sheet_id;
    move |c, w, h| {
        charts_render::build_chart_scene(
            book.workbook(),
            id,
            c,
            &book
                .chart_display(id, &c.id)
                .unwrap_or(bitefoundry_xlsx::charts::ChartDisplay {
                    plot_visible_only: true,
                    data_labels: false,
                }),
            w,
            h,
        )
    }
}

fn studio_palette(styles: &SemanticStyles) -> StudioPalette {
    StudioPalette::from_semantic(styles, !styles.tokens().is_light)
}

type FileResults = (
    Vec<std::path::PathBuf>,
    Vec<crate::index::SearchHit>,
    Option<String>,
);
enum StudioEvent {
    Terminal(Event),
    Files(u64, Result<FileResults>),
    /// A background index update failed.
    IndexWarning(String),
    /// The open file may have changed on disk.
    ExternalChange,
    /// An agent asks to show a range.
    Goto(GotoRequest),
}

type IndexJob = Box<dyn FnOnce() + Send>;

/// Runs index updates and file searches one at a time, in the order they were asked for.
#[derive(Default)]
struct IndexWorker {
    tx: Option<std::sync::mpsc::Sender<IndexJob>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl IndexWorker {
    fn run(&mut self, job: IndexJob) {
        let tx = self.tx.get_or_insert_with(|| {
            let (tx, jobs) = std::sync::mpsc::channel::<IndexJob>();
            self.handle = Some(std::thread::spawn(move || {
                jobs.into_iter().for_each(|f| f())
            }));
            tx
        });
        // The worker only stops after this sender is dropped.
        tx.send(job).expect("index worker running");
    }
}

impl Drop for IndexWorker {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
pub struct StudioApp {
    pub index_path: std::path::PathBuf,
    generation: u64,
    events: Option<std::sync::mpsc::Sender<(Instant, StudioEvent)>>,
    index_worker: IndexWorker,
    print_temps: Vec<tempfile::TempPath>,
    pub session: WorkbookSession,
    pub ui: StudioUiState,
    pub text_ui: bool,
    pub quit: bool,
    pub toasts: ToastQueue,
    pub hits: HitMap<StudioHit>,
    pub geom: GridGeom,
    editor: Editor,
    fonts: Option<StudioFonts>,
    pub clipboard: Box<dyn clipboard::ClipboardIo>,
    pub osc52: Box<dyn Write>,
    input: input::Input,
    live: input::live::Live,
    styles: SemanticStyles,
    palette: StudioPalette,
    area: Rect,
    protocol: ProtocolArg,
    overlay: geom::SheetOverlay,
    /// Names the characters the last pixel frame could only draw as empty boxes.
    glyph_notice: Option<String>,
}

impl StudioApp {
    pub fn blank() -> Result<Self> {
        Self::launch(InteractiveLaunch::Blank {
            open_files_drawer: false,
            ui: UiFlags::default(),
        })
    }

    pub fn open(path: &Path, styles: SemanticStyles) -> Result<Self> {
        Ok(Self::new(
            WorkbookSession::open(path)?,
            styles,
            UiFlags::default(),
        ))
    }

    fn new(session: WorkbookSession, styles: SemanticStyles, flags: UiFlags) -> Self {
        let mut ui = StudioUiState::from_session(&session);
        ui.hangul = flags.ko;
        Self {
            session,
            index_path: crate::index::default_db_path(),
            events: None,
            index_worker: IndexWorker::default(),
            generation: 0,
            print_temps: vec![],
            ui,
            text_ui: flags.text_ui || flags.protocol == ProtocolArg::Halfblock,
            protocol: flags.protocol,
            quit: false,
            toasts: ToastQueue::new(),
            hits: HitMap::new(),
            geom: GridGeom::default(),
            editor: Editor::new(flags.ko),
            fonts: None,
            clipboard: Box::<clipboard::OsClipboard>::default(),
            osc52: Box::new(io::stdout()),
            input: input::Input::default(),
            live: input::live::Live::new(flags.no_bridge),
            palette: studio_palette(&styles),
            styles,
            area: Rect::ZERO,
            overlay: geom::SheetOverlay::default(),
            glyph_notice: None,
        }
    }

    /// Re-read the active sheet's overlays only after the workbook, sheet or view changed.
    fn prepare_overlay_cache(&mut self, id: u32, view_mode: geom::ViewMode) {
        let page_break = view_mode == geom::ViewMode::PageBreak;
        if self.overlay.key == Some((self.session.generation(), id, page_break)) {
            return;
        }
        let (overlay, warning) = geom::SheetOverlay::load(&self.session, id, page_break);
        self.overlay = overlay;
        if let Some(warning) = warning {
            self.toasts.warn(warning);
        }
    }

    /// Repaints the whole studio in `styles`, as the theme picker previews and restores.
    fn set_styles(&mut self, styles: SemanticStyles) {
        self.palette = studio_palette(&styles);
        self.styles = styles;
    }

    pub fn launch(launch: InteractiveLaunch) -> Result<Self> {
        use InteractiveLaunch::*;
        let (session, flags, files) = match launch {
            Blank {
                open_files_drawer,
                ui,
            } => (WorkbookSession::blank()?, ui, open_files_drawer),
            OpenFile { path, ui } => (WorkbookSession::open(&path)?, ui, false),
            CreateAndOpen { path, ui } => {
                ops::new_workbook(&ops::PathScope::default().write_target(&path)?)?;
                (WorkbookSession::open(&path)?, ui, false)
            }
        };
        let theme = builtin_theme("editorial-auto").unwrap_or_else(editorial_dark);
        let mut app = Self::new(session, SemanticStyles::new(theme), flags);
        if files {
            app.execute(actions::ActionId::ViewToggleFilesDrawer);
        }
        Ok(app)
    }

    #[allow(clippy::too_many_arguments)]
    fn view<'a>(
        session: &'a WorkbookSession,
        ui: &'a StudioUiState,
        layout: StudioLayout,
        palette: &'a StudioPalette,
        styles: &'a SemanticStyles,
        toasts: &'a ToastQueue,
        input: &input::Input,
        live: &input::live::Live,
        overlay: &'a geom::SheetOverlay,
    ) -> StudioFrameView<'a> {
        let mut v =
            StudioFrameView::from_parts_with(session, ui, layout, palette, styles, Some(overlay));
        if ui.mode != geom::EditMode::Ready || ui.focus == geom::FocusArea::NameBox {
            v.undo_label = (!input.undo.is_empty()).then_some("Typing");
            v.redo_label = (!input.redo.is_empty()).then_some("Typing");
        }
        v.resize = input.resize_preview();
        v.hover = input.hover;
        v.phase = input.phase;
        v.ghost = input.ghost;
        v.filter_index = input.filter_index;
        v.toast = live.message(toasts);
        v
    }

    fn render_text(&mut self, buf: &mut Buffer) -> Option<(u16, u16)> {
        self.area = buf.area;
        self.prepare_overlay_cache(self.session.position.active_sheet_id, self.ui.view_mode);
        let mut view = Self::view(
            &self.session,
            &self.ui,
            StudioLayout::compute(self.area, &self.ui),
            &self.palette,
            &self.styles,
            &self.toasts,
            &self.input,
            &self.live,
            &self.overlay,
        );
        if !view.view.col_widths.is_empty() || !view.view.row_heights.is_empty() {
            view.mdw = Some(popovers::measure_mdw(
                &mut self.fonts.get_or_insert_with(StudioFonts::default).fonts,
                &self.session.normal_font_spec(),
            ));
        }
        text_ui::render_text(
            buf,
            self.area,
            &view,
            &mut self.editor,
            &mut self.geom,
            &mut self.hits,
        )
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        if let Some(pos) = self.render_text(frame.buffer_mut()) {
            frame.set_cursor_position(pos);
        }
    }

    fn paint_pixel_regions(
        &mut self,
        compositor: &mut PixelCompositor<5>,
        protocol: Protocol,
        cell: (u16, u16),
    ) -> Option<PixelPaintOutcome> {
        let layout = StudioLayout::compute(self.area, &self.ui);
        let rects = [
            layout.top,
            layout.left,
            layout.grid,
            layout.sheet_tabs,
            layout.status,
        ];
        let specs = std::array::from_fn(|i| RegionSpec {
            rect: rects[i],
            background: self.palette.chrome_bg,
            kitty_base: SLOT_KITTY_BASES[i],
        });
        if !compositor.layout(specs, cell) {
            return None;
        }
        self.prepare_overlay_cache(self.session.position.active_sheet_id, self.ui.view_mode);
        let mut view = Self::view(
            &self.session,
            &self.ui,
            layout,
            &self.palette,
            &self.styles,
            &self.toasts,
            &self.input,
            &self.live,
            &self.overlay,
        );
        let fonts = self.fonts.get_or_insert_with(StudioFonts::default);
        view.mdw = Some(popovers::measure_mdw(
            &mut fonts.fonts,
            &self.session.normal_font_spec(),
        ));
        let mut cursor = None;
        for (slot, area) in rects.into_iter().enumerate() {
            if area.is_empty() {
                continue;
            }
            let region = compositor.region_mut(slot);
            let safe_height = region.safe_height(protocol);
            let mut surf = region.surface();
            let mut ctx = DrawCtx {
                surf: &mut surf,
                palette: view.palette,
                fonts: &mut fonts.fonts,
                swash: &mut fonts.swash,
            };
            let labels = (&mut fonts.text_cache, fonts.font_gen);
            let hits = &mut self.hits;
            match slot {
                SLOT_TOP => {
                    cursor = chrome::render_top(
                        &mut ctx,
                        labels,
                        area,
                        cell,
                        &view,
                        &mut self.editor,
                        hits,
                    )
                }
                SLOT_LEFT => chrome::render_left(&mut ctx, labels, area, cell, &view, hits),
                SLOT_GRID => {
                    fonts.glyphs.begin();
                    cursor = grid_pixel::render_grid_cached(
                        &mut ctx,
                        labels,
                        (&mut fonts.cell_text_cache, fonts.font_gen),
                        area,
                        cell,
                        safe_height,
                        &view,
                        &mut self.editor,
                        &mut self.geom,
                        self.input.scroll_state(),
                        &mut fonts.glyphs,
                        hits,
                    )
                    .or(cursor);
                    let glyphs = &mut fonts.glyphs;
                    grid_pixel::pixel_overlays(&mut ctx, &view, &self.geom, glyphs, hits);
                    self.glyph_notice = glyphs.warning().map(|w| w.notice());
                    let clean = matches!(view.external_status, ops::ExternalChangeStatus::Clean);
                    if let (Some(message), None, true) = (&self.glyph_notice, view.toast, clean) {
                        // One line over the column headers. It takes no clicks from them.
                        let covered = layout.drawer_overlay.map_or(0, |d| d.width);
                        let row = Rect::new(area.x + covered, area.y, area.width - covered, 1);
                        let level = ToastLevel::Warning;
                        Toast { message, level }.render(&mut ctx, area, cell, row);
                    }
                }
                SLOT_SHEET_TABS => {
                    chrome::render_sheet_tabs(&mut ctx, labels, area, cell, &view, hits)
                }
                SLOT_STATUS => chrome::render_status(&mut ctx, labels, area, cell, &view, hits),
                _ => unreachable!(),
            }
        }
        if let Some(rect) = layout.drawer_overlay.filter(|r| !r.is_empty()) {
            if !compositor.composite_overlay(rect, |surf| {
                let mut surf = surf;
                let mut ctx = DrawCtx {
                    surf: &mut surf,
                    palette: view.palette,
                    fonts: &mut fonts.fonts,
                    swash: &mut fonts.swash,
                };
                let labels = (&mut fonts.text_cache, fonts.font_gen);
                chrome::render_drawer_overlay(&mut ctx, labels, rect, cell, &view, &mut self.hits)
            }) {
                return None;
            }
        }
        let mut cut = view.modal.map(|m| text_ui::modal_rect(self.area, m));
        if let Some(ModalView::ThemePicker(picker)) = view.modal {
            // Dim every region, then copy only the card and its shadow; past the surface
            // limit the text card is cut in.
            let area = self.area;
            let state = &picker.state;
            let card = theme_picker_card_rect(area, state.filtered.len());
            let pad = shadow_pad_rect(card, area, cell);
            let mut painted = None;
            let composited = !card.is_empty()
                && compositor.composite_overlay_scrim(pad, THEME_PICKER_SCRIM, |surf| {
                    let mut surf = surf;
                    let mut ctx = DrawCtx {
                        surf: &mut surf,
                        palette: view.palette,
                        fonts: &mut fonts.fonts,
                        swash: &mut fonts.swash,
                    };
                    painted = Some(paint_theme_picker_card_pixel(
                        &mut ctx,
                        pad,
                        area,
                        cell,
                        state,
                        picker.hover,
                        &THEME_LABELS,
                    ));
                });
            if let (true, Some((layout, caret))) = (composited, painted) {
                self.hits.push(layout.modal_area, StudioHit::ModalArea);
                self.hits.push(layout.filter_area, StudioHit::ModalFilter);
                for (i, row) in layout.row_rects {
                    self.hits.push(row, StudioHit::ModalItem(i));
                }
                cursor = caret;
                cut = None;
            }
        }
        // The text modal is written over the emitted pixels with this frame's view.
        let modal_buf = cut.filter(|r| is_safe_terminal_area(*r)).map(|rect| {
            let mut buf = Buffer::empty(rect);
            cursor = text_ui::render_modal(&mut buf, rect, &view, &mut self.editor, &mut self.hits);
            buf
        });
        Some(PixelPaintOutcome {
            cursor,
            modal_cut: cut,
            modal_buf,
        })
    }

    /// Composite all five HiDPI studio regions into one contiguous RGBA image.
    pub fn render_pixel_rgba(
        &mut self,
        area: Rect,
        cell: (u16, u16),
    ) -> Option<(u32, u32, Vec<u8>)> {
        if area.is_empty() || cell.0 == 0 || cell.1 == 0 {
            return None;
        }
        self.area = area;
        self.hits.clear();
        self.geom = GridGeom::default();
        self.editor.cursor = None;
        let mut compositor = PixelCompositor::<5>::default();
        self.paint_pixel_regions(&mut compositor, Protocol::Kitty, cell)?;
        let total_w = u32::from(area.width).checked_mul(u32::from(cell.0))?;
        let total_h = u32::from(area.height).checked_mul(u32::from(cell.1))?;
        let mut out = Vec::with_capacity((total_w as usize) * (total_h as usize) * 4);
        for _ in 0..(total_w as usize) * (total_h as usize) {
            out.extend_from_slice(&self.palette.chrome_bg);
        }
        for slot in 0..5 {
            let region = compositor.region(slot);
            if region.rect.is_empty() {
                continue;
            }
            let rw = usize::from(region.rect.width) * usize::from(cell.0);
            let rh = usize::from(region.rect.height) * usize::from(cell.1);
            let ox = usize::from(region.rect.x - area.x) * usize::from(cell.0);
            let oy = usize::from(region.rect.y - area.y) * usize::from(cell.1);
            let src = region.present_rgba();
            let stride = (total_w as usize) * 4;
            let row_bytes = rw * 4;
            for y in 0..rh {
                let dst_start = (oy + y) * stride + ox * 4;
                let src_start = y * row_bytes;
                out[dst_start..dst_start + row_bytes]
                    .copy_from_slice(&src[src_start..src_start + row_bytes]);
            }
        }
        Some((total_w, total_h, out))
    }
}

struct PixelPaintOutcome {
    cursor: Option<(u16, u16)>,
    modal_cut: Option<Rect>,
    modal_buf: Option<Buffer>,
}

#[derive(Default)]
struct Display {
    compositor: PixelCompositor<5>,
    tracker: PixelLayerTracker,

    caps: TerminalGraphicsCaps,
    prev_modal_buf: Option<Buffer>,
    prev_text: Option<Buffer>,
    /// The background and ink `write_cells` diffed the previous buffers against.
    prev_defaults: Option<([u8; 4], [u8; 4])>,
}

impl Display {
    fn cleanup(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.compositor.delete_all_kitty(out)?;
        out.flush()?;
        self.prev_modal_buf = None;
        self.prev_text = None;
        self.prev_defaults = None;
        Ok(())
    }

    fn probe(&mut self, app: &mut StudioApp, probe: impl FnOnce() -> (TerminalGraphicsCaps, bool)) {
        let (caps, through) = probe();
        self.caps = caps;
        self.compositor.set_tmux_passthrough(through);
        app.text_ui = caps.protocol == Protocol::Halfblock;
        if app.text_ui {
            app.toasts.warn("No graphics reply. Using text view.");
        } else if let Err(e) =
            crate::fonts::ensure_usable(&app.fonts.get_or_insert_with(Default::default).fonts)
        {
            app.text_ui = true;
            app.toasts.warn(format!("Using text view: {e}"));
        }
    }

    fn paint(&mut self, app: &mut StudioApp, area: Rect, out: &mut impl Write) -> Result<()> {
        app.area = area;
        app.hits.clear();
        app.geom = GridGeom::default();
        if area.is_empty() {
            return Ok(());
        }
        app.editor.cursor = None;
        // A new theme changes the default colors, so no previous cell can be skipped.
        let defaults = (app.palette.chrome_bg, app.palette.ink);
        if self.prev_defaults != Some(defaults) {
            self.prev_text = None;
            self.prev_modal_buf = None;
            self.prev_defaults = Some(defaults);
        }
        if !app.text_ui && self.caps.protocol != Protocol::Halfblock && self.pixels(app, out)? {
            return Ok(());
        }
        if !app.text_ui {
            self.cleanup(out)?;
            app.text_ui = true;
            app.toasts
                .warn("Graphics unavailable at this size. Using text view.");
        }
        // Clip oversized text grids to the addressable Ratatui buffer.
        let area = Rect {
            height: area.height.min(u16::MAX / area.width),
            ..area
        };
        if is_safe_terminal_area(area) {
            let mut buf = Buffer::empty(area);
            let cursor = app.render_text(&mut buf);
            write_cells(out, &buf, self.prev_text.as_ref(), &app.palette)?;
            self.prev_text = Some(buf);
            place_cursor(out, cursor)?;
        }
        Ok(())
    }

    fn pixels(&mut self, app: &mut StudioApp, out: &mut impl Write) -> Result<bool> {
        let TerminalGraphicsCaps {
            protocol,
            cell_px: cell,
            ..
        } = self.caps;
        let Some(PixelPaintOutcome {
            cursor,
            modal_cut: cut,
            modal_buf,
        }) = app.paint_pixel_regions(&mut self.compositor, protocol, cell)
        else {
            return Ok(false);
        };
        self.compositor
            .emit(out, protocol, &mut self.tracker, cut.as_slice())?;
        if let Some(buf) = modal_buf {
            write_cells(out, &buf, self.prev_modal_buf.as_ref(), &app.palette)?;
            self.prev_modal_buf = Some(buf);
        } else {
            self.prev_modal_buf = None;
        }
        place_cursor(out, cursor)?;
        Ok(true)
    }
}

fn write_cells(
    out: &mut impl Write,
    buf: &Buffer,
    prev: Option<&Buffer>,
    p: &StudioPalette,
) -> io::Result<()> {
    let rgb = |[r, g, b, _]: [u8; 4]| (r, g, b);
    write_chrome(
        out,
        buf,
        prev.filter(|b| b.area == buf.area),
        rgb(p.chrome_bg),
        rgb(p.ink),
        color_to_rgb,
        sanitize_terminal_inline,
    )
}

fn place_cursor(out: &mut impl Write, cursor: Option<(u16, u16)>) -> io::Result<()> {
    if let Some((x, y)) = cursor {
        write!(out, "\x1b[{};{}H\x1b[?25h", y + 1, x + 1)
    } else {
        out.write_all(b"\x1b[?25l")
    }
}

fn next_loop_deadline(app: &StudioApp, frame: Option<Instant>) -> Option<Instant> {
    [
        frame,
        app.toasts.next_expiry(),
        app.input.burst_due,
        app.input.drag_due,
        app.input.search_due,
        app.input.ants_due,
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Whether `next` only supersedes `last`: another resize or hover, or an active drag
/// continuing with the same button and modifiers.
fn supersedes(last: &StudioEvent, next: &StudioEvent, drag_active: bool) -> bool {
    use StudioEvent::Terminal as T;
    match (last, next) {
        (T(Event::Resize(..)), T(Event::Resize(..))) => true,
        (T(Event::Mouse(a)), T(Event::Mouse(b))) => match (a.kind, b.kind) {
            (MouseEventKind::Moved, MouseEventKind::Moved) => true,
            (MouseEventKind::Drag(x), MouseEventKind::Drag(y)) => {
                drag_active && x == y && a.modifiers == b.modifiers
            }
            _ => false,
        },
        _ => false,
    }
}

/// Collapse the queued run that `first` supersedes into its latest `(receipt, event)`. The
/// first other event waits in `pending`. Keys, pastes, clicks, wheels, focus and file
/// results never merge, so paste-burst timing and ordering stay intact.
fn coalesce_queued(
    first: (Instant, StudioEvent),
    pending: &mut Option<(Instant, StudioEvent)>,
    drag_active: bool,
    deadline: Instant,
    mut try_next: impl FnMut() -> Option<(Instant, StudioEvent)>,
) -> (Instant, StudioEvent) {
    let mut last = first;
    // Only an event that would supersede its own repeat starts a run.
    if !supersedes(&last.1, &last.1, drag_active) {
        return last;
    }
    for _ in 1..BATCH_EVENT_CAP {
        if Instant::now() >= deadline {
            break;
        }
        let Some(next) = try_next() else { break };
        if !supersedes(&last.1, &next.1, drag_active) {
            *pending = Some(next);
            break;
        }
        last = next;
    }
    last
}

pub fn run_studio(launch: InteractiveLaunch) -> Result<()> {
    let mut guard = TerminalGuard::enter_with_options(TerminalOptions {
        mouse: false,
        focus_change: true,
        ..Default::default()
    })?;
    let mut app = StudioApp::launch(launch)?;
    app.input.bracketed_paste = guard.bracketed_paste_enabled();
    let mut display = Display::default();
    let pref = app.protocol.to_preference();
    let probe = || probe_terminal_graphics_caps_with_passthrough(pref);
    if !app.text_ui {
        display.probe(&mut app, probe);
    }
    guard.set_mouse_capture(true)?;
    // Timestamp at receipt so a slow image encode cannot merge separate keystrokes.
    let (tx, reader) = std::sync::mpsc::channel();
    app.events = Some(tx.clone());
    app.attach_live();
    app.remember(false);
    let events = EventReader::spawn(move |event| {
        tx.send((Instant::now(), StudioEvent::Terminal(event)))
            .is_ok()
    })?;
    let mut out = io::BufWriter::new(io::stdout());
    let result = (|| -> Result<()> {
        let mut pacer = FramePacer::new(FRAME_MIN_INTERVAL);
        let mut dirty = true;
        let (w, h) = terminal::size()?;
        let mut area = Rect::new(0, 0, w, h);
        let mut was_text = app.text_ui;
        let mut received = None;
        let mut pending: Option<(Instant, StudioEvent)> = None;
        let mut force_draw = false;
        while !app.quit {
            let now = Instant::now();
            // Drain already queued keys on their arrival timeline before timing out a burst.
            dirty |= app.tick(received.take().unwrap_or(now));
            if app.quit {
                break;
            }
            if app.text_ui != was_text {
                display.cleanup(&mut out)?;
                if !app.text_ui {
                    display.probe(&mut app, || {
                        refresh_cell_px_paused(Some(&events), &guard, probe)
                    });
                }
            }
            if guard.mouse_capture_enabled() != app.ui.mouse_captured {
                guard.set_mouse_capture(app.ui.mouse_captured)?;
            }
            // Repaint right after a resize, so the next key or click meets the new layout.
            let frame = if dirty && !force_draw {
                pacer.next_render_deadline(now)
            } else {
                None
            };
            let paint = dirty && frame.is_none();
            if paint {
                let sync = SyncGuard::begin()?;
                display.paint(&mut app, area, &mut out)?;
                out.flush()?;
                sync.finish()?;
                pacer.mark_rendered(now);
                dirty = false;
                force_draw = false;
            }
            was_text = app.text_ui;
            if paint && app.confirm_goto() {
                (dirty, force_draw) = (true, true);
                continue;
            }
            app.publish_selection();
            // A changed file or a goto waits until the input that arrived before it is handled.
            if pending.is_none() && app.live_due() {
                pending = reader.try_recv().ok();
                if pending.is_none() {
                    if app.run_live() {
                        (dirty, force_draw) = (true, true);
                    }
                    continue;
                }
            }
            let first = match pending.take() {
                Some(queued) => queued,
                None => match next_loop_deadline(&app, frame) {
                    Some(at) => {
                        match reader.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Ok(ev) => ev,
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(e) => return Err(e.into()),
                        }
                    }
                    None => reader.recv()?,
                },
            };
            let deadline = Instant::now() + BATCH_TIME_CAP;
            let (at, event) =
                coalesce_queued(first, &mut pending, app.is_drag_active(), deadline, || {
                    reader.try_recv().ok()
                });

            let event = match event {
                StudioEvent::Terminal(event) => event,
                StudioEvent::Files(g, paths) => {
                    received = Some(at);
                    dirty |= app.receive_files(g, paths);
                    continue;
                }
                StudioEvent::IndexWarning(warning) => {
                    app.toasts.warn(warning);
                    dirty = true;
                    continue;
                }
                StudioEvent::ExternalChange => {
                    received = Some(at);
                    app.live.check = true;
                    continue;
                }
                StudioEvent::Goto(request) => {
                    received = Some(at);
                    app.live.gotos.push_back(request);
                    continue;
                }
            };
            if let Event::Resize(w, h) = event {
                area = Rect::new(0, 0, w, h);
                display.cleanup(&mut out)?;
                if !was_text {
                    refresh_cell_px_paused(Some(&events), &guard, || {
                        refresh_cell_pixel_size_with_passthrough(
                            &mut display.caps,
                            display.compositor.tmux_passthrough(),
                        )
                    });
                }
                force_draw = true;
            }
            received = Some(at);
            dirty |= app.handle_at(event, at);
        }
        Ok(())
    })();
    let cleanup = display.cleanup(&mut out);
    drop(events);
    guard.restore()?;
    cleanup?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use actions::ActionId::*;
    use geom::ModalView;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Duration;

    const AREA: Rect = Rect::new(0, 0, 80, 24);

    fn frame(display: &mut Display, app: &mut StudioApp, area: Rect) -> String {
        let mut bytes = Vec::new();
        display.paint(app, area, &mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn missing_glyph_banner_names_what_the_grid_and_charts_draw() -> Result<()> {
        use bitefoundry_xlsx::{CellCoord, CellRange};
        use serde_json::json;
        // Private use characters that no font draws.
        let [seen, hidden, far, chart] = ['\u{10FFFD}', '\u{10FFFC}', '\u{10FFFA}', '\u{10FFFB}'];
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("book.xlsx");
        let scope = ops::PathScope::default();
        ops::new_workbook(&scope.write_target(&path)?)?;
        let edit = |edits: serde_json::Value| {
            let args = json!({"path":path,"edits":edits});
            ops::write::run_ops(&scope, "edit", &args).unwrap();
        };
        let set = |address: &str, text: String| {
            let value = json!({"type":"Text","value":text});
            json!({"op":"set","address":address,"value":value})
        };
        edit(json!([
            set("A1", format!("x {seen}")),
            set("A2", format!("x {hidden}")),
            set("A500", format!("x {far}")),
            set("B1", "1".into()),
            {"op":"rows","action":"hide","address":"A2"},
            {"op":"chart","action":"add","sheet":"Sheet1","type":"col",
             "options":{"title":format!("T {chart}")},
             "series":[{"name":"S","values_formula":"Sheet1!$B$1:$B$3"}],
             "anchor":{"from_col":2,"from_row":2,"to_col":7,"to_row":12}}
        ]));
        let open = || StudioApp::open(&path, SemanticStyles::new(editorial_dark()));
        let mut a = open()?;
        // The pixels of the first grid line and of the status line.
        let paint = |a: &mut StudioApp| {
            let pixels = a.render_pixel_rgba(AREA, (8, 16)).unwrap().2;
            let layout = StudioLayout::compute(AREA, &a.ui);
            let line = AREA.width as usize * 8 * 16 * 4;
            let at = |y: u16| pixels[y as usize * line..][..line].to_vec();
            (at(layout.grid.y), at(layout.status.y))
        };
        let (banner, status) = paint(&mut a);
        let notice = a.glyph_notice.clone().unwrap();
        assert!(notice.contains(seen) && notice.contains(chart), "{notice}");
        assert!(!notice.contains(hidden) && !notice.contains(far));
        let count = |a: &StudioApp| a.fonts.as_ref().unwrap().glyphs.warning().unwrap().count;
        assert_eq!(count(&a), 2);

        // It stays while several cells are selected, and a frame counts afresh.
        let a1 = CellCoord { row: 1, col: 1 };
        a.ui.view.selection.range = CellRange::new(a1, CellCoord { row: 4, col: 2 });
        assert!(paint(&mut a).0 == banner);
        assert_eq!(count(&a), 2);
        a.ui.view.selection.range = CellRange::single(a1);

        // A toast or a changed file comes first.
        a.toasts.warn("Changed on disk");
        let (headers, toast) = paint(&mut a);
        assert!(headers != banner && toast != status);
        a.toasts = ToastQueue::new();
        assert!(paint(&mut a) == (banner, status));
        edit(json!([set("A1", "x".into())]));
        a.session.check_external_change();
        assert!(paint(&mut a).0 == headers);

        // The chart alone still counts.
        let mut a = open()?;
        paint(&mut a);
        assert_eq!(count(&a), 1);
        edit(
            json!([{"op":"chart","action":"delete","sheet":"Sheet1","id":a.session.charts(1)?[0].id}]),
        );
        let mut a = open()?;
        assert!(paint(&mut a).0 == headers && a.glyph_notice.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "manual P2 workload, run with --ignored --nocapture"]
    fn p2_wave4_timings() -> Result<()> {
        use bitefoundry_xlsx::{CellCoord, CellRange, EditValue, XlsxEdit};
        let start = Instant::now();
        let mut last = start;
        let mut lap = |stage: &str| {
            eprintln!("P2 {stage}: {:?}", last.elapsed());
            last = Instant::now();
        };
        let set = |row, col, n| XlsxEdit::Set {
            sheet_id: 1,
            coord: CellCoord { row, col },
            value: EditValue::Number(n),
        };
        let mut a = StudioApp::blank()?;
        let apply = |a: &mut StudioApp, edits: &[XlsxEdit]| {
            a.session
                .apply_edits(edits, Default::default(), a.session.position.clone())
        };
        apply(&mut a, &[set(1, 1, 1.), set(1048576, 16384, 2.)])?;
        assert_eq!(a.session.active_grid(1).unwrap().cells.len(), 2);
        lap("sparse A1 + XFD1048576");
        let mut a = StudioApp::blank()?;
        apply(
            &mut a,
            &[XlsxEdit::Set {
                sheet_id: 1,
                coord: CellCoord { row: 1, col: 101 },
                value: EditValue::Formula("COUNTA(A1:CV100)&A1".into()),
            }],
        )?;
        let plain = vec![vec!["1"; 100].join("\t"); 100].join("\n");
        let html = format!(
            "<table>{}</table>",
            format!(
                "<tr>{}</tr>",
                "<td style=\"font-weight:bold\">2</td>".repeat(100)
            )
            .repeat(100)
        );
        a.session.calc_calls = (0, 0);
        lap("warm setup");
        a.paste(&plain);
        assert_eq!(a.session.calc_calls, (0, 1));
        assert_eq!(
            a.session.active_grid(1).unwrap().cells[&(1, 101)].display,
            "100001"
        );
        lap("10k TSV import=0 evaluate=1");
        a.clipboard = Box::new(clipboard::MemoryClipboard {
            html: Some(html),
            ..Default::default()
        });
        a.session.calc_calls = (0, 0);
        a.execute(Paste);
        assert_eq!(a.session.calc_calls, (0, 1));
        assert_eq!(
            a.session.active_grid(1).unwrap().cells[&(1, 101)].display,
            "100002",
            "{:?}",
            a.toasts.current()
        );
        assert!(
            a.session
                .cell_style(1, CellCoord { row: 100, col: 100 })?
                .font
                .bold
        );
        lap("10k formatted HTML");
        assert!(a.session.undo()?);
        assert!(
            !a.session
                .cell_style(1, CellCoord { row: 100, col: 100 })?
                .font
                .bold
        );
        assert_eq!(
            a.session.active_grid(1).unwrap().cells[&(1, 101)].display,
            "100001"
        );
        lap("10k undo");
        assert!(a.session.redo()?);
        assert!(
            a.session
                .cell_style(1, CellCoord { row: 100, col: 100 })?
                .font
                .bold
        );
        assert_eq!(
            a.session.active_grid(1).unwrap().cells[&(1, 101)].display,
            "100002"
        );
        lap("10k redo");
        let mut a = StudioApp::blank()?;
        for i in 1..=200 {
            apply(&mut a, &[set(i, 1, i as f64)])?;
        }
        lap("200 edits");
        for _ in 0..200 {
            assert!(a.session.undo()?);
        }
        lap("200 undo");
        for _ in 0..200 {
            assert!(a.session.redo()?);
        }
        lap("200 redo");
        let mut a = StudioApp::blank()?;
        let range = CellRange::new(
            geom::A1,
            CellCoord {
                row: 100001,
                col: 1,
            },
        );
        let mut edits = vec![XlsxEdit::Set {
            sheet_id: 1,
            coord: geom::A1,
            value: EditValue::Text("Group".into()),
        }];
        edits.extend((2..=100001).map(|i| set(i, 1, (i % 10) as f64)));
        apply(&mut a, &edits)?;
        lap("100k populate");
        let dir = tempfile::tempdir()?;
        a.session
            .save_as(&dir.path().join("large.xlsx"), ops::OverwritePolicy::Ask)?;
        lap("baseline save");
        a.ui.view.selection.range = range;
        a.execute(SortAsc);
        assert_eq!(
            a.session.active_grid(1).unwrap().cells[&(2, 1)].display,
            "0",
            "{:?}",
            a.toasts.current()
        );
        lap("100k sort");
        a.execute(AutoFilter);
        a.execute(ColumnFilter);
        let Some(ModalView::AutoFilterPopover(f)) = &mut a.ui.modal else {
            panic!("{:?}", a.toasts.current())
        };
        f.toggle(0);
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(a.session.hidden_row_reasons(1).filter.len(), 10000);
        lap("100k filter");
        a.execute(AutoFitColumn);
        assert!(a.ui.view.col_widths.contains_key(&1));
        lap("100k auto-fit");
        let bytes = a
            .session
            .workbook()
            .serialize_working_copy(Default::default())?;
        lap("save ZIP");
        assert!(a.session.compare_original()?);
        lap("save source compare");
        std::fs::write(dir.path().join("output.xlsx"), bytes)?;
        lap("save disk write");
        a.session.save()?;
        lap("in-place save total");
        Ok(())
    }

    fn press(a: &mut StudioApp, key: KeyCode) {
        a.handle_key(KeyEvent::new(key, KeyModifiers::NONE))
    }
    fn choose(a: &mut StudioApp, range: &str) {
        let r = bitefoundry_xlsx::CellRange::parse(range).unwrap();
        a.ui.view.selection = geom::CellSelection {
            range: r,
            ..geom::CellSelection::single(r.start)
        };
    }
    fn wave_display(a: &mut StudioApp, protocol: Protocol) -> Display {
        let mut d = Display::default();
        d.probe(a, || {
            (
                TerminalGraphicsCaps {
                    protocol,
                    cell_px: (8, 16),
                    cell_px_exact: true,
                },
                false,
            )
        });
        d
    }
    fn target(a: &StudioApp, h: StudioHit) -> Rect {
        a.hits
            .find_rect(|t| *t == h)
            .unwrap_or_else(|| panic!("Missing {h:?} {:?}", a.toasts.current()))
    }
    fn pointer(a: &mut StudioApp, kind: ratatui::crossterm::event::MouseEventKind, x: u16, y: u16) {
        a.handle_event(Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
    }
    fn chart_app() -> Result<StudioApp> {
        use KeyCode::*;
        let mut a = StudioApp::blank()?;
        for (r, s) in [
            ("A1", "Region"),
            ("A2", "East"),
            ("A3", "West"),
            ("B1", "Total"),
            ("B2", "-5"),
            ("B3", "12"),
        ] {
            choose(&mut a, r);
            for c in s.chars() {
                press(&mut a, Char(c))
            }
            press(&mut a, Enter);
        }
        choose(&mut a, "A1:B3");
        a.handle_key(KeyEvent::new(F(1), KeyModifiers::ALT));
        assert!(matches!(a.ui.modal, Some(ModalView::ChartInspector(_))));
        a.paste("Sales");
        press(&mut a, Enter);
        assert_eq!(a.session.charts(1)?.len(), 1, "{:?}", a.toasts.current());
        Ok(a)
    }
    const LARGE: Rect = Rect::new(0, 0, 140, 38);
    #[test]
    fn wave4_u10_chart_gestures_and_live_values() -> Result<()> {
        use ratatui::crossterm::event::{KeyCode::*, MouseButton as B, MouseEventKind as M};
        let mut a = chart_app()?;
        let mut d = wave_display(&mut a, Protocol::Kitty);
        let chart = |a: &StudioApp| a.session.charts(1).unwrap().remove(0);
        let anchor = chart(&a).anchor;
        press(&mut a, Esc);
        assert!(a.ui.selected_chart.is_none());
        frame(&mut d, &mut a, LARGE);
        let r = target(&a, StudioHit::ChartObject(0));
        let (x, y) = (r.x + 4, r.y + 5);
        for (kind, dx) in [
            (M::Down(B::Left), 0),
            (M::Drag(B::Left), 2),
            (M::Up(B::Left), 2),
        ] {
            pointer(&mut a, kind, x + dx, y)
        }
        assert!(a.ui.selected_chart.is_some());
        assert_ne!(chart(&a).anchor, anchor);
        for handle in 0..8 {
            frame(&mut d, &mut a, LARGE);
            let h = StudioHit::ChartHandle { chart: 0, handle };
            let r = target(&a, h);
            let before = chart(&a).anchor;
            assert_eq!(a.hits.hit(r.x, r.y), Some(h));
            pointer(&mut a, M::Down(B::Left), r.x, r.y);
            pointer(&mut a, M::Drag(B::Left), r.x + 1, r.y + 1);
            pointer(&mut a, M::Up(B::Left), r.x + 1, r.y + 1);
            assert_ne!(chart(&a).anchor, before, "handle {handle}");
        }
        let before = chart(&a).anchor;
        press(&mut a, Right);
        assert_ne!(chart(&a).anchor, before);
        frame(&mut d, &mut a, LARGE);
        let r = target(&a, StudioHit::ChartObject(0));
        for _ in 0..2 {
            pointer(&mut a, M::Down(B::Left), r.x + 3, r.y + 4);
            pointer(&mut a, M::Up(B::Left), r.x + 3, r.y + 4);
        }
        assert!(matches!(a.ui.modal, Some(ModalView::ChartInspector(_))));
        a.paste(" FY");
        press(&mut a, Enter);
        assert_eq!(chart(&a).title.as_deref(), Some("Sales FY"));
        press(&mut a, Esc);
        choose(&mut a, "B2");
        press(&mut a, Char('9'));
        press(&mut a, Enter);
        let mut c = chart(&a);
        assert_eq!(
            c.series[0].values[0],
            bitefoundry_xlsx::CellValue::Number(9.)
        );
        c.is_3d_unsupported = true;
        let summary = charts_render::chart_text_summary(a.session.workbook(), 1, &c, 80, 6);
        assert!(summary[0].contains("read-only"));
        let scene = chart_builder(&a.session)(&c, 300., 160.);
        assert!(scene.hover_targets.is_empty());
        let card = crate::export::scene::paint_chart_scene_pixmap(&scene, 1.)?;
        assert_eq!(card.width(), 300);
        let display = a.session.chart_display(1, &c.id)?;
        assert!(charts_render::ChartInspector::edit(1, c, display)
            .save()
            .is_err());
        choose(&mut a, "B2:B3");
        a.execute(InsertSparkline);
        assert_eq!(
            a.session.sparklines(1)?.len(),
            1,
            "{:?}",
            a.toasts.current()
        );
        a.ui.selected_chart = Some(chart(&a).id);
        press(&mut a, Delete);
        assert!(a.session.charts(1)?.is_empty());
        a.execute(EditUndo);
        assert_eq!(chart(&a).title.as_deref(), Some("Sales FY"));
        Ok(())
    }

    #[test]
    fn wave4_display_protocols_f6_and_hit_maps() -> Result<()> {
        use ratatui::{
            backend::TestBackend,
            crossterm::event::{KeyCode::*, MouseButton as B, MouseEventKind as M},
        };
        use StudioHit::{
            Action, ChartHandle, ChartObject, CommentBadge, LinkCell, PageBreakLine, RibbonTab,
        };
        let mut a = chart_app()?;
        choose(&mut a, "B2:B3");
        a.execute(ConditionalFormatting);
        press(&mut a, Char('+'));
        press(&mut a, Esc);
        assert!(a
            .session
            .evaluate_conditional_formats(1)?
            .values()
            .any(|cf| cf.bar_fraction.is_some()));
        choose(&mut a, "A2");
        a.execute(LegacyNote);
        a.paste("Review East");
        press(&mut a, Enter);
        choose(&mut a, "A3");
        a.execute(Hyperlink);
        a.paste("#Sheet1!A2");
        press(&mut a, Enter);
        choose(&mut a, "A5");
        a.execute(InsertPageBreak);
        a.execute(ViewPageBreak);
        choose(&mut a, "A4");
        a.execute(DataValidation);
        a.paste("yes,no");
        press(&mut a, Enter);
        let sel = a.ui.view.selection.clone();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(LARGE.width, LARGE.height))?;
        let verify = |a: &StudioApp| {
            for h in [
                CommentBadge(bitefoundry_xlsx::CellCoord { row: 2, col: 1 }),
                LinkCell(bitefoundry_xlsx::CellCoord { row: 3, col: 1 }),
                PageBreakLine {
                    is_row: true,
                    index: 5,
                },
                ChartObject(0),
            ] {
                target(a, h);
            }
            for handle in 0..8 {
                target(a, ChartHandle { chart: 0, handle });
            }
            for (tab, _, _) in actions::TABS {
                target(a, RibbonTab(tab));
            }
        };
        for (proto, marker) in [
            (Protocol::Kitty, "\x1b_G"),
            (Protocol::Sixel, "\x1bP"),
            (Protocol::ITerm2, "1337;File="),
        ] {
            let mut d = wave_display(&mut a, proto);
            press(&mut a, F(1));
            assert!(frame(&mut d, &mut a, LARGE).contains(marker));
            verify(&a);
            let pixels = d.compositor.region_mut(SLOT_GRID).present_rgba();
            assert!(
                pixels.as_chunks::<4>().0.contains(&[65, 133, 217, 255]),
                "negative data bar missing"
            );
            let r = target(&a, ChartObject(0));
            pointer(&mut a, M::Moved, r.x + 3, r.y + 3);
            assert!(a.input.hover.is_some());
            assert!(!frame(&mut d, &mut a, LARGE).is_empty());
            press(&mut a, F(6));
            terminal.draw(|f| a.draw(f))?;
            verify(&a);
            let b = terminal.backend().buffer();
            let bar = target(
                &a,
                StudioHit::Cell(bitefoundry_xlsx::CellCoord { row: 2, col: 2 }),
            );
            assert_eq!(
                b[(bar.x, bar.y)].bg,
                ratatui::style::Color::Rgb(65, 133, 217)
            );
            let text = b.content.iter().map(|c| c.symbol()).collect::<String>();
            assert!(text.contains("Sales"));
            let link = target(&a, LinkCell(bitefoundry_xlsx::CellCoord { row: 3, col: 1 }));
            assert!(b[(link.x, link.y)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED));
            press(&mut a, F(6));
            press(&mut a, Esc);
            for action in [ReviewDrawer, PrintPreview, DataValidation] {
                if action == DataValidation {
                    a.handle_key(KeyEvent::new(Down, KeyModifiers::ALT));
                } else {
                    a.execute(action);
                }
                frame(&mut d, &mut a, LARGE);
                let hit = if action == ReviewDrawer {
                    StudioHit::DrawerItem(0)
                } else {
                    StudioHit::ModalArea
                };
                target(&a, hit);
                press(&mut a, F(6));
                terminal.draw(|f| a.draw(f))?;
                target(&a, hit);
                press(&mut a, F(6));
                press(&mut a, Esc);
                assert_eq!(a.ui.view.selection, sel);
            }
            a.ui.ribbon_tab = actions::RibbonTabId::Insert;
            frame(&mut d, &mut a, LARGE);
            let r = target(&a, Action(Hyperlink));
            pointer(&mut a, M::Down(B::Left), r.x, r.y);
            assert!(matches!(a.ui.modal, Some(ModalView::HyperlinkEditor(_))));
            press(&mut a, Esc);
            assert!(a.session.is_dirty() && a.session.undo_label().is_some());
        }
        a.execute(EditUndo);
        assert!(a.session.data_validations(1)?.is_empty());
        Ok(())
    }

    #[test]
    fn wave4_file_search_event_generation_and_nonfatal_index_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut a = StudioApp::blank()?;
        let (tx, rx) = std::sync::mpsc::channel();
        a.events = Some(tx);
        a.ui.files_dir = dir.path().to_path_buf();
        a.index_path = dir.path().join("search.db");
        let file = dir.path().join("sample.xlsx");
        a.paste("needle");
        press(&mut a, KeyCode::Enter);
        a.execute(FileSaveAs);
        a.paste(file.to_str().unwrap());
        press(&mut a, KeyCode::Enter);
        a.execute(FileOpen);
        a.paste("needle");
        let mut responses = vec![];
        for _ in 0..2 {
            let (_, StudioEvent::Files(g, paths)) = rx.recv_timeout(Duration::from_secs(10))?
            else {
                unreachable!()
            };
            responses.push((g, paths))
        }
        responses.sort_by_key(|r| r.0);
        let (g, paths) = responses.pop().unwrap();
        assert!(a.receive_files(g, paths));
        assert_eq!(a.ui.file_entries.len(), 1);
        let (old, paths) = responses.pop().unwrap();
        assert!(!a.receive_files(old, paths));
        assert_eq!(a.ui.file_entries.len(), 1);
        press(&mut a, KeyCode::Esc);
        assert!(!a.receive_files(g, Ok(Default::default())));
        a.index_path = file.join("unwritable.db");
        a.paste("later");
        press(&mut a, KeyCode::Enter);
        a.execute(FileSave);
        assert!(!a.session.is_dirty());
        assert_eq!(
            WorkbookSession::open(&file)?.active_grid(1).unwrap().cells[&(2, 1)].display,
            "later"
        );
        Ok(())
    }

    #[test]
    fn new_terminal_default_colors_repaint_the_whole_text_frame() -> Result<()> {
        let mut a = StudioApp::blank()?;
        a.text_ui = true;
        let mut d = Display::default();
        let full = frame(&mut d, &mut a, AREA).len();
        let same = frame(&mut d, &mut a, AREA).len();
        a.palette.ink = [1, 2, 3, 255];
        let repaint = frame(&mut d, &mut a, AREA).len();
        assert!(
            same < full / 4 && repaint > full / 2,
            "{full} {same} {repaint}"
        );
        Ok(())
    }

    #[test]
    fn wave1_keytip_shortcuts_overlay_reuse_find_debounce_and_missing_index() -> Result<()> {
        use KeyCode::*;
        let dir = tempfile::tempdir()?;
        let mut a = StudioApp::blank()?;
        press(&mut a, Char('7'));
        press(&mut a, Enter);
        // A modified key leaves key tips for its own shortcut.
        press(&mut a, F(1));
        assert!(a.ui.keytips.is_some());
        a.handle_key(KeyEvent::new(Char('z'), KeyModifiers::CONTROL));
        assert!(a.ui.keytips.is_none() && !a.session.is_dirty());
        // Overlays are read again only for a new session generation.
        a.prepare_overlay_cache(1, a.ui.view_mode);
        let cf = a.overlay.cf.clone();
        a.prepare_overlay_cache(1, a.ui.view_mode);
        assert!(std::sync::Arc::ptr_eq(&cf, &a.overlay.cf));
        a.execute(EditRedo);
        a.prepare_overlay_cache(1, a.ui.view_mode);
        assert!(!std::sync::Arc::ptr_eq(&cf, &a.overlay.cf));
        // Typed queries wait for the debounce, and closing Find drops a pending one.
        let (tx, _rx) = std::sync::mpsc::channel();
        a.events = Some(tx);
        a.execute(FindReplace);
        press(&mut a, Char('7'));
        assert!(a.input.search_due.is_some() && a.ui.find_state.matches.is_empty());
        assert!(a.tick(Instant::now() + Duration::from_millis(60)));
        assert_eq!(a.ui.find_state.matches.len(), 1);
        press(&mut a, Backspace);
        press(&mut a, Esc);
        assert!(a.input.search_due.is_none());
        // Clearing an index that was never created does not create one.
        a.events = None;
        a.ui.files_dir = dir.path().to_path_buf();
        a.index_path = dir.path().join("missing.db");
        a.execute(ClearRecent);
        assert!(!a.index_path.exists(), "{:?}", a.toasts.current());
        Ok(())
    }

    #[test]
    fn wave4_scenario_c_filtered_report_and_macro_guard() -> Result<()> {
        use KeyCode::*;
        let dir = tempfile::tempdir()?;
        // Use the engine budget_macro.xlsm fixture when provided. The in-repo
        // budget exercises the same sheet layout and extension guard on CI.
        let source = std::env::var_os("XLSX_SCENARIO_C")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "tests/fixtures/budget_kr.xlsx".into());
        for text in [false, true] {
            let path = dir.path().join(format!("report-{text}.xlsm"));
            std::fs::copy(&source, &path)?;
            let mut a = StudioApp::open(&path, SemanticStyles::new(editorial_dark()))?;
            a.index_path = dir.path().join("index.db");
            let mut d = wave_display(&mut a, Protocol::Kitty);
            a.text_ui = text;
            let id = a.session.position.active_sheet_id;
            let charts = a.session.charts(id)?;
            assert!(!charts.is_empty());
            a.execute(FreezeTopRow);
            choose(&mut a, "A1:B10");
            if a.ui.view.auto_filters.is_empty() {
                a.execute(AutoFilter)
            }
            a.execute(ColumnFilter);
            let Some(ModalView::AutoFilterPopover(f)) = &mut a.ui.modal else {
                panic!("{:?}", a.toasts.current())
            };
            f.toggle(0);
            press(&mut a, Enter);
            let hidden = a.session.hidden_row_reasons(id).filter;
            assert!(!hidden.is_empty(), "{:?}", a.toasts.current());
            choose(&mut a, "A1");
            a.execute(SetPrintTitles);
            frame(&mut d, &mut a, LARGE);
            let plan = crate::export::page_plan::PagePlan::new(
                &a.session,
                Default::default(),
                None,
                None,
            )?;
            for i in 0..plan.page_count() {
                let pg = plan.page(i)?;
                assert!(pg.rows.iter().all(|r| !hidden.contains(&r.index)));
                assert_eq!(pg.rows.iter().filter(|r| r.index == 1).count(), 1);
            }
            let pdf = dir.path().join(format!("report-{text}.pdf"));
            a.execute(Export);
            a.paste(pdf.to_str().unwrap());
            press(&mut a, Enter);
            assert!(pdf.is_file(), "{:?}", a.toasts.current());
            let plain = dir.path().join("loss.xlsx");
            a.execute(FileSaveAs);
            a.paste(plain.to_str().unwrap());
            press(&mut a, Enter);
            assert!(matches!(a.ui.modal, Some(ModalView::Confirm(_))));
            press(&mut a, Esc);
            assert!(!plain.exists());
            let output = dir.path().join(format!("result-{text}.xlsm"));
            a.execute(FileSaveAs);
            a.paste(output.to_str().unwrap());
            press(&mut a, Enter);
            let b = StudioApp::open(&output, SemanticStyles::new(editorial_dark()))?;
            assert_eq!(b.session.charts(id)?.len(), charts.len());
            assert_eq!(b.session.page_setup(id)?.repeat_rows, Some((1, 1)));
            assert_eq!(b.ui.view.freeze.unwrap().rows, 1);
            assert!(!b.ui.view.auto_filters.is_empty());
            assert!(b.session.active_grid(id).unwrap().cells[&(11, 2)]
                .formula
                .is_some());
        }
        Ok(())
    }

    #[test]
    fn p1_protocol_matrix_and_scoped_modal_damage() {
        let mut app = StudioApp::blank().unwrap();
        let mut d = Display::default();
        for (proto, tmux, marker) in [
            (Protocol::Sixel, false, "\x1bP"),
            (Protocol::ITerm2, false, "1337;File="),
            (Protocol::Kitty, false, "\x1b_G"),
            (Protocol::Kitty, true, "\x1bPtmux;\x1b\x1b_G"),
        ] {
            d.probe(&mut app, || {
                (
                    TerminalGraphicsCaps {
                        protocol: proto,
                        cell_px: (8, 16),
                        cell_px_exact: true,
                    },
                    tmux,
                )
            });
            let output = frame(&mut d, &mut app, AREA);
            assert!(output.contains(marker), "{proto:?}");
            // Sixel also uses a background erase for partial bands. Only cell runs write foreground.
            assert!(!output.contains("\x1b[38;2;"));
            assert!(d.prev_modal_buf.is_none());
            if proto == Protocol::Kitty {
                for base in SLOT_KITTY_BASES {
                    assert!(output.contains(&format!("i={base},")));
                }
                let mut prior = None;
                for x in [7, 44] {
                    let menu = bitefoundry_tui_chrome::ContextMenuState::new(
                        "Actions",
                        (x, 10),
                        vec![bitefoundry_tui_chrome::ContextMenuItem::new("Save", None)],
                    );
                    let modal = ModalView::ContextMenu(menu);
                    let rect = text_ui::modal_rect(AREA, &modal);
                    assert_ne!(Some(rect), prior);
                    prior = Some(rect);
                    app.ui.modal = Some(modal);
                    let moved = frame(&mut d, &mut app, AREA);
                    assert!(moved.contains(marker) && moved.contains("d=I,i="));
                    assert_eq!(d.prev_modal_buf.as_ref().unwrap().area, rect);
                    let mut expected = Vec::new();
                    write_cells(
                        &mut expected,
                        d.prev_modal_buf.as_ref().unwrap(),
                        None,
                        &app.palette,
                    )
                    .unwrap();
                    assert!(moved.ends_with(&format!(
                        "{}\x1b[?25l",
                        String::from_utf8(expected).unwrap()
                    )));
                    assert_eq!(d.compositor.placed_bands(SLOT_GRID), 0);
                    assert!(d.compositor.piece_count() > 0);
                    let same = frame(&mut d, &mut app, AREA);
                    assert!(!same.contains("\x1b[48;2;"));
                }
                app.ui.modal = None;
                let close = frame(&mut d, &mut app, AREA);
                assert!(close.contains("i=4300,") && close.contains("d=I,i=14300,"));
                assert!(d.prev_modal_buf.is_none());
                assert!(!close.contains("\x1b[48;2;"));
                assert!(d.compositor.placed_bands(SLOT_GRID) > 0);
            }
            let mut cleanup = Vec::new();
            d.cleanup(&mut cleanup).unwrap();
            let cleanup = String::from_utf8(cleanup).unwrap();
            if proto == Protocol::Kitty {
                assert!(cleanup.contains("d=I,i=4300,"));
                assert_eq!(cleanup.contains("tmux;"), tmux);
                if tmux {
                    for bytes in [&output, &cleanup] {
                        for (i, _) in bytes.match_indices("\x1b_G") {
                            assert!(bytes[..i].ends_with("\x1bPtmux;\x1b"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wave3_style_palette_and_clipboard_animation() {
        use bitefoundry_xlsx::StyleColor::*;
        assert_eq!(grid_pixel::rgb(&Indexed(42)), Some([204, 255, 204, 255]));
        assert_eq!(grid_pixel::rgb(&Indexed(64)), None);
        assert_eq!(
            grid_pixel::rgb(&Theme {
                theme: 1,
                tint: Some(0.5)
            }),
            Some([128, 128, 128, 255])
        );
        assert_eq!(
            grid_pixel::rgb(&Theme {
                theme: 4,
                tint: Some(-0.5)
            }),
            Some([32, 56, 100, 255])
        );
        let mut a = StudioApp::blank().unwrap();
        a.clipboard = Box::<clipboard::MemoryClipboard>::default();
        a.execute(actions::ActionId::Copy);
        assert!(a.tick(Instant::now()));
        let phase = a.input.phase;
        assert!(a.tick(a.input.ants_due.unwrap()));
        assert_ne!(phase, a.input.phase);
        a.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        a.tick(Instant::now());
        assert!(a.input.ants_due.is_none());
    }

    #[test]
    fn wave3_display_paints_and_dispatches_real_targets() {
        use bitefoundry_xlsx::{CellCoord, CellRange};
        use geom::{CellSelection, A1};
        use ratatui::crossterm::event::{MouseButton::Left, MouseEvent, MouseEventKind as M};
        let cell = |s| CellCoord::from_a1(s).unwrap();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let down = |a: &mut StudioApp, x, y| {
            a.handle_event(Event::Mouse(MouseEvent {
                kind: M::Down(Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let target = |a: &StudioApp, t| {
            let r = a
                .hits
                .find_rect(|h| *h == t)
                .unwrap_or_else(|| panic!("{t:?}"));
            assert_eq!(a.hits.hit(r.x, r.y), Some(t));
            r
        };
        let click = |a: &mut StudioApp, t| {
            let r = target(a, t);
            down(a, r.x, r.y);
        };
        for (protocol, marker) in [
            (Protocol::Kitty, "\x1b_G"),
            (Protocol::Sixel, "\x1bP"),
            (Protocol::ITerm2, "1337;File="),
        ] {
            let mut d = Display::default();
            let mut a = StudioApp::blank().unwrap();
            a.clipboard = Box::<clipboard::MemoryClipboard>::default();
            d.probe(&mut a, || {
                (
                    TerminalGraphicsCaps {
                        protocol,
                        cell_px: (8, 16),
                        cell_px_exact: true,
                    },
                    false,
                )
            });
            a.paste("City\tCount\nSeoul\t3\nTokyo\t5");
            a.ui.view.selection.range = CellRange::parse("A1:B3").unwrap();
            a.execute(AutoFilter);
            a.ui.view.selection = CellSelection::single(cell("B2"));
            a.execute(FreezePanes);
            a.ui.view.selection = CellSelection::single(cell("C1"));
            a.execute(FillColor);
            if let Some(ModalView::QuickPopover(q, _)) = &mut a.ui.modal {
                q.selected = 16
            } else {
                panic!()
            }
            a.handle_key(key(KeyCode::Enter));
            a.ui.view.selection = CellSelection::single(cell("E2"));
            a.ui.view.top_row = 4;
            let image = frame(&mut d, &mut a, AREA);
            assert!(image.contains(marker), "{protocol:?}");
            assert_eq!(a.geom.rows[0].0, 1);
            assert_eq!(a.geom.rows[1].0, 4);
            assert_eq!(a.geom.cols[0].0, 1);
            let (_, x, right) = a.geom.cols[2];
            let (_, top, bottom) = a.geom.rows[0];
            let region = d.compositor.region(SLOT_GRID);
            let mid =
                ((top + bottom) / 2 * region.rect.width as u32 * 8 + (x + right) / 2) as usize * 4;
            assert_eq!(&region.base_rgba[mid..mid + 4], &[0xff, 0, 0, 255]);
            target(&a, StudioHit::SheetAdd);
            click(&mut a, StudioHit::StatusStatsCopy);
            assert!(a.clipboard.read_text().unwrap().contains('\t'));
            click(
                &mut a,
                StudioHit::FilterArrow {
                    owner_idx: 0,
                    col_id: 1,
                },
            );
            assert!(matches!(a.ui.modal, Some(ModalView::AutoFilterPopover(_))));
            frame(&mut d, &mut a, AREA);
            target(&a, StudioHit::ModalItem(0));
            a.handle_key(key(KeyCode::Esc));
            a.execute(FormatCells);
            frame(&mut d, &mut a, AREA);
            click(&mut a, StudioHit::FormatTab(2));
            assert!(matches!(&a.ui.modal,Some(ModalView::FormatInspector(f)) if f.tab==2));
            a.handle_key(key(KeyCode::Esc));
            a.execute(FindReplace);
            a.paste("Seoul");
            frame(&mut d, &mut a, AREA);
            target(&a, StudioHit::DrawerItem(0));
            a.handle_key(key(KeyCode::Esc));
            for c in "=SU".chars() {
                a.handle_key(key(KeyCode::Char(c)))
            }
            frame(&mut d, &mut a, AREA);
            click(&mut a, StudioHit::PopoverItem(0));
            assert_eq!(a.ui.draft, "=SUM(");
            frame(&mut d, &mut a, AREA);
            target(&a, StudioHit::PopoverArea);
            let g = &a.geom;
            let (x, y) = (
                g.area.x + ((g.cols[0].1 + g.cols[0].2) / 16) as u16,
                g.area.y + ((g.rows[0].1 + g.rows[0].2) / 32) as u16,
            );
            assert_eq!(g.hit_test(x, y), Some(StudioHit::Cell(A1)));
            down(&mut a, x, y);
            assert_eq!(a.ui.draft, "=SUM(A1");
            frame(&mut d, &mut a, AREA);
            assert!(d
                .compositor
                .region(SLOT_GRID)
                .base_rgba
                .as_chunks::<4>()
                .0
                .contains(&[0x27, 0x8a, 0xff, 0xff]));
            a.handle_key(key(KeyCode::Esc));
            a.handle_key(key(KeyCode::Esc));
            a.ui.view.selection = CellSelection::single(A1);
            a.execute(AutoFitColumn);
            let width = a.ui.view.col_widths[&1];
            a.execute(EditUndo);
            frame(&mut d, &mut a, AREA);
            let g = &a.geom;
            let (x, y) = (g.area.x + (g.cols[0].2 / 8) as u16, g.area.y);
            assert_eq!(g.hit_test(x, y), Some(StudioHit::ColumnResize(1)));
            down(&mut a, x, y);
            down(&mut a, x, y);
            assert_eq!(a.ui.view.col_widths[&1], width);
            frame(&mut d, &mut a, AREA);
            click(&mut a, StudioHit::SheetAdd);
            assert_eq!(a.ui.visible_sheets.len(), 2);
            a.execute(EditUndo);
            assert_eq!(a.ui.visible_sheets.len(), 1);
        }
    }

    #[test]
    fn p1_halfblock_timeout_extreme_geometry_and_fallback() {
        let mut app = StudioApp::launch(InteractiveLaunch::Blank {
            open_files_drawer: false,
            ui: UiFlags {
                protocol: ProtocolArg::Halfblock,
                ko: true,
                ..Default::default()
            },
        })
        .unwrap();
        let mut d = Display::default();
        assert!(app.text_ui && app.ui.hangul);
        app.execute(ViewToggleTextUi);
        assert!(frame(&mut d, &mut app, AREA).contains("Untitled"));
        assert!(app.fonts.is_none() && !d.tracker.was_kitty_used());
        assert!(frame(&mut d, &mut app, Rect::ZERO).is_empty());
        assert!(frame(&mut d, &mut app, Rect::new(0, 0, 400, 200)).contains("Sheet1"));
        let mut app = StudioApp::blank().unwrap();
        // Supply delayed and timed-out SSH responses without touching stdin.
        let (tx, rx) = std::sync::mpsc::channel();
        let slow = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            tx.send((
                TerminalGraphicsCaps {
                    protocol: Protocol::Kitty,
                    cell_px: (8, 16),
                    cell_px_exact: true,
                },
                true,
            ))
            .unwrap();
        });
        d.probe(&mut app, || {
            rx.recv_timeout(Duration::from_millis(800)).unwrap()
        });
        slow.join().unwrap();
        assert!(!app.text_ui);
        app.execute(ViewToggleSheetsDrawer);
        let _ = frame(&mut d, &mut app, AREA);
        let overlay = StudioLayout::compute(AREA, &app.ui).drawer_overlay.unwrap();
        assert_eq!(
            app.hits.hit(overlay.x, overlay.y + 2),
            Some(StudioHit::DrawerItem(0))
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('9'), KeyModifiers::NONE));
        d.caps.cell_px = (64, 64);
        let output = frame(&mut d, &mut app, Rect::new(0, 0, 180, 100));
        assert!(output.contains("tmux;\x1b\x1b_Ga=d,"));
        assert!(app.text_ui && app.toasts.current().is_some());
        assert_eq!(app.ui.draft, "9");
        assert!(d.compositor.region(SLOT_GRID).is_oversized());
        let (_no_reply, rx) = std::sync::mpsc::channel();
        d.probe(&mut app, || {
            rx.recv_timeout(Duration::from_millis(800))
                .unwrap_or_default()
        });
        assert!(app.text_ui && !d.compositor.tmux_passthrough());
        assert!(!frame(&mut d, &mut app, AREA).contains("\x1b_G"));
    }

    #[test]
    fn idle_deadlines_only_wake_for_pending_work() {
        let mut app = StudioApp::blank().unwrap();
        assert_eq!(next_loop_deadline(&app, None), None);
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        app.toasts.info("notice");
        let due = next_loop_deadline(&app, None).unwrap();
        let frame = due - Duration::from_millis(1);
        assert_eq!(next_loop_deadline(&app, Some(frame)), Some(frame));
        assert!(app.tick(due));
        assert_eq!(app.ui.view.selection.active.col, 2);
        assert!(app.tick(next_loop_deadline(&app, None).unwrap()));
        assert_eq!(next_loop_deadline(&app, None), None);
    }

    #[test]
    fn one_slot_coalescing_keeps_latest_receipt_and_input_order() {
        use ratatui::crossterm::event::{MouseButton as B, MouseEvent, MouseEventKind as M};
        use std::collections::VecDeque;
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let ev = StudioEvent::Terminal;
        let mouse = |kind, modifiers| {
            ev(Event::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers,
            }))
        };
        let moved = || mouse(M::Moved, KeyModifiers::NONE);
        let drag = |b, m| mouse(M::Drag(b), m);
        let key = |c| ev(Event::Key(KeyEvent::new(c, KeyModifiers::NONE)));
        let files = || StudioEvent::Files(0, Ok(Default::default()));
        // Event n arrives at n ms; Files shows as None.
        let shown = |(at, e): (Instant, StudioEvent)| match e {
            StudioEvent::Terminal(e) => ((at - t0).as_millis(), Some(e)),
            _ => ((at - t0).as_millis(), None),
        };
        let queue = |events: Vec<StudioEvent>| (0..).map(ms).zip(events).collect::<VecDeque<_>>();
        // Deliver the way run_studio does: the pending slot first, then the queue.
        let run = |events: Vec<StudioEvent>, drag_active: bool| {
            let (mut queue, mut pending, mut out) = (queue(events), None, Vec::new());
            while let Some(first) = pending.take().or_else(|| queue.pop_front()) {
                let far = ms(3_600_000);
                out.push(shown(coalesce_queued(
                    first,
                    &mut pending,
                    drag_active,
                    far,
                    || queue.pop_front(),
                )));
            }
            out
        };
        let only = |events: Vec<StudioEvent>, keep: &[usize]| {
            let all: Vec<_> = queue(events).into_iter().map(shown).collect();
            keep.iter().map(|&i| all[i].clone()).collect::<Vec<_>>()
        };

        let storm = || (0..5).map(|_| moved()).collect();
        assert_eq!(run(storm(), false), only(storm(), &[4]));

        let mut pending = None;
        let down = || mouse(M::Down(B::Left), KeyModifiers::NONE);
        let mut rest = queue(vec![
            ev(Event::Resize(80, 24)),
            ev(Event::Resize(90, 30)),
            down(),
        ]);
        let first = rest.pop_front().unwrap();
        let resized = coalesce_queued(first, &mut pending, false, ms(1000), || rest.pop_front());
        assert_eq!(shown(resized), (1, Some(Event::Resize(90, 30))));
        assert_eq!(
            pending.map(shown),
            only(vec![moved(), moved(), down()], &[2]).pop()
        );

        let ordered = || {
            vec![
                ev(Event::Resize(80, 24)),
                key(KeyCode::Char('a')),
                ev(Event::Resize(90, 30)),
            ]
        };
        assert_eq!(run(ordered(), true), only(ordered(), &[0, 1, 2]));

        let drags = || {
            vec![
                drag(B::Left, KeyModifiers::NONE),
                drag(B::Left, KeyModifiers::NONE),
                drag(B::Left, KeyModifiers::SHIFT),
                drag(B::Right, KeyModifiers::NONE),
                drag(B::Right, KeyModifiers::NONE),
            ]
        };
        assert_eq!(run(drags(), false), only(drags(), &[0, 1, 2, 3, 4]));
        assert_eq!(run(drags(), true), only(drags(), &[1, 2, 4]));

        let keys = || {
            vec![
                key(KeyCode::Char('a')),
                key(KeyCode::Tab),
                key(KeyCode::Char('b')),
            ]
        };
        for active in [false, true] {
            assert_eq!(run(keys(), active), only(keys(), &[0, 1, 2]));
        }
        let mixed = || vec![moved(), moved(), files(), files(), moved()];
        assert_eq!(run(mixed(), true), only(mixed(), &[1, 2, 3, 4]));

        let mut rest = queue(vec![moved()]);
        let (at, _) = coalesce_queued((t0, moved()), &mut None, true, t0, || rest.pop_front());
        assert!(
            at == t0 && rest.len() == 1,
            "an expired batch reads nothing more"
        );
    }

    #[test]
    fn sheet_tab_drags_coalesce_only_past_the_move_threshold() {
        use ratatui::crossterm::event::{MouseButton as B, MouseEventKind as M};
        let mut a = StudioApp::blank().unwrap();
        frame(&mut Display::default(), &mut a, AREA);
        let tab = target(&a, StudioHit::SheetTab(1));
        pointer(&mut a, M::Down(B::Left), tab.x, tab.y);
        pointer(&mut a, M::Drag(B::Left), tab.x + 1, tab.y);
        assert!(!a.is_drag_active());
        pointer(&mut a, M::Drag(B::Left), tab.x + 3, tab.y);
        assert!(a.is_drag_active());
        pointer(&mut a, M::Up(B::Left), tab.x + 3, tab.y);
        assert!(!a.is_drag_active());
    }
    fn theme_modal(a: &StudioApp) -> &geom::ThemePickerModal {
        match &a.ui.modal {
            Some(ModalView::ThemePicker(t)) => t,
            _ => panic!("theme picker closed: {:?}", a.toasts.current()),
        }
    }
    fn shown(a: &StudioApp) -> SemanticStyles {
        let entry = theme_modal(a).state.selected_entry().unwrap();
        SemanticStyles::new(entry.tokens.clone())
    }

    #[test]
    fn theme_picker_previews_live_and_cancel_restores_custom_styles() -> Result<()> {
        use ratatui::crossterm::event::{MouseButton as B, MouseEventKind as M};
        use KeyCode::*;
        // Styles from outside the catalog must come back exactly, palette included.
        let mut tokens = editorial_dark();
        tokens.accent = ratatui::style::Color::Rgb(1, 2, 3);
        let mut a = StudioApp::blank()?;
        a.set_styles(SemanticStyles::new(tokens));
        let (styles, palette) = (a.styles.clone(), a.palette);
        press(&mut a, Char('4'));
        for key in [F(1), Char('W'), Char('Y')] {
            press(&mut a, key);
        }
        assert_eq!(theme_modal(&a).state.active_id, "");
        assert!(a.is_editing() && a.ui.draft == "4" && !a.session.is_dirty());
        press(&mut a, Down);
        assert_eq!(a.styles, shown(&a));
        assert_ne!(a.palette, palette);
        for c in "/nord".chars() {
            press(&mut a, Char(c));
        }
        assert_eq!(theme_modal(&a).state.query, "nord");
        assert_eq!(a.styles, SemanticStyles::new(bitefoundry_theme::nord()));
        // The first Esc only clears the filter; the second cancels.
        press(&mut a, Esc);
        assert!(theme_modal(&a).state.query.is_empty());
        press(&mut a, Esc);
        assert!(a.ui.modal.is_none());
        assert_eq!((&a.styles, a.palette), (&styles, palette));
        assert!(a.is_editing() && a.ui.draft == "4");
        press(&mut a, Esc);

        let mut d = wave_display(&mut a, Protocol::Kitty);
        a.execute(ThemePicker);
        frame(&mut d, &mut a, LARGE);
        assert!(
            d.prev_modal_buf.is_none(),
            "the pixel card needs no text cut"
        );
        let card = target(&a, StudioHit::ModalArea);
        let row = target(&a, StudioHit::ModalItem(3));
        assert!(card.contains(row.as_position()));
        pointer(&mut a, M::Down(B::Left), row.x + 1, row.y);
        assert_eq!(theme_modal(&a).state.selected, 3);
        assert_eq!(a.styles, shown(&a));
        pointer(&mut a, M::ScrollDown, row.x + 1, row.y);
        assert_eq!(theme_modal(&a).state.selected, 4);
        pointer(&mut a, M::Moved, row.x + 1, row.y);
        assert_eq!(theme_modal(&a).hover, Some(3));
        let filter = target(&a, StudioHit::ModalFilter);
        pointer(&mut a, M::Down(B::Left), filter.x + 1, filter.y);
        for c in "zz".chars() {
            press(&mut a, Char(c));
        }
        assert!(theme_modal(&a).state.filtered.is_empty());
        // An outside click cancels at once, even with a filter typed.
        pointer(&mut a, M::Down(B::Left), 0, LARGE.height - 1);
        assert!(a.ui.modal.is_none());
        assert_eq!((&a.styles, a.palette), (&styles, palette));
        Ok(())
    }

    #[test]
    fn theme_picker_confirms_and_survives_text_toggle() -> Result<()> {
        use ratatui::crossterm::event::{MouseButton as B, MouseEventKind as M};
        use KeyCode::*;
        let mut a = StudioApp::blank()?;
        let mut d = wave_display(&mut a, Protocol::Kitty);
        a.execute(ThemePicker);
        frame(&mut d, &mut a, LARGE);
        let row = target(&a, StudioHit::ModalItem(2));
        pointer(&mut a, M::Down(B::Left), row.x + 1, row.y);
        assert!(a.ui.modal.is_some(), "one click only previews");
        let picked = shown(&a);
        pointer(&mut a, M::Down(B::Left), row.x + 1, row.y);
        assert!(a.ui.modal.is_none(), "a double click applies the row");
        assert_eq!(a.styles, picked);

        a.execute(ThemePicker);
        let active = &theme_modal(&a).state.active_id;
        assert_eq!(theme_modal(&a).state.selected_entry().unwrap().id, *active);
        for c in "/ar".chars() {
            press(&mut a, Char(c));
        }
        press(&mut a, Down);
        let (selected, query) = (theme_modal(&a).state.selected, "ar");
        press(&mut a, F(6));
        assert!(a.text_ui);
        let t = theme_modal(&a);
        assert_eq!(
            (t.state.selected, t.state.query.as_str()),
            (selected, query)
        );
        assert_eq!(t.original_styles, picked);
        let mut buf = Buffer::empty(LARGE);
        let caret = a
            .render_text(&mut buf)
            .expect("the filter row shows a caret");
        let card = target(&a, StudioHit::ModalArea);
        let row = target(&a, StudioHit::ModalItem(selected));
        assert!(card.contains(caret.into()) && card.contains(row.as_position()));
        press(&mut a, Enter);
        assert!(a.ui.modal.is_none());
        assert_ne!(a.styles, picked);
        Ok(())
    }

    #[test]
    fn bracketed_terminal_types_a_fast_line_as_keys() -> Result<()> {
        use KeyCode::*;
        let mut a = StudioApp::blank()?;
        a.input.bracketed_paste = true;
        for k in [Char('='), Char('1'), Char('+'), Char('2'), Enter] {
            a.handle_event(Event::Key(KeyEvent::new(k, KeyModifiers::NONE)));
        }
        a.tick(Instant::now() + Duration::from_millis(20));
        let a1 = &a.session.active_grid(1).unwrap().cells[&(1, 1)];
        assert_eq!(a1.formula.as_deref(), Some("1+2"));
        assert_eq!(a.ui.view.selection.active.to_a1(), "A2");
        Ok(())
    }

    #[test]
    fn formula_bar_click_measures_from_the_start() -> Result<()> {
        use ratatui::crossterm::event::{MouseButton as B, MouseEventKind as M};
        let mut a = StudioApp::blank()?;
        for _ in 0..200 {
            press(&mut a, KeyCode::Char('x'));
        }
        press(&mut a, KeyCode::Enter);
        press(&mut a, KeyCode::Up);
        press(&mut a, KeyCode::F(6));
        a.render_text(&mut Buffer::empty(AREA));
        let bar = target(&a, StudioHit::FormulaBar);
        pointer(&mut a, M::Down(B::Left), bar.x + 2, bar.y);
        assert!(a.is_editing());
        assert_eq!(a.editor.caret, 2);
        Ok(())
    }

    #[test]
    fn collapsed_ribbon_shows_keytips_in_the_title_row() -> Result<()> {
        let mut a = StudioApp::blank()?;
        let mut d = wave_display(&mut a, Protocol::Kitty);
        a.execute(ViewToggleRibbonCollapse);
        for key in [KeyCode::F(1), KeyCode::Char('W')] {
            press(&mut a, key);
        }
        frame(&mut d, &mut a, LARGE);
        let theme = target(&a, StudioHit::Action(ThemePicker));
        assert!(theme.y < LARGE.height / 4);
        Ok(())
    }
}
