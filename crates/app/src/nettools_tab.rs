//! "Network tools" tab: ping, a TCP port scanner, DNS lookup and this
//! computer's network setup, each on its own page of a view switcher.
//!
//! The work runs on the shared tokio runtime and reports back over a
//! channel. Every run bumps a generation counter, so output from a run that
//! was stopped (or replaced by a new one) is dropped.

use std::cell::{Cell, RefCell};
use std::net::IpAddr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use corrosion_nettools::{
    self as net, COMMON_PORTS, NetInfo, PingMethod, PingReply, PingStats, Pinger, PortResult,
    PortState,
};
use gtk::glib;

/// Widget name of the network tools page.
pub const NETTOOLS_PAGE_NAME: &str = "network-tools";

/// Port timed instead of ICMP when the system does not allow ICMP and no
/// port is known for the host.
const DEFAULT_TCP_PING_PORT: u16 = 443;
/// Ports checked at once by the scanner.
const SCAN_PARALLEL: usize = 128;

/// Open the network tools tab, or bring the open one forward. `target` is a
/// host (and port) to fill in, usually the selected session's server.
pub fn open(tab_view: &adw::TabView, target: Option<(String, u16)>) {
    let existing = (0..tab_view.n_pages())
        .map(|i| tab_view.nth_page(i))
        .find(|p| p.child().widget_name() == NETTOOLS_PAGE_NAME);
    let page = match existing {
        Some(page) => page,
        None => build(tab_view),
    };
    tab_view.set_selected_page(&page);
    if let Some((host, port)) = target {
        let _ = page.child().activate_action(
            "tools.set-target",
            Some(&(host, u32::from(port)).to_variant()),
        );
    }
}

fn build(tab_view: &adw::TabView) -> adw::TabPage {
    let stack = adw::ViewStack::new();
    stack.set_vexpand(true);
    // One host shared by every tool, so switching tools keeps it.
    let host = gtk::EntryBuffer::default();
    let ping = PingView::new(&host);
    let scan = ScanView::new(&host);
    let dns = DnsView::new(&host);
    let info = InfoView::new();
    stack
        .add_titled(&ping.root, Some("ping"), "Ping")
        .set_icon_name(Some("network-transmit-receive-symbolic"));
    stack
        .add_titled(&scan.root, Some("scan"), "Port scan")
        .set_icon_name(Some("system-search-symbolic"));
    stack
        .add_titled(&dns.root, Some("dns"), "DNS lookup")
        .set_icon_name(Some("network-server-symbolic"));
    stack
        .add_titled(&info.root, Some("info"), "Network info")
        .set_icon_name(Some("network-wired-symbolic"));

    let switcher = adw::ViewSwitcher::builder()
        .stack(&stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .halign(gtk::Align::Center)
        .margin_top(6)
        .margin_bottom(6)
        .build();

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.set_widget_name(NETTOOLS_PAGE_NAME);
    root.append(&switcher);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    root.append(&stack);

    // Filled in from the selected session when the tab is opened.
    let actions = gtk::gio::SimpleActionGroup::new();
    let set_target =
        gtk::gio::SimpleAction::new("set-target", Some(&<(String, u32)>::static_variant_type()));
    let p = Rc::downgrade(&ping.0);
    set_target.connect_activate(move |_, arg| {
        let Some((target, port)) = arg.and_then(|v| v.get::<(String, u32)>()) else {
            return;
        };
        host.set_text(&target);
        if let Some(p) = p.upgrade() {
            p.tcp_port
                .set(u16::try_from(port).unwrap_or(DEFAULT_TCP_PING_PORT));
        }
    });
    actions.add_action(&set_target);
    root.insert_action_group("tools", Some(&actions));

    let page = tab_view.append(&root);
    page.set_title("Network tools");
    page.set_icon(Some(&gtk::gio::ThemedIcon::new(
        "network-workgroup-symbolic",
    )));

    // The views live as long as the page; stop anything running when it
    // closes.
    let handler = Rc::new(Cell::new(None));
    let h = handler.clone();
    let closing_page = page.clone();
    let owned = RefCell::new(Some((ping, scan, dns, info)));
    let id = tab_view.connect_close_page(move |tv, closing| {
        if *closing == closing_page {
            if let Some((ping, scan, dns, _info)) = owned.borrow_mut().take() {
                ping.stop();
                scan.stop();
                dns.job.next();
            }
            if let Some(id) = h.take() {
                tv.disconnect(id);
            }
        }
        glib::Propagation::Proceed
    });
    handler.set(Some(id));
    page
}

// ---------------------------------------------------------------------------
// Shared bits

fn host_entry(buffer: &gtk::EntryBuffer) -> gtk::Entry {
    gtk::Entry::builder()
        .buffer(buffer)
        .placeholder_text("Host name or address")
        .hexpand(true)
        .build()
}

fn toolbar() -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    b.set_margin_top(12);
    b.set_margin_start(12);
    b.set_margin_end(12);
    b
}

fn labelled(text: &str, widget: &impl IsA<gtk::Widget>) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    b.append(&gtk::Label::new(Some(text)));
    b.append(widget);
    b
}

/// Start/Stop button: suggested while idle, destructive while running.
fn set_running(button: &gtk::Button, running: bool) {
    button.set_label(if running { "Stop" } else { "Start" });
    if running {
        button.remove_css_class("suggested-action");
        button.add_css_class("destructive-action");
    } else {
        button.remove_css_class("destructive-action");
        button.add_css_class("suggested-action");
    }
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

/// A task on the tokio runtime and the generation it belongs to.
#[derive(Default)]
struct Job {
    task: RefCell<Option<tokio::task::AbortHandle>>,
    generation: Cell<u64>,
}

impl Job {
    /// Stop the current run; returns the generation for the next one.
    fn next(&self) -> u64 {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.generation.set(self.generation.get() + 1);
        self.generation.get()
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.get() == generation
    }

    fn running(&self) -> bool {
        self.task.borrow().is_some()
    }
}

// ---------------------------------------------------------------------------
// Ping

enum PingEvent {
    Started {
        addr: IpAddr,
        method: PingMethod,
    },
    Reply {
        seq: u16,
        result: Result<Option<PingReply>, String>,
    },
    Failed(String),
}

struct PingInner {
    root: gtk::Box,
    host: gtk::Entry,
    count: gtk::SpinButton,
    interval: gtk::SpinButton,
    button: gtk::Button,
    summary: gtk::Label,
    log: gtk::TextView,
    /// Port timed when ICMP is not allowed.
    tcp_port: Cell<u16>,
    stats: RefCell<PingStats>,
    job: Job,
}

#[derive(Clone)]
struct PingView(Rc<PingInner>);

impl std::ops::Deref for PingView {
    type Target = PingInner;
    fn deref(&self) -> &PingInner {
        &self.0
    }
}

impl PingView {
    fn new(buffer: &gtk::EntryBuffer) -> PingView {
        let host = host_entry(buffer);
        host.set_tooltip_text(Some(
            "Add :port (example.com:443) to time TCP connections to that port instead of ICMP",
        ));
        let count = gtk::SpinButton::with_range(0.0, 100_000.0, 1.0);
        count.set_value(4.0);
        count.set_tooltip_text(Some("Number of pings; 0 keeps going until stopped"));
        let interval = gtk::SpinButton::with_range(0.2, 60.0, 0.5);
        interval.set_digits(1);
        interval.set_value(1.0);
        let button = gtk::Button::new();
        set_running(&button, false);

        let bar = toolbar();
        bar.append(&host);
        bar.append(&labelled("Count", &count));
        bar.append(&labelled("Every (s)", &interval));
        bar.append(&button);

        let summary = gtk::Label::builder()
            .xalign(0.0)
            .margin_start(12)
            .margin_end(12)
            .selectable(true)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();

        let log = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(6)
            .bottom_margin(6)
            .left_margin(8)
            .right_margin(8)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&log)
            .vexpand(true)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .css_classes(["card"])
            .build();

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.append(&bar);
        root.append(&summary);
        root.append(&scroller);

        let view = PingView(Rc::new(PingInner {
            root,
            host: host.clone(),
            count,
            interval,
            button: button.clone(),
            summary,
            log,
            tcp_port: Cell::new(DEFAULT_TCP_PING_PORT),
            stats: RefCell::default(),
            job: Job::default(),
        }));
        let weak = Rc::downgrade(&view.0);
        button.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                PingView(v).toggle();
            }
        });
        let weak = Rc::downgrade(&view.0);
        host.connect_activate(move |_| {
            if let Some(v) = weak.upgrade() {
                let v = PingView(v);
                if !v.job.running() {
                    v.start();
                }
            }
        });
        view
    }

    fn toggle(&self) {
        if self.job.running() {
            self.stop();
        } else {
            self.start();
        }
    }

    fn stop(&self) {
        let was_running = self.job.running();
        self.job.next();
        set_running(&self.button, false);
        if was_running {
            self.append("Stopped.");
            self.show_summary(true);
        }
    }

    fn append(&self, line: &str) {
        let buf = self.log.buffer();
        let mut end = buf.end_iter();
        buf.insert(&mut end, &format!("{line}\n"));
        let mark = buf.create_mark(None, &buf.end_iter(), false);
        self.log.scroll_mark_onscreen(&mark);
        buf.delete_mark(&mark);
    }

    fn start(&self) {
        let target = self.host.text().to_string();
        let (host, port) = net::split_host_port(&target);
        let host = net::clean_host(host).to_string();
        if host.is_empty() {
            self.host.grab_focus();
            return;
        }
        let count = self.count.value_as_int().max(0) as u32;
        let interval = Duration::from_secs_f64(self.interval.value());
        let fallback_port = self.tcp_port.get();
        let generation = self.job.next();
        self.log.buffer().set_text("");
        self.stats.replace(PingStats::default());
        self.summary.set_text("");
        set_running(&self.button, true);
        self.append(&format!("Looking up {host}…"));

        let (tx, rx) = async_channel::unbounded::<PingEvent>();
        let task = crate::runtime().spawn(async move {
            let addr = match net::resolve(&host).await {
                Ok(ips) => ips[0],
                Err(e) => {
                    let _ = tx.send(PingEvent::Failed(e.to_string())).await;
                    return;
                }
            };
            let pinger = match port {
                Some(p) => Pinger::tcp(addr, p),
                None => Pinger::new(addr, fallback_port),
            };
            let _ = tx
                .send(PingEvent::Started {
                    addr,
                    method: pinger.method(),
                })
                .await;
            let timeout = interval.max(Duration::from_secs(2));
            let mut seq: u16 = 0;
            let mut sent: u32 = 0;
            while count == 0 || sent < count {
                seq = seq.wrapping_add(1);
                sent += 1;
                let started = Instant::now();
                let result = pinger.ping(seq, timeout).await.map_err(|e| e.to_string());
                if tx.send(PingEvent::Reply { seq, result }).await.is_err() {
                    return;
                }
                if count == 0 || sent < count {
                    tokio::time::sleep(interval.saturating_sub(started.elapsed())).await;
                }
            }
        });
        self.job.task.replace(Some(task.abort_handle()));

        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let mut addr = None;
            while let Ok(event) = rx.recv().await {
                let Some(v) = weak.upgrade().map(PingView) else {
                    return;
                };
                if !v.job.is_current(generation) {
                    return;
                }
                v.on_event(event, &mut addr);
            }
            // The task finished on its own.
            if let Some(v) = weak.upgrade().map(PingView)
                && v.job.is_current(generation)
                && v.job.running()
            {
                v.job.task.replace(None);
                set_running(&v.button, false);
                v.show_summary(true);
            }
        });
    }

    fn on_event(&self, event: PingEvent, addr: &mut Option<IpAddr>) {
        match event {
            PingEvent::Started { addr: a, method } => {
                *addr = Some(a);
                match method {
                    PingMethod::Icmp => self.append(&format!("PING {a} (ICMP echo)")),
                    PingMethod::Tcp(port) => self.append(&format!(
                        "PING {a} (timing TCP connections to port {port}{})",
                        if self.host.text().contains(&format!(":{port}")) {
                            String::new()
                        } else {
                            "; this system does not allow ICMP ping".to_string()
                        }
                    )),
                }
            }
            PingEvent::Reply { seq, result } => {
                let a = addr.map(|a| a.to_string()).unwrap_or_default();
                match &result {
                    Ok(Some(r)) if r.bytes > 0 => self.append(&format!(
                        "{} bytes from {a}: seq={seq} time={}",
                        r.bytes,
                        ms(r.rtt)
                    )),
                    Ok(Some(r)) => self.append(&format!("{a}: seq={seq} time={}", ms(r.rtt))),
                    Ok(None) => self.append(&format!("seq={seq}: no answer (timed out)")),
                    Err(e) => self.append(&format!("seq={seq}: {e}")),
                }
                self.stats
                    .borrow_mut()
                    .record(result.ok().flatten().as_ref());
                self.show_summary(false);
            }
            PingEvent::Failed(e) => {
                self.append(&format!("Could not look up the host: {e}"));
                self.job.task.replace(None);
                set_running(&self.button, false);
            }
        }
    }

    fn show_summary(&self, finished: bool) {
        let s = self.stats.borrow();
        if s.sent == 0 {
            return;
        }
        let mut text = format!(
            "{} sent, {} received, {:.0}% lost",
            s.sent,
            s.received,
            s.loss_percent()
        );
        if let Some((min, avg, max)) = s.min_avg_max() {
            text.push_str(&format!(
                " · round trip min {} / avg {} / max {}",
                ms(min),
                ms(avg),
                ms(max)
            ));
        }
        if finished {
            self.append(&format!("--- {text}"));
        }
        self.summary.set_text(&text);
    }
}

// ---------------------------------------------------------------------------
// Port scan

const PRESETS: &[(&str, &str)] = &[
    ("Common ports", ""),
    ("Well-known (1–1024)", "1-1024"),
    ("All (1–65535)", "1-65535"),
];

enum ScanEvent {
    Started { addr: IpAddr, total: usize },
    Result(PortResult),
    Failed(String),
}

struct ScanInner {
    root: gtk::Box,
    host: gtk::Entry,
    ports: gtk::Entry,
    timeout: gtk::SpinButton,
    button: gtk::Button,
    progress: gtk::ProgressBar,
    summary: gtk::Label,
    list: gtk::ListBox,
    /// Open ports shown in the list, in order.
    shown: RefCell<Vec<u16>>,
    counts: Cell<(usize, usize, usize)>,
    total: Cell<usize>,
    job: Job,
}

#[derive(Clone)]
struct ScanView(Rc<ScanInner>);

impl std::ops::Deref for ScanView {
    type Target = ScanInner;
    fn deref(&self) -> &ScanInner {
        &self.0
    }
}

fn common_ports_spec() -> String {
    COMMON_PORTS
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl ScanView {
    fn new(buffer: &gtk::EntryBuffer) -> ScanView {
        let host = host_entry(buffer);
        let ports = gtk::Entry::builder()
            .text(common_ports_spec())
            .placeholder_text("Ports, e.g. 22, 80, 8000-8100")
            .hexpand(true)
            .build();
        let names: Vec<&str> = PRESETS.iter().map(|(n, _)| *n).collect();
        let preset = gtk::DropDown::from_strings(&names);
        preset.set_tooltip_text(Some("Fill in a set of ports"));
        let p = ports.clone();
        preset.connect_selected_notify(move |d| {
            let i = d.selected() as usize;
            match PRESETS.get(i) {
                Some((_, "")) => p.set_text(&common_ports_spec()),
                Some((_, spec)) => p.set_text(spec),
                None => {}
            }
        });
        let timeout = gtk::SpinButton::with_range(100.0, 10_000.0, 100.0);
        timeout.set_value(800.0);
        timeout.set_tooltip_text(Some(
            "How long to wait for each port before calling it filtered",
        ));
        let button = gtk::Button::new();
        set_running(&button, false);

        let bar = toolbar();
        bar.append(&host);
        bar.append(&button);
        let bar2 = toolbar();
        bar2.set_margin_top(0);
        bar2.append(&preset);
        bar2.append(&ports);
        bar2.append(&labelled("Timeout (ms)", &timeout));

        let progress = gtk::ProgressBar::builder()
            .show_text(true)
            .margin_start(12)
            .margin_end(12)
            .visible(false)
            .build();
        let summary = gtk::Label::builder()
            .xalign(0.0)
            .margin_start(12)
            .margin_end(12)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .valign(gtk::Align::Start)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .build();
        list.set_placeholder(Some(
            &gtk::Label::builder()
                .label("Open ports show up here")
                .css_classes(["dim-label"])
                .margin_top(18)
                .margin_bottom(18)
                .build(),
        ));
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.append(&bar);
        root.append(&bar2);
        root.append(&progress);
        root.append(&summary);
        root.append(&scroller);

        let view = ScanView(Rc::new(ScanInner {
            root,
            host: host.clone(),
            ports,
            timeout,
            button: button.clone(),
            progress,
            summary,
            list,
            shown: RefCell::default(),
            counts: Cell::new((0, 0, 0)),
            total: Cell::new(0),
            job: Job::default(),
        }));
        let weak = Rc::downgrade(&view.0);
        button.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade().map(ScanView) {
                if v.job.running() {
                    v.stop();
                } else {
                    v.start();
                }
            }
        });
        let weak = Rc::downgrade(&view.0);
        host.connect_activate(move |_| {
            if let Some(v) = weak.upgrade().map(ScanView)
                && !v.job.running()
            {
                v.start();
            }
        });
        view
    }

    fn stop(&self) {
        let was_running = self.job.running();
        self.job.next();
        set_running(&self.button, false);
        if was_running {
            self.show_summary("Stopped");
        }
    }

    fn clear(&self) {
        self.list.remove_all();
        self.shown.borrow_mut().clear();
        self.counts.set((0, 0, 0));
        self.total.set(0);
        self.progress.set_fraction(0.0);
        self.progress.set_text(None);
    }

    fn start(&self) {
        let host = net::clean_host(net::split_host_port(&self.host.text()).0).to_string();
        if host.is_empty() {
            self.host.grab_focus();
            return;
        }
        let ports = match net::parse_ports(&self.ports.text()) {
            Ok(p) => p,
            Err(e) => {
                self.summary.set_text(&e);
                self.ports.grab_focus();
                return;
            }
        };
        let timeout = Duration::from_millis(self.timeout.value_as_int().max(1) as u64);
        let generation = self.job.next();
        self.clear();
        self.summary.set_text(&format!("Looking up {host}…"));
        self.progress.set_visible(true);
        set_running(&self.button, true);

        let (tx, rx) = async_channel::unbounded::<ScanEvent>();
        let task = crate::runtime().spawn(async move {
            let addr = match net::resolve(&host).await {
                Ok(ips) => ips[0],
                Err(e) => {
                    let _ = tx.send(ScanEvent::Failed(e.to_string())).await;
                    return;
                }
            };
            let _ = tx
                .send(ScanEvent::Started {
                    addr,
                    total: ports.len(),
                })
                .await;
            net::scan::scan(addr, ports, timeout, SCAN_PARALLEL, |r| {
                let _ = tx.try_send(ScanEvent::Result(r));
            })
            .await;
        });
        self.job.task.replace(Some(task.abort_handle()));

        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let mut addr = None;
            while let Ok(event) = rx.recv().await {
                let Some(v) = weak.upgrade().map(ScanView) else {
                    return;
                };
                if !v.job.is_current(generation) {
                    return;
                }
                match event {
                    ScanEvent::Started { addr: a, total } => {
                        addr = Some(a);
                        v.total.set(total);
                        v.show_summary(&format!("Scanning {a}"));
                    }
                    ScanEvent::Result(r) => v.on_result(r, addr),
                    ScanEvent::Failed(e) => {
                        v.summary
                            .set_text(&format!("Could not look up the host: {e}"));
                        v.progress.set_visible(false);
                    }
                }
            }
            if let Some(v) = weak.upgrade().map(ScanView)
                && v.job.is_current(generation)
                && v.job.running()
            {
                v.job.task.replace(None);
                set_running(&v.button, false);
                if v.total.get() > 0 {
                    v.show_summary(&format!(
                        "Done: {}",
                        addr.map(|a| a.to_string()).unwrap_or_default()
                    ));
                }
            }
        });
    }

    fn on_result(&self, r: PortResult, addr: Option<IpAddr>) {
        let (mut open, mut closed, mut filtered) = self.counts.get();
        match r.state {
            PortState::Open => open += 1,
            PortState::Closed => closed += 1,
            PortState::Filtered => filtered += 1,
        }
        self.counts.set((open, closed, filtered));
        let done = open + closed + filtered;
        let total = self.total.get().max(1);
        self.progress.set_fraction(done as f64 / total as f64);
        self.progress
            .set_text(Some(&format!("{done} of {total} checked")));
        if done % 64 == 0 || done == total {
            self.show_summary(&format!(
                "Scanning {}",
                addr.map(|a| a.to_string()).unwrap_or_default()
            ));
        }
        if r.state != PortState::Open {
            return;
        }

        let title = match net::service_name(r.port) {
            Some(name) => format!("{}/tcp · {name}", r.port),
            None => format!("{}/tcp", r.port),
        };
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(match r.rtt {
                Some(rtt) => format!("Open · answered in {}", ms(rtt)),
                None => "Open".to_string(),
            })
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("emblem-ok-symbolic"));
        let mut shown = self.shown.borrow_mut();
        let pos = shown.partition_point(|p| *p < r.port);
        shown.insert(pos, r.port);
        self.list.insert(&row, pos as i32);
    }

    fn show_summary(&self, prefix: &str) {
        let (open, closed, filtered) = self.counts.get();
        self.summary.set_text(&format!(
            "{prefix}: {open} open, {closed} closed, {filtered} filtered (no answer)"
        ));
    }
}

// ---------------------------------------------------------------------------
// DNS lookup

struct DnsInner {
    root: gtk::Box,
    host: gtk::Entry,
    status: gtk::Label,
    list: gtk::ListBox,
    job: Job,
}

#[derive(Clone)]
struct DnsView(Rc<DnsInner>);

impl std::ops::Deref for DnsView {
    type Target = DnsInner;
    fn deref(&self) -> &DnsInner {
        &self.0
    }
}

impl DnsView {
    fn new(buffer: &gtk::EntryBuffer) -> DnsView {
        let host = host_entry(buffer);
        let button = gtk::Button::builder()
            .label("Look up")
            .css_classes(["suggested-action"])
            .build();
        let bar = toolbar();
        bar.append(&host);
        bar.append(&button);

        let status = gtk::Label::builder()
            .xalign(0.0)
            .margin_start(12)
            .margin_end(12)
            .wrap(true)
            .css_classes(["dim-label"])
            .label("Finds a name's addresses, and the names those addresses point back to")
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .valign(gtk::Align::Start)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .visible(false)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.append(&bar);
        root.append(&status);
        root.append(&scroller);

        let view = DnsView(Rc::new(DnsInner {
            root,
            host: host.clone(),
            status,
            list,
            job: Job::default(),
        }));
        let weak = Rc::downgrade(&view.0);
        button.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                DnsView(v).lookup();
            }
        });
        let weak = Rc::downgrade(&view.0);
        host.connect_activate(move |_| {
            if let Some(v) = weak.upgrade() {
                DnsView(v).lookup();
            }
        });
        view
    }

    fn lookup(&self) {
        let host = net::clean_host(net::split_host_port(&self.host.text()).0).to_string();
        if host.is_empty() {
            self.host.grab_focus();
            return;
        }
        let generation = self.job.next();
        self.list.remove_all();
        self.list.set_visible(false);
        self.status.set_text(&format!("Looking up {host}…"));

        let task = crate::runtime().spawn(async move {
            let started = Instant::now();
            let ips = net::resolve(&host).await?;
            let elapsed = started.elapsed();
            let mut out = Vec::with_capacity(ips.len());
            for ip in ips {
                out.push((ip, net::reverse(ip).await.ok().flatten()));
            }
            Ok::<_, std::io::Error>((out, elapsed))
        });
        self.job.task.replace(Some(task.abort_handle()));
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let Ok(result) = task.await else { return };
            let Some(v) = weak.upgrade().map(DnsView) else {
                return;
            };
            if !v.job.is_current(generation) {
                return;
            }
            v.job.task.replace(None);
            match result {
                Err(e) => v.status.set_text(&format!("Lookup failed: {e}")),
                Ok((answers, elapsed)) => {
                    v.status.set_text(&format!(
                        "{} address{} in {}",
                        answers.len(),
                        if answers.len() == 1 { "" } else { "es" },
                        ms(elapsed)
                    ));
                    for (ip, name) in answers {
                        let row = adw::ActionRow::builder()
                            .title(ip.to_string())
                            .title_selectable(true)
                            .subtitle(match &name {
                                Some(n) => format!("{} · reverse: {n}", family(ip)),
                                None => format!("{} · no reverse name", family(ip)),
                            })
                            .subtitle_selectable(true)
                            .build();
                        v.list.append(&row);
                    }
                    v.list.set_visible(true);
                }
            }
        });
    }
}

fn family(ip: IpAddr) -> &'static str {
    if ip.is_ipv4() { "IPv4" } else { "IPv6" }
}

// ---------------------------------------------------------------------------
// Network info

struct InfoInner {
    root: gtk::Box,
    page: adw::PreferencesPage,
    groups: RefCell<Vec<adw::PreferencesGroup>>,
}

#[derive(Clone)]
struct InfoView(Rc<InfoInner>);

impl InfoView {
    fn new() -> InfoView {
        let refresh = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Refresh")
            .halign(gtk::Align::End)
            .build();
        let bar = toolbar();
        bar.set_halign(gtk::Align::End);
        bar.append(&refresh);
        let page = adw::PreferencesPage::new();
        page.set_vexpand(true);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&bar);
        root.append(&page);

        let view = InfoView(Rc::new(InfoInner {
            root,
            page,
            groups: RefCell::default(),
        }));
        let weak = Rc::downgrade(&view.0);
        refresh.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                InfoView(v).refresh();
            }
        });
        // Fill in when first shown, and again each time the page comes back.
        let weak = Rc::downgrade(&view.0);
        view.0.root.connect_map(move |_| {
            if let Some(v) = weak.upgrade() {
                InfoView(v).refresh();
            }
        });
        view
    }

    fn refresh(&self) {
        let info = net::network_info();
        for g in self.0.groups.borrow_mut().drain(..) {
            self.0.page.remove(&g);
        }
        for g in groups(&info) {
            self.0.page.add(&g);
            self.0.groups.borrow_mut().push(g);
        }
    }
}

impl std::ops::Deref for InfoView {
    type Target = InfoInner;
    fn deref(&self) -> &InfoInner {
        &self.0
    }
}

fn info_row(title: &str, value: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .title(title)
        .subtitle(if value.is_empty() { "—" } else { value })
        .subtitle_selectable(true)
        .css_classes(["property"])
        .build()
}

fn join<T: ToString>(items: impl IntoIterator<Item = T>, sep: &str) -> String {
    items
        .into_iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(sep)
}

fn groups(info: &NetInfo) -> Vec<adw::PreferencesGroup> {
    let mut out = Vec::new();

    let general = adw::PreferencesGroup::builder()
        .title("This computer")
        .build();
    general.add(&info_row(
        "Host name",
        info.hostname.as_deref().unwrap_or_default(),
    ));
    general.add(&info_row(
        "Default gateway",
        &join(
            info.gateways
                .iter()
                .map(|g| format!("{} via {}", g.addr, g.interface)),
            "\n",
        ),
    ));
    general.add(&info_row("DNS servers", &join(&info.dns_servers, "\n")));
    if !info.dns_search.is_empty() {
        general.add(&info_row("Search domains", &info.dns_search.join(", ")));
    }
    out.push(general);

    for iface in &info.interfaces {
        let state = if iface.up { "Up" } else { "Down" };
        let mut desc = state.to_string();
        if iface.loopback {
            desc.push_str(" · loopback");
        }
        if let Some(speed) = iface.speed_mbps {
            desc.push_str(&format!(" · {speed} Mb/s"));
        }
        if let Some(mtu) = iface.mtu {
            desc.push_str(&format!(" · MTU {mtu}"));
        }
        let group = adw::PreferencesGroup::builder()
            .title(glib::markup_escape_text(&iface.name).as_str())
            .description(desc)
            .build();
        if !iface.ipv4.is_empty() {
            group.add(&info_row(
                "IPv4",
                &join(iface.ipv4.iter().map(|(a, p)| format!("{a}/{p}")), "\n"),
            ));
        }
        if !iface.ipv6.is_empty() {
            group.add(&info_row(
                "IPv6",
                &join(iface.ipv6.iter().map(|(a, p)| format!("{a}/{p}")), "\n"),
            ));
        }
        if let Some(mac) = &iface.mac {
            group.add(&info_row("MAC address", mac));
        }
        if iface.ipv4.is_empty() && iface.ipv6.is_empty() && iface.mac.is_none() {
            group.add(&info_row("Addresses", "None"));
        }
        out.push(group);
    }
    out
}
