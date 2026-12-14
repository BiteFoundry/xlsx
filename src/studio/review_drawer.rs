//! Local review drafts. Only an explicit activation may ask the OS to open a URL.
use crate::ops::WorkbookSession;
use anyhow::{ensure, Context, Result};
use bitefoundry_runtime::{desktop, is_openable_url};
use bitefoundry_xlsx::{
    CellCoord, CellRange, CommentEdit, HyperlinkInfo, LegacyComment, LinkEdit, PersonEntry,
    SheetTarget, ThreadedComment, XlsxEdit,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers as Mods};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub enum ReviewItem {
    Note(LegacyComment),
    Thread {
        root: ThreadedComment,
        replies: Vec<ThreadedComment>,
    },
}
impl ReviewItem {
    pub fn coord(&self) -> CellCoord {
        match self {
            Self::Note(n) => n.coord,
            Self::Thread { root, .. } => root.coord,
        }
    }
}

pub fn collect_review_items(session: &WorkbookSession, sheet_id: u32) -> Result<Vec<ReviewItem>> {
    let threads = session.threaded_comments(sheet_id)?;
    // session.comments calls bitefoundry_xlsx::review::is_threaded_placeholder with the UID.
    // Do not second-guess a surviving note with a mismatched UID.
    let notes = session.comments(sheet_id)?;
    let mut children = HashMap::<String, Vec<_>>::new();
    let mut items = Vec::new();
    for t in threads {
        if let Some(parent) = &t.parent_id {
            children
                .entry(parent.to_ascii_lowercase())
                .or_default()
                .push(t);
        } else {
            items.push(ReviewItem::Thread {
                root: t,
                replies: vec![],
            });
        }
    }
    for item in &mut items {
        if let ReviewItem::Thread { root, replies } = item {
            let mut next = children
                .remove(&root.id.to_ascii_lowercase())
                .unwrap_or_default();
            while !next.is_empty() {
                for t in std::mem::take(&mut next) {
                    next.extend(
                        children
                            .remove(&t.id.to_ascii_lowercase())
                            .unwrap_or_default(),
                    );
                    replies.push(t);
                }
            }
        }
    }
    items.extend(notes.into_iter().map(ReviewItem::Note));
    items.sort_by_key(ReviewItem::coord);
    Ok(items)
}

#[derive(Debug, PartialEq)]
pub enum CommentBadgeKind {
    Note {
        preview: String,
    },
    Thread {
        replies: usize,
        resolved: bool,
        preview: String,
    },
}
pub fn cell_comment_badge(items: &[ReviewItem], coord: CellCoord) -> Option<CommentBadgeKind> {
    let preview = |s: &str| {
        s.chars()
            .take(100)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    };
    Some(match items.iter().find(|i| i.coord() == coord)? {
        ReviewItem::Note(n) => CommentBadgeKind::Note {
            preview: preview(&n.text),
        },
        ReviewItem::Thread { root, replies } => CommentBadgeKind::Thread {
            replies: replies.len(),
            resolved: root.done,
            preview: preview(&root.text),
        },
    })
}

#[derive(Debug)]
pub enum CommentMode {
    Note { visible: bool },
    Start,
    Reply(String),
    Edit(String),
}
#[derive(Debug)]
pub struct CommentEditor {
    pub sheet_id: u32,
    pub coord: CellCoord,
    pub author: String,
    pub text: String,
    pub mode: CommentMode,
}
impl CommentEditor {
    pub fn shortcut(
        key: KeyEvent,
        items: &[ReviewItem],
        sheet_id: u32,
        coord: CellCoord,
        author: String,
    ) -> Option<Self> {
        let threaded = key.modifiers == Mods::SHIFT | Mods::CONTROL;
        if key.code != KeyCode::F(2) || (!threaded && key.modifiers != Mods::SHIFT) {
            return None;
        }
        let mut draft = Self {
            sheet_id,
            coord,
            author,
            text: String::new(),
            mode: if threaded {
                CommentMode::Start
            } else {
                CommentMode::Note { visible: false }
            },
        };
        for item in items.iter().filter(|i| i.coord() == coord) {
            match item {
                ReviewItem::Note(n) if !threaded => {
                    draft.mode = CommentMode::Note { visible: n.visible };
                    draft.author.clone_from(&n.author);
                    draft.text.clone_from(&n.text);
                }
                ReviewItem::Thread { root, .. } if threaded => {
                    draft.mode = CommentMode::Reply(root.id.clone())
                }
                _ => continue,
            }
            break;
        }
        Some(draft)
    }
    pub fn edit_message(&mut self, message: &ThreadedComment) {
        self.mode = CommentMode::Edit(message.id.clone());
        self.coord = message.coord;
        self.text.clone_from(&message.text);
    }
    pub fn save(&self, date_time: String) -> Result<XlsxEdit> {
        let sheet_id = self.sheet_id;
        let text = self.text.clone();
        ensure!(!text.trim().is_empty(), "Enter a message or choose Delete");
        let person = PersonEntry {
            id: String::new(),
            display_name: self.author.trim().into(),
            user_id: None,
            provider_id: None,
        };
        ensure!(
            !person.display_name.is_empty() || matches!(self.mode, CommentMode::Edit(_)),
            "Enter a local author"
        );
        Ok(XlsxEdit::Comment(match &self.mode {
            CommentMode::Note { visible } => CommentEdit::SetNote {
                sheet_id,
                note: LegacyComment {
                    coord: self.coord,
                    author: person.display_name,
                    text,
                    visible: *visible,
                },
            },
            CommentMode::Start => CommentEdit::StartThread {
                sheet_id,
                coord: self.coord,
                person,
                text,
                date_time,
            },
            CommentMode::Reply(id) => CommentEdit::ReplyThread {
                sheet_id,
                parent_id: id.clone(),
                person,
                text,
                date_time,
            },
            CommentMode::Edit(id) => CommentEdit::EditThread {
                sheet_id,
                id: id.clone(),
                text,
            },
        }))
    }
    fn thread_id(&self) -> Option<String> {
        match &self.mode {
            CommentMode::Reply(id) | CommentMode::Edit(id) => Some(id.clone()),
            _ => None,
        }
    }
    pub fn resolve(&self, resolved: bool) -> Option<XlsxEdit> {
        Some(XlsxEdit::Comment(CommentEdit::SetThreadResolved {
            sheet_id: self.sheet_id,
            id: self.thread_id()?,
            resolved,
        }))
    }
    pub fn delete(&self) -> Option<XlsxEdit> {
        let sheet_id = self.sheet_id;
        Some(XlsxEdit::Comment(match self.mode {
            CommentMode::Note { .. } => CommentEdit::DeleteNote {
                sheet_id,
                coord: self.coord,
            },
            _ => CommentEdit::DeleteThread {
                sheet_id,
                id: self.thread_id()?,
            },
        }))
    }
}

#[derive(Debug)]
pub struct HyperlinkEditor {
    pub sheet_id: u32,
    pub link: HyperlinkInfo,
}
impl HyperlinkEditor {
    pub fn shortcut(
        key: KeyEvent,
        sheet_id: u32,
        range: CellRange,
        links: &[HyperlinkInfo],
    ) -> Option<Self> {
        if key.modifiers != Mods::CONTROL || key.code != KeyCode::Char('k') {
            return None;
        }
        let link = links
            .iter()
            .find(|l| super::popovers::contains(l.range, range.start))
            .cloned()
            .unwrap_or(HyperlinkInfo {
                range,
                rel_id: None,
                target: None,
                location: None,
                display: None,
                tooltip: None,
            });
        Some(Self { sheet_id, link })
    }
    pub fn set_destination(&mut self, destination: String, internal: bool) {
        self.link.rel_id = None;
        (self.link.target, self.link.location) = if internal {
            (None, Some(destination))
        } else {
            (Some(destination), None)
        };
    }
    pub fn save(&self) -> Result<XlsxEdit> {
        if let Some(url) = &self.link.target {
            ensure!(is_openable_url(url), "Unsupported URL");
        } else {
            SheetTarget::parse(
                self.link.location.as_deref().context("Missing location")?,
                None,
            )?;
        }
        Ok(XlsxEdit::Hyperlink(LinkEdit::Upsert {
            sheet_id: self.sheet_id,
            link: self.link.clone(),
        }))
    }
    pub fn delete(&self) -> XlsxEdit {
        XlsxEdit::Hyperlink(LinkEdit::Delete {
            sheet_id: self.sheet_id,
            range: self.link.range,
        })
    }
}

#[derive(Debug, PartialEq)]
pub enum LinkOpenOutcome {
    GoTo(String),
    OpenedExternal(String),
    CopyFallback { url: String, reason: String },
    Blocked(String),
}
pub fn activate_hyperlink(link: &HyperlinkInfo, allow_external_launch: bool) -> LinkOpenOutcome {
    activate(link, allow_external_launch, |url| {
        desktop::can_launch_desktop(None)?;
        desktop::open_external_url(url)
    })
}
fn activate(
    link: &HyperlinkInfo,
    allowed: bool,
    launch: impl FnOnce(&str) -> Result<(), desktop::DesktopError>,
) -> LinkOpenOutcome {
    use LinkOpenOutcome::*;
    let Some(url) = link.target.as_ref() else {
        return link
            .location
            .clone()
            .filter(|s| !s.trim().is_empty())
            .map(GoTo)
            .unwrap_or_else(|| Blocked("Missing location".into()));
    };
    if !is_openable_url(url) {
        return Blocked("Unsupported URL".into());
    }
    if !allowed {
        return Blocked("External links disabled".into());
    }
    match launch(url) {
        Ok(()) => OpenedExternal(url.clone()),
        Err(e) => CopyFallback {
            url: url.clone(),
            reason: e.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitefoundry_xlsx::review::is_threaded_placeholder;

    fn commit(s: &mut WorkbookSession, edit: XlsxEdit) -> Result<()> {
        s.apply_edits(&[edit], Default::default(), s.position.clone())?;
        Ok(())
    }

    #[test]
    fn local_review_lifecycle_keeps_real_notes() -> Result<()> {
        let mut s = WorkbookSession::blank()?;
        let a = CellCoord::from_a1("B2").unwrap();
        let draft = |items: &[ReviewItem], mods| {
            CommentEditor::shortcut(
                KeyEvent::new(KeyCode::F(2), mods),
                items,
                1,
                a,
                "Taylor".into(),
            )
            .unwrap()
        };
        let mut note = draft(&[], Mods::SHIFT);
        note.text = "Original note".into();
        commit(&mut s, note.save(String::new())?)?;
        let items = collect_review_items(&s, 1)?;
        assert_eq!(
            cell_comment_badge(&items, a),
            Some(CommentBadgeKind::Note {
                preview: "Original note".into()
            })
        );
        let mut edit = draft(&items, Mods::SHIFT);
        assert_eq!(edit.text, note.text);
        edit.text = "Revised".into();
        commit(&mut s, edit.save(String::new())?)?;
        let mods = Mods::SHIFT | Mods::CONTROL;
        let mut thread = draft(&items, mods);
        thread.text = "Question".into();
        commit(&mut s, thread.save("2026-01-01T12:00:00Z".into())?)?;
        let items = collect_review_items(&s, 1)?;
        assert_eq!(items.len(), 2);
        let ReviewItem::Thread { root, .. } = &items[0] else {
            panic!()
        };
        let mut placeholder = LegacyComment {
            coord: a,
            author: format!("tc={}", root.id),
            text: "compat".into(),
            visible: false,
        };
        let threads = s.threaded_comments(1)?;
        assert!(is_threaded_placeholder(&placeholder, None, &threads));
        assert!(!is_threaded_placeholder(
            &placeholder,
            Some("different"),
            &threads
        ));
        placeholder.coord.row += 1;
        assert!(!is_threaded_placeholder(&placeholder, None, &threads));
        let mut reply = draft(&items, mods);
        reply.text = "Answer".into();
        commit(&mut s, reply.save("2026-01-02T12:00:00Z".into())?)?;
        commit(&mut s, reply.resolve(true).unwrap())?;
        let items = collect_review_items(&s, 1)?;
        assert_eq!(
            cell_comment_badge(&items, a),
            Some(CommentBadgeKind::Thread {
                replies: 1,
                resolved: true,
                preview: "Question".into()
            })
        );
        commit(&mut s, reply.resolve(false).unwrap())?;
        let ReviewItem::Thread { replies, .. } = &items[0] else {
            panic!()
        };
        edit.edit_message(&replies[0]);
        edit.text = "Updated".into();
        commit(&mut s, edit.save(String::new())?)?;
        assert_eq!(s.threaded_comments(1)?[1].text, "Updated");
        commit(&mut s, reply.delete().unwrap())?;
        assert_eq!(s.comments(1)?[0].text, "Revised");
        commit(&mut s, note.delete().unwrap())?;
        assert!(collect_review_items(&s, 1)?.is_empty());
        Ok(())
    }

    #[test]
    fn link_dispatch_never_launches_in_tests() -> Result<()> {
        use LinkOpenOutcome::*;
        let mut s = WorkbookSession::blank()?;
        let key = KeyEvent::new(KeyCode::Char('k'), Mods::CONTROL);
        let mut editor =
            HyperlinkEditor::shortcut(key, 1, CellRange::parse("A1").unwrap(), &[]).unwrap();
        editor.set_destination("Sheet1!C2".into(), true);
        assert_eq!(
            activate_hyperlink(&editor.link, false),
            GoTo("Sheet1!C2".into())
        );
        editor.link.tooltip = Some("Tip".into());
        editor.link.display = Some("Open".into());
        commit(&mut s, editor.save()?)?;
        assert_eq!(s.hyperlinks(1)?[0].tooltip.as_deref(), Some("Tip"));
        for bad in [
            "file:///bad",
            "javascript:alert(1)",
            "mailto:",
            "https://bad\nhost",
        ] {
            editor.set_destination(bad.into(), false);
            assert!(matches!(
                activate(&editor.link, true, |_| panic!()),
                Blocked(_)
            ));
            assert!(editor.save().is_err());
        }
        for url in ["https://example.org", "mailto:user@example.org"] {
            editor.set_destination(url.into(), false);
            assert!(matches!(
                activate_hyperlink(&editor.link, false),
                Blocked(_)
            ));
            assert!(
                matches!(activate(&editor.link,true,|_|desktop::can_launch_desktop_with_env(true,None,Some("ssh"),None,None,None)),CopyFallback{url:u,..} if u==url)
            );
            assert_eq!(
                activate(&editor.link, true, |_| Ok(())),
                OpenedExternal(url.into())
            );
        }
        commit(&mut s, editor.delete())?;
        assert!(s.hyperlinks(1)?.is_empty());
        Ok(())
    }
}
