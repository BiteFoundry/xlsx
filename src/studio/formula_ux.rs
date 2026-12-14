use bitefoundry_xlsx::CellCoord;

#[derive(Debug, Clone)]
pub struct ErrorInspector {
    pub sheet_id: u32,
    pub coord: CellCoord,
    pub message: String,
}
