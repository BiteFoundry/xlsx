//! Workbook discovery and indexing. The database is a cache, never a grant of access.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use bitefoundry_runtime::{strip_verbatim_prefix, FileStamp};
use bitefoundry_sqlite::{
    build_contextual_snippet, build_fts5_query, ensure_fts5_table, escape_like,
    is_corruption_error, quarantine_corrupt_db, run_migrations, should_use_like_fallback,
    FtsTokenizer, SqlitePool,
};
use bitefoundry_xlsx::{CellCoord, SheetGridData};
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::Serialize;

use crate::ops::{self, PathScope};

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct IndexStats {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchKind {
    FileName,
    SheetName,
    Display,
    Formula,
    Comment,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    #[serde(serialize_with = "serialize_clean_path")]
    pub path: PathBuf,
    pub file_name: String,
    pub sheet: String,
    pub address: String,
    pub coord: CellCoord,
    pub snippet: String,
    pub match_kind: SearchMatchKind,
}

fn serialize_clean_path<S: serde::Serializer>(path: &Path, ser: S) -> Result<S::Ok, S::Error> {
    ser.serialize_str(&strip_verbatim_prefix(&path.to_string_lossy()))
}

#[derive(Debug, Default, Serialize)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    pub total: usize,
    pub next_offset: Option<usize>,
}

pub fn default_db_path() -> PathBuf {
    std::env::var_os("XLSX_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::data_local_dir()
                .unwrap_or_else(|| ".".into())
                .join("xlsx-cli")
        })
        .join("index.db")
}

const FIELDS: [&str; 5] = ["file_name", "sheet_name", "display", "formula", "comment"];

fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE index_roots(root_path TEXT PRIMARY KEY, last_scan_ms INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, norm_path TEXT NOT NULL,
           file_name TEXT NOT NULL, modified_ms INTEGER NOT NULL, len INTEGER NOT NULL,
           last_opened_ms INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX recent ON files(last_opened_ms DESC, path);
         CREATE TABLE cells(id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
           sheet_id INTEGER NOT NULL, sheet_order INTEGER NOT NULL, sheet_name TEXT NOT NULL,
           row INTEGER NOT NULL, col INTEGER NOT NULL, display TEXT NOT NULL, formula TEXT NOT NULL,
           comment TEXT NOT NULL, UNIQUE(file_id, sheet_id, row, col));"
    )?;
    ensure_fts5_table(tx, "cells_fts", &FIELDS, None, None)?;
    // Cells are replaced, never updated in place. Cascading deletes fire this trigger too.
    tx.execute_batch(
        "CREATE TRIGGER index_cell AFTER INSERT ON cells BEGIN
           INSERT INTO cells_fts(rowid,file_name,sheet_name,display,formula,comment)
           SELECT new.id,file_name,new.sheet_name,new.display,new.formula,new.comment
           FROM files WHERE id=new.file_id;
         END;
         CREATE TRIGGER remove_cell AFTER DELETE ON cells BEGIN
           DELETE FROM cells_fts WHERE rowid=old.id;
         END;",
    )?;
    Ok(())
}

enum Database {
    Writable(SqlitePool),
    ReadOnly(PathBuf),
}

impl Database {
    fn writer(&self) -> Result<&SqlitePool> {
        match self {
            Self::Writable(pool) => Ok(pool),
            Self::ReadOnly(_) => anyhow::bail!("index is read-only"),
        }
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let Self::ReadOnly(path) = self else {
            return f(&*self.writer()?.read_conn()?);
        };
        // Re-check on each use: a writer can start after open_readonly. A normal WAL
        // reader can create sidecars, while immutable readers ignore committed WAL rows.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            if Path::new(&sidecar).try_exists()? {
                return f(&*SqlitePool::open_readonly(path)?.read_conn()?);
            }
        }
        let mut uri = String::from("file:");
        for byte in path.as_os_str().as_encoded_bytes() {
            use std::fmt::Write;
            write!(uri, "%{byte:02X}")?;
        }
        uri.push_str("?immutable=1");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        f(&Connection::open_with_flags(uri, flags)?)
    }
}

pub struct XlsxIndex {
    db: Database,
    tokenizer: FtsTokenizer,
}

impl XlsxIndex {
    fn init(db: Database) -> Result<Self> {
        if let Database::Writable(pool) = &db {
            run_migrations(&mut pool.write_conn(), &[(1, migrate)])?;
        }
        let trigram: bool = db.read(|conn| Ok(conn.query_row(
            "SELECT instr(lower(sql),'trigram')>0 FROM sqlite_master WHERE type='table' AND name='cells_fts'",
            [], |row| row.get(0))?))?;
        let tokenizer = if trigram {
            FtsTokenizer::Trigram
        } else {
            FtsTokenizer::Unicode61
        };
        Ok(Self { db, tokenizer })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let open = || Self::init(Database::Writable(SqlitePool::open(path)?));
        match open() {
            Err(e) if is_corruption_error(&e) => {
                quarantine_corrupt_db(path)?;
                open()
            }
            result => result,
        }
    }

    pub fn open_default() -> Result<Self> {
        Self::open(&default_db_path())
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Database::Writable(SqlitePool::open_in_memory()?))
    }

    pub fn open_readonly(path: &Path) -> Result<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        Self::init(Database::ReadOnly(std::path::absolute(path)?)).map(Some)
    }
}

fn native(path: &Path) -> Result<&str> {
    path.to_str().context("index requires UTF-8 paths")
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

type Stamp = (i64, i64);

fn stamp(path: &Path) -> Option<Stamp> {
    let stamp = FileStamp::capture(path)?;
    Some((millis(stamp.modified?), stamp.len as i64))
}

fn workbook(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsx") || ext.eq_ignore_ascii_case("xlsm"))
        && path
            .file_name()
            .is_some_and(|name| !name.as_encoded_bytes().starts_with(b"~$"))
}

fn authorized(scope: &PathScope, raw: &str, dir: Option<&Path>) -> Option<PathBuf> {
    let path = scope.resolve(raw).ok()?;
    if path != Path::new(raw)
        || dir.is_some_and(|d| !path.starts_with(d))
        || !path.is_file()
        || fs::canonicalize(&path).ok()? != path
    {
        return None;
    }
    Some(path)
}

#[derive(Default)]
struct Content {
    display: String,
    formula: String,
    comment: String,
}

struct Sheet {
    id: u32,
    order: usize,
    name: String,
    cells: BTreeMap<CellCoord, Content>,
}

fn extract(path: &Path) -> Result<Vec<Sheet>> {
    let wb = ops::open(path)?;
    let mut sheets = Vec::new();
    for tab in wb.view_meta().sheets {
        let id = tab.sheet_id;
        let mut cells = BTreeMap::new();
        for cell in wb.read_sheet(&tab.name)?.cells.into_values() {
            let formula = cell.formula.unwrap_or_default();
            if !cell.display.is_empty() || !formula.is_empty() {
                cells.insert(
                    cell.coord,
                    Content {
                        display: cell.display,
                        formula,
                        ..Default::default()
                    },
                );
            }
        }
        for note in wb.comments(id)? {
            cells.entry(note.coord).or_default().comment = note.text;
        }
        for reply in wb.threaded_comments(id)? {
            let text = &mut cells.entry(reply.coord).or_default().comment;
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&reply.text);
        }
        sheets.push(Sheet {
            id,
            order: tab.workbook_tab_index,
            name: tab.name,
            cells,
        });
    }
    Ok(sheets)
}

fn file_fields(path: &Path) -> Result<(&str, String, &str)> {
    let name = native(Path::new(path.file_name().context("missing file name")?))?;
    let raw = native(path)?;
    let norm = strip_verbatim_prefix(raw).replace('\\', "/");
    Ok((
        raw,
        if cfg!(windows) {
            norm.to_lowercase()
        } else {
            norm
        },
        name,
    ))
}

fn indexed(conn: &Connection, path: &str) -> Result<Option<Stamp>> {
    Ok(conn
        .query_row(
            "SELECT modified_ms,len FROM files WHERE path=? AND len>=0",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

impl XlsxIndex {
    fn refresh(&self, path: &Path, force: bool, stats: &mut IndexStats) -> Result<()> {
        let pool = self.db.writer()?;
        let (raw, norm, name) = file_fields(path)?;
        let current = stamp(path).context("missing workbook stamp")?;
        let prior = indexed(&*pool.read_conn()?, raw)?;
        if !force && prior == Some(current) {
            stats.unchanged += 1;
            return Ok(());
        }
        let sheets = extract(path)?;
        let mut conn = pool.write_conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            indexed(&tx, raw)? == prior && stamp(path) == Some(current),
            "workbook changed while indexing"
        );
        let id: i64 = tx.query_row(
            "INSERT INTO files(path,norm_path,file_name,modified_ms,len) VALUES(?,?,?,?,?)
             ON CONFLICT(path) DO UPDATE SET modified_ms=excluded.modified_ms,len=excluded.len RETURNING id",
            params![raw,norm,name,current.0,current.1], |r| r.get(0))?;
        tx.execute("DELETE FROM cells WHERE file_id=?", [id])?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO cells(file_id,sheet_id,sheet_order,sheet_name,row,col,display,formula,comment)
                 VALUES(?,?,?,?,?,?,?,?,?)")?;
            for sheet in sheets {
                for (coord, value) in sheet.cells {
                    insert.execute(params![
                        id,
                        sheet.id,
                        sheet.order as i64,
                        sheet.name,
                        coord.row,
                        coord.col,
                        value.display,
                        value.formula,
                        value.comment
                    ])?;
                }
            }
        }
        tx.commit()?;
        if prior.is_some() {
            stats.updated += 1;
        } else {
            stats.added += 1;
        }
        Ok(())
    }

    /// Save hook. A successful save can preserve both the timestamp and length.
    pub fn reindex_file(&self, scope: &PathScope, path: &Path) -> Result<bool> {
        self.db.writer()?;
        let path = scope.write_target(path)?.canonical;
        if !workbook(&path) {
            return Ok(false);
        }
        self.refresh(&path, true, &mut IndexStats::default())?;
        Ok(true)
    }

    /// Save hook for CLI and API writes: refresh only a workbook already indexed, or one
    /// inside an indexed folder. A file that was only opened (len = -1) stays unindexed.
    pub fn reindex_if_tracked(&self, scope: &PathScope, path: &Path) -> Result<bool> {
        let canonical = scope.write_target(path)?.canonical;
        let tracked = self.db.read(|conn| {
            if indexed(conn, native(&canonical)?)?.is_some() {
                return Ok(true);
            }
            let mut stmt = conn.prepare("SELECT root_path FROM index_roots")?;
            let mut roots = stmt.query([])?;
            while let Some(root) = roots.next()? {
                if canonical.starts_with(root.get::<_, String>(0)?) {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        Ok(tracked && self.reindex_file(scope, path)?)
    }

    pub fn index_dir(
        &self,
        scope: &PathScope,
        dir: &Path,
        cancel: Option<&AtomicBool>,
    ) -> Result<IndexStats> {
        let pool = self.db.writer()?;
        let root = scope.resolve_dir(native(dir)?)?;
        let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
        let mut stats = IndexStats::default();
        let mut complete = true;
        let mut walk = ignore::WalkBuilder::new(&root);
        walk.follow_links(false);
        #[cfg(windows)]
        walk.filter_entry(|entry| {
            use std::os::windows::fs::MetadataExt;
            // WalkDir caches Windows metadata. Prune junctions before descending.
            entry
                .metadata()
                .is_ok_and(|m| m.file_attributes() & 0x0400 == 0)
        });
        for item in walk.build() {
            if cancelled() {
                return Ok(stats);
            }
            let Ok(entry) = item else {
                stats.errors += 1;
                complete = false;
                continue;
            };
            if entry.error().is_some() {
                stats.errors += 1;
                complete = false;
            }
            if !entry.file_type().is_some_and(|t| t.is_file()) || !workbook(entry.path()) {
                continue;
            }
            let Ok(path) = scope.write_target(entry.path()) else {
                stats.errors += 1;
                complete = false;
                continue;
            };
            let path = path.canonical;
            if !path.starts_with(&root)
                || path != entry.path()
                || self.refresh(&path, false, &mut stats).is_err()
            {
                stats.errors += 1;
            }
        }
        if !complete || cancelled() {
            return Ok(stats);
        }
        let mut missing = Vec::new();
        for path in self.paths_under(&root)? {
            if cancelled() {
                return Ok(stats);
            }
            if scope.resolve(&path).is_ok_and(|p| p == Path::new(&path)) && missing_file(&path) {
                missing.push(path);
            }
        }
        let mut conn = pool.write_conn();
        let tx = conn.transaction()?;
        for path in missing {
            if cancelled() {
                stats.removed = 0;
                return Ok(stats);
            }
            if missing_file(&path) {
                stats.removed += tx.execute("DELETE FROM files WHERE path=?", [path])?;
            }
        }
        tx.execute(
            "INSERT INTO index_roots VALUES(?,?) ON CONFLICT(root_path)
            DO UPDATE SET last_scan_ms=excluded.last_scan_ms",
            params![native(&root)?, millis(SystemTime::now())],
        )?;
        if cancelled() {
            stats.removed = 0;
        } else {
            tx.commit()?;
        }
        Ok(stats)
    }

    fn paths_under(&self, root: &Path) -> Result<Vec<String>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT path FROM files WHERE len>=0")?;
            let mut paths = Vec::new();
            for path in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let path = path?;
                if Path::new(&path).starts_with(root) {
                    paths.push(path);
                }
            }
            Ok(paths)
        })
    }

    /// Record history without claiming an unindexed file's current stamp (len = -1).
    pub fn record_opened(&self, path: &Path) -> Result<()> {
        let pool = self.db.writer()?;
        let path = PathScope::default().write_target(path)?.canonical;
        ensure!(
            path.is_file() && workbook(&path),
            "expected an existing workbook"
        );
        let (raw, norm, name) = file_fields(&path)?;
        pool.write_conn().execute(
            "INSERT INTO files(path,norm_path,file_name,modified_ms,len,last_opened_ms)
             VALUES(?,?,?,0,-1,max(?,1+(SELECT coalesce(max(last_opened_ms),0) FROM files)))
             ON CONFLICT(path) DO UPDATE SET last_opened_ms=excluded.last_opened_ms",
            params![raw, norm, name, millis(SystemTime::now())],
        )?;
        Ok(())
    }

    pub fn recent_files(&self, scope: &PathScope, limit: usize) -> Result<Vec<PathBuf>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT path FROM files WHERE last_opened_ms>0 ORDER BY last_opened_ms DESC,path",
            )?;
            let mut rows = stmt.query([])?;
            let mut files = Vec::new();
            while files.len() < limit {
                let Some(row) = rows.next()? else { break };
                if let Some(path) = authorized(scope, &row.get::<_, String>(0)?, None) {
                    files.push(path);
                }
            }
            Ok(files)
        })
    }

    pub fn clear_recent(&self) -> Result<usize> {
        let mut conn = self.db.writer()?.write_conn();
        let tx = conn.transaction()?;
        let count = tx.execute(
            "UPDATE files SET last_opened_ms=0 WHERE last_opened_ms>0",
            [],
        )?;
        tx.execute("DELETE FROM files WHERE len<0", [])?;
        tx.commit()?;
        Ok(count)
    }

    /// Drop cells and scan state while retaining independent recent history.
    pub fn clear_root_index(&self, dir: &Path) -> Result<usize> {
        let pool = self.db.writer()?;
        let root = PathScope::default().resolve_dir(native(dir)?)?;
        let paths = self.paths_under(&root)?;
        let mut conn = pool.write_conn();
        let tx = conn.transaction()?;
        for path in &paths {
            tx.execute(
                "DELETE FROM cells WHERE file_id=(SELECT id FROM files WHERE path=?)",
                [path],
            )?;
            tx.execute("UPDATE files SET modified_ms=0,len=-1 WHERE path=?", [path])?;
        }
        tx.execute("DELETE FROM files WHERE last_opened_ms=0 AND len<0", [])?;
        tx.execute(
            "DELETE FROM index_roots WHERE root_path=?",
            [native(&root)?],
        )?;
        tx.commit()?;
        Ok(paths.len())
    }
}

fn missing_file(raw: &str) -> bool {
    fs::symlink_metadata(raw).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && bitefoundry_runtime::canonicalize_existing_ancestor(Path::new(raw)) == Path::new(raw)
}

pub fn fuzzy_filter_paths(query: &str, candidates: &[PathBuf]) -> Vec<PathBuf> {
    if query.trim().is_empty() {
        return candidates.to_vec();
    }
    let paths: Vec<_> = candidates.iter().map(|p| p.to_string_lossy()).collect();
    frizbee::Matcher::new(query.trim(), &frizbee::Config::default())
        .match_list(&paths)
        .into_iter()
        .map(|m| candidates[m.index as usize].clone())
        .collect()
}

// Keep only the last public sheet during a search. Never reuse a formula across searches.
#[derive(Default)]
struct FormulaCheck(Option<(PathBuf, SheetGridData)>);

impl FormulaCheck {
    fn visible(&mut self, path: &Path, sheet: &str, coord: CellCoord, formula: &str) -> bool {
        if !self
            .0
            .as_ref()
            .is_some_and(|(p, g)| p == path && g.name == sheet)
        {
            let Some(grid) = ops::open(path)
                .ok()
                .and_then(|wb| wb.read_sheet(sheet).ok())
            else {
                return false;
            };
            self.0 = Some((path.to_owned(), grid));
        }
        self.0
            .as_ref()
            .and_then(|(_, grid)| grid.cells.get(&(coord.row, coord.col)))
            .is_some_and(|c| !c.formula_hidden && c.formula.as_deref() == Some(formula))
    }
}

impl XlsxIndex {
    pub fn search(
        &self,
        scope: &PathScope,
        query: &str,
        dir: Option<&Path>,
        offset: usize,
        limit: usize,
    ) -> Result<SearchPage> {
        use SearchMatchKind::*;
        let mut page = SearchPage::default();
        let raw = query.replace('\0', "");
        let query = raw.trim();
        if query.is_empty() {
            return Ok(page);
        }
        let dir = dir
            .map(|p| -> Result<_> { Ok(scope.resolve_dir(native(p)?)?) })
            .transpose()?;
        let like = should_use_like_fallback(query, self.tokenizer)
            || self.tokenizer == FtsTokenizer::Unicode61;
        let tokens: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut args = Vec::new();
        let (predicate, rank) = if like {
            // Bind literal substrings per term, including punctuation. Bound the SQL
            // expression depth; verification below covers every term across all fields.
            let mut clauses = Vec::new();
            let mut ranks = Vec::new();
            for term in query.split_whitespace().take(32) {
                args.push(format!("%{}%", escape_like(term)));
                let fields =
                    FIELDS.map(|col| format!("cells_fts.{col} LIKE ?{} ESCAPE '\\'", args.len()));
                clauses.push(format!("({})", fields.join(" OR ")));
                // Prefer a match in cell content over repeated sheet/file metadata.
                let [_, sheet, display, formula, comment] = fields;
                ranks.push(format!("CASE WHEN {display} OR {comment} OR {formula} THEN 0 WHEN {sheet} THEN 1 ELSE 2 END"));
            }
            (clauses.join(" AND "), format!("{},", ranks.join("+")))
        } else {
            args.push(build_fts5_query(query).context("empty search")?);
            (
                "cells_fts MATCH ?".to_owned(),
                "bm25(cells_fts),".to_owned(),
            )
        };
        let sql = format!(
            "SELECT f.path,f.modified_ms,f.len,c.row,c.col,f.file_name,c.sheet_name,c.display,c.formula,c.comment
             FROM cells_fts JOIN cells c ON c.id=cells_fts.rowid JOIN files f ON f.id=c.file_id
             WHERE {predicate} ORDER BY {rank} f.last_opened_ms DESC,f.path,c.sheet_order,c.row,c.col"
        );
        self.db.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(args))?;
            let mut check = FormulaCheck::default();
            'rows: while let Some(row) = rows.next()? {
                let Some(path) = authorized(scope, &row.get::<_, String>(0)?, dir.as_deref())
                else {
                    continue;
                };
                if stamp(&path) != Some((row.get(1)?, row.get(2)?)) {
                    continue;
                }
                let Some(coord) = CellCoord::new(row.get(3)?, row.get(4)?) else {
                    continue;
                };
                let file_name: String = row.get(5)?;
                let sheet: String = row.get(6)?;
                let display: String = row.get(7)?;
                let formula: String = row.get(8)?;
                let comment: String = row.get(9)?;
                let fields = [
                    (Display, &display),
                    (Comment, &comment),
                    (SheetName, &sheet),
                    (FileName, &file_name),
                    (Formula, &formula),
                ];
                let mut matched = None;
                let folded = fields.map(|(_, s)| s.to_lowercase());
                for term in &tokens {
                    let Some(i) = folded.iter().position(|s| s.contains(term)) else {
                        continue 'rows;
                    };
                    let (kind, text) = fields[i];
                    if kind == Formula && !check.visible(&path, &sheet, coord, &formula) {
                        continue 'rows;
                    }
                    matched.get_or_insert((kind, text));
                }
                let Some((match_kind, text)) = matched else {
                    continue;
                };
                if page.total >= offset && page.hits.len() < limit {
                    let snippet = build_contextual_snippet(text, query, 160);
                    page.hits.push(SearchHit {
                        path,
                        file_name,
                        sheet,
                        address: coord.to_a1(),
                        coord,
                        snippet,
                        match_kind,
                    });
                }
                page.total += 1;
            }
            let next = offset.saturating_add(page.hits.len());
            page.next_offset = (limit > 0 && next < page.total).then_some(next);
            Ok(page)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitefoundry_xlsx::{
        CellRange, CommentEdit, EditValue, LegacyComment, PatchField, PersonEntry, ProtectionEdit,
        SheetProtection, StylePatch, XlsxEdit, XlsxWorkbook,
    };
    use tempfile::tempdir;

    const A1: CellCoord = CellCoord { row: 1, col: 1 };

    fn book(edits: &[XlsxEdit]) -> Result<Vec<u8>> {
        Ok(XlsxWorkbook::create_blank()?
            .apply_edits_bytes(edits, Default::default())?
            .0)
    }

    fn write_book(path: &Path, values: &[&str]) -> Result<()> {
        let edits: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(i, value)| XlsxEdit::Set {
                sheet_id: 1,
                coord: CellCoord {
                    row: i as u32 + 1,
                    col: 1,
                },
                value: EditValue::Text((*value).into()),
            })
            .collect();
        fs::write(path, book(&edits)?)?;
        Ok(())
    }

    fn search(index: &XlsxIndex, query: &str) -> Result<SearchPage> {
        index.search(&PathScope::default(), query, None, 0, 20)
    }

    fn counts(index: &XlsxIndex) -> Result<(i64, i64)> {
        index.db.read(|c| {
            Ok(c.query_row(
                "SELECT (SELECT count(*) FROM cells),(SELECT count(*) FROM cells_fts)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
    }

    #[test]
    fn save_hook_reindexes_only_tracked_workbooks() -> Result<()> {
        let tmp = tempdir()?;
        let scope = PathScope::default();
        let root = tmp.path().join("root");
        fs::create_dir(&root)?;
        let (tracked, fresh) = (root.join("tracked.xlsx"), root.join("fresh.xlsx"));
        let opened = tmp.path().join("opened.xlsx");
        write_book(&tracked, &["first"])?;
        write_book(&opened, &["zebra"])?;
        let idx = XlsxIndex::open(&tmp.path().join("index.db"))?;
        idx.record_opened(&opened)?;
        assert!(!idx.reindex_if_tracked(&scope, &opened)?);
        assert_eq!(search(&idx, "zebra")?.total, 0);
        idx.index_dir(&scope, &root, None)?;
        write_book(&tracked, &["second"])?;
        write_book(&fresh, &["walrus"])?;
        assert!(idx.reindex_if_tracked(&scope, &tracked)?);
        assert!(idx.reindex_if_tracked(&scope, &fresh)?);
        assert_eq!(search(&idx, "second")?.total, 1);
        assert_eq!(search(&idx, "walrus")?.total, 1);
        Ok(())
    }

    #[test]
    fn literal_terms_and_actual_tokenizer_on_reopen() -> Result<()> {
        let tmp = tempdir()?;
        let scope = PathScope::default();
        let path = tmp.path().join("year.xlsx");
        write_book(&path, &["예산표 Q1 25%", "item_code", "itemXcode", "plain"])?;
        let db = tmp.path().join("index.db");
        let idx = XlsxIndex::open(&db)?;
        assert_eq!(idx.tokenizer, FtsTokenizer::Trigram);
        for tokenizer in [FtsTokenizer::Trigram, FtsTokenizer::Unicode61] {
            if tokenizer == FtsTokenizer::Unicode61 {
                idx.db.writer()?.write_conn().execute_batch(
                    "DELETE FROM cells; DROP TABLE cells_fts;
                     CREATE VIRTUAL TABLE cells_fts USING fts5(file_name,sheet_name,display,formula,comment,tokenize='unicode61');")?;
            }
            idx.reindex_file(&scope, &path)?;
            let reader = XlsxIndex::open_readonly(&db)?.unwrap();
            assert_eq!(reader.tokenizer, tokenizer);
            for term in [
                "예",
                "예산",
                "예산표",
                "Q1",
                "%",
                "_",
                "item_code",
                "year 예",
                "25%",
            ] {
                assert_eq!(search(&reader, term)?.total, 1, "{term} {tokenizer:?}");
            }
            for term in ["", " \0 ", "\" OR *", "unmatched"] {
                assert_eq!(search(&reader, term)?.total, 0);
            }
            assert_eq!(
                search(&reader, "year")?.hits[0].match_kind,
                SearchMatchKind::FileName
            );
            assert_eq!(
                search(&reader, "Sheet1")?.hits[0].match_kind,
                SearchMatchKind::SheetName
            );
        }
        Ok(())
    }

    #[test]
    fn scope_dir_stamp_and_existence_precede_pagination() -> Result<()> {
        let tmp = tempdir()?;
        let root = tmp.path().join("allowed");
        let outside = tmp.path().join("allowed-sibling");
        fs::create_dir(&root)?;
        fs::create_dir(&outside)?;
        let scope = PathScope::new(Some(&root))?;
        let all = PathScope::default();
        let idx = XlsxIndex::open_in_memory()?;
        let forbidden = outside.join("no.xlsx");
        let live = root.join("ok.xlsx");
        let stale = root.join("stale.xlsx");
        let deleted = root.join("gone.xlsx");
        for p in [&forbidden, &live, &stale, &deleted] {
            write_book(p, &["match", "match", "match"])?;
        }
        assert_eq!(idx.index_dir(&all, tmp.path(), None)?.added, 4);
        idx.record_opened(&forbidden)?;
        assert!(search(&idx, "match")?.hits[..3]
            .iter()
            .all(|hit| hit.file_name == "no.xlsx"));
        fs::remove_file(deleted)?;
        fs::write(stale, b"new content")?;
        for (s, dir) in [(&scope, None), (&all, Some(root.as_path()))] {
            let page = idx.search(s, "match", dir, 1, 1)?;
            assert_eq!(
                (page.total, page.hits.len(), page.next_offset),
                (3, 1, Some(2))
            );
            assert_eq!(page.hits[0].address, "A2");
            assert_eq!(page.hits[0].path, fs::canonicalize(&live)?);
            let tail = idx.search(s, "match", dir, 2, usize::MAX)?;
            assert_eq!((tail.hits.len(), tail.next_offset), (1, None));
            assert_eq!(idx.search(s, "match", dir, usize::MAX, 1)?.total, 3);
        }
        assert!(idx.index_dir(&scope, &outside, None).is_err());
        assert!(!idx
            .search(&scope, "match", Some(&outside), 0, 1)
            .unwrap_err()
            .to_string()
            .contains("sibling"));
        assert!(idx.reindex_file(&scope, &forbidden).is_err());
        Ok(())
    }

    #[test]
    fn same_stamp_protection_masks_new_and_stale_formula_hits() -> Result<()> {
        let tmp = tempdir()?;
        let path = tmp.path().join("calc.xlsx");
        let edits = [
            XlsxEdit::Set {
                sheet_id: 1,
                coord: A1,
                value: EditValue::Formula("SUM(123,456)".into()),
            },
            XlsxEdit::Format {
                sheet_id: 1,
                range: CellRange::new(A1, A1),
                patch: StylePatch {
                    hidden: PatchField::Set(true),
                    ..Default::default()
                },
            },
        ];
        let mut public = book(&edits)?;
        let protect = XlsxEdit::Protection(ProtectionEdit::SetSheet {
            sheet_id: 1,
            protection: SheetProtection {
                protected: true,
                ..Default::default()
            },
        });
        let mut protected = XlsxWorkbook::from_bytes(public.clone(), Default::default())?
            .apply_edits_bytes(&[protect], Default::default())?
            .0;
        // Equalize the opaque files' lengths without accessing any workbook parts.
        let len = public.len().max(protected.len());
        public.resize(len, 0);
        protected.resize(len, 0);
        fs::write(&path, public)?;
        let before = fs::metadata(&path)?.modified()?;
        let scope = PathScope::default();
        let idx = XlsxIndex::open_in_memory()?;
        idx.reindex_file(&scope, &path)?;
        let page = search(&idx, "SUM")?;
        assert_eq!(page.total, 1);
        assert_eq!(page.hits[0].match_kind, SearchMatchKind::Formula);
        assert!(page.hits[0].snippet.contains("SUM"));
        fs::write(&path, protected)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(before)?;
        assert!(ops::open(&path)?.get_cell("Sheet1", A1)?.formula_hidden);
        assert_eq!(idx.index_dir(&scope, tmp.path(), None)?.unchanged, 1);
        for term in ["SUM", "calc SUM", "su"] {
            assert_eq!(search(&idx, term)?.total, 0);
        }
        idx.reindex_file(&scope, &path)?;
        assert_eq!(
            idx.db.writer()?.write_conn().query_row(
                "SELECT count(*) FROM cells_fts WHERE formula<>''",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    }

    #[test]
    fn comments_on_empty_cells_are_searchable() -> Result<()> {
        let tmp = tempdir()?;
        let path = tmp.path().join("review.xlsx");
        fs::write(
            &path,
            book(&[
                XlsxEdit::Comment(CommentEdit::SetNote {
                    sheet_id: 1,
                    note: LegacyComment {
                        coord: A1,
                        author: "Lee".into(),
                        text: "Memo".into(),
                        visible: true,
                    },
                }),
                XlsxEdit::Comment(CommentEdit::StartThread {
                    sheet_id: 1,
                    coord: CellCoord { row: 3, col: 2 },
                    text: "Discussion".into(),
                    person: PersonEntry {
                        id: String::new(),
                        display_name: "Kim".into(),
                        user_id: Some("kim".into()),
                        provider_id: Some("org".into()),
                    },
                    date_time: "2026-12-14T00:00:00Z".into(),
                }),
            ])?,
        )?;
        let idx = XlsxIndex::open_in_memory()?;
        idx.reindex_file(&PathScope::default(), &path)?;
        for (query, address) in [("Memo", "A1"), ("Discussion", "B3")] {
            let page = search(&idx, query)?;
            assert_eq!(page.total, 1);
            assert_eq!(page.hits[0].match_kind, SearchMatchKind::Comment);
            assert_eq!(page.hits[0].address, address);
        }
        Ok(())
    }

    #[test]
    fn interrupted_scan_and_failed_replacement_keep_old_rows() -> Result<()> {
        let tmp = tempdir()?;
        let dir = tmp.path();
        let path = dir.join("data.XLSM");
        let scope = PathScope::default();
        let idx = XlsxIndex::open_in_memory()?;
        write_book(&path, &["before"])?;
        fs::copy(&path, dir.join("~$busy.xlsx"))?;
        fs::copy(&path, dir.join("skip.xls"))?;
        let scan = || idx.index_dir(&scope, dir, None);
        assert_eq!(
            scan()?,
            IndexStats {
                added: 1,
                ..Default::default()
            }
        );
        assert_eq!(scan()?.unchanged, 1);
        fs::write(&path, b"broken")?;
        assert_eq!(scan()?.errors, 1);
        assert_eq!(counts(&idx)?, (1, 1));
        assert_eq!(search(&idx, "before")?.total, 0);
        write_book(&path, &["replacement", "extra"])?;
        assert_eq!(scan()?.updated, 1);
        assert_eq!(counts(&idx)?, (2, 2));
        assert_eq!(search(&idx, "before")?.total, 0);
        assert_eq!(search(&idx, "replacement")?.total, 1);
        fs::remove_file(path)?;
        let cancel = AtomicBool::new(true);
        assert_eq!(idx.index_dir(&scope, dir, Some(&cancel))?.removed, 0);
        assert_eq!(counts(&idx)?, (2, 2));
        let ignore = dir.join(".ignore");
        fs::write(&ignore, "unclosed{brace\n")?;
        assert!(scan()?.errors > 0);
        assert_eq!(counts(&idx)?, (2, 2));
        fs::remove_file(ignore)?;
        assert_eq!(scan()?.removed, 1);
        assert_eq!(counts(&idx)?, (0, 0));
        Ok(())
    }

    #[test]
    fn readonly_absent_closed_and_live_wal() -> Result<()> {
        let tmp = tempdir()?;
        let dir = tmp.path();
        let db = dir.join("cache #%.db");
        let wal = dir.join("cache #%.db-wal");
        let shm = dir.join("cache #%.db-shm");
        let path = dir.join("source.xlsx");
        let scope = PathScope::default();
        assert!(XlsxIndex::open_readonly(&db)?.is_none());
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        write_book(&path, &["first"])?;
        XlsxIndex::open(&db)?.reindex_file(&scope, &path)?;
        assert!(!wal.exists() && !shm.exists());
        let bytes = fs::read(&db)?;
        let modified = FileStamp::capture(&db);
        let read = || XlsxIndex::open_readonly(&db).map(Option::unwrap);
        {
            let idx = read()?;
            assert_eq!(search(&idx, "first")?.total, 1);
            assert!(idx.record_opened(&path).is_err());
            assert!(idx.clear_recent().is_err());
            assert!(idx.clear_root_index(dir).is_err());
            assert!(idx.index_dir(&scope, dir, None).is_err());
            assert!(idx.reindex_file(&scope, &path).is_err());
            assert!(!wal.exists() && !shm.exists());
        }
        assert_eq!(fs::read_dir(dir)?.count(), 2);
        assert_eq!(fs::read(&db)?, bytes);
        assert_eq!(FileStamp::capture(&db), modified);
        let earlier = read()?;
        let writer = XlsxIndex::open(&db)?;
        write_book(&path, &["second"])?;
        writer.reindex_file(&scope, &path)?;
        assert!(wal.is_file() && shm.is_file());
        let state =
            || -> Result<_> { Ok((fs::read(&db)?, fs::read(&wal)?, fs::read_dir(dir)?.count())) };
        let before = state()?;
        {
            let idx = read()?;
            assert_eq!(search(&idx, "second")?.total, 1);
            assert_eq!(search(&earlier, "second")?.total, 1);
            assert_eq!(state()?, before);
        }
        assert_eq!(state()?, before);
        Ok(())
    }

    #[test]
    fn quarantine_only_on_writable_corruption() -> Result<()> {
        let tmp = tempdir()?;
        let db = tmp.path().join("bad.db");
        fs::write(&db, b"bad")?;
        assert!(XlsxIndex::open_readonly(&db).is_err());
        assert_eq!(fs::read(&db)?, b"bad");
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
        let idx = XlsxIndex::open(&db)?;
        assert_eq!(counts(&idx)?, (0, 0));
        assert!(fs::read_dir(tmp.path())?.any(|f| f
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("bad.db.corrupt-")));
        Ok(())
    }

    #[test]
    fn history_and_directory_index_clear_independently() -> Result<()> {
        let tmp = tempdir()?;
        let dir = tmp.path().join("books");
        fs::create_dir(&dir)?;
        let p = dir.join("book.xlsx");
        let other = tmp.path().join("other.xlsx");
        let scope = PathScope::new(Some(&dir))?;
        let all = PathScope::default();
        let idx = XlsxIndex::open_in_memory()?;
        write_book(&p, &["history"])?;
        write_book(&other, &["history"])?;
        idx.record_opened(&p)?;
        idx.record_opened(&other)?;
        assert_eq!(idx.recent_files(&scope, 1)?, [fs::canonicalize(&p)?]);
        assert_eq!(idx.index_dir(&all, tmp.path(), None)?.added, 2);
        assert_eq!(idx.clear_recent()?, 2);
        assert!(idx.recent_files(&all, 1)?.is_empty());
        assert_eq!(search(&idx, "history")?.total, 2);
        idx.record_opened(&p)?;
        assert_eq!(idx.clear_root_index(&dir)?, 1);
        assert_eq!(search(&idx, "history")?.total, 1);
        assert_eq!(counts(&idx)?, (1, 1));
        assert_eq!(idx.recent_files(&all, 1)?, [fs::canonicalize(&p)?]);
        assert_eq!(idx.index_dir(&scope, &dir, None)?.added, 1);
        fs::remove_file(p)?;
        assert!(idx.recent_files(&all, 1)?.is_empty());
        Ok(())
    }

    #[test]
    fn redirected_directory_cannot_publish_an_old_path() -> Result<()> {
        let tmp = tempdir()?;
        let dir = tmp.path().join("books");
        let moved = tmp.path().join("moved");
        fs::create_dir(&dir)?;
        let path = dir.join("book.xlsx");
        write_book(&path, &["redirect"])?;
        let scope = PathScope::new(Some(tmp.path()))?;
        let idx = XlsxIndex::open_in_memory()?;
        idx.index_dir(&scope, &dir, None)?;
        idx.record_opened(&path)?;
        fs::rename(&dir, &moved)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&moved, &dir)?;
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd.exe")
            .current_dir(tmp.path())
            .args(["/D", "/C", "mklink", "/J", "books", "moved"])
            .output()?
            .status
            .success());
        assert!(idx.index_dir(&scope, &dir, None).is_err());
        assert_eq!(search(&idx, "redirect")?.total, 0);
        assert!(idx.recent_files(&scope, 10)?.is_empty());
        let stats = idx.index_dir(&scope, tmp.path(), None)?;
        assert_eq!((stats.added, stats.errors, stats.unchanged), (1, 0, 0));
        let page = search(&idx, "redirect")?;
        assert_eq!(page.total, 1);
        assert_eq!(
            page.hits[0].path,
            fs::canonicalize(moved.join("book.xlsx"))?
        );
        Ok(())
    }

    #[test]
    fn failed_insert_rolls_back_both_cell_tables_and_stamp() -> Result<()> {
        let tmp = tempdir()?;
        let path = tmp.path().join("rollback.xlsx");
        let idx = XlsxIndex::open_in_memory()?;
        let scope = PathScope::default();
        write_book(&path, &["old"])?;
        idx.reindex_file(&scope, &path)?;
        let old = stamp(&path);
        idx.db.writer()?.write_conn().execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON cells WHEN new.row=2 BEGIN SELECT raise(ABORT,'stop'); END;"
        )?;
        write_book(&path, &["changed", "again"])?;
        assert!(idx.reindex_file(&scope, &path).is_err());
        assert_eq!(counts(&idx)?, (1, 1));
        let pool = idx.db.writer()?;
        let conn = pool.write_conn();
        assert_eq!(indexed(&conn, native(&fs::canonicalize(path)?)?)?, old);
        let text:String = conn.query_row(
            "SELECT c.display FROM cells c JOIN cells_fts f ON f.rowid=c.id WHERE cells_fts MATCH 'old'",[],|r|r.get(0))?;
        assert_eq!(text, "old");
        Ok(())
    }

    #[test]
    fn fuzzy_matches_file_and_folder_and_keeps_empty_query_order() {
        let paths = [
            "archive/big-unit-data.xlsx",
            "work/budget.xlsx",
            "other/tax.xlsm",
        ]
        .map(PathBuf::from);
        assert_eq!(fuzzy_filter_paths("", &paths), paths);
        assert_eq!(
            fuzzy_filter_paths("bud", &paths),
            [paths[1].clone(), paths[0].clone()]
        );
        assert_eq!(fuzzy_filter_paths("arcdat", &paths), [paths[0].clone()]);
        assert!(fuzzy_filter_paths("zzz", &paths).is_empty());
    }
}
