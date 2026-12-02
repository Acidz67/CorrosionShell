use adw::prelude::*;
use sourceview::prelude::*;

/// Open a syntax-highlighted editor tab. `save` is called with the buffer
/// contents on Ctrl+S (e.g. to upload back over SFTP).
pub fn open(
    tab_view: &adw::TabView,
    file_name: &str,
    contents: &str,
    save: Option<Box<dyn Fn(String)>>,
) {
    let buffer = sourceview::Buffer::new(None);
    buffer.set_text(contents);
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

    if let Some(save) = save {
        let keys = gtk::ShortcutController::new();
        let buf = buffer.clone();
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>s"),
            Some(gtk::CallbackAction::new(move |_, _| {
                let (start, end) = buf.bounds();
                save(buf.text(&start, &end, true).to_string());
                gtk::glib::Propagation::Stop
            })),
        ));
        view.add_controller(keys);
    }

    let scroller = gtk::ScrolledWindow::builder().child(&view).build();
    let page = tab_view.append(&scroller);
    page.set_title(file_name);
    tab_view.set_selected_page(&page);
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
