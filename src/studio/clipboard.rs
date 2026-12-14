//! Clipboard import and paste options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PasteSpecial {
    #[default]
    All,
    Values,
    Formulas,
    Formats,
    Transpose,
}
