use super::geom::{DrawerKind, StudioUiState};
use ratatui::layout::Rect;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StudioLayout {
    pub top: Rect,
    pub left: Rect,
    pub grid: Rect,
    pub sheet_tabs: Rect,
    pub status: Rect,
    pub drawer_overlay: Option<Rect>,
    pub title_rows: u16,
    pub ribbon_rows: u16,
    pub formula_rows: u16,
    pub rail_cols: u16,
}

impl StudioLayout {
    pub fn compute(area: Rect, ui: &StudioUiState) -> Self {
        let (w, h) = (area.width, area.height);
        let full = ui.ribbon_full.unwrap_or(w >= 150 && h >= 40);
        let title_rows = h.min(1 + u16::from(h >= 28));
        let remaining = h - title_rows;
        let formula_rows = remaining.min(if ui.formula_expanded {
            h / 3
        } else {
            1 + u16::from(h >= 34)
        });
        let remaining = remaining - formula_rows;
        let status = remaining.min(1 + u16::from(h >= 30));
        let tabs = (remaining - status).min(1 + u16::from(h >= 34));
        let body = remaining - status - tabs;
        let ribbon_rows = if ui.ribbon_collapsed || body < 4 {
            0
        } else {
            2 + u16::from(full)
        };
        let top = title_rows + ribbon_rows + formula_rows;
        let rows = body - ribbon_rows;
        let y = area.y.saturating_add(top);
        let rail_cols = w.min(4 + u16::from(w >= 100));
        let drawer = ui
            .drawer
            .map_or(0, |d| {
                d.width.unwrap_or(match w {
                    200.. => 34,
                    160.. => 30,
                    100..=119 => 24,
                    _ => 26,
                })
            })
            .min(w - rail_cols);
        let dock = w >= 100 && h >= 26 && w - rail_cols - drawer >= 64;
        let left = rail_cols + if dock { drawer } else { 0 };
        let grid = Rect::new(area.x.saturating_add(left), y, w - left, rows);
        Self {
            top: Rect::new(area.x, area.y, w, top),
            left: Rect::new(area.x, y, left, rows),
            grid,
            sheet_tabs: Rect::new(area.x, grid.bottom(), w, tabs),
            status: Rect::new(area.x, area.bottom().saturating_sub(status), w, status),
            drawer_overlay: (!dock && drawer > 0).then(|| Rect::new(grid.x, y, drawer, rows)),
            title_rows,
            ribbon_rows,
            formula_rows,
            rail_cols,
        }
    }
}

/// Rows above a drawer's first item: one per title, and the pixel title takes two.
pub fn drawer_header_rows(kind: DrawerKind, text_ui: bool) -> u16 {
    let titles = match kind {
        DrawerKind::Find => 4,
        DrawerKind::Files => 5,
        DrawerKind::Names => 2,
        _ => 1,
    };
    titles + u16::from(!text_ui)
}

#[test]
fn partitions_and_docks() {
    use super::geom::{DrawerKind, DrawerState};
    for (w, h, closed, open, rows) in [
        (80, 24, 76, 76, 18),
        (100, 30, 95, 71, 22),
        (120, 36, 115, 89, 26),
        (160, 45, 155, 125, 34),
        (200, 60, 195, 161, 49),
        (0, 0, 0, 0, 0),
        (2, 1, 0, 0, 0),
    ] {
        let area = Rect::new(1, 2, w, h);
        let mut ui = StudioUiState::default();
        for width in [closed, open] {
            let l = StudioLayout::compute(area, &ui);
            assert_eq!((l.grid.width, l.grid.height), (width, rows));
            assert_eq!(
                l.drawer_overlay.map(|r| r.width),
                (ui.drawer.is_some() && w == 80).then_some(26)
            );
            let regions = [l.top, l.left, l.grid, l.sheet_tabs, l.status];
            assert_eq!(regions.iter().map(|r| r.area()).sum::<u32>(), area.area());
            for (i, r) in regions.iter().enumerate() {
                assert!(regions[..i].iter().all(|s| r.intersection(*s).is_empty()));
            }
            ui.drawer = Some(DrawerState::new(DrawerKind::Files));
        }
    }
}
