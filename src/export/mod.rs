//! Shared layouts and workbook export backends.
pub mod page_plan;
pub mod pdf_png;
pub mod scene;
pub mod text_export;

use crate::ops::{PathScope, WorkbookSession, WriteTarget};
use anyhow::{ensure, Result};
use bitefoundry_runtime::write_atomic_no_follow;

/// Use the session's resolved input path, including for unsaved edits.
fn target(
    scope: &PathScope,
    book: &WorkbookSession,
    path: &str,
    overwrite: bool,
) -> Result<WriteTarget> {
    let dst = scope.resolve_write(path)?;
    if let Some(src) = book.path() {
        dst.check_not_same_file(src)?;
    }
    ensure!(
        overwrite || !dst.raw_path.try_exists()?,
        "output already exists: {path}"
    );
    Ok(dst)
}

fn save(
    scope: &PathScope,
    book: &WorkbookSession,
    path: &str,
    overwrite: bool,
    bytes: &[u8],
) -> Result<()> {
    let lock = target(scope, book, path, overwrite)?.write_lock();
    let _guard = lock
        .try_lock()
        .map_err(|_| anyhow::anyhow!("export in progress"))?;
    let dst = target(scope, book, path, overwrite)?;
    write_atomic_no_follow(&dst.raw_path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{page_plan::*, pdf_png::*, text_export::*, *};
    use crate::{ops::OverwritePolicy, studio::print_preview::PrintPreviewState};
    use bitefoundry_xlsx::*;
    use std::{fs, io::Cursor, process::Command};

    fn range(s: &str) -> CellRange {
        CellRange::parse(s).unwrap()
    }
    fn apply(book: &mut WorkbookSession, edits: &[XlsxEdit]) -> Result<()> {
        book.apply_edits(edits, EditOptions::default(), book.position.clone())?;
        Ok(())
    }
    fn fixture() -> Result<WorkbookSession> {
        let mut book = WorkbookSession::blank()?;
        let sheet_id = book.position.active_sheet_id;
        let mut edits = import_edits(
            &book,
            "한글,hidden,1234\n2,,6\n3,,9\n4,,12".as_bytes(),
            &ImportOptions::default(),
            None,
        )?;
        edits.extend([
            XlsxEdit::Columns(AxisEdit::SetHidden {
                sheet_id,
                start: 2,
                end: 2,
                hidden: true,
            }),
            XlsxEdit::Format {
                sheet_id,
                range: range("C4"),
                patch: StylePatch {
                    fill_color: PatchField::Set(StyleColor::Rgb("FFFF0000".into())),
                    ..Default::default()
                },
            },
            XlsxEdit::PageSetup(PageEdit::Set {
                sheet_id,
                setup: Box::new(PageSetupInfo {
                    print_area: vec![range("A1:C4")],
                    repeat_rows: Some((1, 1)),
                    row_breaks: vec![ManualBreak {
                        id: 3,
                        min: 0,
                        max: 16383,
                    }],
                    paper_size: Some(9),
                    ..Default::default()
                }),
            }),
        ]);
        apply(&mut book, &edits)?;
        Ok(book)
    }
    #[test]
    fn blank_cells_print_their_conditional_formats() -> Result<()> {
        let mut book = WorkbookSession::blank()?;
        let red = StyleColor::Rgb("FFFF0000".into());
        let fill = FillStyle {
            pattern: Some("solid".into()),
            fg_color: Some(red.clone()),
            bg_color: Some(red),
        };
        let rule = ConditionalFormatRule {
            id: String::new(),
            ranges: vec![range("C4")],
            priority: 1,
            stop_if_true: false,
            kind: CfRuleKind::Expression,
            operator: None,
            formulas: vec!["TRUE".into()],
            dxf_id: None,
            dxf: Some(Box::new(DxfStyle {
                fill: Some(fill),
                ..Default::default()
            })),
            thresholds: vec![],
            colors: vec![],
            show_value: true,
        };
        let a1 = XlsxEdit::Set {
            sheet_id: 1,
            coord: range("A1").start,
            value: EditValue::Number(1.),
        };
        let cf = XlsxEdit::ConditionalFormat(RuleEdit::Upsert { sheet_id: 1, rule });
        apply(&mut book, &[a1, cf])?;
        let page = PagePlan::new(&book, PrintScope::CurrentSheet, None, None)?.page(0)?;
        let c4 = page.cells.iter().find(|c| c.coord == range("C4").start);
        assert_ne!(
            c4.expect("blank C4 prints").style.fill,
            FillStyle::default()
        );
        assert!(!page.cells.iter().any(|c| c.coord == range("B2").start));
        Ok(())
    }

    #[test]
    fn u11_preview_print_area_repeat_and_searchable_pdf() -> Result<()> {
        let book = fixture()?;
        let before = book.position.clone();
        assert!(book.is_dirty());
        let mut state = PrintPreviewState::open(&book)?;
        let plan = state.plan(&book, None)?;
        assert_eq!(plan.page_count(), 2);
        let p1 = plan.page(0)?;
        let p2 = state.navigate(&plan, 1)?;
        assert!(state.diagram(&plan)?.contains("2/2"));
        for (p, rows) in [(&p1, vec![1, 2, 3]), (&p2, vec![1, 4])] {
            assert_eq!(p.rows.iter().map(|b| b.index).collect::<Vec<_>>(), rows);
            assert_eq!(p.cols.iter().map(|b| b.index).collect::<Vec<_>>(), [1, 3]);
            assert!((p.width_pt as f64 - 210. * MM).abs() < 0.0001);
            assert!((p.height_pt as f64 - 297. * MM).abs() < 0.0001);
        }
        let dir = tempfile::tempdir()?;
        let scope = PathScope::new(Some(dir.path()))?;
        export_pdf(&plan, 0..2, &scope, "out.pdf", false)?;
        let files = export_png(&plan, 0..2, &scope, "out.png", 72., false)?;
        assert!(files[1].ends_with("out-002.png"));
        let r = p2
            .cells
            .iter()
            .find(|c| c.coord.to_a1() == "C4")
            .unwrap()
            .rect_pt;
        let (x, y) = (r.x() as u32 + 4, r.y() as u32 + 4);
        let check_red = |png: &[u8]| {
            let pix = tiny_skia::Pixmap::decode_png(png).unwrap();
            let pixel = pix.pixel(x, y).unwrap();
            assert_eq!((pixel.red(), pixel.green(), pixel.blue()), (255, 0, 0));
        };
        check_red(&fs::read(&files[1])?);
        let pdf = fs::read(dir.path().join("out.pdf"))?;
        let data = String::from_utf8_lossy(&pdf);
        assert!(data.contains("/ToUnicode"));
        assert_eq!(
            data.matches(&format!("/MediaBox[0 0 {} {}]", p1.width_pt, p1.height_pt))
                .count(),
            2
        );
        // Exercise independent PDF consumers where installed, without a CI dependency.
        if let Ok(text) = Command::new("pdftotext")
            .current_dir(dir.path())
            .args(["-enc", "UTF-8", "out.pdf", "-"])
            .output()
        {
            assert!(text.status.success());
            let s = String::from_utf8(text.stdout)?;
            assert_eq!(s.matches("1234").count(), 2, "{s}");
            assert!(!s.contains("hidden"));
            if cfg!(windows) {
                assert_eq!(s.matches("한글").count(), 2, "{s}")
            }
        }
        if let Ok(image) = Command::new("pdftoppm")
            .current_dir(dir.path())
            .args([
                "-png",
                "-r",
                "72",
                "-f",
                "2",
                "-singlefile",
                "out.pdf",
                "page",
            ])
            .output()
        {
            assert!(image.status.success());
            check_red(&fs::read(dir.path().join("page.png"))?);
        }
        assert_eq!(book.position, before);
        assert!(book.is_dirty());
        Ok(())
    }

    #[test]
    fn two_axes_fit_groups_selection_and_empty_sheet() -> Result<()> {
        let book = WorkbookSession::blank()?;
        assert!(PagePlan::new(&book, PrintScope::CurrentSheet, None, None).is_err());
        let br = ManualBreak {
            id: 3,
            min: 0,
            max: 16383,
        };
        let mut setup = PageSetupInfo {
            print_area: vec![range("A1:D4"), range("G8")],
            repeat_rows: Some((1, 1)),
            repeat_cols: Some((1, 1)),
            row_breaks: vec![br],
            col_breaks: vec![br],
            fit_to_page: true,
            ..Default::default()
        };
        let make =
            |p: &PageSetupInfo| PagePlan::new(&book, PrintScope::CurrentSheet, Some(p), None);
        let plan = make(&setup)?;
        assert!(plan.fit_conflict.is_some());
        assert_eq!(plan.page_count(), 5);
        for i in 0..4 {
            let p = plan.page(i)?;
            for axis in [&p.rows, &p.cols] {
                assert_eq!(axis.iter().filter(|b| b.index == 1).count(), 1)
            }
        }
        assert_eq!(plan.page(4)?.rows.last().unwrap().index, 8);
        let selection = PagePlan::new(
            &book,
            PrintScope::Selection(range("J9")),
            Some(&setup),
            None,
        )?;
        assert_eq!(selection.page_count(), 1);
        assert_eq!(selection.page(0)?.cols.last().unwrap().index, 10);
        setup.fit_to_height = Some(0);
        setup.fit_to_width = Some(2);
        assert!(make(&setup)?.fit_conflict.is_none());
        setup.fit_to_page = false;
        setup.scale = Some(401);
        assert!(make(&setup).is_err());
        setup.scale = Some(100);
        setup.repeat_rows = Some((1, 100));
        assert!(make(&setup).is_err());
        Ok(())
    }

    #[test]
    fn workbook_pages_fit_hidden_rows_and_clipped_merge() -> Result<()> {
        let mut book = WorkbookSession::blank()?;
        let sheet_id = book.position.active_sheet_id;
        let edits = import_edits(
            &book,
            b"second",
            &ImportOptions::default(),
            Some("Two".into()),
        )?;
        apply(&mut book, &edits)?;
        apply(
            &mut book,
            &[
                XlsxEdit::Set {
                    sheet_id,
                    coord: range("A1").start,
                    value: EditValue::Text("title".into()),
                },
                XlsxEdit::Merge(MergeEdit::Merge {
                    sheet_id,
                    range: range("A1:D1"),
                    allow_data_loss: false,
                }),
                XlsxEdit::Rows(AxisEdit::SetHidden {
                    sheet_id,
                    start: 2,
                    end: 2,
                    hidden: true,
                }),
            ],
        )?;
        let mut p = PageSetupInfo {
            orientation: PageOrientation::Landscape,
            header_footer: HeaderFooter {
                odd_header: Some("&A &P/&N".into()),
                ..Default::default()
            },
            print_area: vec![range("A1:D3")],
            headings: true,
            grid_lines: true,
            col_breaks: vec![ManualBreak {
                id: 2,
                min: 0,
                max: CellCoord::MAX_ROW - 1,
            }],
            ..Default::default()
        };
        let plan = PagePlan::new(&book, PrintScope::EntireWorkbook, Some(&p), None)?;
        assert_eq!(plan.page_count(), 3);
        assert_eq!(plan.page(2)?.sheet, "Two");
        for i in 0..2 {
            let page = plan.page(i)?;
            assert!(page.width_pt > page.height_pt);
            assert!(page.print_gridlines && page.print_headings);
            assert!(page.header[1].ends_with(&format!("{}/3", i + 1)));
            assert_eq!(page.rows.len(), 2);
            let cell = &page.cells[0];
            assert!((cell.rect_pt.width() - cell.clip_pt.width() * 2.).abs() < 0.0001);
            assert_eq!(cell.formatted.text, if i == 0 { "title" } else { "" });
        }
        p.print_area = vec![range("A1:Z80")];
        p.col_breaks.clear();
        p.fit_to_page = true;
        p.fit_to_width = Some(1);
        p.fit_to_height = Some(0);
        let plan = PagePlan::new(&book, PrintScope::CurrentSheet, Some(&p), None)?;
        assert!(plan.fit_conflict.is_none());
        let page = plan.page(0)?;
        assert!(page.scale < 1.);
        assert_eq!(page.cols.len(), 26);
        assert!(plan.page_count() > 1);
        Ok(())
    }

    #[test]
    fn collision_and_alias_preflight() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let scope = PathScope::new(Some(dir.path()))?;
        let mut book = fixture()?;
        let src = dir.path().join("input.xlsx");
        book.save_as(&src, OverwritePolicy::Ask)?;
        let plan = PagePlan::new(&book, PrintScope::CurrentSheet, None, None)?;
        let second = dir.path().join("out-002.png");
        fs::write(&second, b"keep")?;
        let png = |overwrite| export_png(&plan, 0..2, &scope, "out.png", 72., overwrite);
        assert!(png(false).is_err());
        assert!(!dir.path().join("out-001.png").exists());
        assert_eq!(fs::read(&second)?, b"keep");
        fs::hard_link(&second, dir.path().join("out-001.png"))?;
        assert!(png(true).is_err());
        fs::hard_link(src, dir.path().join("alias"))?;
        assert!(export_pdf(&plan, 0..1, &scope, "alias", true).is_err());
        assert!(export_png(&plan, 0..1, &scope, "alias", 72., true).is_err());
        assert!(export_text(&scope, &book, "alias", true, "bad").is_err());
        assert!(export_text(&scope, &book, "../outside.csv", true, "bad").is_err());
        assert!(!book.is_dirty());
        Ok(())
    }

    #[test]
    fn chart_vector_operations_clip_and_rollback() -> Result<()> {
        use scene::{ChartDrawOp::*, ChartScene, ChartTextAlign};
        let mut book = fixture()?;
        let sheet_id = book.position.active_sheet_id;
        let chart = ChartInfo {
            id: String::new(),
            part_path: String::new(),
            kind: ChartKind::Col,
            grouping: ChartGrouping::Clustered,
            title: None,
            legend: None,
            category_axis_title: None,
            value_axis_title: None,
            empty_cells: EmptyCellsMode::Gap,
            anchor: TwoCellAnchor {
                to_row: 6,
                to_col: 6,
                ..Default::default()
            },
            is_3d_unsupported: false,
            external_source: None,
            unsupported_plot: None,
            series: vec![ChartSeries {
                values_formula: "Sheet1!$C$1:$C$4".into(),
                ..Default::default()
            }],
        };
        apply(
            &mut book,
            &[XlsxEdit::Chart(ChartEdit::Add { sheet_id, chart })],
        )?;
        let raw = PagePlan::new(&book, PrintScope::CurrentSheet, None, None)?;
        assert!(!raw.page(0)?.unprintable_objects.is_empty());
        let dir = tempfile::tempdir()?;
        let collision = dir.path().join("chart-002.png");
        let scope = PathScope::new(Some(dir.path()))?;
        let build = |_: &ChartInfo, w, h| {
            let color = [0, 0, 220, 255];
            ChartScene {
                width_pt: w,
                height_pt: h,
                ops: vec![
                    FillRect {
                        rect: [0., 0., w, h],
                        color,
                    },
                    StrokeRect {
                        rect: [1., 1., 10., 12.],
                        width: 1.,
                        color,
                    },
                    StrokeLine {
                        from: [1., 2.],
                        to: [10., 1.],
                        width: 1.,
                        color,
                    },
                    Polygon {
                        points: vec![[2., 4.], [5., 7.], [8., 2.]],
                        color,
                    },
                    Polyline {
                        points: vec![[2., 4.], [5., 7.]],
                        width: 1.,
                        color,
                    },
                    Circle {
                        center: [14., 14.],
                        radius: 3.,
                        color,
                    },
                    PieSlice {
                        center: [25., 25.],
                        radius: 10.,
                        start_rad: 0.,
                        sweep_rad: 4.,
                        color,
                    },
                    TextLabel {
                        x: 42.,
                        y: 14.,
                        text: "Q1".into(),
                        font_size_pt: 10.,
                        align: ChartTextAlign::Center,
                        color,
                    },
                ],
                ..Default::default()
            }
        };
        let plan = PagePlan::new(&book, PrintScope::CurrentSheet, None, Some(&build))?;
        let scene = plan.page(1)?;
        let chart = &scene.charts[0];
        assert!(chart.rect_pt.width() > chart.clip_pt.width());
        assert!(chart.rect_pt.y() < chart.clip_pt.y());
        let pix = preview(&scene, 72.)?;
        let (x, y) = (chart.clip_pt.right() as u32, chart.clip_pt.top() as u32 + 4);
        assert_eq!(pix.pixel(x - 3, y).unwrap().blue(), 220);
        assert_eq!(pix.pixel(x + 3, y).unwrap().blue(), 255);
        let bytes = pdf_bytes(&plan, 0..2)?;
        assert!(!String::from_utf8_lossy(&bytes).contains("/Subtype/Image"));
        let fail = |c: &ChartInfo, w, h| {
            if dir.path().join("chart-001.png").exists() {
                fs::write(&collision, b"another writer").unwrap()
            }
            build(c, w, h)
        };
        let plan = PagePlan::new(&book, PrintScope::CurrentSheet, None, Some(&fail))?;
        assert!(export_png(&plan, 0..2, &scope, "chart.png", 72., false).is_err());
        assert_eq!(fs::read(collision)?, b"another writer");
        assert!(!dir.path().join("chart-001.png").exists());
        Ok(())
    }

    #[test]
    fn a4_600dpi_streams_one_complete_png() -> Result<()> {
        let book = fixture()?;
        let mut p = PagePlan::new(&book, PrintScope::CurrentSheet, None, None)?.page(1)?;
        for dpi in [f64::NAN, f64::INFINITY, -1., 0., f64::MAX] {
            assert!(dimensions(&p, dpi).is_err())
        }
        let (w, h) = dimensions(&p, 600.)?;
        assert_eq!((w, h), (4961, 7016));
        assert!(scene::check_rgba_cap(w, h).is_err());
        // Span the 1024-row boundary with a solid mark in point coordinates.
        let rect = tiny_skia::Rect::from_xywh(12., 120., 12., 10.).unwrap();
        p.charts.push(PositionedChart {
            rect_pt: rect,
            clip_pt: rect,
            scene: scene::ChartScene {
                width_pt: 12.,
                height_pt: 10.,
                ops: vec![scene::ChartDrawOp::FillRect {
                    rect: [0., 0., 12., 10.],
                    color: [0, 0, 255, 255],
                }],
                ..Default::default()
            },
        });
        let mut bytes = vec![];
        write_png(&p, 600., &mut bytes)?;
        assert!(bytes.ends_with(b"IEND\xaeB\x60\x82"));
        let mut decoder = png::Decoder::new(Cursor::new(bytes)).read_info()?;
        assert_eq!(decoder.info().size(), (w, h));
        let mut rows = 0;
        while let Some(row) = decoder.next_row()? {
            assert_eq!(row.data().len(), 4 * w as usize);
            if (1022..=1026).contains(&rows) {
                assert_eq!(&row.data()[600..604], &[0, 0, 255, 255]);
            }
            rows += 1
        }
        assert_eq!(rows, h);
        Ok(())
    }

    #[test]
    fn page_order_titles_paper_fields_and_caps() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut book = WorkbookSession::blank()?;
        let sheet_id = book.position.active_sheet_id;
        let set = |a: &str, value| XlsxEdit::Set {
            sheet_id,
            coord: range(a).start,
            value,
        };
        let format = |a: &str, patch| XlsxEdit::Format {
            sheet_id,
            range: range(a),
            patch,
        };
        let merge = |a: &str| {
            XlsxEdit::Merge(MergeEdit::Merge {
                sheet_id,
                range: range(a),
                allow_data_loss: false,
            })
        };
        let edge = |style| PatchField::Set(BorderEdge { style, color: None });
        let accounting = r#"_($* #,##0.00_);_($* (#,##0.00);_($* "-"??_);_(@_)"#;
        apply(
            &mut book,
            &[
                set("A1", EditValue::Text("head".into())),
                set("A2", EditValue::Text("side".into())),
                set("Z200", EditValue::Number(-1234.5)),
                merge("A1:B1"),
                merge("A2:A3"),
                format(
                    "A1",
                    StylePatch {
                        text_rotation: PatchField::Set(45),
                        ..Default::default()
                    },
                ),
                format(
                    "A2",
                    StylePatch {
                        underline: PatchField::Set(true),
                        strike: PatchField::Set(true),
                        ..Default::default()
                    },
                ),
                format(
                    "Z200",
                    StylePatch {
                        num_fmt: PatchField::Set(accounting.into()),
                        border_left: edge(BorderLineStyle::Dashed),
                        border_right: edge(BorderLineStyle::Double),
                        border_top: edge(BorderLineStyle::Hair),
                        border_bottom: edge(BorderLineStyle::MediumDashDotDot),
                        ..Default::default()
                    },
                ),
                // A style that paints nothing does not stretch the printed area.
                format(
                    "AZ500",
                    StylePatch {
                        bold: PatchField::Set(true),
                        ..Default::default()
                    },
                ),
            ],
        )?;
        book.save_as(&dir.path().join("book.xlsx"), OverwritePolicy::Ask)?;
        let mut p = PageSetupInfo {
            paper_size: Some(999),
            repeat_rows: Some((1, 2)),
            header_footer: HeaderFooter {
                odd_header: Some("&L&F&C&\"Arial,Bold\"&14&P of &N&R&Z".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut plan = PagePlan::new(&book, PrintScope::CurrentSheet, Some(&p), None)?;
        let (down, across) = plan.area_pages();
        let n = plan.page_count();
        assert!(down > 1 && across > 1 && n == down * across);
        assert_eq!(
            plan.unprintable_objects(),
            ["Paper size 999 unknown; printed on A4"]
        );
        let text = |page: &PageScene, a: &str| {
            let c = page.cells.iter().find(|c| c.coord == range(a).start);
            c.map(|c| c.formatted.text.clone())
        };
        let (first, second) = (plan.page(0)?, plan.page(1)?);
        assert!((first.width_pt - 595.3).abs() < 0.1);
        let header = ["book.xlsx".to_string(), format!("1 of {n}"), String::new()];
        assert_eq!(first.header, header);
        // Down, then over. Titles repeat; only the merge inside them keeps its value.
        assert_eq!(second.cols[0].index, 1);
        assert_eq!(second.rows[0].index, 1);
        assert_eq!(second.rows[1].index, 2);
        assert_eq!(text(&second, "A1").as_deref(), Some("head"));
        assert_eq!(text(&second, "A2").as_deref(), Some(""));
        assert_eq!(text(&first, "A2").as_deref(), Some("side"));
        let last = plan.page(n - 1)?;
        assert_eq!(last.cols.last().unwrap().index, 26);
        assert_eq!(last.rows.last().unwrap().index, 200);
        plan.local_paths = true;
        let folder = plan.page(0)?.header[2].clone();
        assert!(folder.len() > 1 && folder.ends_with(std::path::MAIN_SEPARATOR));
        assert!(!pdf_bytes(&plan, 0..n)?.is_empty());
        write_png(&last, 72., &mut Vec::new())?;
        assert!(dimensions(&first, MAX_DPI + 1.).is_err());
        p.page_order = PageOrder::OverThenDown;
        let over = PagePlan::new(&book, PrintScope::CurrentSheet, Some(&p), None)?;
        assert_eq!((over.page_at(0, 1), plan.page_at(0, 1)), (1, down));
        let next = over.page(1)?;
        assert!(next.cols[0].index > 1 && next.rows[0].index == 1);
        for (area, error) in [
            ("A1:XFD1048576", "more than 10000 pages"),
            ("A1:Z1048576", "the limit is 10000"),
        ] {
            p.print_area = vec![range(area)];
            let plan = PagePlan::new(&book, PrintScope::CurrentSheet, Some(&p), None);
            let e = plan.err().unwrap().to_string();
            assert!(e.contains(error), "{e}");
        }
        Ok(())
    }
}
