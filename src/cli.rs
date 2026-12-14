//! Command-line interface: argument parsing and the text / `--json` printers.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{bail, Result};
use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_xlsx::{CellChange, CellCoord, CellRange, EditOptions, EditValue};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::{
    mcp,
    ops::{self, Mode, PathScope},
    serve, tui,
};

#[derive(Debug, Parser)]
#[command(
    name = "xlsx",
    version,
    about = "ISO/IEC 29500 (.xlsx/.xlsm) terminal spreadsheet workspace: CLI, TUI, HTTP API and MCP",
    args_conflicts_with_subcommands = true,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Workbook to open in the interactive grid
    pub file: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Open a workbook in the interactive grid
    Open { file: PathBuf },
    /// Show sheets, dimensions, formula counts, date1904 and signature status
    Info {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// List worksheet names in tab order
    ListSheets {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Create a blank workbook without overwriting an existing file
    New {
        file: PathBuf,
        #[arg(long, required = true)]
        no_open: bool,
        #[arg(long)]
        json: bool,
    },
    /// Apply a JSON array of set and clear operations (use - for stdin)
    Edit {
        file: PathBuf,
        edits_json: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        strip_signatures: bool,
        #[arg(long)]
        force_unprotect: bool,
        #[arg(long)]
        json: bool,
    },
    /// Read a cell or range: "/예산/A1:C11", "예산!B2", or "B11" (first sheet)
    Get {
        file: PathBuf,
        address: String,
        /// Show cached values (default)
        #[arg(long, conflicts_with = "formulas")]
        values: bool,
        /// Show formulas where present
        #[arg(long)]
        formulas: bool,
        #[arg(long)]
        json: bool,
    },
    /// Set one existing cell, recalculate dependent formulas, and save
    Set {
        file: PathBuf,
        address: String,
        /// Number, TRUE/FALSE, or text
        #[arg(allow_hyphen_values = true)]
        value: String,
        /// Save to this file instead of overwriting FILE
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Run the MCP server on stdio
    Mcp {
        /// Hide and refuse all writes
        #[arg(long)]
        read_only: bool,
        /// Only allow workbook paths inside this directory
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Run the HTTP API (/api/*, /mcp)
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Refuse all HTTP and MCP writes
        #[arg(long)]
        read_only: bool,
        /// Only allow workbook paths inside this directory
        #[arg(long)]
        root: Option<PathBuf>,
    },
}

impl Cli {
    /// True when errors should be printed as a JSON envelope on stdout.
    pub fn wants_json(&self) -> bool {
        matches!(
            self.command,
            Some(
                Command::Info { json: true, .. }
                    | Command::ListSheets { json: true, .. }
                    | Command::New { json: true, .. }
                    | Command::Edit { json: true, .. }
                    | Command::Get { json: true, .. }
                    | Command::Set { json: true, .. }
            )
        )
    }
}

pub async fn run(cli: Cli) -> Result<()> {
    match (cli.command, cli.file) {
        (Some(Command::Open { file }), _) | (None, Some(file)) => tui::run(&file),
        (None, None) => bail!("missing <FILE>; run `xlsx --help`"),
        (Some(Command::ListSheets { file, json }), _) => {
            let sheets = ops::list_sheets(&file)?;
            if json {
                return print_json(&serde_json::json!({"sheets":sheets}));
            }
            for sheet in sheets {
                println!("{}", sanitize_terminal_inline(&sheet));
            }
            Ok(())
        }
        (Some(Command::New { file, json, .. }), _) => {
            let result = ops::new_workbook(&PathScope::default().write_target(&file)?)?;
            if json {
                return print_json(&result);
            }
            println!("created {}", sanitize_terminal_inline(&result.output));
            Ok(())
        }
        (
            Some(Command::Edit {
                file,
                edits_json,
                output,
                strip_signatures,
                force_unprotect,
                json,
            }),
            _,
        ) => {
            let input = if edits_json == "-" {
                bitefoundry_runtime::read_required_text_input(None, Some("-".as_ref()), "edits")?
            } else {
                edits_json
            };
            let result = ops::edit(
                &PathScope::default(),
                &file,
                serde_json::from_str(&input)?,
                output.as_deref(),
                EditOptions {
                    strip_signatures,
                    force_unprotect,
                },
            )?;
            if json {
                return print_json(&result);
            }
            println!("saved {}", sanitize_terminal_inline(&result.output));
            Ok(())
        }
        (Some(Command::Info { file, json }), _) => {
            let info = ops::info(&file)?;
            if json {
                return print_json(&info);
            }
            for sheet in &info.sheets {
                println!(
                    "{}\t{}\tcells {}\tformulas {}",
                    sanitize_terminal_inline(&sheet.name),
                    ops::dimension(sheet),
                    sheet.cell_count,
                    sheet.formula_count
                );
            }
            println!(
                "date1904: {} · digitally signed: {} · shared strings: {}",
                yes_no(info.date1904),
                yes_no(info.digitally_signed),
                info.shared_string_count
            );
            Ok(())
        }
        (
            Some(Command::Get {
                file,
                address,
                formulas,
                json,
                ..
            }),
            _,
        ) => {
            let mode = if formulas {
                Mode::Formulas
            } else {
                Mode::Values
            };
            let result = ops::get(&file, &address, mode)?;
            if json {
                return print_json(&result);
            }
            print_grid(&result);
            Ok(())
        }
        (
            Some(Command::Set {
                file,
                address,
                value,
                output,
                json,
            }),
            _,
        ) => {
            let value = EditValue::parse_user_input(&value);
            let result = ops::set(&file, &address, value, output.as_deref())?;
            if json {
                return print_json(&result);
            }
            println!(
                "{}  (saved {})",
                change_line(&result.outcome.edited),
                sanitize_terminal_inline(&result.output)
            );
            for change in &result.outcome.recalculated {
                println!("  {}", change_line(change));
            }
            Ok(())
        }
        (Some(Command::Mcp { read_only, root }), _) => mcp::run(read_only, root.as_deref()).await,
        (
            Some(Command::Serve {
                host,
                port,
                read_only,
                root,
            }),
            _,
        ) => serve::run(host, port, read_only, root.as_deref()).await,
    }
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn yes_no(flag: bool) -> &'static str {
    if flag {
        "yes"
    } else {
        "no"
    }
}

fn change_line(change: &CellChange) -> String {
    format!(
        "{}!{}  {} → {}",
        sanitize_terminal_inline(&change.sheet),
        change.coord,
        sanitize_terminal_inline(&ops::plain(&change.before)),
        sanitize_terminal_inline(&ops::plain(&change.after))
    )
}

/// One value for a single cell, or a tab-separated grid for a range (trailing empties trimmed).
fn print_grid(result: &ops::GetResult) {
    let text = |cell: &ops::CellView| {
        let raw = match &cell.formula {
            Some(f) => ops::formula_text(f),
            None => cell.display.clone(),
        };
        sanitize_terminal_inline(&raw).replace('\t', " ")
    };
    if result.bounds.is_single() {
        if let Some(cell) = result.cells.first() {
            println!("{}", text(cell));
        }
        return;
    }
    let start = result.bounds.start;
    let end = result.cells.iter().fold(start, |end, c| CellCoord {
        row: end.row.max(c.coord.row),
        col: end.col.max(c.coord.col),
    });
    if CellRange::new(start, end).cell_count() > 1_000_000 {
        for cell in &result.cells {
            println!("{}\t{}", cell.address, text(cell));
        }
        return;
    }
    let cells: BTreeMap<(u32, u32), String> = result
        .cells
        .iter()
        .map(|c| ((c.coord.row, c.coord.col), text(c)))
        .collect();
    for row in start.row..=end.row {
        let line: Vec<&str> = (start.col..=end.col)
            .map(|col| cells.get(&(row, col)).map_or("", String::as_str))
            .collect();
        println!("{}", line.join("\t"));
    }
}
