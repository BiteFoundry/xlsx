# `@bitefoundry/xlsx`

**ISO/IEC 29500 (`.xlsx` / `.xlsm`) terminal spreadsheet workspace** — open a blank workbook on zero-arg launch or edit existing workbooks losslessly in a 5-region HiDPI pixel studio (with lossless `F6` `--text-ui` parity), live IronCalc recalculation, CLI, HTTP API, and MCP. One engine ([`bitefoundry-xlsx`](https://github.com/BiteFoundry/bitefoundry-ooxml)) behind four interfaces.

## Install

```sh
npm install -g @bitefoundry/xlsx
```

The npm package ships a prebuilt binary for Windows, macOS and Linux (x64 / arm64).

## Commands

| Command | What it does |
| :--- | :--- |
| `xlsx [--protocol auto\|kitty\|sixel\|iterm2\|halfblock] [--text-ui] [--ko]` | Launch a blank `Untitled` workbook in the interactive studio |
| `xlsx <file>` / `xlsx open [file]` | Open a workbook (or blank + Files drawer when omitted) |
| `xlsx new [file] [--no-open] [--json]` | Create a blank workbook without overwriting existing files |
| `xlsx info <file> [--json]` | Sheets, dimensions, formula counts, date1904 and signature status |
| `xlsx list-sheets <file> [--json]` | List worksheet names in tab order |
| `xlsx get <file> <address> [--values\|--formulas] [--json]` | Read one cell or a range |
| `xlsx set <file> <address> <value> [-o <output>] [--json]` | Edit one cell, recalculate, save atomically |
| `xlsx edit <file> <json\|-> [-o <output>] [--strip-signatures] [--force-unprotect] [--json]` | Apply a validated batch of set/clear operations |
| `xlsx mcp [--read-only] [--root <dir>]` | MCP server on stdio |
| `xlsx serve [--host 127.0.0.1] [--port 0] [--read-only] [--root <dir>]` | HTTP API + `/mcp` |

Addresses: `"/예산/A1:C11"`, `"예산!B2"`, or `"B11"` (first sheet).
Values: a number, `TRUE` / `FALSE`, or text.

```console
$ xlsx get budget.xlsx 예산!B11 --formulas
=SUM(B2:B10)

$ xlsx set budget.xlsx 예산!B2 1500 -o out.xlsx
예산!B2  1000 → 1500  (saved out.xlsx)
  예산!B11  4000 → 4500
  요약!B2  4400 → 4950
```

Every failure exits `1`. With `--json`, errors are printed to stdout as
`{"ok": false, "error": {"code": ..., "message": ...}}`.

## Studio TUI

Five-region HiDPI pixel studio (Title/Ribbon/Formula Bar, Left Rail & Files/Sheets/Find/Names Drawer, Virtualized Grid with 4-quadrant Freeze Panes, Sheet Tabs, Status Bar) with automatic SSH/tmux passthrough and lossless `F6` text-mode switching.

| Key | Action |
| :--- | :--- |
| Type directly / `F2` | Enter or edit the active cell (`Enter` down, `Tab` right, `Esc` unwinds one layer) |
| `=…` / `Tab` / `Arrows` / `F4` | 497-function autocomplete, mouse & keyboard Point mode (cross-sheet), reference cycling |
| `Ctrl+1` / `Ctrl+B` `I` `U` | 6-tab Format Inspector / Quick bold, italic, underline (+ Format Painter & popovers) |
| `Ctrl+C` / `X` / `V` / `Ctrl+Alt+V` | 2D HTML/TSV/OSC-52 clipboard, Cut/Move, Paste Special (`Values`/`Formulas`/`Formats`/`Transpose`) |
| `Ctrl+D` / `Ctrl+R` | Fill Down / Fill Right (+ AutoFill drag handle with series & post-fill option swap) |
| `Ctrl+Shift+L` / `Alt+↓` | Toggle AutoFilter / Column filter popover (+ multi-key Sort modal) |
| `Ctrl+F` / `F3` / `Ctrl+F3` | Find & Replace drawer / Next match / Name Manager |
| `Ctrl+Z` / `Ctrl+Y` | 200-step lossless undo / redo (including styles, structure, sheets, sort & filter) |
| `Ctrl+S` / `F12` / `F10` | Save / Save As / Reload from disk |
| `Ctrl+N` / `Ctrl+O` / `Ctrl+Q` | New blank workbook / Open / Quit (with unsaved-change prompt) |
| `Ctrl+G` / `Ctrl+PgDn` / `Ctrl+PgUp` | Go to cell, range, or defined name / Switch visible sheets |
| `F9` / ``Ctrl+` `` | Force recalculate all formulas / Toggle formula view (+ Trace Precedents/Dependents & Error Checking) |
| `F6` / `F8` | Toggle HiDPI pixel vs `--text-ui` / Toggle Korean 2-beolsik IME |
| `F1` / `Ctrl+Shift+P` | KeyTips leader (`File`/`Home`/`Formulas`/`Data`/`View`) / Command Palette |

Mouse: click/drag/Ctrl+click/Shift+click cells & headers, double-click borders to auto-fit, drag AutoFill handle, `+` & drag-reorder sheet tabs, click filter funnels & status stats to copy, right-click context menus.

## MCP

```json
{
  "mcpServers": {
    "xlsx": { "command": "xlsx", "args": ["mcp", "--root", "/path/to/workbooks"] }
  }
}
```

| Tool | Arguments |
| :--- | :--- |
| `xlsx_info` | `path` |
| `xlsx_list_sheets` | `path` |
| `xlsx_get` | `path`, `address`, `mode` (`"values"` \| `"formulas"`) |
| `xlsx_set` | `path`, `address`, `value`, `output_path` (optional) — hidden with `--read-only` |
| `xlsx_new` | `output_path` — hidden with `--read-only` |
| `xlsx_edit` | `path`, `edits`, `output_path`?, `strip_signatures`?, `force_unprotect`? — hidden with `--read-only` |

With `--root`, every `path` / `output_path` is resolved inside that directory; symlinks, reparse points, and paths that escape it are refused.

## HTTP API

`xlsx serve` binds to loopback and prints its address and bearer token on stderr. Send the token as
`Authorization: Bearer <token>`.

| Route | Input |
| :--- | :--- |
| `GET /api/info` | `?path=` |
| `GET /api/list-sheets` | `?path=` |
| `GET /api/get` | `?path=&address=&mode=values\|formulas` |
| `POST /api/new` | JSON `{ "output_path" }` — `403` with `--read-only`, `409` if exists |
| `POST /api/set` | JSON `{ "path", "address", "value", "output_path"? }` — `403` with `--read-only` |
| `POST /api/edit` | JSON `{ "path", "edits", "output_path"?, "strip_signatures"?, "force_unprotect"? }` — `403` with `--read-only` |
| `POST /mcp` | Streamable HTTP MCP, same tools as `xlsx mcp` |

## License

MIT
