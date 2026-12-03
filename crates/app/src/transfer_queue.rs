//! Transfer queue of a file panel.
//!
//! Every upload and download goes through the queue of the panel it was
//! started from. Folders are expanded into one entry per file, so each file
//! shows its own progress and can be paused, cancelled or retried on its
//! own. A strip at the bottom of the panel sums the queue up (overall
//! progress, speed and time left) and opens the full list.
//!
//! Pausing stops a file where it is; resuming continues from that byte
//! (SFTP seeks, FTP uses `REST`/`APPE`) instead of starting over. Retrying a
//! failed file resumes the same way. When the session disconnects, running
//! files wait and carry on by themselves after a reconnect.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use corrosion_core::{EntryKind, Error, RemoteFs};
use gtk::glib;

use crate::file_panel::{human_size, join};

/// How often running transfers refresh their progress.
const TICK: Duration = Duration::from_millis(250);
/// Speeds are averaged over this window.
const RATE_WINDOW: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Queued,
    Running,
    /// Paused by the user.
    Paused,
    /// Interrupted by a disconnect; resumes after a reconnect.
    Waiting,
    Done,
    Failed(String),
}

impl State {
    /// Still has work to do (or is waiting to).
    fn is_open(&self) -> bool {
        matches!(self, State::Queued | State::Running | State::Waiting)
    }
}

/// What the queue tells its panel.
pub enum Event {
    /// Every file of the batch has finished, successfully or not.
    Finished {
        uploaded: usize,
        downloaded: usize,
        failed: usize,
    },
    /// Preparing a transfer failed (e.g. a folder could not be listed).
    Error(String, Error),
}

/// One file to copy, as found by [`plan_upload`] / [`plan_download`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub dir: Direction,
    pub local: PathBuf,
    pub remote: String,
    pub size: u64,
}

/// A remote item to download, and where it goes.
pub struct DownloadItem {
    pub remote: String,
    pub kind: EntryKind,
    pub size: u64,
    pub local: PathBuf,
}

/// Transfer speed over a sliding window of progress samples.
#[derive(Default)]
pub struct Meter {
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    pub fn reset(&mut self) {
        self.samples.clear();
    }

    pub fn sample(&mut self, at: Instant, bytes: u64) {
        // A restart (e.g. a resume that fell back to 0) invalidates history.
        if self.samples.back().is_some_and(|&(_, b)| bytes < b) {
            self.samples.clear();
        }
        self.samples.push_back((at, bytes));
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|&(t, _)| at.duration_since(t) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// Bytes per second, once there is at least half a second of history.
    pub fn rate(&self) -> Option<f64> {
        let (&(t0, b0), &(t1, b1)) = (self.samples.front()?, self.samples.back()?);
        let secs = t1.duration_since(t0).as_secs_f64();
        (secs >= 0.5).then(|| (b1 - b0) as f64 / secs)
    }
}

/// "12 s", "4 min", "1 h 5 min".
pub fn format_eta(secs: f64) -> String {
    let s = secs.ceil().max(1.0) as u64;
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

pub fn format_rate(bytes_per_sec: f64) -> String {
    format!("{}/s", human_size(bytes_per_sec.max(0.0) as u64))
}

/// The byte to resume from: what the earlier attempt reported done, unless
/// the partial file turned out shorter.
pub fn resume_offset(reported: u64, partial_len: Option<u64>) -> u64 {
    partial_len.map_or(0, |len| len.min(reported))
}

type EventFn = Box<dyn Fn(Event)>;

struct Row {
    root: gtk::ListBoxRow,
    title: gtk::Label,
    status: gtk::Label,
    bar: gtk::ProgressBar,
    /// Pause, resume or retry, depending on the state.
    action: gtk::Button,
    remove: gtk::Button,
}

struct Job {
    dir: Direction,
    local: PathBuf,
    remote: String,
    name: String,
    size: Cell<u64>,
    /// Bytes copied so far, updated from the tokio side.
    done: Arc<AtomicU64>,
    state: RefCell<State>,
    task: RefCell<Option<tokio::task::AbortHandle>>,
    /// Bumped whenever a run is stopped or started, so a stale finish is ignored.
    attempt: Cell<u64>,
    /// An earlier run got going, so the next one may resume.
    started: Cell<bool>,
    meter: RefCell<Meter>,
    row: Row,
}

impl Job {
    fn state(&self) -> State {
        self.state.borrow().clone()
    }

    /// Stop the running copy, if any.
    fn stop(&self) {
        self.attempt.set(self.attempt.get() + 1);
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.meter.borrow_mut().reset();
    }

    fn set_state(&self, s: State) {
        self.state.replace(s);
        self.refresh_row();
    }

    fn refresh_row(&self) {
        let state = self.state();
        let size = self.size.get();
        let done = self.done.load(Ordering::Relaxed).min(size.max(1));
        let amount = if size > 0 {
            format!("{} of {}", human_size(done), human_size(size))
        } else {
            human_size(done)
        };
        let text = match &state {
            State::Queued => "Queued".to_owned(),
            State::Running => match self.meter.borrow().rate() {
                Some(r) if r > 0.0 => {
                    let left = size.saturating_sub(done) as f64 / r;
                    format!("{amount} · {} · {} left", format_rate(r), format_eta(left))
                }
                _ => amount,
            },
            State::Paused => format!("Paused · {amount}"),
            State::Waiting => format!("Waiting for the connection · {amount}"),
            State::Done => format!("Done · {}", human_size(size.max(done))),
            State::Failed(e) => format!("Failed: {e}"),
        };
        self.row.status.set_text(&text);
        self.row.status.set_tooltip_text(Some(&text));
        self.row.bar.set_fraction(match state {
            State::Done => 1.0,
            _ if size > 0 => done as f64 / size as f64,
            _ => 0.0,
        });
        // One button whose job follows the state, so rows line up.
        let (icon, tip) = match state {
            State::Paused => ("media-playback-start-symbolic", "Resume"),
            State::Failed(_) => ("view-refresh-symbolic", "Retry"),
            State::Done => ("object-select-symbolic", "Finished"),
            _ => ("media-playback-pause-symbolic", "Pause"),
        };
        self.row.action.set_icon_name(icon);
        self.row.action.set_tooltip_text(Some(tip));
        self.row.action.set_sensitive(state != State::Done);
        if matches!(state, State::Failed(_)) {
            self.row.status.add_css_class("error");
        } else {
            self.row.status.remove_css_class("error");
        }
    }
}

pub struct TransferQueue {
    fs: RefCell<Option<Arc<dyn RemoteFs>>>,
    jobs: RefCell<Vec<Rc<Job>>>,
    /// Folder walks in progress, aborted on disconnect.
    scans: RefCell<Vec<tokio::task::AbortHandle>>,
    /// Files were queued since the last [`Event::Finished`].
    batch_open: Cell<bool>,
    ticker: RefCell<Option<glib::SourceId>>,
    /// Speed of the whole queue, for the summary.
    meter: RefCell<Meter>,
    events: RefCell<Option<EventFn>>,
    revealer: gtk::Revealer,
    summary: gtk::Label,
    bar: gtk::ProgressBar,
    pause_all: gtk::Button,
    retry_all: gtk::Button,
    list: gtk::ListBox,
}

impl Drop for TransferQueue {
    fn drop(&mut self) {
        for job in self.jobs.get_mut().iter() {
            job.stop();
        }
        for scan in self.scans.get_mut().drain(..) {
            scan.abort();
        }
        if let Some(id) = self.ticker.get_mut().take() {
            id.remove();
        }
    }
}

impl TransferQueue {
    pub fn new() -> Rc<Self> {
        let summary = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .hexpand(true)
            .css_classes(["caption"])
            .build();
        let bar = gtk::ProgressBar::new();
        let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        text.set_valign(gtk::Align::Center);
        text.append(&summary);
        text.append(&bar);

        let small = |icon: &str, tip: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .css_classes(["flat", "circular"])
                .valign(gtk::Align::Center)
                .build()
        };
        let pause_all = small("media-playback-pause-symbolic", "Pause all");
        let retry_all = small("view-refresh-symbolic", "Retry failed transfers");
        retry_all.set_visible(false);
        let cancel_all = small("process-stop-symbolic", "Cancel all transfers");

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        list.set_placeholder(Some(
            &gtk::Label::builder()
                .label("No transfers")
                .css_classes(["dim-label"])
                .margin_top(12)
                .margin_bottom(12)
                .build(),
        ));
        let clear = gtk::Button::builder()
            .label("Clear Finished")
            .css_classes(["flat"])
            .build();
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.append(
            &gtk::Label::builder()
                .label("Transfers")
                .xalign(0.0)
                .hexpand(true)
                .css_classes(["heading"])
                .build(),
        );
        header.append(&clear);
        let popover_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        popover_box.set_margin_start(6);
        popover_box.set_margin_end(6);
        popover_box.set_margin_top(6);
        popover_box.set_margin_bottom(6);
        popover_box.append(&header);
        popover_box.append(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .propagate_natural_height(true)
                .max_content_height(380)
                .width_request(380)
                .build(),
        );
        let popover = gtk::Popover::builder().child(&popover_box).build();
        let show_list = gtk::MenuButton::builder()
            .icon_name("view-list-symbolic")
            .tooltip_text("Show the transfer queue")
            .popover(&popover)
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .build();

        let strip = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        strip.set_margin_start(8);
        strip.set_margin_end(4);
        strip.set_margin_top(6);
        strip.set_margin_bottom(6);
        strip.append(&text);
        strip.append(&pause_all);
        strip.append(&retry_all);
        strip.append(&show_list);
        strip.append(&cancel_all);
        let revealer = gtk::Revealer::builder()
            .child(&strip)
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .build();

        let queue = Rc::new(TransferQueue {
            fs: RefCell::default(),
            jobs: RefCell::default(),
            scans: RefCell::default(),
            batch_open: Cell::new(false),
            ticker: RefCell::default(),
            meter: RefCell::default(),
            events: RefCell::default(),
            revealer,
            summary,
            bar,
            pause_all: pause_all.clone(),
            retry_all: retry_all.clone(),
            list,
        });

        let weak = Rc::downgrade(&queue);
        pause_all.connect_clicked(move |_| {
            if let Some(q) = weak.upgrade() {
                q.toggle_pause_all();
            }
        });
        let weak = Rc::downgrade(&queue);
        retry_all.connect_clicked(move |_| {
            if let Some(q) = weak.upgrade() {
                q.retry_failed();
            }
        });
        let weak = Rc::downgrade(&queue);
        cancel_all.connect_clicked(move |_| {
            if let Some(q) = weak.upgrade() {
                q.cancel_all();
            }
        });
        let weak = Rc::downgrade(&queue);
        clear.connect_clicked(move |_| {
            if let Some(q) = weak.upgrade() {
                q.clear_finished();
            }
        });
        queue
    }

    /// The strip to place at the bottom of the panel.
    pub fn widget(&self) -> &gtk::Revealer {
        &self.revealer
    }

    pub fn connect_event(&self, f: impl Fn(Event) + 'static) {
        self.events.replace(Some(Box::new(f)));
    }

    fn emit(&self, e: Event) {
        if let Some(f) = self.events.borrow().as_ref() {
            f(e);
        }
    }

    /// Attach the session transfers run on, or `None` when it disconnects:
    /// running files then wait and resume once a session is attached again.
    pub fn set_fs(self: &Rc<Self>, fs: Option<Arc<dyn RemoteFs>>) {
        let online = fs.is_some();
        self.fs.replace(fs);
        for scan in self.scans.take() {
            scan.abort();
        }
        for job in self.jobs.borrow().iter() {
            match job.state() {
                State::Running | State::Queued if !online => {
                    job.stop();
                    job.set_state(State::Waiting);
                }
                State::Waiting if online => job.set_state(State::Queued),
                _ => {}
            }
        }
        self.pump();
    }

    /// Whether anything is queued, running, paused or being prepared.
    pub fn is_busy(&self) -> bool {
        !self.scans.borrow().is_empty()
            || self
                .jobs
                .borrow()
                .iter()
                .any(|j| j.state().is_open() || j.state() == State::Paused)
    }

    /// Queue local files and folders for upload into the remote `dir`.
    pub fn upload(self: &Rc<Self>, paths: Vec<PathBuf>, dir: String) {
        self.prepare("Could not upload", move |fs| async move {
            let mut plans = Vec::new();
            for path in paths {
                let remote = join(&dir, &local_name(&path));
                plan_upload(&*fs, &path, &remote, &mut plans).await?;
            }
            Ok(plans)
        });
    }

    /// Queue remote files and folders for download.
    pub fn download(self: &Rc<Self>, items: Vec<DownloadItem>) {
        self.prepare("Could not download", move |fs| async move {
            let mut plans = Vec::new();
            for item in items {
                plan_download(&*fs, &item, &mut plans).await?;
            }
            Ok(plans)
        });
    }

    /// Walk folders on the tokio side, then queue the files found.
    fn prepare<F, Fut>(self: &Rc<Self>, what: &'static str, scan: F)
    where
        F: FnOnce(Arc<dyn RemoteFs>) -> Fut,
        Fut: Future<Output = Result<Vec<Plan>, Error>> + Send + 'static,
    {
        let Some(fs) = self.fs.borrow().clone() else {
            return;
        };
        let task = crate::runtime().spawn(scan(fs));
        let handle = task.abort_handle();
        self.scans.borrow_mut().push(handle.clone());
        self.batch_open.set(true);
        self.update_summary();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = task.await;
            let Some(q) = weak.upgrade() else { return };
            let found = {
                let mut scans = q.scans.borrow_mut();
                let before = scans.len();
                scans.retain(|h| h.id() != handle.id());
                scans.len() != before
            };
            match result {
                Ok(Ok(plans)) if found => q.enqueue(plans),
                Ok(Err(e)) if found => q.emit(Event::Error(what.into(), e)),
                _ => {}
            }
            q.pump();
        });
    }

    fn enqueue(self: &Rc<Self>, plans: Vec<Plan>) {
        for plan in plans {
            let job = Rc::new(Job {
                name: match plan.dir {
                    Direction::Upload => local_name(&plan.local),
                    Direction::Download => remote_name(&plan.remote),
                },
                dir: plan.dir,
                local: plan.local,
                remote: plan.remote,
                size: Cell::new(plan.size),
                done: Arc::default(),
                state: RefCell::new(State::Queued),
                task: RefCell::default(),
                attempt: Cell::new(0),
                started: Cell::new(false),
                meter: RefCell::default(),
                row: self.build_row(plan.dir),
            });
            let tip = match job.dir {
                Direction::Upload => format!("{} → {}", job.local.display(), job.remote),
                Direction::Download => format!("{} → {}", job.remote, job.local.display()),
            };
            job.row.root.set_tooltip_text(Some(&tip));
            job.row.title.set_text(&job.name);
            self.wire_row(&job);
            job.refresh_row();
            self.list.append(&job.row.root);
            self.jobs.borrow_mut().push(job);
        }
    }

    fn build_row(&self, dir: Direction) -> Row {
        let icon = gtk::Image::from_icon_name(match dir {
            Direction::Upload => "go-up-symbolic",
            Direction::Download => "go-down-symbolic",
        });
        icon.set_valign(gtk::Align::Center);
        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let status = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["caption", "dim-label", "numeric"])
            .build();
        let bar = gtk::ProgressBar::new();
        let text = gtk::Box::new(gtk::Orientation::Vertical, 3);
        text.set_hexpand(true);
        text.append(&title);
        text.append(&status);
        text.append(&bar);
        let small = |icon: &str, tip: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .css_classes(["flat", "circular"])
                .valign(gtk::Align::Center)
                .build()
        };
        let action = small("media-playback-pause-symbolic", "Pause");
        let remove = small("window-close-symbolic", "Cancel or remove");
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.set_margin_start(8);
        b.set_margin_end(4);
        b.set_margin_top(6);
        b.set_margin_bottom(6);
        b.append(&icon);
        b.append(&text);
        b.append(&action);
        b.append(&remove);
        let root = gtk::ListBoxRow::builder()
            .child(&b)
            .activatable(false)
            .build();
        Row {
            root,
            title,
            status,
            bar,
            action,
            remove,
        }
    }

    fn wire_row(self: &Rc<Self>, job: &Rc<Job>) {
        let (q, j) = (Rc::downgrade(self), Rc::downgrade(job));
        job.row.action.connect_clicked(move |_| {
            if let (Some(q), Some(j)) = (q.upgrade(), j.upgrade()) {
                match j.state() {
                    State::Paused | State::Failed(_) => q.resume(&j),
                    _ => q.pause(&j),
                }
            }
        });
        let (q, j) = (Rc::downgrade(self), Rc::downgrade(job));
        job.row.remove.connect_clicked(move |_| {
            if let (Some(q), Some(j)) = (q.upgrade(), j.upgrade()) {
                q.drop_job(&j);
                q.pump();
            }
        });
    }

    fn pause(self: &Rc<Self>, job: &Rc<Job>) {
        if job.state().is_open() {
            job.stop();
            job.set_state(State::Paused);
            self.pump();
        }
    }

    fn resume(self: &Rc<Self>, job: &Rc<Job>) {
        if matches!(job.state(), State::Paused | State::Failed(_)) {
            job.set_state(if self.fs.borrow().is_some() {
                State::Queued
            } else {
                State::Waiting
            });
            self.batch_open.set(true);
            self.pump();
        }
    }

    /// Cancel an unfinished file (deleting what was copied of it) or take
    /// a finished one off the list.
    fn drop_job(&self, job: &Rc<Job>) {
        job.stop();
        let state = job.state();
        // A half-copied file is no use to anyone: remove it.
        if state != State::Done && job.started.get() {
            let (local, remote) = (job.local.clone(), job.remote.clone());
            let fs = self.fs.borrow().clone();
            match job.dir {
                Direction::Download => {
                    crate::runtime().spawn(async move {
                        let _ = tokio::fs::remove_file(local).await;
                    });
                }
                Direction::Upload => {
                    if let Some(fs) = fs {
                        crate::runtime().spawn(async move {
                            let _ = fs.remove_file(&remote).await;
                        });
                    }
                }
            }
        }
        self.list.remove(&job.row.root);
        self.jobs.borrow_mut().retain(|j| !Rc::ptr_eq(j, job));
    }

    fn toggle_pause_all(self: &Rc<Self>) {
        let jobs = self.jobs.borrow().clone();
        if jobs.iter().any(|j| j.state().is_open()) {
            for j in jobs.iter().filter(|j| j.state().is_open()) {
                j.stop();
                j.set_state(State::Paused);
            }
        } else {
            for j in jobs.iter().filter(|j| j.state() == State::Paused) {
                j.set_state(State::Queued);
            }
            self.set_fs_waiting();
        }
        self.pump();
    }

    /// Without a session, resumed files wait for one.
    fn set_fs_waiting(&self) {
        if self.fs.borrow().is_none() {
            for j in self.jobs.borrow().iter() {
                if j.state() == State::Queued {
                    j.set_state(State::Waiting);
                }
            }
        }
    }

    fn retry_failed(self: &Rc<Self>) {
        for j in self.jobs.borrow().iter() {
            if matches!(j.state(), State::Failed(_)) {
                j.set_state(State::Queued);
            }
        }
        self.batch_open.set(true);
        self.set_fs_waiting();
        self.pump();
    }

    fn cancel_all(self: &Rc<Self>) {
        for scan in self.scans.take() {
            scan.abort();
        }
        let jobs = self.jobs.borrow().clone();
        for j in &jobs {
            self.drop_job(j);
        }
        self.pump();
    }

    fn clear_finished(self: &Rc<Self>) {
        let jobs = self.jobs.borrow().clone();
        for j in jobs
            .iter()
            .filter(|j| matches!(j.state(), State::Done | State::Failed(_)))
        {
            self.list.remove(&j.row.root);
        }
        self.jobs
            .borrow_mut()
            .retain(|j| !matches!(j.state(), State::Done | State::Failed(_)));
        self.update_summary();
    }

    /// Start queued files while there is room, and wrap up a finished batch.
    fn pump(self: &Rc<Self>) {
        if let Some(fs) = self.fs.borrow().clone() {
            let jobs = self.jobs.borrow().clone();
            let running = jobs.iter().filter(|j| j.state() == State::Running).count();
            let room = fs.parallel_transfers().max(1).saturating_sub(running);
            for job in jobs
                .iter()
                .filter(|j| j.state() == State::Queued)
                .take(room)
            {
                self.start(job, fs.clone());
            }
        }

        let jobs = self.jobs.borrow().clone();
        let running = jobs.iter().any(|j| j.state() == State::Running);
        if running && self.ticker.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let id = glib::timeout_add_local(TICK, move || {
                let Some(q) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                q.tick()
            });
            self.ticker.replace(Some(id));
        }

        if self.batch_open.get() && !self.is_busy() {
            self.batch_open.set(false);
            let count = |dir| {
                jobs.iter()
                    .filter(|j| j.dir == dir && j.state() == State::Done)
                    .count()
            };
            let failed = jobs
                .iter()
                .filter(|j| matches!(j.state(), State::Failed(_)))
                .count();
            // A clean batch leaves nothing to look at.
            if failed == 0 {
                self.clear_finished();
            }
            self.emit(Event::Finished {
                uploaded: count(Direction::Upload),
                downloaded: count(Direction::Download),
                failed,
            });
        }
        self.update_summary();
    }

    fn tick(&self) -> glib::ControlFlow {
        let now = Instant::now();
        let mut any = false;
        let total: u64 = self
            .jobs
            .borrow()
            .iter()
            .map(|j| j.done.load(Ordering::Relaxed))
            .sum();
        self.meter.borrow_mut().sample(now, total);
        for j in self.jobs.borrow().iter() {
            if j.state() == State::Running {
                any = true;
                j.meter
                    .borrow_mut()
                    .sample(now, j.done.load(Ordering::Relaxed));
                j.refresh_row();
            }
        }
        self.update_summary();
        if any {
            glib::ControlFlow::Continue
        } else {
            self.ticker.replace(None);
            self.meter.borrow_mut().reset();
            glib::ControlFlow::Break
        }
    }

    fn start(self: &Rc<Self>, job: &Rc<Job>, fs: Arc<dyn RemoteFs>) {
        job.stop();
        let attempt = job.attempt.get();
        let resume = job.started.replace(true);
        job.set_state(State::Running);

        let (dir, local, remote, done) = (
            job.dir,
            job.local.clone(),
            job.remote.clone(),
            job.done.clone(),
        );
        let task = crate::runtime().spawn(async move {
            let reported = done.load(Ordering::Relaxed);
            let progress = |n: u64| done.store(n, Ordering::Relaxed);
            match dir {
                Direction::Download => {
                    let partial = tokio::fs::metadata(&local).await.ok().map(|m| m.len());
                    let offset = if resume {
                        resume_offset(reported, partial)
                    } else {
                        0
                    };
                    progress(offset);
                    fs.download_at(&remote, &local, offset, &progress).await
                }
                Direction::Upload => {
                    let offset = if resume {
                        resume_offset(reported, fs.size(&remote).await.ok())
                    } else {
                        0
                    };
                    progress(offset);
                    fs.upload_at(&local, &remote, offset, &progress).await
                }
            }
        });
        job.task.replace(Some(task.abort_handle()));

        let (weak, job) = (Rc::downgrade(self), job.clone());
        glib::spawn_future_local(async move {
            let result = task.await;
            if job.attempt.get() != attempt {
                return; // Paused, cancelled or disconnected meanwhile.
            }
            job.task.replace(None);
            match result {
                Ok(Ok(n)) => {
                    job.size.set(n);
                    job.done.store(n, Ordering::Relaxed);
                    job.set_state(State::Done);
                }
                Ok(Err(e)) => job.set_state(State::Failed(e.to_string())),
                Err(e) => job.set_state(State::Failed(e.to_string())),
            }
            if let Some(q) = weak.upgrade() {
                q.pump();
            }
        });
    }

    fn update_summary(&self) {
        let jobs = self.jobs.borrow();
        let preparing = !self.scans.borrow().is_empty();
        let count = |f: &dyn Fn(&State) -> bool| jobs.iter().filter(|j| f(&j.state())).count();
        let total = jobs.len();
        let finished = count(&|s| *s == State::Done);
        let failed = count(&|s| matches!(s, State::Failed(_)));
        let running = count(&|s| *s == State::Running);
        let open = count(&|s| s.is_open());
        let paused = count(&|s| *s == State::Paused);
        let waiting = count(&|s| *s == State::Waiting);

        let size: u64 = jobs.iter().map(|j| j.size.get()).sum();
        let done: u64 = jobs
            .iter()
            .map(|j| j.done.load(Ordering::Relaxed).min(j.size.get()))
            .sum();
        let rate = self.meter.borrow().rate().unwrap_or(0.0);
        self.bar.set_fraction(if size > 0 {
            done as f64 / size as f64
        } else {
            0.0
        });

        let files = if total == 1 {
            jobs[0].name.clone()
        } else {
            format!("{finished} of {total} files")
        };
        let text = if running > 0 {
            let current = jobs.iter().find(|j| j.state() == State::Running);
            let verb = match current.map(|j| j.dir) {
                Some(Direction::Upload) => "Uploading",
                _ => "Downloading",
            };
            let mut t = if total == 1 {
                format!("{verb} {files}")
            } else {
                format!("{verb} · {files}")
            };
            if rate > 0.0 {
                let left = size.saturating_sub(done) as f64 / rate;
                t += &format!(" · {} · {} left", format_rate(rate), format_eta(left));
            }
            t
        } else if waiting > 0 {
            format!("Waiting for the connection · {files}")
        } else if preparing {
            "Preparing transfer…".to_owned()
        } else if paused > 0 && open == 0 {
            format!("Paused · {files}")
        } else if failed > 0 {
            format!(
                "{failed} transfer{} failed",
                if failed == 1 { "" } else { "s" }
            )
        } else {
            files
        };
        self.summary.set_text(&text);
        self.summary.set_tooltip_text(Some(&text));

        let (icon, tip) = if open > 0 {
            ("media-playback-pause-symbolic", "Pause all")
        } else {
            ("media-playback-start-symbolic", "Resume all")
        };
        self.pause_all.set_icon_name(icon);
        self.pause_all.set_tooltip_text(Some(tip));
        self.pause_all.set_visible(open > 0 || paused > 0);
        self.retry_all.set_visible(failed > 0 && open == 0);
        self.revealer
            .set_reveal_child(preparing || total > finished);
    }
}

fn local_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "upload".into())
}

fn remote_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

/// A remote name is not trusted as a local path component.
pub fn safe_local_name(name: &str) -> String {
    match name {
        "" | "." | ".." => "_".into(),
        n => n.replace(['/', '\0'], "_"),
    }
}

/// List the files under a local file or folder for upload to `remote`,
/// creating the remote folders on the way.
async fn plan_upload(
    fs: &dyn RemoteFs,
    local: &Path,
    remote: &str,
    plans: &mut Vec<Plan>,
) -> Result<(), Error> {
    let meta = tokio::fs::symlink_metadata(local).await?;
    if meta.is_dir() {
        if let Err(e) = fs.create_dir(remote).await {
            // Fine if it already exists.
            if !fs.is_dir(remote).await.unwrap_or(false) {
                return Err(e);
            }
        }
        let mut dir = tokio::fs::read_dir(local).await?;
        let mut children = Vec::new();
        while let Some(e) = dir.next_entry().await? {
            children.push(e);
        }
        children.sort_by_key(|e| e.file_name());
        for e in children {
            let name = e.file_name().to_string_lossy().into_owned();
            Box::pin(plan_upload(fs, &e.path(), &join(remote, &name), plans)).await?;
        }
    } else if meta.is_file() || meta.file_type().is_symlink() {
        let size = tokio::fs::metadata(local)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        plans.push(Plan {
            dir: Direction::Upload,
            local: local.to_owned(),
            remote: remote.to_owned(),
            size,
        });
    }
    Ok(())
}

/// List the files under a remote item for download, creating the local
/// folders on the way. Links to folders are skipped so a link loop cannot
/// recurse forever.
async fn plan_download(
    fs: &dyn RemoteFs,
    item: &DownloadItem,
    plans: &mut Vec<Plan>,
) -> Result<(), Error> {
    match item.kind {
        EntryKind::Dir => {
            tokio::fs::create_dir_all(&item.local).await?;
            let mut entries = fs.list_dir(&item.remote).await?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for e in entries {
                if e.name == "." || e.name == ".." {
                    continue;
                }
                let child = DownloadItem {
                    remote: join(&item.remote, &e.name),
                    kind: e.kind,
                    size: e.size,
                    local: item.local.join(safe_local_name(&e.name)),
                };
                Box::pin(plan_download(fs, &child, plans)).await?;
            }
        }
        EntryKind::Symlink if fs.is_dir(&item.remote).await.unwrap_or(false) => {}
        kind => {
            let size = if kind == EntryKind::File {
                item.size
            } else {
                fs.size(&item.remote).await.unwrap_or(item.size)
            };
            plans.push(Plan {
                dir: Direction::Download,
                local: item.local.clone(),
                remote: item.remote.clone(),
                size,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_rate_over_window() {
        let t0 = Instant::now();
        let mut m = Meter::default();
        m.sample(t0, 0);
        assert_eq!(m.rate(), None);
        m.sample(t0 + Duration::from_millis(250), 250_000);
        assert_eq!(m.rate(), None, "too little history");
        m.sample(t0 + Duration::from_secs(1), 1_000_000);
        assert_eq!(m.rate(), Some(1_000_000.0));
        // Old samples fall out of the window.
        m.sample(t0 + Duration::from_secs(10), 1_000_000);
        m.sample(t0 + Duration::from_secs(11), 3_000_000);
        assert_eq!(m.rate(), Some(2_000_000.0));
        // Going backwards (restart) clears history.
        m.sample(t0 + Duration::from_secs(12), 10);
        assert_eq!(m.rate(), None);
    }

    #[test]
    fn eta_and_rate_text() {
        assert_eq!(format_eta(0.2), "1 s");
        assert_eq!(format_eta(59.0), "59 s");
        assert_eq!(format_eta(61.0), "2 min");
        assert_eq!(format_eta(3_900.0), "1 h 5 min");
        assert_eq!(format_rate(1536.0), "1.5 KB/s");
    }

    #[test]
    fn resume_takes_the_shorter() {
        assert_eq!(resume_offset(500, Some(400)), 400);
        assert_eq!(resume_offset(500, Some(900)), 500);
        assert_eq!(resume_offset(500, None), 0);
    }

    #[test]
    fn local_names_are_sanitised() {
        assert_eq!(safe_local_name(".."), "_");
        assert_eq!(safe_local_name("a/b"), "a_b");
        assert_eq!(remote_name("/srv/x/y.txt"), "y.txt");
    }
}
