//! Modal controllers. Rebuild the transient plan after changing print settings.
//! Neither navigating nor exporting mutates the session or its grid selection.
use crate::{
    export::{page_plan::*, pdf_png, text_export::*},
    ops::{PathScope, WorkbookSession},
};
use anyhow::Result;
use bitefoundry_xlsx::{CellRange, EditValue, PageSetupInfo, StyleColor, XlsxEdit};
use std::ops::Range;

pub(crate) fn color(c: &StyleColor) -> Option<[u8; 4]> {
    super::grid_pixel::rgb(c)
}

#[derive(Debug, Default)]
pub struct PrintPreviewState {
    pub scope: PrintScope,
    pub setup: Option<Box<PageSetupInfo>>,
    pub page: usize,
    pub page_break_view: bool,
}
impl PrintPreviewState {
    pub fn open(book: &WorkbookSession) -> Result<Self> {
        Ok(Self {
            setup: Some(Box::new(book.page_setup(book.position.active_sheet_id)?)),
            ..Default::default()
        })
    }
    pub fn plan<'a>(
        &self,
        book: &'a WorkbookSession,
        build: Option<&'a ChartBuilder<'a>>,
    ) -> Result<PagePlan<'a>> {
        let mut plan = PagePlan::new(book, self.scope, self.setup.as_deref(), build)?;
        plan.local_paths = true;
        Ok(plan)
    }
    pub fn navigate(&mut self, plan: &PagePlan<'_>, delta: isize) -> Result<PageScene> {
        self.page = self
            .page
            .saturating_add_signed(delta)
            .min(plan.page_count() - 1);
        plan.page(self.page)
    }
    pub fn diagram(&self, plan: &PagePlan<'_>) -> Result<String> {
        use bitefoundry_runtime::sanitize_terminal_inline;
        let page = plan.page(self.page)?;
        let axis = |bands: &[Band]| {
            format!(
                "{}..{} ({})",
                bands[0].index,
                bands.last().unwrap().index,
                bands.len()
            )
        };
        let mut out=format!(
            "{}  {}/{}  {:.0} x {:.0} pt  {:.0}%\n+-------------------------+\n| {:23} |\n| {:23} |\n+-------------------------+",
            sanitize_terminal_inline(&page.sheet), self.page+1, plan.page_count(),
            page.width_pt, page.height_pt, page.scale*100.,
            format!("Cols {}",axis(&page.cols)), format!("Rows {}",axis(&page.rows))
        );
        if self.page_break_view {
            out.push_str(&format!(
                "\nEnds at {}{}",
                bitefoundry_xlsx::col_to_letters(page.cols.last().unwrap().index),
                page.rows.last().unwrap().index
            ));
        }
        for notice in plan.fit_conflict.iter().chain(&page.unprintable_objects) {
            out.push('\n');
            out.push_str(&sanitize_terminal_inline(notice))
        }
        Ok(out)
    }
    /// The app retains this path for the lifetime of an async print job.
    pub fn print(&self, plan: &PagePlan<'_>, all: bool) -> Result<tempfile::TempPath> {
        pdf_png::print_pdf(
            plan,
            if all {
                0..plan.page_count()
            } else {
                self.page..self.page + 1
            },
        )
    }
    pub fn export(&self) -> ExportDialog {
        ExportDialog {
            pages: Some(self.page..self.page + 1),
            ..Default::default()
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    #[default]
    Pdf,
    Png,
    Csv,
    Tsv,
    Gfm,
}

#[derive(Debug)]
pub struct ExportDialog {
    pub format: ExportFormat,
    pub path: String,
    pub overwrite: bool,
    pub dpi: f64,
    pub pages: Option<Range<usize>>,
    pub text: TextOptions,
}
impl Default for ExportDialog {
    fn default() -> Self {
        Self {
            format: ExportFormat::Pdf,
            path: String::new(),
            overwrite: false,
            dpi: 144.,
            pages: None,
            text: TextOptions::default(),
        }
    }
}
impl ExportDialog {
    pub fn sample(&self, book: &WorkbookSession, range: CellRange) -> Result<String> {
        let opts = TextOptions {
            delimiter: if self.format == ExportFormat::Tsv {
                b'\t'
            } else {
                b','
            },
            ..self.text
        };
        render_text(
            book,
            book.position.active_sheet_id,
            range,
            opts,
            self.format == ExportFormat::Gfm,
        )
    }
    pub fn submit(
        &self,
        scope: &PathScope,
        book: &WorkbookSession,
        range: CellRange,
        preview: &PrintPreviewState,
        build: Option<&ChartBuilder<'_>>,
    ) -> Result<()> {
        if !matches!(self.format, ExportFormat::Pdf | ExportFormat::Png) {
            return export_text(
                scope,
                book,
                &self.path,
                self.overwrite,
                &self.sample(book, range)?,
            );
        }
        let plan = preview.plan(book, build)?;
        let pages = self.pages.clone().unwrap_or(0..plan.page_count());
        if self.format == ExportFormat::Pdf {
            pdf_png::export_pdf(&plan, pages, scope, &self.path, self.overwrite)
        } else {
            pdf_png::export_png(&plan, pages, scope, &self.path, self.dpi, self.overwrite)?;
            Ok(())
        }
    }
}

#[derive(Debug, Default)]
pub struct CsvImportDialog {
    pub options: ImportOptions,
    pub new_sheet: Option<String>,
    pub bytes: Vec<u8>,
}
impl CsvImportDialog {
    pub fn open(scope: &PathScope, path: &str) -> Result<Self> {
        let bytes = read_csv_bounded(&scope.resolve(path)?)?;
        let options = ImportOptions {
            delimiter: Some(detect_delimiter(&bytes)),
            columns: vec![],
        };
        Ok(Self {
            options,
            bytes,
            new_sheet: None,
        })
    }
    pub fn preview(&self, book: &WorkbookSession) -> Result<Vec<Vec<EditValue>>> {
        import_preview(&self.bytes, &self.options, book.date1904(), 10)
    }
    pub fn edits(&self, book: &WorkbookSession) -> Result<Vec<XlsxEdit>> {
        import_edits(book, &self.bytes, &self.options, self.new_sheet.clone())
    }
}
