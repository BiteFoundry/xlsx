//! Command-line interface: argument parsing and the text / `--json` printers.

use std::{collections::BTreeMap, io::IsTerminal, path::PathBuf};

use anyhow::{bail, Result};
use bitefoundry_mcp::DEFAULT_MAX_OUTPUT_CHARS;
use bitefoundry_runtime::sanitize_terminal_inline;
use bitefoundry_xlsx::{CellChange, CellCoord, CellRange, EditValue};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    api::{
        self,
        schemas::{Method, SPECS},
    },
    audit, fonts, mcp,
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
    /// Do not let local agents read the selection or navigate; the file still reloads
    #[arg(long)]
    pub no_bridge: bool,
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
    /// Also load the fonts in this directory, or in $BITEFOUNDRY_FONT_DIR
    #[arg(long, value_name = "DIR", global = true)]
    pub font_dir: Option<PathBuf>,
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
    /// Report cell errors, unreadable numbers, cut-off text, placeholders and missing fonts
    Audit {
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
    /// Apply a JSON array of workbook edits (use - for stdin)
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
        confirm: bool,
        /// Skip recalculation; Excel recalculates dependents on open
        #[arg(long)]
        defer: bool,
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
        #[arg(long, default_value_t=DEFAULT_MAX_OUTPUT_CHARS)]
        max_output_chars: usize,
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
        /// Treat VALUE as a formula, with or without a leading =
        #[arg(long)]
        formula: bool,
        /// Save to this file instead of overwriting FILE
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Skip recalculation; Excel recalculates dependents on open
        #[arg(long)]
        defer: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(flatten)]
    Api(ApiCommand),
    /// Run the MCP server on stdio
    Mcp {
        /// Hide and refuse all writes
        #[arg(long)]
        read_only: bool,
        /// Only allow workbook paths inside this directory
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long, default_value_t=DEFAULT_MAX_OUTPUT_CHARS)]
        max_output_chars: usize,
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
        #[arg(long, default_value_t=DEFAULT_MAX_OUTPUT_CHARS)]
        max_output_chars: usize,
    },
}

impl Cli {
    /// True when errors should be printed as a JSON envelope on stdout.
    pub fn wants_json(&self) -> bool {
        matches!(
            self.command,
            Some(
                Command::Api(ApiCommand { json: true, .. })
                    | Command::Info { json: true, .. }
                    | Command::ListSheets { json: true, .. }
                    | Command::Audit { json: true, .. }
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
    fonts::init(cli.font_dir.as_deref())?;
    let scope = PathScope::default();
    match resolve_launch(&cli)? {
        LaunchPlan::Interactive(launch) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                bail!("interactive mode requires a TTY on stdin and stdout. Use info, list-sheets, get, set, edit, new --no-open, mcp or serve");
            }
            return tui::run_studio(launch);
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
        (Some(Command::Api(command)), _) => command.run(&scope),
        (None | Some(Command::Open { .. } | Command::New { .. }), _) => unreachable!(),
        (Some(Command::Audit { file, json }), _) => {
            let report = audit::report(&scope, &json!({"path":file}), usize::MAX)?;
            if json {
                return print_json(&report);
            }
            for f in report["findings"].as_array().into_iter().flatten() {
                let at = ["sheet", "address", "part", "chart", "sample_chars"]
                    .map(|k| audit::text(f, k));
                let at: Vec<_> = at.into_iter().filter(|s| !s.is_empty()).collect();
                let [severity, check, message] =
                    ["severity", "check", "message"].map(|k| audit::text(f, k));
                let line = format!("{severity} {check} {}: {message}", at.join(" "));
                println!("{}", sanitize_terminal_inline(&line));
            }
            let s = &report["summary"];
            println!("{} warnings, {} info", s["warnings"], s["info"]);
            Ok(())
        }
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
                confirm,
                defer,
                json,
            }),
            _,
        ) => {
            let edits: Value = serde_json::from_str(&input(&edits_json)?)?;
            let mut args = json!({"path":file,"edits":edits,"force_unprotect":force_unprotect,"strip_signatures":strip_signatures,"confirm":confirm});
            if let Some(output) = output {
                args["output_path"] = json!(output)
            }
            if defer {
                args["defer"] = json!(true)
            }
            let result = api::execute(&scope, "edit", &args, DEFAULT_MAX_OUTPUT_CHARS)?;
            if json {
                println!("{}", result.text)
            } else {
                println!(
                    "saved {}",
                    sanitize_terminal_inline(
                        result.structured_content.unwrap()["output"]
                            .as_str()
                            .unwrap_or_default()
                    )
                )
            }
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
                max_output_chars,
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
            if json {
                let out = api::execute(
                    &scope,
                    "get",
                    &json!({"path":file,"address":address,"mode":mode}),
                    max_output_chars,
                )?;
                println!("{}", out.text);
            } else {
                print_grid(&ops::get(&file, &address, mode)?);
            }
            Ok(())
        }
        (
            Some(Command::Set {
                file,
                address,
                value,
                formula,
                output,
                defer,
                json,
            }),
            _,
        ) => {
            let value = if formula {
                EditValue::Formula(value.strip_prefix('=').unwrap_or(&value).into())
            } else {
                EditValue::parse_user_input(&value)
            };
            let result = ops::set_with_defer(&file, &address, value, output.as_deref(), defer)?;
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
            for alert in &result.outcome.validation_alerts {
                use bitefoundry_xlsx::ValidationResult::{Info, Warning};
                if let Info { message, .. } | Warning { message, .. } = &alert.result {
                    println!(
                        "  validation {}!{}: {}",
                        sanitize_terminal_inline(&alert.sheet),
                        alert.coord,
                        sanitize_terminal_inline(message)
                    );
                }
            }
            Ok(())
        }
        (
            Some(Command::Mcp {
                read_only,
                root,
                max_output_chars,
            }),
            _,
        ) => mcp::run(read_only, root.as_deref(), max_output_chars).await,
        (
            Some(Command::Serve {
                host,
                port,
                read_only,
                root,
                max_output_chars,
            }),
            _,
        ) => serve::run(host, port, read_only, root.as_deref(), max_output_chars).await,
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

fn input(raw: &str) -> Result<String> {
    use bitefoundry_runtime::cli::read_required_text_input;
    if raw == "-" {
        read_required_text_input(None, Some("-".as_ref()), "JSON")
    } else {
        read_required_text_input(Some(raw), None, "JSON")
    }
}

#[derive(Debug)]
pub struct ApiCommand {
    name: String,
    json: bool,
    args: clap::ArgMatches,
}

fn extra_commands() -> impl Iterator<Item = &'static api::schemas::Spec> {
    SPECS[4..].iter().filter(|s| !matches!(s.0, "new" | "edit"))
}

impl Subcommand for ApiCommand {
    fn augment_subcommands(mut cmd: clap::Command) -> clap::Command {
        use clap::{Arg, ArgAction};
        for &(name, method, desc, fields) in extra_commands() {
            let mut sub = clap::Command::new(name)
                .about(desc)
                .arg(Arg::new("json").long("json").action(ArgAction::SetTrue))
                .arg(
                    Arg::new("max-output-chars")
                        .long("max-output-chars")
                        .value_parser(clap::value_parser!(usize)),
                );
            if name == "search" {
                sub = sub
                    .arg(Arg::new("query").required(true))
                    .arg(Arg::new("dir"));
            } else if name == "index" {
                sub = sub.arg(Arg::new("dir").required(true))
            } else {
                if name != "functions" {
                    sub = sub.arg(Arg::new("path").required(true))
                }
                if fields.split_whitespace().any(|f| f == "address") {
                    sub = sub.arg(Arg::new("address").required(true))
                }
                if method != Method::Get && name != "recalc" {
                    sub = sub.arg(
                        Arg::new("JSON")
                            .required(true)
                            .help("Inline JSON object or - for stdin"),
                    );
                }
                if method == Method::Write && name != "print" {
                    sub = sub.arg(
                        Arg::new("output_path")
                            .long("output")
                            .short('o')
                            .required(name == "export"),
                    )
                }
                if method == Method::Write && api::schemas::is_edit(name) && name != "recalc" {
                    sub = sub.arg(
                        Arg::new("defer")
                            .long("defer")
                            .action(ArgAction::SetTrue)
                            .help("Skip recalculation; Excel recalculates dependents on open"),
                    )
                }
            }
            if method == Method::Get {
                for k in fields
                    .split_whitespace()
                    .filter_map(|f| f.strip_suffix('?'))
                    .filter(|k| *k != "dir")
                {
                    sub = sub.arg(Arg::new(k).long(k))
                }
            }
            cmd = cmd.subcommand(sub)
        }
        cmd
    }
    fn augment_subcommands_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_subcommands(cmd)
    }
    fn has_subcommand(name: &str) -> bool {
        extra_commands().any(|s| s.0 == name)
    }
}
impl clap::FromArgMatches for ApiCommand {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let (name, args) = matches.subcommand().ok_or_else(|| {
            clap::Error::raw(clap::error::ErrorKind::MissingSubcommand, "missing command")
        })?;
        Ok(Self {
            name: name.into(),
            args: args.clone(),
            json: args.get_flag("json"),
        })
    }
    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}
impl ApiCommand {
    fn run(self, scope: &PathScope) -> Result<()> {
        let mut a = match self.args.try_get_one::<String>("JSON").ok().flatten() {
            Some(raw) => serde_json::from_str(&input(raw)?)?,
            None => json!({}),
        };
        let map = a
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("expected a JSON object"))?;
        for k in self.args.ids().map(|id| id.as_str()).filter(|k| {
            !matches!(
                *k,
                "json" | "JSON" | "max-output-chars" | "defer" | "font_dir"
            )
        }) {
            let v = self.args.get_one::<String>(k).unwrap();
            let value = if k == "offset" {
                json!(v.parse::<usize>()?)
            } else {
                json!(v)
            };
            if map.insert(k.into(), value).is_some() {
                bail!("duplicate {k}")
            }
        }
        if self.args.ids().any(|id| id == "defer")
            && self.args.get_flag("defer")
            && map.insert("defer".into(), json!(true)).is_some()
        {
            bail!("duplicate defer")
        }
        let max = self
            .args
            .get_one::<usize>("max-output-chars")
            .copied()
            .unwrap_or(DEFAULT_MAX_OUTPUT_CHARS);
        if self.name == "search" {
            println!("{}", ops::read::run_local_search(scope, &a, max)?);
        } else {
            println!("{}", api::execute(scope, &self.name, &a, max)?.text);
        }
        Ok(())
    }
}
