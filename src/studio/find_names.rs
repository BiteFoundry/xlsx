use bitefoundry_xlsx::{DefinedNameInfo, FindMatch};

#[derive(Debug, Default)]
pub struct FindState {
    pub query: String,
    pub replacement: String,
    pub matches: Vec<FindMatch>,
}

#[derive(Debug, Default)]
pub struct NamesState {
    pub names: Vec<DefinedNameInfo>,
}
