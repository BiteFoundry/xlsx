use bitefoundry_xlsx::StylePatch;

#[derive(Debug, Default)]
pub struct FormatInspector {
    pub tab: usize,
    pub patch: StylePatch,
}
