# `@bitefoundry/xlsx`

**ISO/IEC 29500 (`.xlsx` / `.xlsm`) terminal spreadsheet studio & AI agent toolkit** — open a blank workbook on zero-arg launch or edit existing workbooks losslessly in an 8-tab HiDPI pixel studio (with lossless `F6` `--text-ui` parity), live IronCalc recalculation, charts & sparklines, conditional formatting & validation, review threads, vector PDF/PNG/CSV/Markdown export, SQLite FTS5 cross-workbook search, and 43 operations shared by the CLI, HTTP API, and a 7-tool MCP surface. One engine ([`bitefoundry-xlsx`](https://github.com/BiteFoundry/bitefoundry-ooxml)) behind four interfaces.

[![BiteFoundry/xlsx MCP server](https://glama.ai/mcp/servers/BiteFoundry/xlsx/badges/score.svg)](https://glama.ai/mcp/servers/BiteFoundry/xlsx)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://bitefoundry.dev/assets/demos/xlsx-dark.avif?v=20261221-4" type="image/avif">
  <source media="(prefers-color-scheme: light)" srcset="https://bitefoundry.dev/assets/demos/xlsx-light.avif?v=20261221-4" type="image/avif">
  <img alt="BiteFoundry xlsx v0.5.0 Terminal Spreadsheet Studio Demo" src="https://bitefoundry.dev/assets/demos/xlsx.gif?v=20261221-4">
</picture>

## Install

```sh
npm install -g @bitefoundry/xlsx
```

The npm package ships a prebuilt binary for Windows, macOS and Linux (x64 / arm64).

## Commands

| Command | What it does |
| :--- | :--- |
| `xlsx [--protocol auto\|kitty\|sixel\|iterm2\|halfblock] [--text-ui] [--ko] [--no-bridge]` | Launch a blank `Untitled` workbook in the interactive studio |
| `xlsx <file>` / `xlsx open [file]` | Open a workbook (or blank + Files drawer when omitted) |
| `xlsx new [file] [--no-open] [--json]` | Create a blank workbook without overwriting existing files |
| `xlsx info <file> [--json]` | Sheets, dimensions, formula counts, date1904 and signature status |
| `xlsx list-sheets <file> [--json]` | List worksheet names in tab order |
| `xlsx get <file> <address> [--values\|--formulas] [--max-output-chars N] [--json]` | Read one cell or a range (with budget pagination) |
| `xlsx set <file> <address> <value> [--formula] [--defer] [-o <output>] [--json]` | Edit one cell, recalculate, save atomically |
| `xlsx edit <file> <json\|-> [-o <output>] [--strip-signatures] [--force-unprotect] [--confirm] [--json]` | Apply a validated atomic batch of workbook edits |
| `xlsx <tool> ... [--json]` | Invoke any of the 43 read/write operations (charts, rules, review, export, search, etc.) |
| `xlsx mcp [--read-only] [--root <dir>] [--max-output-chars N]` | MCP server on stdio (7 tools; 3 read-only with `--read-only`) |
| `xlsx serve [--host 127.0.0.1] [--port 0] [--read-only] [--root <dir>] [--max-output-chars N]` | Loopback HTTP API (`/api/*`) + Streamable HTTP `/mcp` |

Addresses: `"/예산/A1:C11"`, `"예산!B2"`, or `"B11"` (first sheet).
Values: a number, `TRUE` / `FALSE`, or text. To store a formula, run
`xlsx set budget.xlsx C1 "=A1*2" --formula`. The leading `=` is optional with this flag.
Add `--defer` to postpone recalculation until the workbook is opened.

```console
$ xlsx get budget.xlsx 예산!B11 --formulas
=SUM(B2:B10)

$ xlsx set budget.xlsx 예산!B2 1500 -o out.xlsx
예산!B2  1000 → 1500  (saved out.xlsx)
  예산!B11  4000 → 4500
  요약!B2  4400 → 4950
```

`xlsx audit budget.xlsx` lists cell errors, numbers shown as `#` or rounded, wrapped text cut off by its
row, leftover placeholders (`{{…}}`, `<TODO>`, `lorem ipsum`), unnamed chart series, and characters no
font covers. It reads the saved values and never recalculates or saves.

On a machine without suitable fonts, install them or pass a directory of font files with
`--font-dir DIR` after the command, such as `xlsx mcp --font-dir ~/fonts`, or set
`BITEFOUNDRY_FONT_DIR`. Pages with characters that no font covers are still rendered, with one
`missing_glyphs` entry in `warnings`.

Every failure exits `1`. With `--json`, errors are printed to stdout as
`{"ok": false, "error": {"code": ..., "message": ...}}`.

## Studio TUI

Five-region, 8-tab HiDPI pixel studio (Title/Ribbon/Formula Bar, Left Rail & Files/Sheets/Find/Names/Review Drawers, Virtualized Grid with 4-quadrant Freeze Panes & Page Break Preview, Sheet Tabs, Status Bar) with automatic SSH/tmux passthrough and lossless `F6` text-mode switching.

| Key | Action |
| :--- | :--- |
| Type directly / `F2` | Enter or edit the active cell (`Enter` down, `Tab` right, `Esc` unwinds one layer) |
| `=…` / `Tab` / `Arrows` / `F4` | 497-function autocomplete, mouse & keyboard Point mode (cross-sheet), reference cycling |
| `Ctrl+1` / `Ctrl+B` `I` `U` | 6-tab Format Inspector / Quick bold, italic, underline (+ Format Painter & CF Rules Manager) |
| `Ctrl+C` / `X` / `V` / `Ctrl+Alt+V` | 2D HTML/TSV/OSC-52 clipboard, Cut/Move, Paste Special (`Values`/`Formulas`/`Formats`/`Transpose`) |
| `Ctrl+D` / `Ctrl+R` | Fill Down / Fill Right (+ AutoFill drag handle with series & post-fill option swap) |
| `Alt+F1` / `Ctrl+K` | Insert 2D Chart (6 families + 8-handle move/resize + sparklines) / Insert or edit Hyperlink |
| `Shift+F2` / `Ctrl+Shift+F2` | Insert or edit Cell Note / Start Threaded Comment (+ Review drawer) |
| `Ctrl+Shift+L` / `Alt+↓` | Toggle AutoFilter / Data Validation dropdown or Column filter popover (+ multi-key Sort modal) |
| `Ctrl+F` / `F3` / `Ctrl+F3` | Find & Replace drawer / Next match / Name Manager |
| `Ctrl+P` | Print Preview & Page Setup (vector PDF, single/multi-page PNG, OWASP-safe CSV/TSV, GFM Markdown) |
| `Ctrl+Z` / `Ctrl+Y` | 200-step lossless undo / redo (styles, structure, sheets, charts, rules, review, sort & filter) |
| `Ctrl+S` / `F12` / `F10` | Save (with `.xlsm` macro-loss guard) / Save As / Reload from disk |
| `Ctrl+N` / `Ctrl+O` / `Ctrl+Q` | New blank workbook / Quick Open (SQLite FTS5 + fuzzy search) / Quit |
| `Ctrl+G` / `Ctrl+PgDn` / `Ctrl+PgUp` | Go to cell, range, or defined name / Switch visible sheets |
| `F9` / ``Ctrl+` `` | Force recalculate all formulas / Toggle formula view (+ Trace Precedents/Dependents & Error Checking) |
| `F6` / `F8` | Toggle HiDPI pixel vs `--text-ui` / Toggle Korean 2-beolsik IME |
| `F1` / `Ctrl+Shift+P` | KeyTips leader (`File`/`Home`/`Insert`/`Page Layout`/`Formulas`/`Data`/`Review`/`View`) / Command Palette |

Mouse: click/drag/Ctrl+click/Shift+click cells & headers, double-click borders to auto-fit, drag AutoFill handle & chart 8-handles, `+` & drag-reorder sheet tabs, click hyperlinks, filter funnels & status stats, right-click context menus.

### Working with an agent on the same file

When another program saves the open workbook, an idle studio shows the new version within a moment, on the
same sheet and position. With unsaved edits the status line offers `Alt+R` to reload or `Alt+K` to keep
your edits. In the middle of an action, such as typing, dragging or a pending cut, nothing is reloaded until it
ends.

An agent of the same OS user can read the current selection with `xlsx_inspect` op `selection` and show
you a range with `xlsx_edit` op `goto`, which is refused while you have unsaved edits or are in the
middle of an action. This runs over an authenticated loopback port that cannot write files. Start the studio
with `--no-bridge` to turn it off; reloading still works.

## MCP

```json
{
  "mcpServers": {
    "xlsx": { "command": "xlsx", "args": ["mcp", "--root", "/path/to/workbooks"] }
  }
}
```

Seven tools, with every other operation one `xlsx_help` call away:

| Tool | What it does |
| :--- | :--- |
| `xlsx_help` | List all ops, or get the schema and a callable example of one (`{"op":"sheet","action":"rename"}`) |
| `xlsx_get` | Read a cell or range (`mode`: `"values"` \| `"formulas"`, `@Coord` resume pagination) |
| `xlsx_inspect` | `info`, `list_sheets`, `list_names`, `list_comments`, `list_charts`, `list_rules`, `find`, `inspect`, `trace`, `errors`, `audit`, `functions`, `page_preview`, `selection`, `search` |
| `xlsx_new` | Create a blank workbook |
| `xlsx_edit` | One atomic batch of `set`, `clear`, `format`, `copy`, `fill`, `rows`, `columns`, `merge`, `freeze`, `sheet`, `name`, `sort`, `filter`, `replace`, `conditional_format`, `validation`, `comment`, `hyperlink`, `chart`, `sparkline`, `protection`, `page_setup`; or `import_csv`, `recalc`, `goto` or `index` on its own |
| `xlsx_export` | `pdf`, `png`, `csv`, `tsv` or `md` to a new file |
| `xlsx_print` | Print (`confirm: true`) |

```json
{
  "path": "budget.xlsx",
  "ops": [
    { "op": "set", "params": { "address": "B2", "value": 1500 } },
    { "op": "set", "params": { "address": "C1", "value": "A1*2", "formula": true } },
    { "op": "rows", "action": "insert", "params": { "address": "A3" } }
  ]
}
```

String values are stored as text unless `formula` is `true`. If an op fails, nothing is saved and the
error's `op_index` (counted from 0) names it. Saving `.xlsm` as `.xlsx` requires `allow_macro_loss: true`.

`page_preview` returns page metadata. Add `"inline_image": true` for PNG images of `page` or `pages`, or
`"grid": "auto"` (or a column count) for one contact sheet; `dpi` defaults to 150 and nothing is written
to disk. `xlsx_export` with `"format": "png"` and `grid` saves the contact sheet as one new file.

With `--read-only`, only `xlsx_help`, `xlsx_get` and `xlsx_inspect` are listed and callable. With `--root`, every `path` / `output_path` / `source_path` / `dir` is resolved inside that directory; symlinks, reparse points, and escaping paths are refused. Destructive merges, non-empty sheet deletions, and `xlsx_print` require explicit `confirm: true`.

## HTTP API

`xlsx serve` binds to loopback and prints its address and bearer token on stderr. Send the token as
`Authorization: Bearer <token>`.

| Surface | Routes |
| :--- | :--- |
| `GET /api/*` (10 read routes) | `info`, `list-sheets`, `get`, `inspect`, `list-names`, `list-comments`, `list-charts`, `list-rules`, `errors`, `search` |
| `POST /api/*` (4 JSON read routes) | `find`, `trace`, `functions`, `page-preview` |
| `POST /api/*` (29 write routes, `403` with `--read-only`) | `new`, `set`, `edit`, `clear`, `format`, `copy`, `fill`, `rows`, `columns`, `merge`, `freeze`, `sheet`, `name`, `sort`, `filter`, `replace`, `conditional-format`, `validation`, `comment`, `hyperlink`, `chart`, `sparkline`, `page-setup`, `protection`, `recalc`, `import-csv`, `export`, `print`, `index` |
| `POST /mcp` | Streamable HTTP MCP, same 7 tools & `--read-only` / `--root` enforcement as `xlsx mcp` |

`POST /api/set` takes `{"path":"budget.xlsx","address":"C1","value":"=A1*2","formula":true}`; `formula` works with string values only.
Unlike MCP, `/api/set` without `formula` reads a string as typed: `"42"` becomes a number.

## Security, Privacy & Local Storage

- Opening, calculating and indexing workbooks run locally without telemetry. `xlsx serve` listens
  on `127.0.0.1` by default. Choose the listening address with `--host`. Opening an external
  hyperlink hands it to your system's default application, which may contact the destination.
- The index stores workbook paths, recent files and searchable cell content. On Windows it lives
  at `%LOCALAPPDATA%\xlsx-cli\index.db`. Set `XLSX_DATA_DIR` to choose a different directory.
  To clear it, close all xlsx processes and delete `index.db` and any matching sidecars or
  `index.db.corrupt-*` backups. Run `xlsx index <dir>` to rebuild it.
- For `mcp` and `serve`, use `--root <dir>` to restrict file access and `--read-only` to reject writes.
- Edits that would invalidate digital signatures or violate sheet protection are refused by default.
  Use `xlsx edit --strip-signatures` or `--force-unprotect` only when you intend to remove those safeguards.
- To prevent formula injection, `set` stores strings beginning with `=` as text by default.
  Use `--formula` or `formula: true` only for trusted formulas.

## License

MIT
