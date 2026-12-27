//! The studio next to an agent: reloading, selection and goto.

use bitefoundry_mcp::handle_json_line;
use bitefoundry_xlsx::{CellCoord, CellRange};
use ratatui::{
    backend::TestBackend,
    crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    Terminal,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::TempDir;
use xlsx_cli::{
    mcp::{self, XlsxMcp},
    ops::{ExternalChangeStatus, PathScope, SessionError, WorkbookSession},
    studio::{
        actions::ActionId::{self, *},
        clipboard::MemoryClipboard,
        geom::{CellSelection, DrawerKind, FocusArea, StudioHit},
        StudioApp,
    },
};

/// One tool call as the stdio server answers it: the JSON-RPC reply.
fn call(max: usize, root: Option<&Path>, read_only: bool, tool: &str, args: Value) -> Value {
    let handler = XlsxMcp::new(PathScope::new(root).unwrap()).with_max_output_chars(max);
    let config = mcp::config(read_only).with_max_output_chars(max);
    let line = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":tool,"arguments":args}});
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let reply = runtime.block_on(handle_json_line(&line.to_string(), &config, &handler));
    serde_json::from_str(&reply.unwrap()).unwrap()
}
fn edit(path: &Path, ops: Value) {
    let reply = call(
        32_000,
        None,
        false,
        "xlsx_edit",
        json!({"path":path,"ops":ops}),
    );
    assert_ne!(reply["result"]["isError"], true, "{reply}");
}
fn set(address: &str, value: impl Into<Value>) -> Value {
    json!({"op":"set","params":{"address":address,"value":value.into()}})
}
fn chart(sheet: &str) -> Value {
    json!({"op":"chart","action":"add","params":{"sheet":sheet,"type":"col",
        "series":[{"values_formula":format!("{sheet}!$B$1:$B$3")}],
        "anchor":{"from_col":3,"from_row":3,"to_col":8,"to_row":12}}})
}
/// Sheet1 and Costs, with numbers in B1:B3 of both.
fn book() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.xlsx");
    create(&path, &["Costs"]);
    (dir, path)
}
fn create(path: &Path, sheets: &[&str]) {
    let reply = call(32_000, None, false, "xlsx_new", json!({"output_path":path}));
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    let mut ops = vec![];
    for sheet in sheets {
        ops.push(json!({"op":"sheet","action":"add","params":{"name":sheet}}));
    }
    for sheet in ["Sheet1"].iter().chain(sheets) {
        for row in 1..=3 {
            ops.push(set(&format!("'{}'!B{row}", sheet.replace('\'', "''")), row));
        }
    }
    edit(path, json!(ops));
}

fn open(path: &Path) -> StudioApp {
    let styles = bitefoundry_theme::SemanticStyles::new(bitefoundry_theme::editorial_dark());
    let mut app = StudioApp::open(path, styles).unwrap();
    app.index_path = path.with_file_name("index.db");
    app.clipboard = Box::<MemoryClipboard>::default();
    app.osc52 = Box::new(std::io::sink());
    app.attach_live();
    screen(&mut app);
    app
}
fn screen(app: &mut StudioApp) -> String {
    let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    let buffer = terminal.backend().buffer();
    buffer.content.iter().map(|c| c.symbol()).collect()
}
fn key(app: &mut StudioApp, code: KeyCode, modifiers: KeyModifiers) {
    app.handle_event(Event::Key(KeyEvent::new(code, modifiers)));
    app.tick(Instant::now() + Duration::from_millis(50));
}
fn press(app: &mut StudioApp, code: KeyCode) {
    key(app, code, KeyModifiers::NONE);
}
fn mouse(app: &mut StudioApp, kind: MouseEventKind, (column, row): (u16, u16)) {
    app.handle_event(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }));
}
const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

fn at(app: &mut StudioApp, a1: &str) {
    app.ui.view.selection = CellSelection::single(CellCoord::from_a1(a1).unwrap());
}
fn shown(app: &StudioApp, a1: &str) -> String {
    let c = CellCoord::from_a1(a1).unwrap();
    let grid = app
        .session
        .active_grid(app.session.position.active_sheet_id);
    let cell = grid.unwrap().cells.get(&(c.row, c.col));
    cell.map(|c| c.display.clone()).unwrap_or_default()
}

/// Saves a new Z1 to both sheets from outside. Returns whether the studio took it.
fn takes_edit(app: &mut StudioApp, path: &Path) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    edit(path, json!([set("Sheet1!Z1", n), set("Costs!Z1", n)]));
    app.check_live();
    shown(app, "Z1") == n.to_string()
}
/// `start` holds back reloads and goto, and `end` alone brings both back.
fn protects(name: &str, start: impl Fn(&mut StudioApp), end: impl Fn(&mut StudioApp)) {
    let (_dir, path) = book();
    let mut app = open(&path);
    start(&mut app);
    assert!(app.has_active_interaction(), "{name}");
    assert!(!takes_edit(&mut app, &path), "{name}");
    assert!(screen(&mut app).contains("[Alt+R] Reload"), "{name}");
    end(&mut app);
    assert!(!app.has_active_interaction(), "{name} ended");
    app.check_live();
    assert_ne!(shown(&app, "Z1"), "", "{name} ended");
    assert!(!screen(&mut app).contains("[Alt+R] Reload"), "{name} ended");
}
fn allows(name: &str, start: impl Fn(&mut StudioApp)) {
    let (_dir, path) = book();
    let mut app = open(&path);
    start(&mut app);
    assert!(!app.has_active_interaction(), "{name}");
    assert!(takes_edit(&mut app, &path), "{name}");
}
fn esc(app: &mut StudioApp) {
    press(app, KeyCode::Esc);
}

#[test]
fn unfinished_actions_hold_back_a_reload_until_they_end() {
    let run = |id: ActionId| move |a: &mut StudioApp| a.execute(id);
    for id in [
        ViewHelp,
        FileOpen,
        FileSaveAs,
        FormatCells,
        ViewCommandPalette,
    ] {
        protects(&format!("{id:?}"), run(id), esc);
    }
    protects("find drawer", run(FindReplace), esc);
    protects("files drawer", run(ViewToggleFilesDrawer), esc);
    protects("pending cut", run(Cut), esc);
    protects("format painter", run(FormatPainter), esc);
    protects("name box", run(EditFocusNameBox), esc);
    protects("empty cell editor", run(EditStartFormula), esc);
    protects("keytips", |a| press(a, KeyCode::F(1)), esc);
    let chord = |a: &mut StudioApp| {
        press(a, KeyCode::F(1));
        press(a, KeyCode::Char('h'));
        assert_eq!(a.ui.keytips.unwrap().leader, Some('H'));
    };
    protects("keytip chord", chord, esc);
    protects("typing", |a| press(a, KeyCode::Char('r')), esc);
    // One key inside the 16 ms that tell typing from a paste.
    let buffered = |a: &mut StudioApp| {
        let x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        a.handle_event(Event::Key(x));
        assert!(!a.is_editing());
    };
    protects("buffered key", buffered, |a| {
        a.tick(Instant::now() + Duration::from_millis(20));
        assert_eq!(a.ui.draft, "x");
        esc(a);
    });

    // Every drag that takes effect on release, also when the release never comes.
    for hit in [
        StudioHit::AutoFillHandle,
        StudioHit::ColumnResize(2),
        StudioHit::RowResize(2),
    ] {
        let grab = move |a: &mut StudioApp| {
            let (area, all) = (a.geom.area, 0..140 * 40u16);
            let mut points = all.map(|i| (i % 140, i / 140));
            let point = points.find(|&(x, y)| {
                area.contains((x, y).into())
                    && match a.hits.hit(x, y) {
                        Some(StudioHit::Grid) => a.geom.hit_test(x, y) == Some(hit),
                        other => other == Some(hit),
                    }
            });
            mouse(a, DOWN, point.unwrap_or_else(|| panic!("no {hit:?}")));
        };
        protects(&format!("{hit:?}"), grab, |a| {
            a.handle_event(Event::FocusLost);
        });
        protects(&format!("{hit:?} released"), grab, |a| {
            mouse(a, UP, (0, 39))
        });
    }
}

#[test]
fn finished_actions_and_idle_views_do_not_hold_back_a_reload() {
    allows("idle grid", |_| {});
    allows("plain copy", |a| {
        a.execute(Copy);
        assert!(a.ui.clipboard_marker.is_some());
    });
    for id in [ReviewDrawer, NameManager, ViewToggleSheetsDrawer] {
        allows(&format!("{id:?}"), move |a| {
            a.execute(id);
            assert_eq!(a.ui.focus, FocusArea::Drawer);
        });
    }
    allows("open but unfocused find drawer", |a| {
        a.execute(FindReplace);
        a.ui.focus = FocusArea::Grid;
        assert_eq!(a.ui.drawer.unwrap().kind, DrawerKind::Find);
    });

    // The option of a saved fill can still be swapped. After Esc only its ranges remain.
    let (_dir, path) = book();
    let mut app = open(&path);
    app.ui.view.selection.range = CellRange::parse("B1:B3").unwrap();
    app.execute(FillDown);
    app.execute(FileSave);
    assert!(app.ui.autofill_option.is_some() && !app.session.is_dirty());
    assert!(!takes_edit(&mut app, &path));
    esc(&mut app);
    app.check_live();
    assert_ne!(shown(&app, "Z1"), "");
}

#[test]
fn a_copy_still_pastes_after_a_reload() {
    let (_dir, path) = book();
    let mut app = open(&path);
    at(&mut app, "B3");
    app.execute(Copy);
    assert!(takes_edit(&mut app, &path));
    at(&mut app, "D9");
    app.execute(Paste);
    assert_eq!(shown(&app, "D9"), "3");
}

#[test]
fn chart_selection_never_outlives_or_leaves_its_sheet() {
    // Alt+F1, Sales, Enter, Ctrl+Z.
    let (_dir, path) = book();
    let mut app = open(&path);
    app.ui.view.selection.range = CellRange::parse("A1:B3").unwrap();
    key(&mut app, KeyCode::F(1), KeyModifiers::ALT);
    app.paste("Sales");
    press(&mut app, KeyCode::Enter);
    assert!(app.ui.selected_chart.is_some() && app.has_active_interaction());
    key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(app.ui.selected_chart.is_none() && !app.session.is_dirty());
    assert!(takes_edit(&mut app, &path));

    // Both sheets have a chart with the same id.
    edit(&path, json!([chart("Sheet1"), chart("Costs")]));
    let mut app = open(&path);
    let ids = |app: &StudioApp, sheet| -> Vec<_> {
        let charts = app.session.charts(sheet).unwrap();
        charts.into_iter().map(|c| c.id).collect()
    };
    assert_eq!(ids(&app, 1), ids(&app, 2));
    // Each click is on another cell, or two would be a double-click.
    let clicks = std::cell::Cell::new(0);
    let click_chart = |app: &mut StudioApp| {
        clicks.set(clicks.get() + 3);
        screen(app);
        let hit = |h: &StudioHit| matches!(h, StudioHit::ChartObject(0));
        let r = app.hits.find_rect(hit).unwrap();
        mouse(app, DOWN, (r.x + clicks.get(), r.y));
        mouse(app, UP, (r.x + clicks.get(), r.y));
        assert!(app.ui.selected_chart.is_some());
    };

    // Sheet1 D4=7, Costs, its chart, Ctrl+Z.
    at(&mut app, "D4");
    press(&mut app, KeyCode::Char('7'));
    press(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::PageDown, KeyModifiers::CONTROL);
    click_chart(&mut app);
    key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert_eq!(app.sheet_name(), "Sheet1");
    assert!(app.ui.selected_chart.is_none());
    assert!(takes_edit(&mut app, &path));
    press(&mut app, KeyCode::Delete);
    assert_eq!((ids(&app, 1).len(), ids(&app, 2).len()), (1, 1));
    key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);

    // Undo on the same sheet keeps the selection of a chart that is still there.
    press(&mut app, KeyCode::Char('7'));
    press(&mut app, KeyCode::Enter);
    click_chart(&mut app);
    key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(app.ui.selected_chart.is_some());

    // The selected chart waits for its Delete, which leaves the cells alone.
    at(&mut app, "B2");
    assert!(!takes_edit(&mut app, &path));
    press(&mut app, KeyCode::Delete);
    assert_eq!((ids(&app, 1).len(), shown(&app, "B2")), (0, "2".into()));
    key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(!app.has_active_interaction());
    app.check_live();
    assert_ne!(shown(&app, "Z1"), "");
    click_chart(&mut app);
    esc(&mut app);
    assert!(takes_edit(&mut app, &path));

    // Sheet1 chart, add a sheet, Ctrl+S.
    click_chart(&mut app);
    app.execute(SheetAdd);
    app.execute(FileSave);
    assert!(app.ui.selected_chart.is_none() && !app.session.is_dirty());
    assert!(!app.has_active_interaction());
    edit(&path, json!([set("Sheet1!Z1", "NEW")]));
    app.check_live();
    let sheet1 = app.session.active_grid(1).unwrap();
    assert_eq!(sheet1.cells[&(1, 26)].display, "NEW");
    assert_eq!(app.session.external_status(), ExternalChangeStatus::Clean);
}

#[test]
fn a_reload_keeps_the_sheet_by_name_with_its_position_and_zoom() {
    let (dir, path) = book();
    let mut app = open(&path);
    at(&mut app, "C7");
    key(&mut app, KeyCode::PageDown, KeyModifiers::CONTROL);
    app.ui.view.selection = CellSelection {
        range: CellRange::parse("D90:F95").unwrap(),
        additional: vec![CellRange::parse("H99").unwrap()],
        ..CellSelection::single(CellCoord::from_a1("E91").unwrap())
    };
    (app.ui.view.top_row, app.ui.view.left_col, app.ui.zoom) = (80, 3, 130);
    app.execute(ReviewDrawer);
    let selection = app.ui.view.selection.clone();
    let id = app.session.position.active_sheet_id;

    // The same tab with another id, behind a new first tab.
    let other = dir.path().join("other.xlsx");
    create(&other, &["First", "Second", "Costs"]);
    fs::rename(&other, &path).unwrap();
    app.check_live();
    assert_eq!(app.sheet_name(), "Costs");
    assert_ne!(app.session.position.active_sheet_id, id);
    let view = &app.ui.view;
    assert_eq!((view.top_row, view.left_col, app.ui.zoom), (80, 3, 130));
    assert_eq!(view.selection, selection);
    assert_eq!(app.session.position.selection, selection);
    assert_eq!(app.session.position.anchor, CellCoord { row: 80, col: 3 });
    assert_eq!(app.ui.drawer.unwrap().kind, DrawerKind::Review);
    // The other tabs remember where they were, too.
    for _ in 0..3 {
        key(&mut app, KeyCode::PageUp, KeyModifiers::CONTROL);
    }
    assert_eq!(app.sheet_name(), "Sheet1");
    assert_eq!(app.ui.view.selection.active.to_a1(), "C7");
    key(&mut app, KeyCode::PageDown, KeyModifiers::CONTROL);

    // A deleted tab leaves the one the new file shows.
    let position = WorkbookSession::open(&{
        create(&other, &["Costs"]);
        other.clone()
    });
    let active = position.unwrap().position.active_sheet_id;
    fs::rename(&other, &path).unwrap();
    app.check_live();
    assert_eq!(app.session.position.active_sheet_id, active);
    screen(&mut app);
}

#[test]
fn unsaved_edits_choose_between_reload_and_keep() {
    let (_dir, path) = book();
    let mut app = open(&path);
    let dirty = |app: &mut StudioApp| {
        at(app, "A1");
        press(app, KeyCode::Char('5'));
        press(app, KeyCode::Enter);
        assert!(app.session.is_dirty());
    };
    dirty(&mut app);
    assert!(!takes_edit(&mut app, &path));
    assert!(screen(&mut app).contains("[Alt+R] Reload · [Alt+K] Keep"));

    // Typed words are not answers, however slowly they start.
    for word in ["rent", "kent", "Rent", "Kent"] {
        at(&mut app, "A2");
        for c in word.chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.ui.draft, word);
        // Nor are the shortcuts while a cell is being typed.
        key(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
        key(&mut app, KeyCode::Char('k'), KeyModifiers::ALT);
        assert_eq!(app.ui.draft, word);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            (shown(&app, "A1"), shown(&app, "A2")),
            ("5".into(), word.into())
        );
        assert!(screen(&mut app).contains("[Alt+R] Reload"));
    }

    key(&mut app, KeyCode::Char('k'), KeyModifiers::ALT);
    assert!(!screen(&mut app).contains("[Alt+R] Reload"));
    assert!(app.session.is_dirty() && !app.is_editing());
    app.check_live();
    assert!(!screen(&mut app).contains("[Alt+R] Reload"));
    // Saving would still overwrite the other version.
    assert!(matches!(
        app.session.save(),
        Err(SessionError::ExternalConflict)
    ));

    // A newer version asks again. One that does not open keeps everything.
    assert!(!takes_edit(&mut app, &path));
    assert!(screen(&mut app).contains("[Alt+R] Reload"));
    let good = fs::read(&path).unwrap();
    fs::write(&path, "not a workbook").unwrap();
    app.check_live();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
    assert!(app.session.is_dirty() && shown(&app, "A1") == "5");
    assert!(app.session.undo_label().is_some());
    fs::write(&path, good).unwrap();
    app.toasts.clear();
    app.check_live();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
    assert!(!app.session.is_dirty() && shown(&app, "A1").is_empty());
    assert_ne!(shown(&app, "Z1"), "");

    // An idle studio survives a broken file as well.
    fs::write(&path, "not a workbook").unwrap();
    app.check_live();
    assert_eq!(shown(&app, "B3"), "3");

    // Rewriting the same bytes is no change.
    let (_dir, path) = book();
    let mut app = open(&path);
    dirty(&mut app);
    fs::write(&path, fs::read(&path).unwrap()).unwrap();
    app.check_live();
    assert!(!screen(&mut app).contains("[Alt+R] Reload"));
    app.session.save().unwrap();
}

#[test]
fn selection_addresses_are_quoted_and_the_preview_is_what_the_grid_shows() {
    let (_dir, path) = book();
    edit(
        &path,
        json!([
            {"op":"sheet","action":"add","params":{"name":"Q1 Sales"}},
            {"op":"sheet","action":"add","params":{"name":"O'Brien"}},
            set("'Q1 Sales'!B2", "Rent"),
            {"op":"set","params":{"address":"'Q1 Sales'!C3","value":"40+2","formula":true}},
            {"op":"set","params":{"address":"'Q1 Sales'!B4","value":"6*7000","formula":true}},
            {"op":"format","params":{"address":"'Q1 Sales'!C3","patch":{"hidden":true}}},
            {"op":"rows","action":"hide","params":{"address":"'Q1 Sales'!B4"}}
        ]),
    );
    edit(
        &path,
        json!([{"op":"protection","action":"set","params":{"scope":"Q1 Sales"}}]),
    );
    let mut app = open(&path);
    let id = |app: &StudioApp, name: &str| {
        let tab = app.ui.visible_sheets.iter().find(|s| s.name == name);
        tab.unwrap().sheet_id
    };
    let show = |app: &mut StudioApp, name: &str| {
        while app.sheet_name() != name {
            let to = id(app, name) > app.session.position.active_sheet_id;
            let code = if to {
                KeyCode::PageDown
            } else {
                KeyCode::PageUp
            };
            key(app, code, KeyModifiers::CONTROL);
        }
    };
    show(&mut app, "Q1 Sales");
    app.ui.view.selection = CellSelection {
        range: CellRange::parse("B2:C4").unwrap(),
        additional: vec![
            CellRange::parse("E1").unwrap(),
            CellRange::parse("B2").unwrap(),
        ],
        ..CellSelection::single(CellCoord::from_a1("C3").unwrap())
    };
    // The formula view shows formulas on screen, never here.
    app.execute(FormulaToggleShow);
    let snapshot = app.selection_snapshot();
    assert_eq!(
        (
            snapshot.app.as_str(),
            snapshot.dirty,
            Path::new(&snapshot.file)
        ),
        ("xlsx", false, path.as_path())
    );
    assert_eq!(
        snapshot.selection,
        json!({
            "kind": "xlsx_range",
            "sheet": "Q1 Sales",
            "active": "'Q1 Sales'!C3",
            "primary_range": "'Q1 Sales'!B2:C4",
            "ranges": ["'Q1 Sales'!B2:C4", "'Q1 Sales'!E1", "'Q1 Sales'!B2"],
            "text_preview": "Rent\n\t42\nRent"
        })
    );
    show(&mut app, "O'Brien");
    let selection = app.selection_snapshot().selection;
    assert_eq!(selection["active"], "'O''Brien'!A1");
    assert_eq!(selection["primary_range"], "'O''Brien'!A1");
}

#[test]
fn goto_is_an_edit_that_read_only_servers_do_not_have() {
    let (dir, path) = book();
    let before = fs::read(&path).unwrap();
    let goto = |root: Value, params: Value, ro| {
        let mut args = json!({"path":path,"ops":[{"op":"goto","params":params}]});
        args.as_object_mut()
            .unwrap()
            .extend(root.as_object().unwrap().clone());
        call(32_000, Some(dir.path()), ro, "xlsx_edit", args).to_string()
    };
    let a1 = json!({"address":"A1"});
    assert!(goto(json!({}), a1.clone(), false).contains("no_active_studio"));
    let refused = goto(json!({}), a1.clone(), true);
    assert!(refused.contains("read-only") && !refused.contains("no_active_studio"));
    for (root, params) in [
        (json!({}), json!({})),
        (json!({"output_path":"copy.xlsx"}), a1.clone()),
        (json!({"path":"/etc/book.xlsx"}), a1.clone()),
    ] {
        let reply = goto(root, params, false);
        assert!(reply.contains("\"isError\":true"), "{reply}");
        assert!(!reply.contains("no_active_studio"), "{reply}");
    }
    let mixed = json!({"path":path,"ops":[{"op":"goto","params":a1}, set("A1", 1)]});
    let reply = call(32_000, None, false, "xlsx_edit", mixed);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(fs::read(&path).unwrap(), before);

    let select = |path: &str| {
        let args = json!({"op":"selection","path":path});
        let reply = call(32_000, Some(dir.path()), true, "xlsx_inspect", args);
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let error = &reply["result"]["structuredContent"]["error"];
        error["message"].as_str().unwrap().to_owned()
    };
    let none = select("book.xlsx");
    assert!(none.starts_with("no_active_studio") && !none.contains('\n'));
    assert!(!select("/etc/book.xlsx").contains("no_active_studio"));
}

/// The real binary in a pseudoterminal.
#[cfg(unix)]
mod terminal {
    use super::*;
    use bitefoundry_serve::studio_bridge::{fetch_selection, post_goto, StudioClientError};
    use std::{
        fs::File,
        io::{Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::process::CommandExt,
        },
        process::{Child, Command},
        sync::{Arc, Mutex},
        thread,
    };

    struct Studio {
        child: Child,
        dir: PathBuf,
        input: File,
        output: Arc<Mutex<Vec<u8>>>,
    }
    impl Drop for Studio {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            // A killed studio cannot remove its registration.
            for (file, entry) in registry() {
                if Path::new(entry["file_path"].as_str().unwrap_or_default()).starts_with(&self.dir)
                {
                    let _ = fs::remove_file(file);
                }
            }
        }
    }
    impl Studio {
        fn start(dir: &Path, args: &[&str]) -> Self {
            Self::start_with(dir, args, &[])
        }
        fn start_with(dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Self {
            Self::start_sized(dir, args, env, (140, 40))
        }
        fn start_sized(
            dir: &Path,
            args: &[&str],
            env: &[(&str, &Path)],
            (ws_col, ws_row): (u16, u16),
        ) -> Self {
            let (mut master, mut slave) = (0, 0);
            let mut size = libc::winsize {
                ws_row,
                ws_col,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: the out-pointers and the size are valid for the call.
            let opened = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::addr_of_mut!(size),
                )
            };
            assert_eq!(opened, 0);
            // SAFETY: openpty just returned both descriptors, and nothing else owns them.
            let (mut read, tty) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
            let mut command = Command::new(env!("CARGO_BIN_EXE_xlsx"));
            command
                .args(args)
                .arg("--text-ui")
                .current_dir(dir)
                .env("TERM", "xterm-256color")
                .env("XLSX_DATA_DIR", dir.join("data"))
                .env_remove("TMUX")
                .envs(env.iter().copied())
                .stdin(tty.try_clone().unwrap())
                .stdout(tty.try_clone().unwrap())
                .stderr(tty.try_clone().unwrap());
            let fd = tty.as_raw_fd();
            // SAFETY: both calls are async-signal-safe, and fd stays open until the exec.
            unsafe {
                command.pre_exec(move || {
                    if libc::setsid() < 0 || libc::ioctl(fd, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn().unwrap();
            let input = read.try_clone().unwrap();
            let output = Arc::new(Mutex::new(vec![]));
            let sink = output.clone();
            thread::spawn(move || {
                let mut chunk = [0; 65536];
                while let Ok(n @ 1..) = read.read(&mut chunk) {
                    sink.lock().unwrap().extend(&chunk[..n]);
                }
            });
            Self {
                child,
                dir: dir.canonicalize().unwrap(),
                input,
                output,
            }
        }
        fn send(&mut self, keys: &str) {
            self.input.write_all(keys.as_bytes()).unwrap();
            // Longer than the paste detection waits.
            thread::sleep(Duration::from_millis(60));
        }
        /// Forgets what was drawn so far.
        fn mark(&self) {
            self.output.lock().unwrap().clear();
        }
        fn drew(&self, text: &str) -> bool {
            let output = self.output.lock().unwrap();
            output.windows(text.len()).any(|w| w == text.as_bytes())
        }
        fn wait(&self, text: &str) {
            until(text, || self.drew(text));
        }
    }
    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let limit = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < limit, "timed out: {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }
    fn ready(path: &Path) {
        until("bridge", || fetch_selection("xlsx", path).is_ok());
    }
    fn goto(path: &Path, address: &str) -> Result<Value, String> {
        post_goto("xlsx", path, &json!({ "address": address })).map_err(|e| match e {
            StudioClientError::Rejected { code, .. } => code,
            e => e.to_string(),
        })
    }
    fn active(path: &Path) -> Value {
        fetch_selection("xlsx", path).unwrap().selection["active"].clone()
    }
    fn closed(path: &Path) -> bool {
        let reply = fetch_selection("xlsx", path);
        matches!(reply, Err(StudioClientError::NoActiveStudio { .. }))
    }
    /// The discovery files, which hold the tokens.
    fn registry() -> Vec<(PathBuf, Value)> {
        let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir).join("bitefoundry"),
            // SAFETY: geteuid always succeeds.
            None => std::env::temp_dir()
                .join(format!("bitefoundry-studio-{}", unsafe { libc::geteuid() })),
        };
        let read = |e: fs::DirEntry| {
            let entry = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
            Some((e.path(), entry))
        };
        let files = fs::read_dir(dir).into_iter().flatten().flatten();
        files.filter_map(read).collect()
    }
    fn registrations(path: &Path) -> Vec<Value> {
        let path = json!(path.canonicalize().unwrap());
        let entries = registry().into_iter().map(|(_, entry)| entry);
        entries.filter(|e| e["file_path"] == path).collect()
    }

    /// What the saved file shows in a cell.
    fn saved(path: &Path, sheet: u32, a1: &str) -> String {
        let session = WorkbookSession::open(path).unwrap();
        let c = CellCoord::from_a1(a1).unwrap();
        let cell = session
            .active_grid(sheet)
            .unwrap()
            .cells
            .get(&(c.row, c.col));
        cell.map(|c| c.display.clone()).unwrap_or_default()
    }
    /// Types `text` into the active cell and saves.
    fn type_and_save(studio: &mut Studio, path: &Path, text: &str) {
        studio.send(text);
        studio.send("\r");
        until("edit", || fetch_selection("xlsx", path).unwrap().dirty);
        studio.send("\x13"); // Ctrl+S
        until("save", || !fetch_selection("xlsx", path).unwrap().dirty);
    }

    fn replace(path: &Path, bytes: &[u8]) {
        let next = path.with_extension("next");
        fs::write(&next, bytes).unwrap();
        fs::rename(&next, path).unwrap();
    }
    /// Replaces the file in one step and times until `text` is on screen.
    fn swap(studio: &Studio, path: &Path, bytes: &[u8], text: &str) -> Duration {
        replace(path, bytes);
        let start = Instant::now();
        studio.wait(text);
        start.elapsed()
    }

    #[test]
    fn an_idle_studio_draws_an_external_edit_within_300_ms() {
        let (dir, path) = book();
        let versions: Vec<_> = (0..4)
            .map(|i| {
                edit(&path, json!([set("C5", format!("LIVE{i}"))]));
                fs::read(&path).unwrap()
            })
            .collect();
        for args in [&["book.xlsx"][..], &["open", "book.xlsx", "--no-bridge"]] {
            fs::write(&path, &versions[0]).unwrap();
            let studio = Studio::start(dir.path(), args);
            studio.wait("LIVE0");
            // The digit is all that changes on screen, so look for it in the redrawn cell.
            thread::sleep(Duration::from_millis(300));
            let mut times = vec![];
            for (i, bytes) in versions.iter().enumerate().skip(1) {
                studio.mark();
                times.push(swap(&studio, &path, bytes, &i.to_string()));
                thread::sleep(Duration::from_millis(200));
            }
            println!("external edit to redraw: {times:?}");
            // Other tests share the machine; the best run shows what the studio adds.
            assert!(times.iter().min().unwrap() <= &Duration::from_millis(300));
            assert_eq!(closed(&path), args.contains(&"--no-bridge"));
        }
    }

    #[test]
    fn without_a_private_registry_only_the_bridge_is_off() {
        let (dir, path) = book();
        // A file where the directory of the registry should be.
        let env = [("XDG_RUNTIME_DIR", path.as_path())];
        let studio = Studio::start_with(dir.path(), &["book.xlsx"], &env);
        studio.wait("Studio bridge is off");
        edit(&path, json!([set("C5", "RELOADED")]));
        studio.wait("RELOADED");
        assert!(closed(&path));
    }

    #[test]
    fn a_waiting_edit_loads_as_soon_as_a_chord_is_cancelled() {
        let (dir, path) = book();
        let mut studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        studio.send("\x1bOP"); // F1
        studio.send("h");
        edit(&path, json!([set("C5", "WAITED")]));
        studio.wait("[Alt+R] Reload");
        assert_eq!(goto(&path, "Costs!A1"), Err("active_interaction".into()));
        assert!(!studio.drew("WAITED"));
        assert_eq!(active(&path), "'Sheet1'!A1");
        studio.send("\x1b");
        studio.wait("WAITED");
        assert!(goto(&path, "Costs!A1").is_ok());
    }

    #[test]
    fn goto_shows_targets_of_the_newest_file_and_spares_unsaved_work() {
        let (dir, path) = book();
        let mut studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        // The tab exists only in a version that the watcher has not reported yet.
        edit(
            &path,
            json!([
                {"op":"sheet","action":"add","params":{"name":"Q1 Sales"}},
                {"op":"sheet","action":"add","params":{"name":"Secret"}},
                {"op":"sheet","action":"hide","params":{"sheet":"Secret"}},
                {"op":"rows","action":"hide","params":{"address":"'Q1 Sales'!A5:A6"}},
                set("'Q1 Sales'!AB900", "FARAWAY"),
                set("'Q1 Sales'!C20", "NEARBY")
            ]),
        );
        let shown = goto(&path, "'Q1 Sales'!AB900:AC901").unwrap();
        assert_eq!(shown, json!({"address":"'Q1 Sales'!AB900:AC901"}));
        assert!(studio.drew("FARAWAY"));
        let selection = fetch_selection("xlsx", &path).unwrap().selection;
        assert_eq!(selection["primary_range"], "'Q1 Sales'!AB900:AC901");
        assert_eq!(selection["text_preview"], "FARAWAY");

        // Row 20 of another tab is in the rows of the last frame, but not in this tab's view.
        goto(&path, "Sheet1!A20").unwrap();
        goto(&path, "Sheet1!A1").unwrap();
        studio.mark();
        goto(&path, "'Q1 Sales'!C20").unwrap();
        assert!(studio.drew("NEARBY"));

        for (address, reason) in [
            ("nonsense", "invalid_target"),
            ("Nowhere!A1", "not_found"),
            ("Secret!A1", "not_found"),
            ("A5:C6", "hidden_target"),
        ] {
            assert_eq!(goto(&path, address), Err(reason.into()), "{address}");
        }
        let bad = post_goto("xlsx", &path, &json!({"address":5}));
        assert!(bad.unwrap_err().to_string().starts_with("invalid_target"));
        assert_eq!(active(&path), "'Q1 Sales'!C20");

        // A key sent just before the request is typed first.
        studio.input.write_all(b"9").unwrap();
        thread::sleep(Duration::from_millis(5));
        assert_eq!(goto(&path, "Sheet1!A1"), Err("active_interaction".into()));
        studio.send("\r");
        assert_eq!(goto(&path, "Sheet1!A1"), Err("dirty".into()));
        assert!(fetch_selection("xlsx", &path).unwrap().dirty);
        studio.send("\x13"); // Ctrl+S
        until("save", || !fetch_selection("xlsx", &path).unwrap().dirty);
        assert!(goto(&path, "Sheet1!A1").is_ok());
    }

    #[test]
    fn words_typed_beside_the_conflict_message_reach_the_cells() {
        let (dir, path) = book();
        let mut studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        studio.send("5\r");
        edit(&path, json!([set("C5", "THEIRS")]));
        studio.wait("[Alt+R] Reload · [Alt+K] Keep");
        let preview = |address: &str| {
            let selection = fetch_selection("xlsx", &path).unwrap();
            assert!(selection.dirty, "{address}");
            assert_eq!(selection.selection["active"], address);
            selection.selection["text_preview"].clone()
        };
        for (word, address) in [("rent", "'Sheet1'!A2"), ("kent", "'Sheet1'!A3")] {
            studio.send(&word[..1]);
            thread::sleep(Duration::from_millis(90));
            studio.send(&word[1..]);
            studio.send("\r");
            studio.send("\x1b[A"); // Up, back to the typed cell
            until(word, || preview(address) == word);
            studio.send("\x1b[B");
        }
        assert!(!studio.drew("THEIRS"));
        studio.send("\x1br");
        studio.wait("THEIRS");
        assert!(!fetch_selection("xlsx", &path).unwrap().dirty);
        goto(&path, "A1:A3").unwrap();
        let selection = fetch_selection("xlsx", &path).unwrap().selection;
        assert_eq!(selection["text_preview"], "");
    }

    #[test]
    fn goto_activates_the_first_visible_cell_of_a_range() {
        let (dir, path) = book();
        edit(
            &path,
            json!([
                set("B5", "HIDDEN"),
                {"op":"rows","action":"hide","params":{"address":"A5"}},
                {"op":"columns","action":"hide","params":{"address":"E1"}}
            ]),
        );
        let mut studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        assert_eq!(goto(&path, "B5"), Err("hidden_target".into()));
        assert_eq!(active(&path), "'Sheet1'!A1");
        goto(&path, "E5:F6").unwrap();
        assert_eq!(active(&path), "'Sheet1'!F6");
        let shown = goto(&path, "B5:B6").unwrap();
        assert_eq!(shown, json!({"address":"'Sheet1'!B5:B6"}));
        let selection = fetch_selection("xlsx", &path).unwrap().selection;
        assert_eq!(selection["active"], "'Sheet1'!B6");
        assert_eq!(selection["primary_range"], "'Sheet1'!B5:B6");
        type_and_save(&mut studio, &path, "9");
        assert_eq!(saved(&path, 1, "B5"), "HIDDEN");
        assert_eq!(saved(&path, 1, "B6"), "9");
    }

    #[test]
    fn a_goto_that_cannot_be_shown_goes_back() {
        let (dir, path) = book();
        edit(
            &path,
            json!([{"op":"freeze","params":{"address":"A31","mode":"row"}}]),
        );
        let small = |dir: &Path| Studio::start_sized(dir, &["book.xlsx"], &[], (80, 24));
        let mut studio = small(dir.path());
        ready(&path);
        goto(&path, "A1").unwrap();
        assert_eq!(goto(&path, "B70"), Err("not_visible".into()));
        assert_eq!(active(&path), "'Sheet1'!A1");
        type_and_save(&mut studio, &path, "9");
        assert_eq!(saved(&path, 1, "A1"), "9");
        assert_eq!(saved(&path, 1, "B70"), "");

        // From another sheet as well, which both sheets still remember.
        goto(&path, "Sheet1!C3").unwrap();
        goto(&path, "Costs!D40:E41").unwrap();
        assert_eq!(goto(&path, "Sheet1!B70"), Err("not_visible".into()));
        let selection = fetch_selection("xlsx", &path).unwrap().selection;
        assert_eq!(selection["active"], "'Costs'!D40");
        assert_eq!(selection["primary_range"], "'Costs'!D40:E41");
        studio.send("\x1b[5;5~"); // Ctrl+PgUp
        until("Sheet1", || active(&path) == "'Sheet1'!C3");
        studio.send("\x1b[6;5~");
        until("Costs", || active(&path) == "'Costs'!D40");
        type_and_save(&mut studio, &path, "8");
        assert_eq!(saved(&path, 2, "D40"), "8");
        assert_eq!(saved(&path, 1, "B70"), "");
    }

    #[test]
    fn goto_never_reports_a_cell_behind_a_drawer() {
        let (dir, path) = book();
        // Below the targets, because the formula bar shows the target itself.
        edit(&path, json!([set("A7", "COVERED"), set("E7", "BESIDE")]));
        let mut studio = Studio::start_sized(dir.path(), &["book.xlsx"], &[], (80, 24));
        ready(&path);
        studio.wait("COVERED");
        goto(&path, "F9").unwrap();
        studio.send("\x1bOP"); // F1 W S opens the Sheets drawer over the grid.
        studio.send("w");
        studio.send("s");
        studio.mark();
        assert_eq!(goto(&path, "A6"), Err("not_visible".into()));
        assert_eq!(active(&path), "'Sheet1'!F9");
        assert!(!studio.drew("COVERED"));

        // Scrolling brings any later column out from behind it.
        goto(&path, "Z900").unwrap();
        studio.mark();
        goto(&path, "E6").unwrap();
        assert_eq!(active(&path), "'Sheet1'!E6");
        assert!(studio.drew("BESIDE"));

        studio.send("\x1b");
        studio.mark();
        goto(&path, "A6").unwrap();
        assert!(studio.drew("COVERED"));
    }

    #[test]
    fn goto_loads_a_repaired_file_at_once() {
        let (dir, path) = book();
        let old = fs::read(&path).unwrap();
        edit(
            &path,
            json!([
                {"op":"sheet","action":"add","params":{"name":"Repaired"}},
                set("Repaired!B2", "VALID")
            ]),
        );
        let good = fs::read(&path).unwrap();
        fs::write(&path, &old).unwrap();
        let studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        for repaired in [&good, &old] {
            replace(&path, b"not a workbook");
            assert_eq!(goto(&path, "Costs!A1"), Err("reload_failed".into()));
            // The watcher has reported the broken version, too.
            thread::sleep(Duration::from_millis(400));
            assert_eq!(goto(&path, "Costs!A1"), Err("reload_failed".into()));
            replace(&path, repaired);
            let start = Instant::now();
            let found = goto(&path, "Repaired!B2");
            println!("goto after the repair: {:?}", start.elapsed());
            if *repaired == good {
                found.unwrap();
                assert!(studio.drew("VALID"));
                assert_eq!(active(&path), "'Repaired'!B2");
            } else {
                assert_eq!(found, Err("not_found".into()));
                goto(&path, "Costs!A1").unwrap();
            }
        }
    }

    #[test]
    fn each_document_has_its_own_token() {
        let (dir, path) = book();
        let mut studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        let token = |path: &Path| {
            let found = registrations(path);
            assert_eq!(found.len(), 1);
            found[0]["token"].clone()
        };
        let first = token(&path);
        studio.send("5\r");
        studio.send("\x0e"); // Ctrl+N asks first; Esc cancels.
        studio.send("\x1b");
        thread::sleep(Duration::from_millis(100));
        assert_eq!(token(&path), first);
        // Neither does F6, which finds no graphics here, or saving in place.
        studio.send("\x1b[17~");
        studio.wait("graphics reply");
        studio.send("\x13");
        until("save", || !fetch_selection("xlsx", &path).unwrap().dirty);
        assert_eq!(token(&path), first);

        studio.send("\x1b[24~"); // F12, Save As
        studio.send("second.xlsx");
        studio.send("\r");
        let second = dir.path().join("second.xlsx");
        ready(&second);
        assert!(closed(&path));
        assert_ne!(token(&second), first);

        // Its new file is watched, and the old one no longer.
        edit(&second, json!([set("C5", "SECOND")]));
        studio.wait("SECOND");

        studio.send("\x0e");
        until("teardown", || closed(&second));
        assert!(registrations(&second).is_empty());
        studio.send("7\r");
        studio.send("\x13");
        studio.send("third.xlsx");
        studio.send("\r");
        ready(&dir.path().join("third.xlsx"));
    }

    #[test]
    fn mcp_reads_the_selection_within_its_budget() {
        use axum::{body::Body, http::Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let (dir, path) = book();
        edit(&path, json!([set("A1", "long \"text\" ".repeat(400))]));
        let _studio = Studio::start(dir.path(), &["book.xlsx"]);
        ready(&path);
        let root = Some(dir.path());
        let path_args = json!({"op":"selection","path":path});
        let http = |max: usize| -> Value {
            let router =
                xlsx_cli::serve::router_with_budget(PathScope::new(root).unwrap(), true, max);
            let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"xlsx_inspect","arguments":path_args}});
            let request = Request::post("/mcp")
                .header("host", "127.0.0.1:8788")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let reply = router.oneshot(request).await.unwrap();
                let bytes = reply.into_body().collect().await.unwrap().to_bytes();
                serde_json::from_slice(&bytes).unwrap()
            })
        };
        let full = call(32_000, root, true, "xlsx_inspect", path_args.clone());
        let full = full["result"]["structuredContent"].clone();
        assert!(full["selection"]["text_preview"].as_str().unwrap().len() > 4000);
        let max = 420;
        for reply in [
            call(max, root, true, "xlsx_inspect", path_args.clone()),
            http(max),
        ] {
            let result = &reply["result"];
            assert_ne!(result["isError"], true, "{reply}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.chars().count() <= max, "{text}");
            let mut kept = result["structuredContent"].clone();
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), kept);
            let preview = kept["selection"]["text_preview"].take();
            assert!(preview.as_str().unwrap().ends_with('…'));
            let mut expected = full.clone();
            expected["selection"]["text_preview"].take();
            assert_eq!(kept, expected);
        }
        let tiny = call(50, root, true, "xlsx_inspect", path_args.clone());
        assert_eq!(tiny["result"]["isError"], true, "{tiny}");

        let ops = json!([{"op":"goto","params":{"address":"Costs!B2"}}]);
        let edit = json!({"path":path,"ops":ops});
        let before = fs::read(&path).unwrap();
        let reply = call(32_000, root, false, "xlsx_edit", edit);
        assert_eq!(
            reply["result"]["structuredContent"],
            json!({"address":"'Costs'!B2"}),
            "{reply}"
        );
        assert_eq!(active(&path), "'Costs'!B2");
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
