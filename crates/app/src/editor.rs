use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use sourceview::prelude::*;

/// Called when the user saves (Ctrl+S): gets the buffer contents and a
/// callback to report the outcome, e.g. after uploading over SFTP.
pub type SaveFn = Rc<dyn Fn(String, Box<dyn FnOnce(Result<(), String>)>)>;

/// Open a syntax-highlighted editor tab. `tooltip` is shown on the tab
/// (e.g. the full remote path). With `save`, Ctrl+S saves and the tab title
/// shows a dot while there are unsaved changes.
pub fn open(
    tab_view: &adw::TabView,
    file_name: &str,
    tooltip: Option<&str>,
    contents: &str,
    save: Option<SaveFn>,
) {
    let buffer = sourceview::Buffer::new(None);
    // Loading the text is not an edit the user can undo.
    buffer.begin_irreversible_action();
    buffer.set_text(contents);
    buffer.end_irreversible_action();
    buffer.place_cursor(&buffer.start_iter());
    buffer.set_modified(false);
    buffer.set_highlight_syntax(true);

    let lm = sourceview::LanguageManager::default();
    if let Some(lang) = lm.guess_language(Some(file_name), None) {
        buffer.set_language(Some(&lang));
    }
    apply_scheme(&buffer);

    let view = sourceview::View::builder()
        .buffer(&buffer)
        .monospace(true)
        .show_line_numbers(true)
        .highlight_current_line(true)
        .auto_indent(true)
        .tab_width(4)
        .build();

    let scroller = gtk::ScrolledWindow::builder().child(&view).build();
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&scroller));
    let page = tab_view.append(&toasts);
    page.set_title(file_name);
    if let Some(t) = tooltip {
        page.set_tooltip(&glib::markup_escape_text(t));
    }
    tab_view.set_selected_page(&page);
    view.grab_focus();

    let Some(save) = save else { return };

    let name = file_name.to_owned();
    let p = page.clone();
    buffer.connect_modified_changed(move |b| {
        p.set_title(&if b.is_modified() {
            format!("• {name}")
        } else {
            name.clone()
        });
    });

    // GtkTextBuffer has no change counter; keep one so a save that finishes
    // after further typing does not clear the unsaved-changes dot.
    let revision = Rc::new(Cell::new(0u64));
    let r = revision.clone();
    buffer.connect_changed(move |_| r.set(r.get() + 1));

    let saving = Rc::new(Cell::new(false));
    let keys = gtk::ShortcutController::new();
    let buf = buffer.clone();
    let name = file_name.to_owned();
    keys.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("<Control>s"),
        Some(gtk::CallbackAction::new(move |_, _| {
            if saving.replace(true) {
                return glib::Propagation::Stop;
            }
            let (start, end) = buf.bounds();
            let text = buf.text(&start, &end, true).to_string();
            let at_save = revision.get();
            let (b, t, s, n, r) = (
                buf.clone(),
                toasts.clone(),
                saving.clone(),
                name.clone(),
                revision.clone(),
            );
            save(
                text,
                Box::new(move |result| {
                    s.set(false);
                    match result {
                        Ok(()) => {
                            if r.get() == at_save {
                                b.set_modified(false);
                            }
                            t.add_toast(
                                adw::Toast::builder()
                                    .title(format!("Saved {n}"))
                                    .timeout(2)
                                    .build(),
                            );
                        }
                        Err(e) => t.add_toast(
                            adw::Toast::builder()
                                .title(format!("Could not save {n}: {e}"))
                                .timeout(0)
                                .build(),
                        ),
                    }
                }),
            );
            glib::Propagation::Stop
        })),
    ));
    view.add_controller(keys);
}

/// Follow the system light/dark preference.
fn apply_scheme(buffer: &sourceview::Buffer) {
    let style = adw::StyleManager::default();
    let pick = |dark: bool| {
        sourceview::StyleSchemeManager::default().scheme(if dark {
            "Adwaita-dark"
        } else {
            "Adwaita"
        })
    };
    buffer.set_style_scheme(pick(style.is_dark()).as_ref());
    let buf = buffer.clone();
    style.connect_dark_notify(move |s| buf.set_style_scheme(pick(s.is_dark()).as_ref()));
}
