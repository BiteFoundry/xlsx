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
    Formulas,
    View,
}

macro_rules! actions {
    ($($id:ident, $group:literal, $leader:literal, $chord:literal, $key:literal $(| $alias:literal)*, $label:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ActionId { $($id,)+ }

        pub static WAVE2_ACTIONS: [ActionDescriptor<ActionId, ActionScope>; 26] = [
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
    FileQuit, "File", 'F', 'Q', "Ctrl+Q", "Quit";
    EditUndo, "Home", 'H', 'U', "Ctrl+Z", "Undo";
    EditRedo, "Home", 'H', 'R', "Ctrl+Y", "Redo";
    EditClearContents, "Home", 'H', 'Z', "Delete", "Clear contents";
    EditStartFormula, "Home", 'H', 'E', "F2", "Edit formula";
    EditFocusNameBox, "Home", 'H', 'G', "Ctrl+G", "Go to";
    FormulaRecalc, "Formulas", 'M', 'C', "F9", "Recalculate";
    FormulaToggleShow, "Formulas", 'M', 'V', "Ctrl+`" | "Ctrl+~", "Show formulas";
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
}

pub const ACTION_REGISTRY: ActionRegistry<ActionId, ActionScope> =
    ActionRegistry::new(&WAVE2_ACTIONS);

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
