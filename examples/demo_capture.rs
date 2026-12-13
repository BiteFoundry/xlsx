//! Captures real `ratatui::TestBackend` frames (120x34) from `xlsx_cli::tui::App`
//! using a freshly generated 100% English 3-sheet `.xlsx` workbook (`Budget`, `Summary`, `Headcount`)
//! with real Excel formulas evaluated live by IronCalc.
//!
//! Run with:
//!   DEMO_THEME_MODE=dark DEMO_FRAMES_OUT=frames-dark.json cargo run --example demo_capture
//!   DEMO_THEME_MODE=light DEMO_FRAMES_OUT=frames-light.json cargo run --example demo_capture

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use bitefoundry_theme::{builtin_theme, editorial_dark, SemanticStyles, ThemeTokens};
use bitefoundry_xlsx::CellCoord;
use ratatui::{
    backend::TestBackend,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Modifier},
    Terminal,
};
use serde_json::{json, Value};
use xlsx_cli::tui::App;

const DEFAULT_WIDTH: u16 = 120;
const DEFAULT_HEIGHT: u16 = 34;

fn demo_cols() -> u16 {
    std::env::var("DEMO_COLS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_WIDTH)
}

fn demo_rows() -> u16 {
    std::env::var("DEMO_ROWS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_HEIGHT)
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency ZIP (STORE method 0) writer for valid OOXML `.xlsx`
// ---------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn write_zip_store(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = u32::try_from(data.len()).expect("entry fits u32");
        let name_len = u16::try_from(name_bytes.len()).expect("name fits u16");
        let offset = u32::try_from(out.len()).expect("offset fits u32");

        // Local file header
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0u16.to_le_bytes()); // general purpose flags
        out.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory file header
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = u32::try_from(out.len()).expect("cd offset fits u32");
    let cd_size = u32::try_from(central.len()).expect("cd size fits u32");
    let count = u16::try_from(entries.len()).expect("entry count fits u16");
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk num
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    out
}

// ---------------------------------------------------------------------------
// English Q4 Engineering Budget `.xlsx` generator (`Budget`, `Summary`, `Headcount`)
// ---------------------------------------------------------------------------

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

struct SharedStrings {
    items: Vec<String>,
}

impl SharedStrings {
    fn new() -> Self {
        Self { items: Vec::new() }
    }

    fn intern(&mut self, text: &str) -> usize {
        if let Some(idx) = self.items.iter().position(|s| s == text) {
            return idx;
        }
        let idx = self.items.len();
        self.items.push(text.to_string());
        idx
    }

    fn to_xml(&self) -> String {
        let mut xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="{n}" uniqueCount="{n}">"#,
            n = self.items.len()
        );
        for item in &self.items {
            xml.push_str("<si><t>");
            xml.push_str(&xml_escape(item));
            xml.push_str("</t></si>");
        }
        xml.push_str("</sst>");
        xml
    }
}

/// Cell style indices in `xl/styles.xml`:
/// - `0`: General
/// - `1`: Currency `$#,##0`
/// - `2`: Percentage `0.0%`
/// - `3`: Integer `#,##0`
const STYLE_CURRENCY: u32 = 1;
const STYLE_PERCENT: u32 = 2;
const STYLE_INT: u32 = 3;

enum CellSpec<'a> {
    Text(&'a str),
    Num(f64, u32),
    Formula(&'a str, f64, u32),
}

fn build_sheet_xml(rows: &[(u32, Vec<(&str, CellSpec<'_>)>)], sst: &mut SharedStrings) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
    );
    for (row_idx, cells) in rows {
        xml.push_str(&format!(r#"<row r="{row_idx}">"#));
        for (col_letters, spec) in cells {
            let addr = format!("{col_letters}{row_idx}");
            match spec {
                CellSpec::Text(s) => {
                    let idx = sst.intern(s);
                    xml.push_str(&format!(r#"<c r="{addr}" t="s"><v>{idx}</v></c>"#));
                }
                CellSpec::Num(n, style) => {
                    if *style == 0 {
                        xml.push_str(&format!(r#"<c r="{addr}"><v>{n}</v></c>"#));
                    } else {
                        xml.push_str(&format!(r#"<c r="{addr}" s="{style}"><v>{n}</v></c>"#));
                    }
                }
                CellSpec::Formula(f, cached, style) => {
                    let f_esc = xml_escape(f);
                    if *style == 0 {
                        xml.push_str(&format!(
                            r#"<c r="{addr}"><f>{f_esc}</f><v>{cached}</v></c>"#
                        ));
                    } else {
                        xml.push_str(&format!(
                            r#"<c r="{addr}" s="{style}"><f>{f_esc}</f><v>{cached}</v></c>"#
                        ));
                    }
                }
            }
        }
        xml.push_str("</row>");
    }
    xml.push_str("</sheetData></worksheet>");
    xml
}

fn write_demo_workbook(path: &Path) -> Result<()> {
    let mut sst = SharedStrings::new();

    // Sheet 1: Budget (Q4 Engineering Cloud & Tooling Budget)
    let budget_rows: Vec<(u32, Vec<(&str, CellSpec<'_>)>)> = vec![
        (
            1,
            vec![
                ("A", CellSpec::Text("Line Item")),
                ("B", CellSpec::Text("Team")),
                ("C", CellSpec::Text("Unit Cost")),
                ("D", CellSpec::Text("Units")),
                ("E", CellSpec::Text("Q4 Forecast")),
                ("F", CellSpec::Text("Q4 Plan")),
                ("G", CellSpec::Text("Variance")),
                ("H", CellSpec::Text("Share")),
            ],
        ),
        (
            2,
            vec![
                ("A", CellSpec::Text("Cloud Compute (AWS)")),
                ("B", CellSpec::Text("Platform")),
                ("C", CellSpec::Num(4200.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(12.0, STYLE_INT)),
                ("E", CellSpec::Formula("C2*D2", 50400.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(48000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E2-F2", 2400.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E2/$E$9", 50400.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            3,
            vec![
                ("A", CellSpec::Text("Managed Postgres")),
                ("B", CellSpec::Text("Data")),
                ("C", CellSpec::Num(2800.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(6.0, STYLE_INT)),
                ("E", CellSpec::Formula("C3*D3", 16800.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(18000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E3-F3", -1200.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E3/$E$9", 16800.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            4,
            vec![
                ("A", CellSpec::Text("CI/CD Build Runners")),
                ("B", CellSpec::Text("Infra")),
                ("C", CellSpec::Num(1450.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(10.0, STYLE_INT)),
                ("E", CellSpec::Formula("C4*D4", 14500.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(14000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E4-F4", 500.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E4/$E$9", 14500.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            5,
            vec![
                ("A", CellSpec::Text("Observability & APM")),
                ("B", CellSpec::Text("SRE")),
                ("C", CellSpec::Num(3100.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(8.0, STYLE_INT)),
                ("E", CellSpec::Formula("C5*D5", 24800.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(25000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E5-F5", -200.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E5/$E$9", 24800.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            6,
            vec![
                ("A", CellSpec::Text("AI Eval & Inference")),
                ("B", CellSpec::Text("ML Core")),
                ("C", CellSpec::Num(3600.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(5.0, STYLE_INT)),
                ("E", CellSpec::Formula("C6*D6", 18000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(16500.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E6-F6", 1500.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E6/$E$9", 18000.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            7,
            vec![
                ("A", CellSpec::Text("Security & Pen-Test")),
                ("B", CellSpec::Text("SecOps")),
                ("C", CellSpec::Num(5400.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(2.0, STYLE_INT)),
                ("E", CellSpec::Formula("C7*D7", 10800.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(12000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E7-F7", -1200.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E7/$E$9", 10800.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            8,
            vec![
                ("A", CellSpec::Text("DevEx SaaS Licenses")),
                ("B", CellSpec::Text("DevEx")),
                ("C", CellSpec::Num(650.0, STYLE_CURRENCY)),
                ("D", CellSpec::Num(12.0, STYLE_INT)),
                ("E", CellSpec::Formula("C8*D8", 7800.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(8000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E8-F8", -200.0, STYLE_CURRENCY)),
                (
                    "H",
                    CellSpec::Formula("E8/$E$9", 7800.0 / 143100.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            9,
            vec![
                ("A", CellSpec::Text("Total Q4 Budget")),
                ("B", CellSpec::Text("All Teams")),
                (
                    "C",
                    CellSpec::Formula("AVERAGE(C2:C8)", 21200.0 / 7.0, STYLE_CURRENCY),
                ),
                ("D", CellSpec::Formula("SUM(D2:D8)", 55.0, STYLE_INT)),
                (
                    "E",
                    CellSpec::Formula("SUM(E2:E8)", 143100.0, STYLE_CURRENCY),
                ),
                (
                    "F",
                    CellSpec::Formula("SUM(F2:F8)", 141500.0, STYLE_CURRENCY),
                ),
                ("G", CellSpec::Formula("SUM(G2:G8)", 1600.0, STYLE_CURRENCY)),
                ("H", CellSpec::Formula("SUM(H2:H8)", 1.0, STYLE_PERCENT)),
            ],
        ),
        (
            11,
            vec![
                ("A", CellSpec::Text("Average Line Item")),
                ("B", CellSpec::Text("Stats")),
                ("C", CellSpec::Formula("MIN(C2:C8)", 650.0, STYLE_CURRENCY)),
                ("D", CellSpec::Formula("MAX(D2:D8)", 12.0, STYLE_INT)),
                (
                    "E",
                    CellSpec::Formula("AVERAGE(E2:E8)", 143100.0 / 7.0, STYLE_CURRENCY),
                ),
                (
                    "F",
                    CellSpec::Formula("AVERAGE(F2:F8)", 141500.0 / 7.0, STYLE_CURRENCY),
                ),
                (
                    "G",
                    CellSpec::Formula("E11-F11", 1600.0 / 7.0, STYLE_CURRENCY),
                ),
                (
                    "H",
                    CellSpec::Formula("E9/F9-1", 143100.0 / 141500.0 - 1.0, STYLE_PERCENT),
                ),
            ],
        ),
        (
            12,
            vec![
                ("A", CellSpec::Text("Contingency (8%)")),
                ("B", CellSpec::Text("Finance")),
                ("E", CellSpec::Formula("E9*0.08", 11448.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(12000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E12-F12", -552.0, STYLE_CURRENCY)),
            ],
        ),
        (
            13,
            vec![
                ("A", CellSpec::Text("Grand Total w/ Buffer")),
                ("B", CellSpec::Text("CFO")),
                ("E", CellSpec::Formula("E9+E12", 154548.0, STYLE_CURRENCY)),
                ("F", CellSpec::Formula("F9+F12", 153500.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("E13-F13", 1048.0, STYLE_CURRENCY)),
            ],
        ),
    ];

    // Sheet 2: Summary (Cross-Sheet Executive Rollup)
    let summary_rows: Vec<(u32, Vec<(&str, CellSpec<'_>)>)> = vec![
        (
            1,
            vec![
                ("A", CellSpec::Text("Executive Metric")),
                ("B", CellSpec::Text("Q4 Forecast")),
                ("C", CellSpec::Text("Q4 Plan")),
                ("D", CellSpec::Text("Variance")),
                ("E", CellSpec::Text("Attainment")),
                ("F", CellSpec::Text("Source Ref")),
            ],
        ),
        (
            2,
            vec![
                ("A", CellSpec::Text("Core Infrastructure")),
                (
                    "B",
                    CellSpec::Formula("Budget!E9", 143100.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("Budget!F9", 141500.0, STYLE_CURRENCY),
                ),
                ("D", CellSpec::Formula("B2-C2", 1600.0, STYLE_CURRENCY)),
                (
                    "E",
                    CellSpec::Formula("B2/C2", 143100.0 / 141500.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Budget!E9:F9")),
            ],
        ),
        (
            3,
            vec![
                ("A", CellSpec::Text("Contingency Reserve")),
                (
                    "B",
                    CellSpec::Formula("Budget!E12", 11448.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("Budget!F12", 12000.0, STYLE_CURRENCY),
                ),
                ("D", CellSpec::Formula("B3-C3", -552.0, STYLE_CURRENCY)),
                (
                    "E",
                    CellSpec::Formula("B3/C3", 11448.0 / 12000.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Budget!E12:F12")),
            ],
        ),
        (
            4,
            vec![
                ("A", CellSpec::Text("Engineering Payroll")),
                (
                    "B",
                    CellSpec::Formula("Headcount!E8", 1566000.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("Headcount!F8", 1699500.0, STYLE_CURRENCY),
                ),
                ("D", CellSpec::Formula("B4-C4", -133500.0, STYLE_CURRENCY)),
                (
                    "E",
                    CellSpec::Formula("B4/C4", 1566000.0 / 1699500.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Headcount!E8:F8")),
            ],
        ),
        (
            5,
            vec![
                ("A", CellSpec::Text("Total Q4 Eng Spend")),
                (
                    "B",
                    CellSpec::Formula("SUM(B2:B4)", 1720548.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("SUM(C2:C4)", 1853000.0, STYLE_CURRENCY),
                ),
                ("D", CellSpec::Formula("B5-C5", -132452.0, STYLE_CURRENCY)),
                (
                    "E",
                    CellSpec::Formula("B5/C5", 1720548.0 / 1853000.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Cross-sheet SUM")),
            ],
        ),
        (
            7,
            vec![
                ("A", CellSpec::Text("Infra Cost / Engineer")),
                (
                    "B",
                    CellSpec::Formula("B2/Headcount!C8", 143100.0 / 47.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("C2/Headcount!C8", 141500.0 / 47.0, STYLE_CURRENCY),
                ),
                (
                    "D",
                    CellSpec::Formula("B7-C7", 1600.0 / 47.0, STYLE_CURRENCY),
                ),
                (
                    "E",
                    CellSpec::Formula("B7/C7", 143100.0 / 141500.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Budget / Headcount")),
            ],
        ),
        (
            8,
            vec![
                ("A", CellSpec::Text("Active Engineers (FTE)")),
                ("B", CellSpec::Formula("Headcount!C8", 47.0, STYLE_INT)),
                ("C", CellSpec::Formula("Headcount!D8", 51.0, STYLE_INT)),
                ("D", CellSpec::Formula("B8-C8", -4.0, STYLE_INT)),
                ("E", CellSpec::Formula("B8/C8", 47.0 / 51.0, STYLE_PERCENT)),
                ("F", CellSpec::Text("Headcount!C8:D8")),
            ],
        ),
        (
            9,
            vec![
                ("A", CellSpec::Text("Largest Infra Line")),
                (
                    "B",
                    CellSpec::Formula("MAX(Budget!E2:E8)", 50400.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("MAX(Budget!F2:F8)", 48000.0, STYLE_CURRENCY),
                ),
                ("D", CellSpec::Formula("B9-C9", 2400.0, STYLE_CURRENCY)),
                (
                    "E",
                    CellSpec::Formula("B9/C9", 50400.0 / 48000.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Budget!E2:E8")),
            ],
        ),
        (
            10,
            vec![
                ("A", CellSpec::Text("Average Infra Line")),
                (
                    "B",
                    CellSpec::Formula("AVERAGE(Budget!E2:E8)", 143100.0 / 7.0, STYLE_CURRENCY),
                ),
                (
                    "C",
                    CellSpec::Formula("AVERAGE(Budget!F2:F8)", 141500.0 / 7.0, STYLE_CURRENCY),
                ),
                (
                    "D",
                    CellSpec::Formula("B10-C10", 1600.0 / 7.0, STYLE_CURRENCY),
                ),
                (
                    "E",
                    CellSpec::Formula("B10/C10", 143100.0 / 141500.0, STYLE_PERCENT),
                ),
                ("F", CellSpec::Text("Budget!E2:E8")),
            ],
        ),
    ];

    // Sheet 3: Headcount (Engineering Team Capacity & Payroll)
    let headcount_rows: Vec<(u32, Vec<(&str, CellSpec<'_>)>)> = vec![
        (
            1,
            vec![
                ("A", CellSpec::Text("Squad")),
                ("B", CellSpec::Text("Lead")),
                ("C", CellSpec::Text("Active FTE")),
                ("D", CellSpec::Text("Plan FTE")),
                ("E", CellSpec::Text("Q4 Payroll")),
                ("F", CellSpec::Text("Q4 Plan")),
                ("G", CellSpec::Text("Open Reqs")),
            ],
        ),
        (
            2,
            vec![
                ("A", CellSpec::Text("Platform Core")),
                ("B", CellSpec::Text("Elena Park")),
                ("C", CellSpec::Num(12.0, STYLE_INT)),
                ("D", CellSpec::Num(13.0, STYLE_INT)),
                ("E", CellSpec::Num(390000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(422500.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("D2-C2", 1.0, STYLE_INT)),
            ],
        ),
        (
            3,
            vec![
                ("A", CellSpec::Text("Infra & SRE")),
                ("B", CellSpec::Text("Marcus Chen")),
                ("C", CellSpec::Num(9.0, STYLE_INT)),
                ("D", CellSpec::Num(10.0, STYLE_INT)),
                ("E", CellSpec::Num(297000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(330000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("D3-C3", 1.0, STYLE_INT)),
            ],
        ),
        (
            4,
            vec![
                ("A", CellSpec::Text("Data & Storage")),
                ("B", CellSpec::Text("Priya Patel")),
                ("C", CellSpec::Num(8.0, STYLE_INT)),
                ("D", CellSpec::Num(8.0, STYLE_INT)),
                ("E", CellSpec::Num(260000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(260000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("D4-C4", 0.0, STYLE_INT)),
            ],
        ),
        (
            5,
            vec![
                ("A", CellSpec::Text("ML Core")),
                ("B", CellSpec::Text("David Kim")),
                ("C", CellSpec::Num(7.0, STYLE_INT)),
                ("D", CellSpec::Num(8.0, STYLE_INT)),
                ("E", CellSpec::Num(252000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(288000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("D5-C5", 1.0, STYLE_INT)),
            ],
        ),
        (
            6,
            vec![
                ("A", CellSpec::Text("Security Ops")),
                ("B", CellSpec::Text("Sofia Morales")),
                ("C", CellSpec::Num(5.0, STYLE_INT)),
                ("D", CellSpec::Num(5.0, STYLE_INT)),
                ("E", CellSpec::Num(175000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(175000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("D6-C6", 0.0, STYLE_INT)),
            ],
        ),
        (
            7,
            vec![
                ("A", CellSpec::Text("Developer Exp")),
                ("B", CellSpec::Text("Alex Rivera")),
                ("C", CellSpec::Num(6.0, STYLE_INT)),
                ("D", CellSpec::Num(7.0, STYLE_INT)),
                ("E", CellSpec::Num(192000.0, STYLE_CURRENCY)),
                ("F", CellSpec::Num(224000.0, STYLE_CURRENCY)),
                ("G", CellSpec::Formula("D7-C7", 1.0, STYLE_INT)),
            ],
        ),
        (
            8,
            vec![
                ("A", CellSpec::Text("Total Engineering")),
                ("B", CellSpec::Text("6 Squads")),
                ("C", CellSpec::Formula("SUM(C2:C7)", 47.0, STYLE_INT)),
                ("D", CellSpec::Formula("SUM(D2:D7)", 51.0, STYLE_INT)),
                (
                    "E",
                    CellSpec::Formula("SUM(E2:E7)", 1566000.0, STYLE_CURRENCY),
                ),
                (
                    "F",
                    CellSpec::Formula("SUM(F2:F7)", 1699500.0, STYLE_CURRENCY),
                ),
                ("G", CellSpec::Formula("SUM(G2:G7)", 4.0, STYLE_INT)),
            ],
        ),
    ];

    let sheet1 = build_sheet_xml(&budget_rows, &mut sst);
    let sheet2 = build_sheet_xml(&summary_rows, &mut sst);
    let sheet3 = build_sheet_xml(&headcount_rows, &mut sst);
    let shared_strings = sst.to_xml();

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet3.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <workbookPr date1904="0"/>
  <sheets>
    <sheet name="Budget" sheetId="1" r:id="rId1"/>
    <sheet name="Summary" sheetId="2" r:id="rId2"/>
    <sheet name="Headcount" sheetId="3" r:id="rId3"/>
  </sheets>
  <calcPr calcId="191029"/>
</workbook>"#;

    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;

    let styles = r##"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="3">
    <numFmt numFmtId="164" formatCode="$#,##0"/>
    <numFmt numFmtId="165" formatCode="0.0%"/>
    <numFmt numFmtId="166" formatCode="#,##0"/>
  </numFmts>
  <fonts count="1"><font><sz val="11"/><name val="Carlito"/></font></fonts>
  <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="4">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
    <xf numFmtId="165" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
    <xf numFmtId="166" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
  </cellXfs>
  <cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>
</styleSheet>"##;

    let zip_bytes = write_zip_store(&[
        ("[Content_Types].xml", content_types.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()),
        ("xl/styles.xml", styles.as_bytes()),
        ("xl/sharedStrings.xml", shared_strings.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet1.as_bytes()),
        ("xl/worksheets/sheet2.xml", sheet2.as_bytes()),
        ("xl/worksheets/sheet3.xml", sheet3.as_bytes()),
    ]);

    std::fs::write(path, zip_bytes)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Frame capture helpers (exact schema for `render_frames_media.mjs`)
// ---------------------------------------------------------------------------

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn is_light_mode() -> bool {
    std::env::var("DEMO_THEME_MODE")
        .map(|v| v.trim().eq_ignore_ascii_case("light"))
        .unwrap_or(false)
}

fn indexed_to_rgb(idx: u8) -> (u8, u8, u8) {
    match idx {
        0 => (24, 26, 33),
        1 => (247, 118, 142),
        2 => (158, 206, 106),
        3 => (224, 175, 104),
        4 => (122, 162, 247),
        5 => (187, 154, 247),
        6 => (125, 207, 255),
        7 => (169, 177, 214),
        8 => (86, 95, 137),
        9 => (255, 140, 160),
        10 => (175, 224, 128),
        11 => (240, 200, 130),
        12 => (148, 184, 255),
        13 => (205, 176, 255),
        14 => (155, 222, 255),
        15 => (240, 244, 252),
        16..=231 => {
            let n = idx - 16;
            let b = n % 6;
            let g = (n / 6) % 6;
            let r = n / 36;
            let map = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (map(r), map(g), map(b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            (v, v, v)
        }
    }
}

fn theme_rgb(c: Color, fallback: [u8; 3]) -> [u8; 3] {
    match c {
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Indexed(idx) => {
            let (r, g, b) = indexed_to_rgb(idx);
            [r, g, b]
        }
        _ => fallback,
    }
}

fn color_to_json(c: Color) -> Value {
    match c {
        Color::Reset => Value::Null,
        Color::Rgb(r, g, b) => json!([r, g, b]),
        Color::Black => json!("Black"),
        Color::Red => json!("Red"),
        Color::Green => json!("Green"),
        Color::Yellow => json!("Yellow"),
        Color::Blue => json!("Blue"),
        Color::Magenta => json!("Magenta"),
        Color::Cyan => json!("Cyan"),
        Color::Gray => json!("Gray"),
        Color::DarkGray => json!("DarkGray"),
        Color::LightRed => json!("LightRed"),
        Color::LightGreen => json!("LightGreen"),
        Color::LightYellow => json!("LightYellow"),
        Color::LightBlue => json!("LightBlue"),
        Color::LightMagenta => json!("LightMagenta"),
        Color::LightCyan => json!("LightCyan"),
        Color::White => json!("White"),
        Color::Indexed(idx) => {
            let (r, g, b) = indexed_to_rgb(idx);
            json!([r, g, b])
        }
    }
}

fn modifier_to_flags(m: Modifier) -> u8 {
    let mut f = 0u8;
    if m.contains(Modifier::BOLD) {
        f |= 1;
    }
    if m.contains(Modifier::ITALIC) {
        f |= 2;
    }
    if m.contains(Modifier::DIM) {
        f |= 4;
    }
    if m.contains(Modifier::UNDERLINED) {
        f |= 8;
    }
    if m.contains(Modifier::REVERSED) {
        f |= 16;
    }
    f
}

fn capture_buffer(buf: &Buffer, duration_ms: u32, bg: [u8; 3], fg: [u8; 3]) -> Value {
    let area = buf.area;
    let mut rows = Vec::with_capacity(area.height as usize);
    for y in area.y..area.bottom() {
        let mut runs: Vec<Value> = Vec::new();
        let mut cur_text = String::new();
        let mut cur_fg: Option<Color> = None;
        let mut cur_bg: Option<Color> = None;
        let mut cur_flags: u8 = 0;

        for x in area.x..area.right() {
            let cell = &buf[(x, y)];
            let ch = if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
                ' '
            } else {
                cell.symbol()
                    .chars()
                    .find(|c| !matches!(*c, '\u{FE0E}' | '\u{FE0F}' | '\u{200D}'))
                    .unwrap_or(' ')
            };
            let cell_fg = cell.fg;
            let cell_bg = cell.bg;
            let flags = modifier_to_flags(cell.modifier);

            if cur_fg == Some(cell_fg) && cur_bg == Some(cell_bg) && cur_flags == flags {
                cur_text.push(ch);
            } else {
                if !cur_text.is_empty() {
                    runs.push(json!([
                        cur_text,
                        color_to_json(cur_fg.unwrap_or(Color::Reset)),
                        color_to_json(cur_bg.unwrap_or(Color::Reset)),
                        cur_flags
                    ]));
                    cur_text.clear();
                }
                cur_text.push(ch);
                cur_fg = Some(cell_fg);
                cur_bg = Some(cell_bg);
                cur_flags = flags;
            }
        }
        if !cur_text.is_empty() {
            runs.push(json!([
                cur_text,
                color_to_json(cur_fg.unwrap_or(Color::Reset)),
                color_to_json(cur_bg.unwrap_or(Color::Reset)),
                cur_flags
            ]));
        }
        rows.push(Value::Array(runs));
    }

    json!({
        "duration_ms": duration_ms,
        "bg": bg,
        "fg": fg,
        "rows": rows,
    })
}

fn tokens_palette(tokens: &ThemeTokens) -> ([u8; 3], [u8; 3]) {
    let default_bg = if tokens.is_light {
        [255, 255, 255]
    } else {
        [16, 18, 22]
    };
    let default_fg = if tokens.is_light {
        [20, 24, 31]
    } else {
        [240, 244, 250]
    };
    (
        theme_rgb(tokens.bg_canvas, default_bg),
        theme_rgb(tokens.fg_primary, default_fg),
    )
}

fn render_and_capture(app: &mut App, tokens: &ThemeTokens, duration_ms: u32) -> Value {
    let backend = TestBackend::new(demo_cols(), demo_rows());
    let mut terminal = Terminal::new(backend).expect("terminal init");
    terminal.draw(|f| app.draw(f)).expect("ratatui draw failed");
    let (bg, fg) = tokens_palette(tokens);
    capture_buffer(terminal.backend().buffer(), duration_ms, bg, fg)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Set column widths to fit all columns cleanly in `cols - 5` cells (row gutter = 5) with zero clipping.
fn apply_budget_widths(app: &mut App, cols: u16) {
    let mut widths: [u16; 8] = if cols == 140 {
        // (25+1)+(13+1)+(16+1)+(12+1)+(17+1)+(17+1)+(15+1)+13 = 135 (= 140 - 5)
        [25, 13, 16, 12, 17, 17, 15, 13]
    } else {
        // (23+1)+(11+1)+(12+1)+(9+1)+(15+1)+(14+1)+(14+1)+10 = 115 (= 120 - 5)
        [23, 11, 12, 9, 15, 14, 14, 10]
    };
    if cols > 120 && cols != 140 {
        let extra = usize::from(cols - 120);
        for i in 0..extra {
            widths[i % widths.len()] += 1;
        }
    }
    for (idx, w) in widths.into_iter().enumerate() {
        app.state.set_col_width((idx + 1) as u32, w);
    }
}

fn apply_summary_widths(app: &mut App, cols: u16) {
    let mut widths: [u16; 6] = if cols == 140 {
        // (28+1)+(21+1)+(21+1)+(18+1)+(16+1)+26 = 135 (= 140 - 5)
        [28, 21, 21, 18, 16, 26]
    } else {
        // (26+1)+(16+1)+(16+1)+(15+1)+(14+1)+23 = 115 (= 120 - 5)
        [26, 16, 16, 15, 14, 23]
    };
    if cols > 120 && cols != 140 {
        let extra = usize::from(cols - 120);
        for i in 0..extra {
            widths[i % widths.len()] += 1;
        }
    }
    for (idx, w) in widths.into_iter().enumerate() {
        app.state.set_col_width((idx + 1) as u32, w);
    }
}

fn main() -> Result<()> {
    let light_mode = is_light_mode();
    let tokens = if light_mode {
        builtin_theme("editorial-light").expect("editorial-light builtin")
    } else {
        editorial_dark()
    };

    let tmp_dir = tempfile::tempdir()?;
    let book_path = tmp_dir.path().join("q4-engineering-budget.xlsx");
    write_demo_workbook(&book_path)?;

    let cols = demo_cols();
    let mut app = App::open(&book_path, SemanticStyles::new(tokens.clone()))?;
    apply_budget_widths(&mut app, cols);

    let mut frames = Vec::new();

    // Frame 1: Budget values view with cursor on E9 (`=SUM(E2:E8)` -> $143,100)
    app.state.cursor = CellCoord { row: 9, col: 5 };
    frames.push(render_and_capture(&mut app, &tokens, 2300));

    // Frame 2: Formula view toggled (`f`) showing raw formulas across the grid, cursor on E2 (`=C2*D2`)
    app.handle_key(key(KeyCode::Char('f')));
    app.state.cursor = CellCoord { row: 2, col: 5 };
    frames.push(render_and_capture(&mut app, &tokens, 2100));

    // Frame 3: Back to values view, inline edit on C4 (CI/CD Build Runners Unit Cost: 1450 -> 1250)
    app.handle_key(key(KeyCode::Char('f')));
    app.state.cursor = CellCoord { row: 4, col: 3 };
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..4 {
        app.handle_key(key(KeyCode::Backspace));
    }
    for ch in "1250".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    frames.push(render_and_capture(&mut app, &tokens, 1900));

    // Frame 4: Commit edit (`Enter`) — live IronCalc recalculation updates E4, G4, E9, G9, H2:H8, E12, E13 + toast
    app.handle_key(key(KeyCode::Enter));
    assert!(
        !app.is_editing(),
        "edit commit failed: {:?}",
        app.toasts.current()
    );
    app.state.cursor = CellCoord { row: 9, col: 5 };
    frames.push(render_and_capture(&mut app, &tokens, 2200));

    // Frame 5: Switch to `Summary` sheet (`Tab`) showing live-updated cross-sheet rollups
    app.toasts.tick(Instant::now() + Duration::from_secs(30));
    app.handle_key(key(KeyCode::Tab));
    apply_summary_widths(&mut app, cols);
    app.state.cursor = CellCoord { row: 2, col: 2 }; // B2 = `=Budget!E9` ($141,100!)
    frames.push(render_and_capture(&mut app, &tokens, 2100));

    // Frame 6: Help modal overlay (`?`) showing keybindings
    app.handle_key(key(KeyCode::Char('?')));
    frames.push(render_and_capture(&mut app, &tokens, 2000));

    let (spec_bg, spec_fg) = tokens_palette(&tokens);
    let spec = json!({
        "title": "xlsx — Q4 Engineering Budget",
        "badge": format!("@bitefoundry/xlsx v{}", env!("CARGO_PKG_VERSION")),
        "mode": if light_mode { "light" } else { "dark" },
        "width": cols,
        "height": demo_rows(),
        "bg": spec_bg,
        "fg": spec_fg,
        "frames": frames,
    });

    let out_json = env_path("DEMO_FRAMES_OUT").unwrap_or_else(|| {
        PathBuf::from("target").join("demo-frames").join(format!(
            "xlsx-{}.json",
            if light_mode { "light" } else { "dark" }
        ))
    });
    if let Some(parent) = out_json.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_json, serde_json::to_string(&spec)?)?;
    println!(
        "Wrote {} frames ({}) to {}",
        frames.len(),
        if light_mode { "light" } else { "dark" },
        out_json.display()
    );
    Ok(())
}
