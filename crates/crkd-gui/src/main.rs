//! Graphical firmware updater for CRKD guitar controllers, built on
//! `crkd-core` and iced.
//!
//! Every device found in update mode is identified on its own worker thread
//! (RAM loader, session, product ID; nothing is written). The worker keeps
//! the connection open and flashes over it only when told to.

use crkd_core::Package;
use crkd_core::scsi;
use crkd_core::updater::{self, Connection, Target, load_exe};
use iced::futures::channel::mpsc as fmpsc;
use iced::widget::{
    button, column, container, progress_bar, radio, row, rule, scrollable, space, text,
};
use iced::{Alignment, Element, Length, Subscription, Task, time};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

fn main() -> iced::Result {
    iced::application(App::new, App::update, App::view)
        .title("CRKD Guitar Firmware Updater")
        .subscription(App::subscription)
        .window_size((680.0, 700.0))
        .run()
}

/// A loaded updater package (cheap to clone into messages and threads).
#[derive(Clone)]
struct Pkg(Arc<Package>);

impl fmt::Debug for Pkg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Package({} firmware)", self.0.ufws.len())
    }
}

/// Events from a device worker thread.
#[derive(Debug, Clone)]
enum WorkerEvent {
    Log(String),
    Identified {
        target: Target,
        pid: String,
        flash_kib: u32,
    },
    IdentifyFailed(String),
    Progress(u32, u32),
    Done(Target, Result<String, String>),
}

#[derive(Debug, Clone)]
enum Message {
    Browse,
    Picked(Option<PathBuf>),
    Loaded(PathBuf, Result<Pkg, String>),
    Select(Target),
    Tick,
    AskFlash,
    CancelFlash,
    ConfirmFlash,
    DismissNeckNotice,
    Worker(PathBuf, WorkerEvent),
}

enum DevState {
    Identifying,
    Identified {
        target: Target,
        pid: String,
        flash_kib: u32,
    },
    Failed(String),
    /// Flashed (or tried) in this session. Its connection is closed, so it
    /// is not offered again until it is replugged.
    Updated,
}

struct Dev {
    state: DevState,
    /// Sending on this tells the worker to flash. Dropping it (when the
    /// device disappears) makes the worker close the connection and exit.
    flash_tx: mpsc::Sender<()>,
}

enum Job {
    Idle,
    Flashing(PathBuf),
    Finished(Result<String, String>),
}

/// Whether the connected devices allow an update, and if not, why.
enum Readiness {
    NoFirmware,
    NoDevice,
    Identifying,
    Failed,
    Duplicate(Target),
    Ready,
}

struct App {
    exe: Option<PathBuf>,
    pkg: Option<Pkg>,
    load_error: Option<String>,
    loading: bool,
    selected: Option<Target>,
    devices: BTreeMap<PathBuf, Dev>,
    job: Job,
    progress: f32,
    confirming: bool,
    /// After a successful guitar update: the success message, shown with
    /// the fret neck steps in place of the normal view until dismissed.
    neck_notice: Option<String>,
}

impl App {
    fn new() -> (App, Task<Message>) {
        let app = App {
            exe: None,
            pkg: None,
            load_error: None,
            loading: false,
            selected: None,
            devices: BTreeMap::new(),
            job: Job::Idle,
            progress: 0.0,
            confirming: false,
            neck_notice: None,
        };
        let initial = std::env::args_os()
            .nth(1)
            .map(PathBuf::from)
            .or_else(find_exe_nearby);
        let task = match initial {
            Some(p) => Task::done(Message::Picked(Some(p))),
            None => Task::none(),
        };
        (app, Task::batch([task, Task::done(Message::Tick)]))
    }

    fn flashing(&self) -> bool {
        matches!(self.job, Job::Flashing(_))
    }

    /// Identified devices of one type.
    fn by_target(&self, t: Target) -> Vec<&Path> {
        self.devices
            .iter()
            .filter(|(_, d)| matches!(d.state, DevState::Identified { target, .. } if target == t))
            .map(|(p, _)| p.as_path())
            .collect()
    }

    fn readiness(&self) -> Readiness {
        if self.pkg.is_none() {
            return Readiness::NoFirmware;
        }
        if self.devices.is_empty() {
            return Readiness::NoDevice;
        }
        let states = || self.devices.values().map(|d| &d.state);
        if states().any(|s| matches!(s, DevState::Identifying)) {
            return Readiness::Identifying;
        }
        if states().any(|s| matches!(s, DevState::Failed(_))) {
            return Readiness::Failed;
        }
        if let Some(t) = Target::ALL
            .into_iter()
            .find(|&t| self.by_target(t).len() > 1)
        {
            return Readiness::Duplicate(t);
        }
        Readiness::Ready
    }

    /// The device that would be flashed: exactly one identified device of
    /// the selected type, with nothing unidentified or duplicated connected.
    fn flash_candidate(&self) -> Option<PathBuf> {
        if !matches!(self.readiness(), Readiness::Ready) || self.flashing() {
            return None;
        }
        match self.by_target(self.selected?).as_slice() {
            [p] => Some(p.to_path_buf()),
            _ => None,
        }
    }

    /// Keep the selection on a type that is actually connected.
    fn fix_selection(&mut self) {
        let present: Vec<Target> = Target::ALL
            .into_iter()
            .filter(|&t| !self.by_target(t).is_empty())
            .collect();
        if !self.selected.is_some_and(|t| present.contains(&t)) {
            self.selected = present.first().copied();
            self.confirming = false;
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Browse => {
                if !self.devices.is_empty() || self.flashing() {
                    return Task::none();
                }
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose an official CRKD guitar updater")
                        .add_filter("Windows executable", &["exe"])
                        .pick_file(),
                    |f| Message::Picked(f.map(|h| h.path().to_path_buf())),
                );
            }
            Message::Picked(Some(path)) if self.devices.is_empty() && !self.flashing() => {
                self.loading = true;
                self.load_error = None;
                let p = path.clone();
                return Task::perform(
                    async move {
                        load_exe(&p)
                            .map(|pkg| Pkg(Arc::new(pkg)))
                            .map_err(|e| format!("{e:#}"))
                    },
                    move |r| Message::Loaded(path.clone(), r),
                );
            }
            Message::Picked(_) => {}
            Message::Loaded(path, result) => {
                self.loading = false;
                self.exe = Some(path);
                match result {
                    Ok(pkg) => {
                        self.pkg = Some(pkg);
                        self.load_error = None;
                        return Task::done(Message::Tick);
                    }
                    Err(e) => {
                        self.pkg = None;
                        self.load_error = Some(e);
                    }
                }
            }
            Message::Select(t) if !self.flashing() => {
                self.selected = Some(t);
                self.confirming = false;
            }
            Message::Select(_) => {}
            Message::Tick => return self.scan(),
            Message::AskFlash => self.confirming = self.flash_candidate().is_some(),
            Message::CancelFlash => self.confirming = false,
            Message::DismissNeckNotice => self.neck_notice = None,
            Message::ConfirmFlash => {
                self.confirming = false;
                if let Some(path) = self.flash_candidate()
                    && let Some(dev) = self.devices.get(&path)
                    && dev.flash_tx.send(()).is_ok()
                {
                    self.progress = 0.0;
                    note(format!("{}: starting update", short(&path)));
                    self.job = Job::Flashing(path);
                }
            }
            Message::Worker(path, ev) => self.worker_event(path, ev),
        }
        Task::none()
    }

    fn worker_event(&mut self, path: PathBuf, ev: WorkerEvent) {
        match ev {
            WorkerEvent::Log(l) => note(format!("{}: {l}", short(&path))),
            WorkerEvent::Identified {
                target,
                pid,
                flash_kib,
            } => {
                if let Some(d) = self.devices.get_mut(&path) {
                    note(format!("{}: identified as {target} ({pid})", short(&path)));
                    d.state = DevState::Identified {
                        target,
                        pid,
                        flash_kib,
                    };
                }
                self.fix_selection();
            }
            WorkerEvent::IdentifyFailed(e) => {
                note(format!("{}: error: {e}", short(&path)));
                if let Some(d) = self.devices.get_mut(&path) {
                    d.state = DevState::Failed(e);
                }
            }
            WorkerEvent::Progress(done, total) => {
                self.progress = done as f32 / total.max(1) as f32;
            }
            WorkerEvent::Done(target, r) => {
                match &r {
                    Ok(m) => note(format!("{}: {m}", short(&path))),
                    Err(e) => note(format!("{}: error: {e}", short(&path))),
                }
                if matches!(&self.job, Job::Flashing(p) if *p == path) {
                    if let (Target::Guitar, Ok(m)) = (target, &r) {
                        self.neck_notice = Some(m.clone());
                    }
                    self.job = Job::Finished(r);
                }
                // The connection is gone either way. It is forgotten once it
                // leaves the bus, and identified afresh if it comes back.
                if let Some(d) = self.devices.get_mut(&path) {
                    d.state = DevState::Updated;
                }
                self.fix_selection();
            }
        }
    }

    /// Look for devices in update mode: start identifying new ones and
    /// forget ones that went away.
    fn scan(&mut self) -> Task<Message> {
        if self.flashing() {
            return Task::none();
        }
        let found: Vec<PathBuf> = scsi::find_uboot_devices()
            .into_iter()
            .map(|c| c.dev)
            .collect();
        let before = self.devices.len();
        self.devices.retain(|p, _| found.contains(p));
        if self.devices.len() != before {
            self.fix_selection();
        }
        let Some(pkg) = self.pkg.clone() else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        for path in found {
            if self.devices.contains_key(&path) {
                continue;
            }
            if matches!(self.job, Job::Finished(_)) {
                self.job = Job::Idle;
            }
            let (flash_tx, flash_rx) = mpsc::channel();
            if !can_open(&path) {
                // Listed as failed, so nothing proceeds while it is there.
                self.devices.insert(
                    path,
                    Dev {
                        state: DevState::Failed(
                            "cannot open the device. Run as root or install the udev rule (see README)."
                                .into(),
                        ),
                        flash_tx,
                    },
                );
                continue;
            }
            let (tx, rx) = fmpsc::unbounded();
            let (pkg, p) = (pkg.clone(), path.clone());
            std::thread::spawn(move || device_worker(&pkg.0, &p, tx, flash_rx));
            self.devices.insert(
                path.clone(),
                Dev {
                    state: DevState::Identifying,
                    flash_tx,
                },
            );
            note(format!("{}: found, identifying…", short(&path)));
            tasks.push(Task::run(rx, move |e| Message::Worker(path.clone(), e)));
        }
        Task::batch(tasks)
    }

    fn subscription(&self) -> Subscription<Message> {
        if self.flashing() {
            Subscription::none()
        } else {
            time::every(Duration::from_secs(1)).map(|_| Message::Tick)
        }
    }

    fn view(&self) -> Element<'_, Message> {
        if let Some(m) = &self.neck_notice {
            return frame(neck_notice(m));
        }
        let flashing = self.flashing();

        // 1. Firmware source.
        let exe_name = self
            .exe
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "No updater selected".into());
        let firmware_line: Element<_> = if self.loading {
            text("Reading firmware…").into()
        } else if let Some(e) = &self.load_error {
            text(format!("Could not read firmware: {e}"))
                .style(text::danger)
                .into()
        } else if let Some(pkg) = &self.pkg {
            let parts: Vec<String> = Target::ALL
                .into_iter()
                .filter_map(|t| {
                    let u = pkg.0.firmware_for(t).ok()?;
                    Some(format!("{t} ({})", u.product_id()))
                })
                .collect();
            text(format!("Contains firmware for: {}", parts.join(", ")))
                .style(text::success)
                .into()
        } else {
            text("Choose an official CRKD guitar updater .exe file.").into()
        };
        let browse_hint: Element<_> = if self.devices.is_empty() {
            space().into()
        } else {
            text("Unplug all devices to choose a different updater.")
                .style(text::secondary)
                .size(13)
                .into()
        };
        let firmware = column![
            heading("1. Firmware"),
            row![
                text(exe_name).width(Length::Fill),
                button("Browse…").on_press_maybe(
                    (self.devices.is_empty() && !flashing).then_some(Message::Browse)
                ),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
            firmware_line,
            browse_hint,
        ]
        .spacing(8);

        // 2. Devices: only what was detected.
        let mut device_rows = column![].spacing(8);
        if self.devices.is_empty() {
            device_rows = device_rows.push(text(if self.pkg.is_some() {
                "No device in update mode found yet. To put one into update mode:"
            } else {
                "Choose an updater first. To put a device into update mode:"
            }));
            for t in Target::ALL {
                device_rows = device_rows.push(text(format!("{t}:")));
                for (i, s) in t.instructions().iter().enumerate() {
                    device_rows = device_rows.push(text(format!("    {}. {s}", i + 1)).size(14));
                }
            }
        }
        for (path, d) in &self.devices {
            let line: Element<_> = match &d.state {
                DevState::Identifying => text(format!("{}: identifying…", path.display())).into(),
                DevState::Failed(e) => text(format!("{}: {e}", path.display()))
                    .style(text::danger)
                    .into(),
                DevState::Updated => text(format!(
                    "{}: update finished; waiting for it to restart (replug it if it stays here).",
                    path.display()
                ))
                .style(text::secondary)
                .into(),
                DevState::Identified {
                    target,
                    pid,
                    flash_kib,
                } => radio(
                    format!(
                        "{target}  ({pid}, {flash_kib} KiB flash, {})",
                        path.display()
                    ),
                    *target,
                    self.selected,
                    Message::Select,
                )
                .into(),
            };
            device_rows = device_rows.push(line);
        }
        let device = column![heading("2. Device"), device_rows].spacing(10);

        // 3. Update.
        let problem: Option<String> = match self.readiness() {
            Readiness::Duplicate(t) => Some(format!(
                "More than one {} is in update mode. Unplug all but one to continue.",
                t.to_string().to_lowercase()
            )),
            Readiness::Failed => Some("A device could not be used (see above).".into()),
            Readiness::NoFirmware
            | Readiness::NoDevice
            | Readiness::Identifying
            | Readiness::Ready => None,
        };
        let candidate = self.flash_candidate();
        let what = self
            .selected
            .map(|t| t.to_string().to_lowercase())
            .unwrap_or_default();
        let actions: Element<_> = if self.confirming && candidate.is_some() {
            column![
                text(format!(
                    "Erase and reflash the {what}? Do not unplug it until the update finishes."
                )),
                row![
                    button("Yes, update now")
                        .style(button::danger)
                        .on_press(Message::ConfirmFlash),
                    button("Cancel")
                        .style(button::secondary)
                        .on_press(Message::CancelFlash),
                ]
                .spacing(10),
            ]
            .spacing(8)
            .into()
        } else {
            let label = if candidate.is_some() {
                format!("Update {what}")
            } else {
                "Update firmware".into()
            };
            button(text(label))
                .on_press_maybe(candidate.map(|_| Message::AskFlash))
                .into()
        };

        let status: Element<_> = match (&self.job, &problem) {
            (Job::Flashing(_), _) => column![
                text("Updating — do not unplug the device."),
                progress_bar(0.0..=1.0, self.progress),
            ]
            .spacing(6)
            .into(),
            (_, Some(p)) => text(p.clone()).style(text::danger).into(),
            (Job::Finished(Ok(m)), None) => text(m.as_str()).style(text::success).into(),
            (Job::Finished(Err(e)), None) => {
                text(format!("Failed: {e}")).style(text::danger).into()
            }
            (Job::Idle, None) => space().into(),
        };
        let update = column![heading("3. Update"), actions, status].spacing(10);

        let body = column![
            firmware,
            rule::horizontal(1),
            device,
            rule::horizontal(1),
            update,
        ]
        .spacing(16);
        frame(body.into())
    }
}

/// Window layout: scrolling content with the disclaimer pinned below it.
fn frame(body: Element<'_, Message>) -> Element<'_, Message> {
    let footer = container(
        text(
            "Unofficial third-party tool, not affiliated with or endorsed by CRKD. \
             Use at your own risk.",
        )
        .size(12)
        .style(text::secondary),
    )
    .padding([8, 20]);
    column![
        scrollable(container(body).padding(20)).height(Length::Fill),
        rule::horizontal(1),
        footer
    ]
    .into()
}

/// Full-window page after a guitar update: the fret neck steps.
fn neck_notice(message: &str) -> Element<'_, Message> {
    let mut steps = column![].spacing(10);
    for (i, s) in updater::NECK_UPDATE_STEPS.iter().enumerate() {
        steps = steps.push(
            row![
                text(format!("{}.", i + 1)).width(24),
                text(*s).width(Length::Fill)
            ]
            .spacing(4),
        );
    }
    column![
        text(message).style(text::success),
        rule::horizontal(1),
        heading(updater::NECK_UPDATE_TITLE),
        text(
            "The guitar body now carries the fret neck firmware and installs it into the neck itself."
        ),
        steps,
        text(updater::NECK_UPDATE_NOTE).style(text::secondary),
        button("Done").on_press(Message::DismissNeckNotice),
    ]
    .spacing(16)
    .into()
}

fn heading(s: &str) -> Element<'_, Message> {
    text(s).size(20).into()
}

/// Progress and diagnostics go to stderr, for when the GUI is started
/// from a terminal.
fn note(line: String) {
    eprintln!("{line}");
}

/// "/dev/sg3" -> "sg3", for log lines.
fn short(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Identify one device, then wait with the connection open until told to
/// flash (or until the GUI forgets the device, which closes the channel).
fn device_worker(
    pkg: &Package,
    path: &Path,
    tx: fmpsc::UnboundedSender<WorkerEvent>,
    flash_rx: mpsc::Receiver<()>,
) {
    let emit = |e: WorkerEvent| {
        let _ = tx.unbounded_send(e);
    };
    let mut conn = match updater::identify(pkg, path, &mut |m| emit(WorkerEvent::Log(m.into()))) {
        Ok(c) => c,
        Err(e) => return emit(WorkerEvent::IdentifyFailed(format!("{e:#}"))),
    };
    emit(WorkerEvent::Identified {
        target: conn.target,
        pid: conn.status.pid.clone().unwrap_or_default(),
        flash_kib: conn.flash.flash_size / 1024,
    });
    if flash_rx.recv().is_err() {
        return;
    }
    let r = flash(&mut conn, &emit).map_err(|e| format!("{e:#}"));
    emit(WorkerEvent::Done(conn.target, r));
}

fn flash(conn: &mut Connection, emit: &dyn Fn(WorkerEvent)) -> anyhow::Result<String> {
    // identify() already matched the product ID to the target; check again.
    conn.check_product(false)?;
    let plan = conn.plan()?;
    emit(WorkerEvent::Log(format!(
        "writing {} ({} bytes, for {})",
        plan.image_name,
        plan.data.len(),
        plan.pid
    )));
    conn.write(&plan, &mut |done, total| {
        emit(WorkerEvent::Progress(done, total))
    })?;
    let what = conn.target;
    Ok(match conn.restart() {
        Ok(_) => format!("{what} updated. It is restarting into the new firmware."),
        Err(e) => format!(
            "{what} updated, but the restart command failed ({e:#}). \
             Unplug it and power it on normally."
        ),
    })
}

/// Try to open a device node read-write without sending it anything.
fn can_open(path: &Path) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .is_ok()
}

/// An updater .exe in the working directory, if there is exactly one.
fn find_exe_nearby() -> Option<PathBuf> {
    let mut found = std::fs::read_dir(".")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"))
                && p.file_name()
                    .is_some_and(|n| n.to_string_lossy().to_lowercase().contains("crkd"))
        });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}
