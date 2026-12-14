//! Command-line interface: argument parsing and the text / `--json` printers.

use std::{collections::BTreeMap, io::IsTerminal, path::PathBuf};

use anyhow::{bail, Result};
use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_xlsx::{CellChange, CellCoord, CellRange, EditOptions, EditValue};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::{
    mcp,
    ops::{self, Mode, PathScope},
    serve, tui,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ProtocolArg {
    #[default]
    Auto,
    Kitty,
    Sixel,
    Iterm2,
    Halfblock,
}

impl ProtocolArg {
    pub fn to_preference(self) -> bitefoundry_media::ImageProtocolPreference {
        use bitefoundry_media::ImageProtocolPreference as Pref;
        match self {
            Self::Auto => Pref::Auto,
            Self::Kitty => Pref::Kitty,
            Self::Sixel => Pref::Sixel,
            Self::Iterm2 => Pref::Iterm2,
            Self::Halfblock => Pref::Halfblock,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Args)]
pub struct UiFlags {
    #[arg(long, value_enum, default_value_t = ProtocolArg::Auto)]
    pub protocol: ProtocolArg,
    #[arg(long)]
    pub text_ui: bool,
    #[arg(long)]
    pub ko: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "xlsx",
    version,
    about = "ISO/IEC 29500 (.xlsx/.xlsm) terminal spreadsheet workspace: CLI, TUI, HTTP API and MCP",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(flatten)]
    pub ui: UiFlags,
    /// Workbook to open in the interactive grid
    pub file: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Open a workbook in the interactive grid
    Open {
        file: Option<PathBuf>,
        #[command(flatten)]
        ui: UiFlags,
    },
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
        file: Option<PathBuf>,
        #[command(flatten)]
        ui: UiFlags,
        #[arg(long)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractiveLaunch {
    Blank {
        open_files_drawer: bool,
        ui: UiFlags,
    },
    OpenFile {
        path: PathBuf,
        ui: UiFlags,
    },
    CreateAndOpen {
        path: PathBuf,
        ui: UiFlags,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchPlan {
    Interactive(InteractiveLaunch),
    Create { path: PathBuf, json: bool },
    Command,
}

pub fn resolve_launch(cli: &Cli) -> Result<LaunchPlan> {
    use InteractiveLaunch::*;
    Ok(LaunchPlan::Interactive(match &cli.command {
        None => match &cli.file {
            None => Blank {
                open_files_drawer: false,
                ui: cli.ui,
            },
            Some(path) => OpenFile {
                path: path.clone(),
                ui: cli.ui,
            },
        },
        Some(Command::Open { file, ui }) => match file {
            None => Blank {
                open_files_drawer: true,
                ui: *ui,
            },
            Some(path) => OpenFile {
                path: path.clone(),
                ui: *ui,
            },
        },
        Some(Command::New {
            file,
            ui,
            json,
            no_open,
        }) => match file {
            None if *no_open || *json => bail!("FILE is required with --no-open or --json"),
            None => Blank {
                open_files_drawer: false,
                ui: *ui,
            },
            Some(path) if *no_open || *json => {
                return Ok(LaunchPlan::Create {
                    path: path.clone(),
                    json: *json,
                })
            }
            Some(path) => CreateAndOpen {
                path: path.clone(),
                ui: *ui,
            },
        },
        _ => return Ok(LaunchPlan::Command),
    }))
}

pub async fn run(cli: Cli) -> Result<()> {
    let scope = PathScope::default();
    match resolve_launch(&cli)? {
        LaunchPlan::Interactive(launch) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                bail!("interactive mode requires a TTY on stdin and stdout. Use info, list-sheets, get, set, edit, new --no-open, mcp or serve");
            }
            // Stage 2C replaces the path-only loop with the Studio launcher.
            let file = match launch {
                InteractiveLaunch::Blank { .. } => bail!(
                    "this build requires a workbook path. Use xlsx new FILE or xlsx open FILE"
                ),
                InteractiveLaunch::OpenFile { path, .. } => scope.resolve_path(&path)?,
                InteractiveLaunch::CreateAndOpen { path, .. } => {
                    ops::new_workbook(&scope.write_target(&path)?)?;
                    path
                }
            };
            return tui::run(&file);
        }
        LaunchPlan::Create { path, json } => {
            let result = ops::new_workbook(&scope.write_target(&path)?)?;
            if json {
                return print_json(&result);
            }
            println!("created {}", sanitize_terminal_inline(&result.output));
            return Ok(());
        }
        LaunchPlan::Command => {}
    }
    match (cli.command, cli.file) {
        (None | Some(Command::Open { .. } | Command::New { .. }), _) => unreachable!(),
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
