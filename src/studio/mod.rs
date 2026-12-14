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

/// Reuse the shaping and glyph caches across regions and frames.
pub struct StudioFonts {
    pub fonts: cosmic_text::FontSystem,
    pub swash: cosmic_text::SwashCache,
}

impl Default for StudioFonts {
    fn default() -> Self {
        Self {
            fonts: cosmic_text::FontSystem::new(),
            swash: cosmic_text::SwashCache::new(),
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
use bitefoundry_pixel_ui::{DrawCtx, PixelCompositor, RegionSpec, StudioPalette};
use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_theme::{builtin_theme, editorial_dark, SemanticStyles};
use bitefoundry_tui_chrome::{
    is_safe_terminal_area, refresh_cell_px_paused, write_chrome, Editor, EventReader, FramePacer,
    SyncGuard, TerminalGuard, TerminalOptions, ToastQueue, FRAME_MIN_INTERVAL,
};
use bitefoundry_tui_mouse::HitMap;
use geom::{GridGeom, StudioFrameView, StudioHit, StudioUiState};
use layout::StudioLayout;
use ratatui::{
    buffer::Buffer,
    crossterm::{event::Event, terminal},
    layout::Rect,
    Frame,
};
use std::{
    io::{self, Write},
    path::Path,
    sync::mpsc::RecvTimeoutError,
    time::Instant,
};

pub struct StudioApp {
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
    styles: SemanticStyles,
    palette: StudioPalette,
    area: Rect,
    protocol: ProtocolArg,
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
            palette: StudioPalette::from_semantic(&styles, !styles.tokens().is_light),
            styles,
            area: Rect::ZERO,
        }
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

    fn view<'a>(
        session: &'a WorkbookSession,
        ui: &'a StudioUiState,
        layout: StudioLayout,
        palette: &'a StudioPalette,
        styles: &'a SemanticStyles,
        toasts: &'a ToastQueue,
        input: &input::Input,
    ) -> StudioFrameView<'a> {
        let mut v = StudioFrameView::from_parts(session, ui, layout, palette, styles);
        if ui.mode != geom::EditMode::Ready || ui.focus == geom::FocusArea::NameBox {
            v.undo_label = (!input.undo.is_empty()).then_some("Typing");
            v.redo_label = (!input.redo.is_empty()).then_some("Typing");
        }
        v.resize = input.resize_preview();
        v.phase = input.phase;
        v.ghost = input.ghost;
        v.filter_index = input.filter_index;
        v.toast = toasts.current().map(|t| (t.message.as_str(), t.level));
        v
    }

    fn render_text(&mut self, buf: &mut Buffer) -> Option<(u16, u16)> {
        self.area = buf.area;
        let mut view = Self::view(
            &self.session,
            &self.ui,
            StudioLayout::compute(self.area, &self.ui),
            &self.palette,
            &self.styles,
            &self.toasts,
            &self.input,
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
}

#[derive(Default)]
struct Display {
    compositor: PixelCompositor<5>,
    tracker: PixelLayerTracker,

    caps: TerminalGraphicsCaps,
    prev_modal_buf: Option<Buffer>,
    prev_text: Option<Buffer>,
}

impl Display {
    fn cleanup(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.compositor.delete_all_kitty(out)?;
        out.flush()?;
        self.prev_modal_buf = None;
        self.prev_text = None;
        Ok(())
    }

    fn probe(&mut self, app: &mut StudioApp, probe: impl FnOnce() -> (TerminalGraphicsCaps, bool)) {
        let (caps, through) = probe();
        self.caps = caps;
        self.compositor.set_tmux_passthrough(through);
        app.text_ui = caps.protocol == Protocol::Halfblock;
        if app.text_ui {
            app.toasts.warn("No graphics reply. Using text view.");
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
        let layout = StudioLayout::compute(app.area, &app.ui);
        let rects = [
            layout.top,
            layout.left,
            layout.grid,
            layout.sheet_tabs,
            layout.status,
        ];
        let specs = std::array::from_fn(|i| RegionSpec {
            rect: rects[i],
            background: app.palette.chrome_bg,
            kitty_base: SLOT_KITTY_BASES[i],
        });
        let compositor = &mut self.compositor;
        if !compositor.layout(specs, cell) {
            return Ok(false);
        }
        let mut view = StudioApp::view(
            &app.session,
            &app.ui,
            layout,
            &app.palette,
            &app.styles,
            &app.toasts,
            &app.input,
        );
        let fonts = app.fonts.get_or_insert_with(StudioFonts::default);
        view.mdw = Some(popovers::measure_mdw(
            &mut fonts.fonts,
            &app.session.normal_font_spec(),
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
            let hits = &mut app.hits;
            match slot {
                SLOT_TOP => {
                    cursor = chrome::render_top(&mut ctx, area, cell, &view, &mut app.editor, hits)
                }
                SLOT_LEFT => chrome::render_left(&mut ctx, area, cell, &view, hits),
                SLOT_GRID => {
                    cursor = grid_pixel::render_grid(
                        &mut ctx,
                        area,
                        cell,
                        safe_height,
                        &view,
                        &mut app.editor,
                        &mut app.geom,
                        app.input.scroll_state(),
                        hits,
                    )
                    .or(cursor);
                    grid_pixel::pixel_overlays(&mut ctx, &view, &app.geom, hits);
                }
                SLOT_SHEET_TABS => chrome::render_sheet_tabs(&mut ctx, area, cell, &view, hits),
                SLOT_STATUS => chrome::render_status(&mut ctx, area, cell, &view, hits),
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
                chrome::render_drawer_overlay(&mut ctx, rect, cell, &view, &mut app.hits)
            }) {
                return Ok(false);
            }
        }
        let cut = view.modal.map(|m| text_ui::modal_rect(app.area, m));
        compositor.emit(out, protocol, &mut self.tracker, cut.as_slice())?;
        if let Some(rect) = cut.filter(|r| is_safe_terminal_area(*r)) {
            let mut buf = Buffer::empty(rect);
            cursor = text_ui::render_modal(&mut buf, rect, &view, &mut app.editor, &mut app.hits);
            write_cells(out, &buf, self.prev_modal_buf.as_ref(), view.palette)?;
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
        app.input.ants_due,
    ]
    .into_iter()
    .flatten()
    .min()
}

pub fn run_studio(launch: InteractiveLaunch) -> Result<()> {
    let mut guard = TerminalGuard::enter_with_options(TerminalOptions {
        mouse: false,
        focus_change: true,
        ..Default::default()
    })?;
    let mut app = StudioApp::launch(launch)?;
    let mut display = Display::default();
    let pref = app.protocol.to_preference();
    let probe = || probe_terminal_graphics_caps_with_passthrough(pref);
    if !app.text_ui {
        display.probe(&mut app, probe);
    }
    guard.set_mouse_capture(true)?;
    // Timestamp at receipt so a slow image encode cannot merge separate keystrokes.
    let (tx, reader) = std::sync::mpsc::channel();
    let events = EventReader::spawn(move |event| tx.send((Instant::now(), event)).is_ok())?;
    let mut out = io::BufWriter::new(io::stdout());
    let result = (|| -> Result<()> {
        let mut pacer = FramePacer::new(FRAME_MIN_INTERVAL);
        let mut dirty = true;
        let (w, h) = terminal::size()?;
        let mut area = Rect::new(0, 0, w, h);
        let mut was_text = app.text_ui;
        let mut received = None;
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
            let frame = if dirty {
                pacer.next_render_deadline(now)
            } else {
                None
            };
            if dirty && frame.is_none() {
                let sync = SyncGuard::begin()?;
                display.paint(&mut app, area, &mut out)?;
                out.flush()?;
                sync.finish()?;
                pacer.mark_rendered(now);
                dirty = false;
            }
            was_text = app.text_ui;
            let (at, event) = match next_loop_deadline(&app, frame) {
                Some(at) => match reader.recv_timeout(at.saturating_duration_since(Instant::now()))
                {
                    Ok(ev) => ev,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(e) => return Err(e.into()),
                },
                None => reader.recv()?,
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
                text_ui: false,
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
}
