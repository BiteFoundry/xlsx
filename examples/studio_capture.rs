//! Captures 1:1 Rust Compositor HiDPI PNG frames (1440x864) directly from
//! `xlsx_cli::tui::StudioApp::render_pixel_rgba` using a 100% English 3-sheet
//! Q4 Engineering Budget workbook showcasing Wave 4 features:
//!   - 8-tab HiDPI Ribbon + Formula Bar + Activity Rail + Sheet Tabs + Status Bar
//!   - Styled currency/percent/integer formatting, Freeze Panes & AutoFilter
//!   - Conditional Formatting (DataBar + positive/negative variance highlights)
//!   - Line Sparklines + Live 2D Clustered Column Chart (with 8-handle selection)
//!   - Docked Review Drawer (Threaded Comments, Replies & Cell Notes) & Hyperlinks
//!   - Page Break Preview & Formula View
//!
//! Run with:
//!   DEMO_THEME_MODE=dark DEMO_PIXEL_DIR=out/dark cargo run --example studio_capture
//!   DEMO_THEME_MODE=light DEMO_PIXEL_DIR=out/light cargo run --example studio_capture

use std::{
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use bitefoundry_theme::{builtin_theme, editorial_dark, SemanticStyles};
use bitefoundry_xlsx::{
    AxisEdit, BorderEdge, BorderLineStyle, CellCoord, CellRange, CfOperator, CfRuleKind,
    CfValueObject, CfValueType, ChartEdit, ChartGrouping, ChartInfo, ChartKind, ChartSeries,
    CommentEdit, ConditionalFormatRule, DxfFont, DxfStyle, EditOptions, EditValue, EmptyCellsMode,
    FillStyle, FilterEdit, FilterOwner, HorizontalAlign, HyperlinkInfo, LegacyComment, LegendPos,
    LinkEdit, ManualBreak, PageEdit, PageOrientation, PageSetupInfo, PaneEdit, PatchField,
    PersonEntry, RuleEdit, SheetEdit, SparklineColors, SparklineEdit, SparklineGroupInfo,
    SparklineItem, SparklineKind, StyleColor, StylePatch, TwoCellAnchor, VerticalAlign, XlsxEdit,
};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
};
use xlsx_cli::{
    ops::{OverwritePolicy, WorkbookSession},
    studio::{
        actions::{ActionId, RibbonTabId},
        geom::ViewMode,
    },
    tui::StudioApp,
};

const COLS: u16 = 160;
const ROWS: u16 = 48;
const CELL_PX: (u16, u16) = (9, 18); // 160*9 = 1440, 48*18 = 864 (5:3 matching docx Studio)

fn coord(a1: &str) -> CellCoord {
    CellCoord::from_a1(a1).expect("valid A1 coord")
}

fn range(a1: &str) -> CellRange {
    CellRange::parse(a1).expect("valid A1 range")
}

fn apply(session: &mut WorkbookSession, edits: &[XlsxEdit]) -> Result<()> {
    let pos = session.position.clone();
    session.apply_edits(edits, EditOptions::default(), pos)?;
    Ok(())
}

fn rgb(hex: &str) -> StyleColor {
    StyleColor::Rgb(hex.to_string())
}

fn set_text(sheet_id: u32, a1: &str, s: &str) -> XlsxEdit {
    XlsxEdit::Set {
        sheet_id,
        coord: coord(a1),
        value: EditValue::Text(s.to_string()),
    }
}

fn set_num(sheet_id: u32, a1: &str, n: f64) -> XlsxEdit {
    XlsxEdit::Set {
        sheet_id,
        coord: coord(a1),
        value: EditValue::Number(n),
    }
}

fn set_formula(sheet_id: u32, a1: &str, f: &str) -> XlsxEdit {
    XlsxEdit::Set {
        sheet_id,
        coord: coord(a1),
        value: EditValue::Formula(f.to_string()),
    }
}

fn fmt(sheet_id: u32, a1: &str, patch: StylePatch) -> XlsxEdit {
    XlsxEdit::Format {
        sheet_id,
        range: range(a1),
        patch,
    }
}

fn build_demo_workbook(path: &Path, is_light: bool) -> Result<()> {
    let mut session = WorkbookSession::blank()?;
    let budget_id = 1u32;

    // Rename default Sheet1 -> Budget, add Summary & Trends
    let summary_id = 2u32;
    let trends_id = 3u32;
    apply(
        &mut session,
        &[
            XlsxEdit::Sheet(SheetEdit::Rename {
                sheet_id: budget_id,
                new_name: "Budget".to_string(),
            }),
            XlsxEdit::Sheet(SheetEdit::Add {
                name: "Summary".to_string(),
                after_sheet_id: Some(budget_id),
                sheet_id: Some(summary_id),
            }),
            XlsxEdit::Sheet(SheetEdit::Add {
                name: "Trends".to_string(),
                after_sheet_id: Some(summary_id),
                sheet_id: Some(trends_id),
            }),
        ],
    )?;

    // 1. Populate Budget sheet
    let mut edits = vec![
        set_text(budget_id, "A1", "Line Item"),
        set_text(budget_id, "B1", "Team"),
        set_text(budget_id, "C1", "Unit Cost"),
        set_text(budget_id, "D1", "Units"),
        set_text(budget_id, "E1", "Q4 Forecast"),
        set_text(budget_id, "F1", "Q4 Plan"),
        set_text(budget_id, "G1", "Variance"),
        set_text(budget_id, "H1", "Share"),
        set_text(budget_id, "I1", "Q1-Q4 Trend"),
    ];

    let rows_data = [
        (
            "Cloud Compute (AWS)",
            "Platform",
            4200.0,
            12.0,
            48000.0,
            [41.0, 44.5, 47.2, 50.4],
        ),
        (
            "Managed Postgres",
            "Data",
            2800.0,
            6.0,
            18000.0,
            [19.5, 18.8, 17.4, 16.8],
        ),
        (
            "CI/CD Build Runners",
            "Infra",
            1450.0,
            10.0,
            14000.0,
            [11.2, 12.6, 13.8, 14.5],
        ),
        (
            "Observability & APM",
            "SRE",
            3100.0,
            8.0,
            25000.0,
            [22.4, 24.1, 25.6, 24.8],
        ),
        (
            "AI Eval & Inference",
            "ML Core",
            3600.0,
            5.0,
            16500.0,
            [10.5, 13.2, 15.9, 18.0],
        ),
        (
            "Security & Pen-Test",
            "SecOps",
            5400.0,
            2.0,
            12000.0,
            [11.8, 12.0, 11.4, 10.8],
        ),
        (
            "DevEx SaaS Licenses",
            "DevEx",
            650.0,
            12.0,
            8000.0,
            [7.2, 7.5, 7.9, 7.8],
        ),
    ];

    for (idx, (item, team, unit_cost, units, plan, q_trend)) in rows_data.iter().enumerate() {
        let r = idx + 2;
        edits.push(set_text(budget_id, &format!("A{r}"), item));
        edits.push(set_text(budget_id, &format!("B{r}"), team));
        edits.push(set_num(budget_id, &format!("C{r}"), *unit_cost));
        edits.push(set_num(budget_id, &format!("D{r}"), *units));
        edits.push(set_formula(
            budget_id,
            &format!("E{r}"),
            &format!("=C{r}*D{r}"),
        ));
        edits.push(set_num(budget_id, &format!("F{r}"), *plan));
        edits.push(set_formula(
            budget_id,
            &format!("G{r}"),
            &format!("=E{r}-F{r}"),
        ));
        edits.push(set_formula(
            budget_id,
            &format!("H{r}"),
            &format!("=E{r}/$E$9"),
        ));

        // Populate Trends sheet for Sparklines
        edits.push(set_text(trends_id, &format!("A{r}"), item));
        for (q, val) in q_trend.iter().enumerate() {
            let col = ["B", "C", "D", "E"][q];
            edits.push(set_num(trends_id, &format!("{col}{r}"), *val));
        }
    }

    // Total row (Row 9) + Hyperlink note (Row 10)
    edits.extend([
        set_text(budget_id, "A9", "Total Q4 Engineering"),
        set_text(budget_id, "B9", "7 Teams"),
        set_formula(budget_id, "D9", "=SUM(D2:D8)"),
        set_formula(budget_id, "E9", "=SUM(E2:E8)"),
        set_formula(budget_id, "F9", "=SUM(F2:F8)"),
        set_formula(budget_id, "G9", "=E9-F9"),
        set_formula(budget_id, "H9", "=SUM(H2:H8)"),
        set_text(budget_id, "A10", "Q4 FinOps Runbook ↗"),
        set_text(budget_id, "E10", "Budget Status:"),
        set_formula(budget_id, "F10", "=IF(G9<=0,\"Under Plan\",\"Within Cap\")"),
    ]);

    // Trends headers
    edits.extend([
        set_text(trends_id, "A1", "Service"),
        set_text(trends_id, "B1", "Q1 ($k)"),
        set_text(trends_id, "C1", "Q2 ($k)"),
        set_text(trends_id, "D1", "Q3 ($k)"),
        set_text(trends_id, "E1", "Q4 ($k)"),
    ]);

    // Summary sheet cross-sheet rollups
    edits.extend([
        set_text(summary_id, "A1", "Executive Metric"),
        set_text(summary_id, "B1", "Q4 Value"),
        set_text(summary_id, "C1", "Target"),
        set_text(summary_id, "D1", "Formula"),
        set_text(summary_id, "A2", "Total Q4 Forecast"),
        set_formula(summary_id, "B2", "=Budget!E9"),
        set_formula(summary_id, "C2", "=Budget!F9"),
        set_text(summary_id, "D2", "=Budget!E9"),
        set_text(summary_id, "A3", "Net Plan Variance"),
        set_formula(summary_id, "B3", "=Budget!G9"),
        set_num(summary_id, "C3", 0.0),
        set_text(summary_id, "D3", "=Budget!G9"),
        set_text(summary_id, "A4", "Variance % of Plan"),
        set_formula(summary_id, "B4", "=Budget!G9/Budget!F9"),
        set_num(summary_id, "C4", 0.015),
        set_text(summary_id, "D4", "=Budget!G9/Budget!F9"),
        set_text(summary_id, "A5", "Cloud Compute Share"),
        set_formula(summary_id, "B5", "=Budget!H2"),
        set_num(summary_id, "C5", 0.35),
        set_text(summary_id, "D5", "=Budget!H2"),
    ]);

    apply(&mut session, &edits)?;

    // 2. Styling (adaptive to Dark / Light Studio so cells look crisp and native)
    let (
        hdr_bg,
        hdr_fg,
        tot_bg,
        tot_fg,
        zebra_bg,
        border_hex,
        link_fg,
        ok_fg,
        over_bg,
        over_fg,
        under_bg,
        under_fg,
    ) = if is_light {
        (
            "0F2942", "FFFFFF", "ECFDF5", "065F46", "F8FAFC", "CBD5E1", "2563EB", "047857",
            "FEF2F2", "B91C1C", "ECFDF5", "047857",
        )
    } else {
        (
            "163832", "ECFDF5", "1B2A38", "E2E8F0", "19202D", "2D3748", "60A5FA", "34D399",
            "3B1D24", "FCA5A5", "14332A", "6EE7B7",
        )
    };

    let thin_border = BorderEdge {
        style: BorderLineStyle::Thin,
        color: Some(rgb(border_hex)),
    };
    let accent_border = BorderEdge {
        style: BorderLineStyle::Medium,
        color: Some(rgb("10B981")),
    };

    let style_edits = vec![
        // Header row A1:I1
        fmt(
            budget_id,
            "A1:I1",
            StylePatch {
                bold: PatchField::Set(true),
                font_size_pt: PatchField::Set(10.5),
                font_color: PatchField::Set(rgb(hdr_fg)),
                fill_color: PatchField::Set(rgb(hdr_bg)),
                border_bottom: PatchField::Set(accent_border.clone()),
                vertical: PatchField::Set(VerticalAlign::Center),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "C1:H1",
            StylePatch {
                horizontal: PatchField::Set(HorizontalAlign::Right),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "I1",
            StylePatch {
                horizontal: PatchField::Set(HorizontalAlign::Center),
                ..Default::default()
            },
        ),
        // Subtle zebra rows (3, 5, 7)
        fmt(
            budget_id,
            "A3:I3",
            StylePatch {
                fill_color: PatchField::Set(rgb(zebra_bg)),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "A5:I5",
            StylePatch {
                fill_color: PatchField::Set(rgb(zebra_bg)),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "A7:I7",
            StylePatch {
                fill_color: PatchField::Set(rgb(zebra_bg)),
                ..Default::default()
            },
        ),
        // Body borders & alignment
        fmt(
            budget_id,
            "A2:I8",
            StylePatch {
                border_inner: PatchField::Set(thin_border.clone()),
                border_outline: PatchField::Set(thin_border.clone()),
                vertical: PatchField::Set(VerticalAlign::Center),
                ..Default::default()
            },
        ),
        // Number formats
        fmt(
            budget_id,
            "C2:C8",
            StylePatch {
                num_fmt: PatchField::Set("$#,##0".to_string()),
                horizontal: PatchField::Set(HorizontalAlign::Right),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "D2:D9",
            StylePatch {
                num_fmt: PatchField::Set("#,##0".to_string()),
                horizontal: PatchField::Set(HorizontalAlign::Right),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "E2:F9",
            StylePatch {
                num_fmt: PatchField::Set("$#,##0".to_string()),
                horizontal: PatchField::Set(HorizontalAlign::Right),
                font_color: PatchField::Set(rgb(if is_light { "0F172A" } else { "F8FAFC" })),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "G2:G9",
            StylePatch {
                num_fmt: PatchField::Set("+$#,##0;-$#,##0;$0".to_string()),
                horizontal: PatchField::Set(HorizontalAlign::Right),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "H2:H9",
            StylePatch {
                num_fmt: PatchField::Set("0.0%".to_string()),
                horizontal: PatchField::Set(HorizontalAlign::Right),
                ..Default::default()
            },
        ),
        // Total row A9:I9
        fmt(
            budget_id,
            "A9:I9",
            StylePatch {
                bold: PatchField::Set(true),
                font_color: PatchField::Set(rgb(tot_fg)),
                fill_color: PatchField::Set(rgb(tot_bg)),
                border_top: PatchField::Set(accent_border),
                border_bottom: PatchField::Set(thin_border),
                vertical: PatchField::Set(VerticalAlign::Center),
                ..Default::default()
            },
        ),
        // Hyperlink style on A10 + status on F10
        fmt(
            budget_id,
            "A10:A10",
            StylePatch {
                font_color: PatchField::Set(rgb(link_fg)),
                underline: PatchField::Set(true),
                ..Default::default()
            },
        ),
        fmt(
            budget_id,
            "F10:F10",
            StylePatch {
                bold: PatchField::Set(true),
                font_color: PatchField::Set(rgb(ok_fg)),
                ..Default::default()
            },
        ),
        // Row heights & column widths for crisp readability
        XlsxEdit::Rows(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 1,
            end: 1,
            size: 24.0,
        }),
        XlsxEdit::Rows(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 2,
            end: 9,
            size: 21.0,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 1,
            end: 1,
            size: 27.0,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 2,
            end: 2,
            size: 13.0,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 3,
            end: 3,
            size: 13.5,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 4,
            end: 4,
            size: 12.5,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 5,
            end: 6,
            size: 16.0,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 7,
            end: 7,
            size: 14.5,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 8,
            end: 8,
            size: 13.5,
        }),
        XlsxEdit::Columns(AxisEdit::Resize {
            sheet_id: budget_id,
            start: 9,
            end: 9,
            size: 16.5,
        }),
        // Freeze top header row
        XlsxEdit::Freeze(PaneEdit::Freeze {
            sheet_id: budget_id,
            rows: 1,
            cols: 0,
        }),
        // AutoFilter on A1:I9
        XlsxEdit::Filter(FilterEdit::Toggle {
            sheet_id: budget_id,
            owner: FilterOwner::Worksheet,
            range: range("A1:I9"),
        }),
    ];
    apply(&mut session, &style_edits)?;

    // 3. Wave 4 Visuals, Rules, Review, Links, Page Setup
    let wave4_edits = vec![
        // DataBar CF on Q4 Forecast (E2:E8)
        XlsxEdit::ConditionalFormat(RuleEdit::Upsert {
            sheet_id: budget_id,
            rule: ConditionalFormatRule {
                id: String::new(),
                ranges: vec![range("E2:E8")],
                priority: 1,
                stop_if_true: false,
                kind: CfRuleKind::DataBar,
                operator: None,
                formulas: vec![],
                dxf_id: None,
                dxf: None,
                thresholds: vec![
                    CfValueObject {
                        kind: CfValueType::Min,
                        value: None,
                    },
                    CfValueObject {
                        kind: CfValueType::Max,
                        value: None,
                    },
                ],
                colors: vec![rgb(if is_light { "A7F3D0" } else { "1E3A5F" })],
                show_value: true,
            },
        }),
        // Variance > 0 highlight (G2:G8)
        XlsxEdit::ConditionalFormat(RuleEdit::Upsert {
            sheet_id: budget_id,
            rule: ConditionalFormatRule {
                id: String::new(),
                ranges: vec![range("G2:G8")],
                priority: 2,
                stop_if_true: false,
                kind: CfRuleKind::CellIs,
                operator: Some(CfOperator::GreaterThan),
                formulas: vec!["0".to_string()],
                dxf_id: None,
                dxf: Some(Box::new(DxfStyle {
                    font: Some(DxfFont {
                        bold: Some(true),
                        color: Some(rgb(over_fg)),
                        ..Default::default()
                    }),
                    fill: Some(FillStyle {
                        pattern: Some("solid".to_string()),
                        fg_color: Some(rgb(over_bg)),
                        bg_color: None,
                    }),
                    border: None,
                    num_fmt: None,
                })),
                thresholds: vec![],
                colors: vec![],
                show_value: true,
            },
        }),
        // Variance < 0 highlight (G2:G8)
        XlsxEdit::ConditionalFormat(RuleEdit::Upsert {
            sheet_id: budget_id,
            rule: ConditionalFormatRule {
                id: String::new(),
                ranges: vec![range("G2:G8")],
                priority: 3,
                stop_if_true: false,
                kind: CfRuleKind::CellIs,
                operator: Some(CfOperator::LessThan),
                formulas: vec!["0".to_string()],
                dxf_id: None,
                dxf: Some(Box::new(DxfStyle {
                    font: Some(DxfFont {
                        bold: Some(true),
                        color: Some(rgb(under_fg)),
                        ..Default::default()
                    }),
                    fill: Some(FillStyle {
                        pattern: Some("solid".to_string()),
                        fg_color: Some(rgb(under_bg)),
                        bg_color: None,
                    }),
                    border: None,
                    num_fmt: None,
                })),
                thresholds: vec![],
                colors: vec![],
                show_value: true,
            },
        }),
        // Line Sparklines in I2:I8 referencing Trends!B{r}:E{r}
        XlsxEdit::Sparkline(SparklineEdit::Upsert {
            sheet_id: budget_id,
            group: Box::new(SparklineGroupInfo {
                id: String::new(),
                kind: SparklineKind::Line,
                items: (2..=8)
                    .map(|r| SparklineItem {
                        coord: coord(&format!("I{r}")),
                        formula: format!("Trends!B{r}:E{r}"),
                    })
                    .collect(),
                colors: SparklineColors {
                    series: Some(rgb(if is_light { "059669" } else { "34D399" })),
                    high: Some(rgb("F59E0B")),
                    low: Some(rgb("38BDF8")),
                    markers: Some(rgb(if is_light { "0F766E" } else { "A7F3D0" })),
                    ..Default::default()
                },
                line_weight: 1.5,
                empty_cells: EmptyCellsMode::Gap,
                markers: true,
                high: true,
                low: true,
                first: false,
                last: false,
                negative: false,
                display_axis: false,
                display_hidden: false,
                right_to_left: false,
            }),
        }),
        // Live 2D Clustered Column Chart anchored cleanly at A12:G26
        XlsxEdit::Chart(ChartEdit::Add {
            sheet_id: budget_id,
            chart: ChartInfo {
                id: String::new(),
                part_path: String::new(),
                anchor: TwoCellAnchor {
                    from_col: 0,
                    from_row: 11,
                    from_col_off: 40_000,
                    from_row_off: 40_000,
                    to_col: 7,
                    to_row: 26,
                    to_col_off: 0,
                    to_row_off: 0,
                },
                kind: ChartKind::Col,
                grouping: ChartGrouping::Clustered,
                title: Some("Q4 Engineering Spend — Forecast vs Plan ($)".to_string()),
                legend: Some(LegendPos::Top),
                category_axis_title: None,
                value_axis_title: Some("USD ($)".to_string()),
                empty_cells: EmptyCellsMode::Gap,
                series: vec![
                    ChartSeries {
                        name: Some("Q4 Forecast".to_string()),
                        name_formula: Some("Budget!$E$1".to_string()),
                        categories_formula: Some("Budget!$A$2:$A$8".to_string()),
                        values_formula: "Budget!$E$2:$E$8".to_string(),
                        categories: vec![],
                        values: vec![],
                        color: Some(rgb("10B981")),
                    },
                    ChartSeries {
                        name: Some("Q4 Plan".to_string()),
                        name_formula: Some("Budget!$F$1".to_string()),
                        categories_formula: Some("Budget!$A$2:$A$8".to_string()),
                        values_formula: "Budget!$F$2:$F$8".to_string(),
                        categories: vec![],
                        values: vec![],
                        color: Some(rgb("3B82F6")),
                    },
                ],
                is_3d_unsupported: false,
                unsupported_plot: None,
                external_source: None,
            },
        }),
        // Live 2D Doughnut Chart anchored at H12:K26 showing Spend Share by Team
        XlsxEdit::Chart(ChartEdit::Add {
            sheet_id: budget_id,
            chart: ChartInfo {
                id: String::new(),
                part_path: String::new(),
                anchor: TwoCellAnchor {
                    from_col: 7,
                    from_row: 11,
                    from_col_off: 80_000,
                    from_row_off: 40_000,
                    to_col: 11,
                    to_row: 26,
                    to_col_off: 0,
                    to_row_off: 0,
                },
                kind: ChartKind::Doughnut,
                grouping: ChartGrouping::Standard,
                title: Some("Budget Share by Team".to_string()),
                legend: Some(LegendPos::Right),
                category_axis_title: None,
                value_axis_title: None,
                empty_cells: EmptyCellsMode::Gap,
                series: vec![ChartSeries {
                    name: Some("Q4 Forecast".to_string()),
                    name_formula: Some("Budget!$E$1".to_string()),
                    categories_formula: Some("Budget!$B$2:$B$8".to_string()),
                    values_formula: "Budget!$E$2:$E$8".to_string(),
                    categories: vec![],
                    values: vec![],
                    color: None,
                }],
                is_3d_unsupported: false,
                unsupported_plot: None,
                external_source: None,
            },
        }),
        // Hyperlink on A10
        XlsxEdit::Hyperlink(LinkEdit::Upsert {
            sheet_id: budget_id,
            link: HyperlinkInfo {
                range: range("A10:A10"),
                rel_id: None,
                target: Some("https://bitefoundry.dev/xlsx".to_string()),
                location: None,
                display: Some("Q4 FinOps Runbook ↗".to_string()),
                tooltip: Some("Open BiteFoundry XLSX documentation".to_string()),
            },
        }),
        // Legacy Note on A2 (left-aligned text, clean badge placement)
        XlsxEdit::Comment(CommentEdit::SetNote {
            sheet_id: budget_id,
            note: LegacyComment {
                coord: coord("A2"),
                author: "FinOps".to_string(),
                text: "Includes 3-year AWS Compute Savings Plan (-18%).".to_string(),
                visible: false,
            },
        }),
        // Threaded Comments on A6 and B2 (left-aligned text, zero number overlap)
        XlsxEdit::Comment(CommentEdit::StartThread {
            sheet_id: budget_id,
            coord: coord("A6"),
            person: PersonEntry {
                id: "{11111111-1111-4111-8111-111111111111}".to_string(),
                display_name: "Alex Chen".to_string(),
                user_id: None,
                provider_id: None,
            },
            text: "GPU cluster scale-up approved for v0.5 benchmark run.".to_string(),
            date_time: "2026-12-13T14:20:00Z".to_string(),
        }),
        XlsxEdit::Comment(CommentEdit::StartThread {
            sheet_id: budget_id,
            coord: coord("B2"),
            person: PersonEntry {
                id: "{22222222-2222-4222-8222-222222222222}".to_string(),
                display_name: "Jordan Lee".to_string(),
                user_id: None,
                provider_id: None,
            },
            text: "Track AWS spot burst variance before Q4 board freeze.".to_string(),
            date_time: "2026-12-14T09:15:00Z".to_string(),
        }),
        // Page Setup with Landscape, print area, repeating header row & manual row break
        XlsxEdit::PageSetup(PageEdit::Set {
            sheet_id: budget_id,
            setup: Box::new(PageSetupInfo {
                orientation: PageOrientation::Landscape,
                paper_size: Some(9),
                scale: Some(100),
                fit_to_page: false,
                fit_to_width: None,
                fit_to_height: None,
                horizontal_centered: true,
                vertical_centered: false,
                grid_lines: true,
                headings: false,
                margins: None,
                header_footer: Default::default(),
                row_breaks: vec![ManualBreak {
                    id: 10,
                    min: 0,
                    max: 16383,
                }],
                col_breaks: vec![],
                print_area: vec![range("A1:I25")],
                repeat_rows: Some((1, 1)),
                repeat_cols: None,
                page_order: Default::default(),
            }),
        }),
    ];
    apply(&mut session, &wave4_edits)?;

    // Reply to Alex's thread on A6
    let threads = session.workbook().threaded_comments(budget_id)?;
    if let Some(root) = threads.iter().find(|t| t.coord == coord("A6")) {
        apply(
            &mut session,
            &[XlsxEdit::Comment(CommentEdit::ReplyThread {
                sheet_id: budget_id,
                parent_id: root.id.clone(),
                person: PersonEntry {
                    id: "{33333333-3333-4333-8333-333333333333}".to_string(),
                    display_name: "Priya Nair".to_string(),
                    user_id: None,
                    provider_id: None,
                },
                text: "Confirmed — stays within +1.5% Q4 contingency cap.".to_string(),
                date_time: "2026-12-14T10:05:00Z".to_string(),
            })],
        )?;
    }

    session.save_as(path, OverwritePolicy::Confirmed)?;
    Ok(())
}

fn write_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    Ok(())
}

fn capture(app: &mut StudioApp, out_path: &Path) -> Result<()> {
    let area = Rect::new(0, 0, COLS, ROWS);
    let (w, h, rgba) = app
        .render_pixel_rgba(area, CELL_PX)
        .context("render_pixel_rgba returned None")?;
    write_rgba_png(out_path, w, h, &rgba)?;
    println!("Wrote {} ({}x{})", out_path.display(), w, h);
    Ok(())
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn go(app: &mut StudioApp, address: &str) {
    app.execute(ActionId::EditFocusNameBox);
    app.paste(address);
    app.handle_key(key(KeyCode::Enter));
}

fn main() -> Result<()> {
    let light_mode = std::env::var("DEMO_THEME_MODE")
        .map(|v| v.trim().eq_ignore_ascii_case("light"))
        .unwrap_or(false);
    let out_dir = std::env::var_os("DEMO_PIXEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("target")
                .join("studio-capture")
                .join(if light_mode { "light" } else { "dark" })
        });
    std::fs::create_dir_all(&out_dir)?;

    let tokens = if light_mode {
        builtin_theme("editorial-light").expect("editorial-light builtin")
    } else {
        editorial_dark()
    };

    let tmp_dir = tempfile::tempdir()?;
    let book_path = tmp_dir.path().join("q4-engineering-budget.xlsx");
    build_demo_workbook(&book_path, light_mode)?;

    let mut app = StudioApp::open(&book_path, SemanticStyles::new(tokens))?;
    app.ui.ribbon_full = Some(true);

    // 1. Main Studio (Home tab, styled Budget + CF DataBar + Variance + Sparklines + 2D Column Chart)
    app.ui.ribbon_tab = RibbonTabId::Home;
    go(&mut app, "E9");
    capture(&mut app, &out_dir.join("01-studio.png"))?;

    // 2. Live IronCalc Edit + Chart Selection (C4: $1,450 -> $1,150, Insert tab, chart 8-handles active)
    go(&mut app, "C4");
    app.handle_key(key(KeyCode::F(2)));
    for _ in 0..4 {
        app.handle_key(key(KeyCode::Backspace));
    }
    for ch in "1150".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    app.ui.ribbon_tab = RibbonTabId::Insert;
    if let Some(first_chart) = app.session.charts(1)?.first() {
        app.ui.selected_chart = Some(first_chart.id.clone());
    }
    capture(&mut app, &out_dir.join("02-chart-edit.png"))?;

    // 3. Docked Review Drawer (Review tab, Threaded Comments + Cell Notes visible alongside grid)
    app.ui.selected_chart = None;
    app.ui.ribbon_tab = RibbonTabId::Review;
    go(&mut app, "A6");
    app.execute(ActionId::ReviewDrawer);
    capture(&mut app, &out_dir.join("03-review.png"))?;

    // 4. Page Break Preview (Page Layout tab, blue manual/auto page break lines around table & chart)
    app.execute(ActionId::ReviewDrawer); // close drawer
    app.ui.ribbon_tab = RibbonTabId::PageLayout;
    app.ui.view_mode = ViewMode::PageBreak;
    go(&mut app, "A1");
    capture(&mut app, &out_dir.join("04-page-break.png"))?;

    // 5. Formula View (Formulas tab, live formulas revealed across grid)
    app.ui.view_mode = ViewMode::Normal;
    app.ui.ribbon_tab = RibbonTabId::Formulas;
    app.execute(ActionId::FormulaToggleShow);
    go(&mut app, "E2");
    capture(&mut app, &out_dir.join("05-formulas.png"))?;

    Ok(())
}
