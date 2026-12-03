//! Meeting notes: a panel next to the recorder with text to read from while
//! recording and to edit on the spot, like the script of a voice-over.
//!
//! `omarchy-meeting-recorder --notes <file>` opens it in the recorder
//! window, and so does the [a] in the corner of the recording page. The paragraph with the
//! cursor is lit and the others are dimmed. Ctrl+↓ and Ctrl+↑, or the buttons
//! above the text, move to the next and the previous paragraph and keep it in
//! the middle; so do ↓ and ↑ while the cursor is not in the text. Every edit
//! is written back to the file, so whoever wrote the notes reads what you
//! meant to say. A recording made with notes open keeps a copy as `notes.md`
//! in its meeting folder, and opening that meeting shows them again.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, glib};

use crate::APP_NAME;

/// The notes in a meeting folder, when they were open as it was recorded.
pub const NOTES_FILE: &str = "notes.md";

/// The notes the [a] button opens when none were open yet in this window: a
/// file of the app's own, emptied each time, so a new window starts blank.
pub fn fresh_notes() -> PathBuf {
    let path = glib::user_data_dir().join(APP_NAME).join("notes.md");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, "");
    path
}

/// The paragraphs of `text` as (start, end) in chars: runs of lines that are
/// not blank, from the first char of the first line to the end of the last.
pub fn paragraphs(text: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    let mut offset = 0;
    for line in text.split('\n') {
        let length = line.chars().count();
        if line.trim().is_empty() {
            found.extend(open.take());
        } else {
            let start = open.map_or(offset, |(start, _)| start);
            open = Some((start, offset + length));
        }
        offset += length + 1;
    }
    found.extend(open);
    found
}

/// The paragraph at char `offset`: the one it is in, else the next one, else the last.
pub fn paragraph_at(paragraphs: &[(usize, usize)], offset: usize) -> Option<usize> {
    paragraphs
        .iter()
        .position(|&(_, end)| offset <= end)
        .or_else(|| paragraphs.len().checked_sub(1))
}

/// The room above the first paragraph and below the last, for a panel showing
/// `visible` pixels of text: half of that, so either one can sit in the middle
/// and even short notes scroll. Notes that fit without scrolling were sometimes
/// not drawn at all while the window had focus.
pub fn room_around(visible: f64) -> i32 {
    if visible <= 0.0 {
        return 160;
    }
    (visible / 2.0).ceil() as i32
}

/// Dims with the text's own colour, so the dimmed paragraphs follow the theme.
fn follow_text_color(view: &gtk::TextView, dim: &gtk::TextTag) {
    let color = view.color();
    dim.set_foreground_rgba(Some(&gdk::RGBA::new(
        color.red(),
        color.green(),
        color.blue(),
        0.28,
    )));
}

/// After a theme switch: gives the dimmed paragraphs of every notes panel
/// under `widget` the new text colour, which no style class can reach.
pub fn follow_theme(widget: &gtk::Widget) {
    if let Some(view) = widget.downcast_ref::<gtk::TextView>()
        && view.has_css_class("notes-text")
        && let Some(dim) = view.buffer().tag_table().lookup("dim")
    {
        follow_text_color(view, &dim);
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        follow_theme(&current);
        child = current.next_sibling();
    }
}

pub struct Notes {
    pub widget: gtk::Box,
    pub close_button: gtk::Button,
    view: gtk::TextView,
    scroller: gtk::ScrolledWindow,
    file_label: gtk::Label,
    position_label: gtk::Label,
    dim: gtk::TextTag,
    path: RefCell<Option<PathBuf>>,
    /// The notes that were open last, for the [a] button to bring back.
    last: RefCell<Option<PathBuf>>,
    /// Set while the file is put in the buffer, so that is not saved again.
    loading: Cell<bool>,
    /// Bumped on every edit; a save only runs when no edit came after it.
    edits: Cell<u64>,
    /// The paragraph that was lit last, to scroll only when the cursor leaves it.
    lit: Cell<Option<usize>>,
    /// The scroll under way, stopped when the next one starts.
    scrolling: RefCell<Option<adw::TimedAnimation>>,
    /// A mouse button is down in the text. Scrolling then would move the text
    /// under the pointer and turn the click into a selection, so it waits.
    pressing: Cell<bool>,
    /// A scroll that waits for the button to come up.
    scroll_waiting: Cell<bool>,
}

impl Notes {
    /// The panel looks like the rest of the app: a heading with the file and the
    /// controls at the top, and the text in a card in the app's own font.
    pub fn new() -> Rc<Self> {
        let view = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            // Room above the first paragraph and below the last, so both can
            // sit in the middle: set to the panel's height once it has one.
            .top_margin(room_around(0.0))
            .bottom_margin(room_around(0.0))
            .pixels_below_lines(4)
            .css_classes(["notes-text"])
            .build();
        let dim = gtk::TextTag::new(Some("dim"));
        view.buffer().tag_table().add(&dim);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&view)
            .build();
        // A column of about 65 characters in the middle, however wide the panel is.
        // After the layout pass: changing the text view while GTK lays it out aborts.
        let weak = view.downgrade();
        scroller.hadjustment().connect_changed(move |adj| {
            let side = ((adj.page_size() - 680.0) / 2.0).max(20.0) as i32;
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                let Some(view) = weak.upgrade() else { return };
                if view.left_margin() != side {
                    view.set_left_margin(side);
                    view.set_right_margin(side);
                }
            });
        });

        // The scroller sits in a card, like the transcript beside it.
        scroller.add_css_class("card");
        scroller.set_overflow(gtk::Overflow::Hidden);

        let file_label = gtk::Label::builder()
            .css_classes(["dim-label"])
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let position_label = gtk::Label::builder()
            .css_classes(["dim-label", "numeric"])
            .margin_end(6)
            .build();
        let button = |icon: &str, tooltip: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tooltip)
                .css_classes(["flat", "circular"])
                .valign(gtk::Align::Center)
                .build()
        };
        let previous_button = button("go-up-symbolic", "Previous paragraph (Ctrl+↑)");
        let next_button = button("go-down-symbolic", "Next paragraph (Ctrl+↓)");
        let close_button = button("window-close-symbolic", "Close the meeting notes");
        // A heading like the app's others, with the controls and the close
        // button at the top, level with the window's own.
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.set_margin_top(8);
        header.set_margin_bottom(10);
        header.set_margin_start(24);
        header.set_margin_end(8);
        header.append(
            &gtk::Label::builder()
                .label("Notes")
                .css_classes(["heading"])
                .build(),
        );
        header.append(&file_label);
        header.append(&position_label);
        header.append(&previous_button);
        header.append(&next_button);
        header.append(&close_button);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.add_css_class("notes");
        widget.set_hexpand(true);
        widget.set_visible(false);
        scroller.set_margin_start(24);
        scroller.set_margin_end(24);
        scroller.set_margin_bottom(24);
        widget.append(&header);
        widget.append(&scroller);

        let notes = Rc::new(Notes {
            widget,
            close_button,
            view,
            scroller,
            file_label,
            position_label,
            dim,
            path: RefCell::default(),
            last: RefCell::default(),
            loading: Cell::new(false),
            edits: Cell::new(0),
            lit: Cell::new(None),
            scrolling: RefCell::default(),
            pressing: Cell::new(false),
            scroll_waiting: Cell::new(false),
        });

        let buttons = gtk::EventControllerLegacy::new();
        let weak = Rc::downgrade(&notes);
        buttons.connect_event(move |_, event| {
            let Some(notes) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match event.event_type() {
                gdk::EventType::ButtonPress => notes.pressing.set(true),
                gdk::EventType::ButtonRelease => {
                    notes.pressing.set(false);
                    if notes.scroll_waiting.replace(false) {
                        notes.recenter_animated();
                    }
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
        notes.view.add_controller(buttons);

        let buffer = notes.view.buffer();
        let weak = Rc::downgrade(&notes);
        buffer.connect_cursor_position_notify(move |_| {
            if let Some(notes) = weak.upgrade() {
                notes.highlight();
            }
        });
        let weak = Rc::downgrade(&notes);
        buffer.connect_changed(move |_| {
            if let Some(notes) = weak.upgrade() {
                notes.highlight();
                notes.save_soon();
            }
        });

        let weak = Rc::downgrade(&notes);
        notes.scroller.vadjustment().connect_changed(move |adj| {
            let room = room_around(adj.page_size());
            let weak = weak.clone();
            // After the layout pass, like the side margins.
            glib::idle_add_local_once(move || {
                if let Some(notes) = weak.upgrade() {
                    if notes.view.top_margin() != room {
                        notes.view.set_top_margin(room);
                        notes.view.set_bottom_margin(room);
                    }
                    notes.recenter();
                }
            });
        });

        for (button, forward) in [(&previous_button, false), (&next_button, true)] {
            let weak = Rc::downgrade(&notes);
            button.connect_clicked(move |_| {
                if let Some(notes) = weak.upgrade() {
                    notes.jump(forward);
                }
            });
        }
        // Global: they work from anywhere in the window, also while the text has no focus.
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Global);
        for (key, forward) in [(gdk::Key::Down, true), (gdk::Key::Up, false)] {
            let weak = Rc::downgrade(&notes);
            let action = gtk::CallbackAction::new(move |_, _| {
                match weak.upgrade() {
                    Some(notes) if notes.widget.is_visible() => notes.jump(forward),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            let trigger = gtk::KeyvalTrigger::new(key, gdk::ModifierType::CONTROL_MASK);
            shortcuts.add_shortcut(gtk::Shortcut::new(Some(trigger), Some(action)));
        }
        notes.widget.add_controller(shortcuts);
        notes
    }

    pub fn is_loaded(&self) -> bool {
        self.path.borrow().is_some()
    }

    /// Puts the notes in `path` in the panel. Returns false when they cannot be read.
    pub fn load(&self, path: &Path) -> bool {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("{APP_NAME}: could not read {}: {err}", path.display());
                return false;
            }
        };
        let buffer = self.view.buffer();
        self.loading.set(true);
        buffer.set_text(&text);
        self.loading.set(false);
        buffer.place_cursor(&buffer.start_iter());
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        self.file_label.set_label(&name);
        self.file_label.set_tooltip_text(Some(&path.display().to_string()));
        *self.path.borrow_mut() = Some(path.to_owned());
        self.lit.set(None);
        self.highlight();
        true
    }

    pub fn unload(&self) {
        *self.last.borrow_mut() = self.path.take();
    }

    /// The file of the notes that are open.
    pub fn path(&self) -> Option<PathBuf> {
        self.path.borrow().clone()
    }

    /// The notes as they stand now, when they are open.
    pub fn text(&self) -> Option<String> {
        self.is_loaded().then(|| {
            let buffer = self.view.buffer();
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), false).to_string()
        })
    }

    /// The notes that were open before the panel was closed.
    pub fn last_path(&self) -> Option<PathBuf> {
        self.last.borrow().clone()
    }

    /// Lights the paragraph with the cursor and dims the rest.
    fn highlight(&self) {
        let buffer = self.view.buffer();
        let (start, end) = buffer.bounds();
        buffer.remove_tag(&self.dim, &start, &end);
        follow_text_color(&self.view, &self.dim);
        let text = buffer.text(&start, &end, false);
        let paragraphs = paragraphs(&text);
        let cursor = usize::try_from(buffer.cursor_position()).unwrap_or(0);
        self.position_label.set_label("");
        if let Some(index) = paragraph_at(&paragraphs, cursor) {
            self.position_label
                .set_label(&format!("{} / {}", index + 1, paragraphs.len()));
            let (from, to) = paragraphs[index];
            buffer.apply_tag(&self.dim, &start, &buffer.iter_at_offset(from as i32));
            buffer.apply_tag(&self.dim, &buffer.iter_at_offset(to as i32), &end);
            if self.lit.replace(Some(index)) != Some(index) {
                if self.pressing.get() {
                    self.scroll_waiting.set(true);
                } else {
                    self.scroll_to(from, to, true);
                }
            }
        }
    }

    /// Scrolls the paragraph from char `from` to `to` to the middle of the panel.
    fn scroll_to(&self, from: usize, to: usize, animate: bool) {
        let buffer = self.view.buffer();
        let top = self.view.iter_location(&buffer.iter_at_offset(from as i32));
        let bottom = self.view.iter_location(&buffer.iter_at_offset(to as i32));
        // Where the paragraph is now, measured from the top of what is visible.
        let (_, top) = self
            .view
            .buffer_to_window_coords(gtk::TextWindowType::Widget, 0, top.y());
        let (_, bottom) = self.view.buffer_to_window_coords(
            gtk::TextWindowType::Widget,
            0,
            bottom.y() + bottom.height(),
        );
        let adj = self.scroller.vadjustment();
        let highest = (adj.upper() - adj.page_size()).max(adj.lower());
        let middle = f64::from(top + bottom) / 2.0;
        let to = (adj.value() + middle - adj.page_size() / 2.0).clamp(adj.lower(), highest);
        if let Some(running) = self.scrolling.take() {
            running.pause();
        }
        if !animate {
            adj.set_value(to);
            return;
        }
        let from = adj.value();
        let target = adw::CallbackAnimationTarget::new(move |value| adj.set_value(value));
        let animation = adw::TimedAnimation::new(&self.scroller, from, to, 240, target);
        animation.play();
        *self.scrolling.borrow_mut() = Some(animation);
    }

    /// Scrolls the lit paragraph to the middle, the way moving to it does.
    fn recenter_animated(&self) {
        let buffer = self.view.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let paragraphs = paragraphs(&text);
        if let Some((from, to)) = self.lit.get().and_then(|index| paragraphs.get(index).copied()) {
            self.scroll_to(from, to, true);
        }
    }

    /// Puts the lit paragraph back in the middle, without animating: after a
    /// new layout, a resize, or when the panel comes on screen.
    fn recenter(&self) {
        if self.pressing.get() {
            return;
        }
        let buffer = self.view.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let paragraphs = paragraphs(&text);
        if let Some((from, to)) = self.lit.get().and_then(|index| paragraphs.get(index).copied()) {
            self.scroll_to(from, to, false);
        }
    }

    /// Moves the cursor to the start of the next or the previous paragraph;
    /// lighting it scrolls it to the middle.
    pub fn jump(&self, forward: bool) {
        let buffer = self.view.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let paragraphs = paragraphs(&text);
        let cursor = usize::try_from(buffer.cursor_position()).unwrap_or(0);
        let Some(index) = paragraph_at(&paragraphs, cursor) else {
            return;
        };
        let target = if forward {
            (index + 1).min(paragraphs.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        buffer.place_cursor(&buffer.iter_at_offset(paragraphs[target].0 as i32));
    }

    /// Writes the text back to the file half a second after the last edit.
    fn save_soon(self: &Rc<Self>) {
        if self.loading.get() {
            return;
        }
        let edit = self.edits.get() + 1;
        self.edits.set(edit);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(500), move || {
            let Some(notes) = weak.upgrade() else {
                return;
            };
            if notes.edits.get() != edit {
                return;
            }
            let Some(path) = notes.path.borrow().clone() else {
                return;
            };
            let buffer = notes.view.buffer();
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
            if let Err(err) = std::fs::write(&path, text.as_str()) {
                eprintln!("{APP_NAME}: could not save {}: {err}", path.display());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_notes_still_scroll_and_any_paragraph_can_be_in_the_middle() {
        // Room above and below of half the visible height each: even a single
        // line is taller than the panel, and the first and last paragraphs
        // can scroll to the middle.
        for visible in [300.0, 834.0, 1400.0] {
            let room = room_around(visible);
            assert!(f64::from(2 * room) >= visible, "{visible}: {room}");
            assert!(f64::from(room) >= visible / 2.0 - 1.0, "{visible}: {room}");
        }
        // Before the panel has a size, keep some room.
        assert!(room_around(0.0) > 0);
    }

    #[test]
    fn paragraphs_are_runs_of_lines_between_blank_ones() {
        let script = "Het veld is weg.\nEven uitleggen waarom.\n\n  \nVroeger wél.\n";
        let found = paragraphs(script);
        assert_eq!(found, vec![(0, 39), (44, 56)]);
        let chars: Vec<char> = script.chars().collect();
        let text = |(start, end): (usize, usize)| chars[start..end].iter().collect::<String>();
        assert_eq!(text(found[0]), "Het veld is weg.\nEven uitleggen waarom.");
        assert_eq!(text(found[1]), "Vroeger wél.");
        assert!(paragraphs("\n \n").is_empty());
    }

    #[test]
    fn the_cursor_in_a_blank_line_belongs_to_the_next_paragraph() {
        let found = paragraphs("Een.\n\nTwee.\n\nDrie.");
        assert_eq!(paragraph_at(&found, 0), Some(0));
        assert_eq!(paragraph_at(&found, 4), Some(0));
        assert_eq!(paragraph_at(&found, 5), Some(1));
        assert_eq!(paragraph_at(&found, 99), Some(2));
        assert_eq!(paragraph_at(&[], 3), None);
    }
}
