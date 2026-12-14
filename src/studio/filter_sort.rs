use bitefoundry_xlsx::{FilterOwner, SortEdit};

#[derive(Debug, Clone)]
pub struct SortModal {
    pub edit: SortEdit,
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct AutoFilterPopover {
    pub owner: FilterOwner,
    pub col_id: u32,
    pub search: String,
}
