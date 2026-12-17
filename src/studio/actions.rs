use bitefoundry_tui_chrome::{ActionDescriptor, ActionRegistry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionScope {
    Grid,
    Editing,
    Drawer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RibbonTabId {
    File,
    #[default]
    Home,
    Insert,
    PageLayout,
    Formulas,
    Data,
    Review,
    View,
}

pub const TABS: [(RibbonTabId, &str, char); 8] = [
    (RibbonTabId::File, "File", 'F'),
    (RibbonTabId::Home, "Home", 'H'),
    (RibbonTabId::Insert, "Insert", 'N'),
    (RibbonTabId::PageLayout, "Page Layout", 'P'),
    (RibbonTabId::Formulas, "Formulas", 'M'),
    (RibbonTabId::Data, "Data", 'A'),
    (RibbonTabId::Review, "Review", 'R'),
    (RibbonTabId::View, "View", 'W'),
];

macro_rules! actions {
    ($($id:ident, $group:literal, $leader:literal, $chord:literal, $key:literal $(| $alias:literal)*, $label:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ActionId { $($id,)+ }

        pub static WAVE4_ACTIONS: &[ActionDescriptor<ActionId, ActionScope>] = &[
            $(ActionDescriptor {
                id: ActionId::$id, group: $group, leader: Some($leader), chord: Some($chord),
                keys: &[$key $(, $alias)*], label: $label, scopes: &[], priority: 0, hint_label: None,
            },)+
        ];
    };
}

actions! {
    FileNew, "File", 'F', 'N', "Ctrl+N", "New";
    FileOpen, "File", 'F', 'O', "Ctrl+O", "Open";
    FileSave, "File", 'F', 'S', "Ctrl+S", "Save";
    FileSaveAs, "File", 'F', 'A', "F12", "Save As";
    FileReload, "File", 'F', 'R', "F10", "Reload";
    PrintPreview, "File", 'F', 'P', "Ctrl+P", "Print preview";
    Export, "File", 'F', 'E', "F1 F E", "Export";
    ImportCsv, "File", 'F', 'I', "F1 F I", "Import CSV";
    IndexFolder, "File", 'F', 'X', "F1 F X", "Index folder";
    ClearRecent, "File", 'F', 'C', "F1 F C", "Clear recent";
    ClearFolderIndex, "File", 'F', 'D', "F1 F D", "Clear folder index";
    FileQuit, "File", 'F', 'Q', "Ctrl+Q", "Quit";
    EditUndo, "Home", 'H', 'U', "Ctrl+Z", "Undo";
    EditRedo, "Home", 'H', 'R', "Ctrl+Y", "Redo";
    Cut, "Home", 'H', 'X', "Ctrl+X", "Cut";
    Copy, "Home", 'H', 'C', "Ctrl+C", "Copy";
    Paste, "Home", 'H', 'V', "Ctrl+V", "Paste";
    PasteSpecial, "Home", 'H', 'P', "Ctrl+Alt+V", "Paste special";
    FormatPainter, "Home", 'H', 'T', "F1 H T", "Format painter";
    Bold, "Home", 'H', 'B', "Ctrl+B", "Bold";
    Italic, "Home", 'H', 'I', "Ctrl+I", "Italic";
    Underline, "Home", 'H', 'L', "Ctrl+U", "Underline";
    ConditionalFormatting, "Home", 'H', 'K', "F1 H K", "Conditional formatting";
    FontFamily, "Home", 'H', 'F', "F1 H F", "Font family";
    FontSize, "Home", 'H', 'S', "F1 H S", "Font size";
    FontColor, "Home", 'H', 'A', "F1 H A", "Text color";
    FillColor, "Home", 'H', 'H', "F1 H H", "Fill color";
    Borders, "Home", 'H', 'O', "F1 H O", "Borders";
    AlignLeft, "Home", 'H', '4', "F1 H 4", "Align left";
    AlignCenter, "Home", 'H', '2', "F1 H 2", "Center";
    AlignRight, "Home", 'H', '3', "F1 H 3", "Align right";
    WrapText, "Home", 'H', 'W', "F1 H W", "Wrap text";
    NumberFormat, "Home", 'H', 'N', "F1 H N", "Number format";
    FormatCells, "Home", 'H', '1', "Ctrl+1", "Format cells";
    MergeCenter, "Home", 'H', 'M', "F1 H M", "Merge & center";
    Unmerge, "Home", 'H', '5', "F1 H 5", "Unmerge";
    InsertRow, "Home", 'H', '6', "F1 H 6", "Insert row";
    InsertColumn, "Home", 'H', '7', "F1 H 7", "Insert column";
    DeleteRow, "Home", 'H', '8', "F1 H 8", "Delete row";
    DeleteColumn, "Home", 'H', '9', "F1 H 9", "Delete column";
    AutoFitColumn, "Home", 'H', '0', "F1 H 0", "Auto-fit column";
    AutoFitRow, "Home", 'H', '+', "F1 H +", "Auto-fit row";
    FillDown, "Home", 'H', 'D', "Ctrl+D", "Fill down";
    FillRight, "Home", 'H', 'Y', "Ctrl+R", "Fill right";
    ClearFormats, "Home", 'H', '-', "F1 H -", "Clear formats";
    ClearAll, "Home", 'H', '/', "F1 H /", "Clear all";
    FindReplace, "Home", 'H', 'Q', "Ctrl+F", "Find & replace";
    EditClearContents, "Home", 'H', 'Z', "Delete", "Clear contents";
    EditStartFormula, "Home", 'H', 'E', "F2", "Edit formula";
    EditFocusNameBox, "Home", 'H', 'G', "Ctrl+G", "Go to";
    PasteInternal, "Clipboard", 'H', 'J', "F1 H J", "Paste copied cells";
    PasteInternalMove, "Clipboard", 'H', '.', "F1 H .", "Move cut cells";
    InsertChart, "Insert", 'N', 'C', "Alt+F1", "Insert chart";
    InsertSparkline, "Insert", 'N', 'S', "F1 N S", "Insert sparkline";
    Hyperlink, "Insert", 'N', 'K', "Ctrl+K", "Hyperlink";
    SetPrintArea, "Page Layout", 'P', 'A', "F1 P A", "Set print area";
    ClearPrintArea, "Page Layout", 'P', 'C', "F1 P C", "Clear print area";
    SetPrintTitles, "Page Layout", 'P', 'T', "F1 P T", "Set print titles";
    InsertPageBreak, "Page Layout", 'P', 'B', "F1 P B", "Insert page break";
    RemovePageBreak, "Page Layout", 'P', 'R', "F1 P R", "Remove page break";
    InsertColumnBreak, "Page Layout", 'P', 'I', "F1 P I", "Insert column break";
    RemoveColumnBreak, "Page Layout", 'P', 'D', "F1 P D", "Remove column break";
    PrintGridlines, "Page Layout", 'P', 'G', "F1 P G", "Print gridlines";
    PrintHeadings, "Page Layout", 'P', 'H', "F1 P H", "Print headings";
    PageSetup, "Page Layout", 'P', 'O', "F1 P O", "Page orientation";
    FormulaRecalc, "Formulas", 'M', 'C', "F9", "Recalculate";
    FormulaToggleShow, "Formulas", 'M', 'V', "Ctrl+`" | "Ctrl+~", "Show formulas";
    NameManager, "Formulas", 'M', 'N', "Ctrl+F3", "Name manager";
    TracePrecedents, "Formulas", 'M', 'P', "F1 M P", "Trace precedents";
    TraceDependents, "Formulas", 'M', 'D', "F1 M D", "Trace dependents";
    RemoveArrows, "Formulas", 'M', 'R', "F1 M R", "Remove arrows";
    ErrorChecking, "Formulas", 'M', 'E', "F1 M E", "Error checking";
    DataValidation, "Data", 'A', 'D', "F1 A D", "Data validation";
    DataImportCsv, "Data", 'A', 'I', "F1 A I", "Import CSV";
    Sort, "Data", 'A', 'S', "F1 A S", "Sort";
    SortAsc, "Data", 'A', 'A', "F1 A A", "Sort A-Z";
    SortDesc, "Data", 'A', 'Z', "F1 A Z", "Sort Z-A";
    AutoFilter, "Data", 'A', 'F', "Ctrl+Shift+L", "AutoFilter";
    ColumnFilter, "Data", 'A', 'L', "Alt+Down", "Column filter";
    ClearFilters, "Data", 'A', 'C', "F1 A C", "Clear filters";
    LegacyNote, "Review", 'R', 'N', "Shift+F2", "Note";
    ThreadedComment, "Review", 'R', 'C', "Ctrl+Shift+F2", "Threaded comment";
    ReviewDrawer, "Review", 'R', 'R', "F1 R R", "Review";
    ProtectSheet, "Review", 'R', 'S', "F1 R S", "Protect sheet";
    ProtectWorkbook, "Review", 'R', 'W', "F1 R W", "Protect workbook";
    ThemePicker, "View", 'W', 'Y', "F1 W Y", "Theme";
    ViewNormal, "View", 'W', 'N', "F1 W N", "Normal view";
    ViewPageBreak, "View", 'W', 'B', "F1 W B", "Page break view";
    FreezeTopRow, "View", 'W', '1', "F1 W 1", "Freeze top row";
    FreezeFirstColumn, "View", 'W', '2', "F1 W 2", "Freeze first column";
    FreezePanes, "View", 'W', '3', "F1 W 3", "Freeze panes";
    UnfreezePanes, "View", 'W', '4', "F1 W 4", "Unfreeze panes";
    ViewZoomIn, "View", 'W', '+', "Ctrl+=", "Zoom in";
    ViewZoomOut, "View", 'W', '-', "Ctrl+-", "Zoom out";
    ViewZoomReset, "View", 'W', '0', "Ctrl+0", "Reset zoom";
    ViewToggleRibbonDensity, "View", 'W', 'R', "F1 W R", "Ribbon density";
    ViewToggleRibbonCollapse, "View", 'W', 'K', "Ctrl+F1", "Collapse ribbon";
    ViewToggleFormulaBarExpand, "View", 'W', 'A', "Ctrl+Shift+U", "Expand formula bar";
    ViewToggleTextUi, "View", 'W', 'T', "F6", "Text view";
    ViewToggleFilesDrawer, "View", 'W', 'F', "F1 W F", "Files";
    ViewToggleSheetsDrawer, "View", 'W', 'S', "F1 W S", "Sheets";
    ViewToggleHangul, "View", 'W', 'I', "F8", "Hangul";
    ViewToggleMouseCapture, "View", 'W', 'C', "F1 W C", "Mouse capture";
    ViewCommandPalette, "View", 'W', 'P', "Ctrl+Shift+P", "Command palette";
    ViewHelp, "View", 'W', '?', "F1 W ?", "Help";
    SheetAdd, "Sheets", 'W', 'G', "F1 W G", "Add sheet";
    SheetRename, "Sheets", 'W', 'E', "F1 W E", "Rename sheet";
    SheetDuplicate, "Sheets", 'W', 'D', "F1 W D", "Duplicate sheet";
    SheetDelete, "Sheets", 'W', 'X', "F1 W X", "Delete sheet";
    SheetHide, "Sheets", 'W', 'H', "F1 W H", "Hide sheet";
    SheetUnhide, "Sheets", 'W', 'U', "F1 W U", "Unhide sheet";
    SheetTabColor, "Sheets", 'W', 'L', "F1 W L", "Tab color";
}

pub const ACTION_REGISTRY: ActionRegistry<ActionId, ActionScope> =
    ActionRegistry::new(WAVE4_ACTIONS);

pub const QUICK_ACCESS: [ActionId; 4] = [
    ActionId::FileSave,
    ActionId::EditUndo,
    ActionId::EditRedo,
    ActionId::FileOpen,
];

pub fn resolve_keytip(leader: Option<char>, key: char) -> Option<ActionId> {
    match leader {
        Some(l) => ACTION_REGISTRY.resolve_leader_chord(
            l.to_ascii_uppercase(),
            key.to_ascii_uppercase(),
            ActionScope::Grid,
        ),
        None if key == '/' => Some(ActionId::ViewCommandPalette),
        None => QUICK_ACCESS
            .get(key.to_digit(10)?.checked_sub(1)? as usize)
            .copied(),
    }
}

#[test]
fn unique_chords_and_quick_access_aliases() {
    let mut ids = std::collections::HashSet::new();
    for a in ACTION_REGISTRY.all() {
        assert!(ids.insert(a.id));
        assert_eq!(resolve_keytip(a.leader, a.chord.unwrap()), Some(a.id));
    }
    for (key, id) in "1234".chars().zip(QUICK_ACCESS) {
        assert_eq!(resolve_keytip(None, key), Some(id));
    }
    assert_eq!(resolve_keytip(None, '/'), resolve_keytip(Some('w'), 'p'));
}
