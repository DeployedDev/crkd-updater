//! Graphical firmware updater for CRKD guitar controllers, built on
//! `crkd-core` and iced.

use crkd_core::Package;
use crkd_core::scsi::{self, Candidate};
use crkd_core::updater::{self, Target, load_exe};
use iced::futures::channel::mpsc;
use iced::widget::{
    button, checkbox, column, container, progress_bar, radio, row, rule, scrollable, space, text,
};
use iced::{Element, Font, Length, Subscription, Task, time};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn main() -> iced::Result {
    iced::application(App::new, App::update, App::view)
        .title("CRKD Firmware Updater")
        .subscription(App::subscription)
        .window_size((680.0, 760.0))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Probe,
    Flash,
}

#[derive(Debug, Clone)]
enum WorkerEvent {
    Log(String),
    Progress(u32, u32),
    Done(Result<String, String>),
}

#[derive(Debug, Clone)]
enum Message {
    Browse,
    Picked(Option<PathBuf>),
    Loaded(PathBuf, Result<Pkg, String>),
    TargetSelected(Target),
    Tick,
    Probe,
    AskFlash,
    CancelFlash,
    ConfirmFlash,
    ForceToggled(bool),
    Worker(WorkerEvent),
}

enum Job {
    Idle,
    Running(Op),
    Finished(Result<String, String>),
}

struct App {
    exe: Option<PathBuf>,
    pkg: Option<Pkg>,
    load_error: Option<String>,
    loading: bool,
    target: Target,
    devices: Vec<Candidate>,
    /// Whether the single detected device node can be opened read-write.
    device_accessible: bool,
    job: Job,
    log: Vec<String>,
    progress: Option<f32>,
    confirming: bool,
    force: bool,
}

impl App {
    fn new() -> (App, Task<Message>) {
        let app = App {
            exe: None,
            pkg: None,
            load_error: None,
            loading: false,
            target: Target::Guitar,
            devices: Vec::new(),
            device_accessible: true,
            job: Job::Idle,
            log: Vec::new(),
            progress: None,
            confirming: false,
            force: false,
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

    fn busy(&self) -> bool {
        matches!(self.job, Job::Running(_))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Browse => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose an official CRKD updater")
                        .add_filter("Windows executable", &["exe"])
                        .pick_file(),
                    |f| Message::Picked(f.map(|h| h.path().to_path_buf())),
                );
            }
            Message::Picked(Some(path)) if !self.busy() => {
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
                    }
                    Err(e) => {
                        self.pkg = None;
                        self.load_error = Some(e);
                    }
                }
            }
            Message::TargetSelected(t) if !self.busy() => {
                self.target = t;
                self.confirming = false;
            }
            Message::TargetSelected(_) => {}
            Message::Tick => {
                let devices = scsi::find_uboot_devices();
                if devices.len() == 1
                    && self.devices.first().map(|d| &d.dev) != Some(&devices[0].dev)
                {
                    self.device_accessible = can_open(&devices[0].dev);
                }
                self.devices = devices;
            }
            Message::Probe => return self.start(Op::Probe),
            Message::AskFlash => self.confirming = true,
            Message::CancelFlash => self.confirming = false,
            Message::ConfirmFlash => {
                self.confirming = false;
                return self.start(Op::Flash);
            }
            Message::ForceToggled(v) => self.force = v,
            Message::Worker(ev) => match ev {
                WorkerEvent::Log(l) => self.log.push(l),
                WorkerEvent::Progress(done, total) => {
                    self.progress = Some(done as f32 / total.max(1) as f32)
                }
                WorkerEvent::Done(r) => {
                    if let Job::Running(_) = self.job {
                        match &r {
                            Ok(m) => self.log.push(m.clone()),
                            Err(e) => self.log.push(format!("Error: {e}")),
                        }
                        self.job = Job::Finished(r);
                    }
                }
            },
        }
        Task::none()
    }

    /// Run a probe or flash on a worker thread, streaming its events back.
    fn start(&mut self, op: Op) -> Task<Message> {
        let (Some(pkg), [device]) = (self.pkg.clone(), self.devices.as_slice()) else {
            return Task::none();
        };
        if self.busy() {
            return Task::none();
        }
        let path = device.dev.clone();
        let (target, force) = (self.target, self.force);
        self.job = Job::Running(op);
        self.progress = None;
        self.log = vec![format!(
            "Using {} ({} {})",
            path.display(),
            device.vendor,
            device.model
        )];

        let (tx, rx) = mpsc::unbounded();
        std::thread::spawn(move || {
            let mut emit = |e: WorkerEvent| {
                let _ = tx.unbounded_send(e);
            };
            let r = run_job(&pkg.0, target, &path, op, force, &mut emit);
            emit(WorkerEvent::Done(r.map_err(|e| format!("{e:#}"))));
        });
        Task::run(rx, Message::Worker)
    }

    fn subscription(&self) -> Subscription<Message> {
        if self.busy() {
            Subscription::none()
        } else {
            time::every(Duration::from_secs(1)).map(|_| Message::Tick)
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let busy = self.busy();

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
            match pkg.0.firmware_for(self.target) {
                Ok(u) => text(format!(
                    "{} firmware for {} (chip {})",
                    self.target,
                    u.product_id(),
                    u.chip
                ))
                .style(text::success)
                .into(),
                Err(e) => text(format!("{e:#}")).style(text::danger).into(),
            }
        } else {
            text("Choose the official CRKD updater .exe to take the firmware from.").into()
        };
        let firmware = column![
            heading("1. Firmware"),
            row![
                text(exe_name).width(Length::Fill),
                button("Browse…").on_press_maybe((!busy).then_some(Message::Browse)),
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center),
            firmware_line,
        ]
        .spacing(8);

        // 2. Device.
        let targets = row(Target::ALL
            .map(|t| radio(t.to_string(), t, Some(self.target), Message::TargetSelected).into()))
        .spacing(24);
        let steps = column(
            self.target
                .instructions()
                .iter()
                .enumerate()
                .map(|(i, s)| text(format!("{}. {s}", i + 1)).into()),
        )
        .spacing(4);
        let device_line: Element<_> = match self.devices.as_slice() {
            [] => text("Waiting for a device in update mode…").into(),
            [d] if !self.device_accessible => text(format!(
                "Found {}, but it cannot be opened. Run as root or install the udev rule (see README).",
                d.dev.display()
            ))
            .style(text::danger)
            .into(),
            [d] => text(format!("Found {} ({} {})", d.dev.display(), d.vendor, d.model))
                .style(text::success)
                .into(),
            many => text(format!(
                "{} devices in update mode are connected; connect only one.",
                many.len()
            ))
            .style(text::danger)
            .into(),
        };
        let device = column![heading("2. Device"), targets, steps, device_line].spacing(10);

        // 3. Update.
        let ready =
            !busy && self.pkg.is_some() && self.devices.len() == 1 && self.device_accessible;
        let actions: Element<_> = if self.confirming {
            column![
                text(format!(
                    "Erase and reflash the {}? Do not unplug it until the update finishes.",
                    self.target.to_string().to_lowercase()
                )),
                row![
                    button("Yes, update now")
                        .style(button::danger)
                        .on_press_maybe(ready.then_some(Message::ConfirmFlash)),
                    button("Cancel")
                        .style(button::secondary)
                        .on_press(Message::CancelFlash),
                ]
                .spacing(10),
            ]
            .spacing(8)
            .into()
        } else {
            row![
                button("Check device")
                    .style(button::secondary)
                    .on_press_maybe(ready.then_some(Message::Probe)),
                button("Update firmware").on_press_maybe(ready.then_some(Message::AskFlash)),
            ]
            .spacing(10)
            .into()
        };
        let force = checkbox(self.force)
            .label("Skip the product ID check (only if you are sure the firmware fits)")
            .on_toggle_maybe((!busy).then_some(Message::ForceToggled));

        let status: Element<_> = match &self.job {
            Job::Idle => space().into(),
            Job::Running(Op::Probe) => text("Checking device…").into(),
            Job::Running(Op::Flash) => column![
                text("Updating — do not unplug the device."),
                progress_bar(0.0..=1.0, self.progress.unwrap_or(0.0)),
            ]
            .spacing(6)
            .into(),
            Job::Finished(Ok(m)) => text(m).style(text::success).into(),
            Job::Finished(Err(e)) => text(format!("Failed: {e}")).style(text::danger).into(),
        };
        let update = column![heading("3. Update"), actions, force, status].spacing(10);

        let log = scrollable(
            column(
                self.log
                    .iter()
                    .map(|l| text(l).font(Font::MONOSPACE).size(13).into()),
            )
            .spacing(2),
        )
        .height(Length::Fill)
        .anchor_bottom();

        container(
            column![
                firmware,
                rule::horizontal(1),
                device,
                rule::horizontal(1),
                update,
                rule::horizontal(1),
                log
            ]
            .spacing(16),
        )
        .padding(20)
        .into()
    }
}

fn heading(s: &str) -> Element<'_, Message> {
    text(s).size(20).into()
}

/// The probe or flash flow, run on a worker thread.
fn run_job(
    pkg: &Package,
    target: Target,
    path: &Path,
    op: Op,
    force: bool,
    emit: &mut dyn FnMut(WorkerEvent),
) -> anyhow::Result<String> {
    let mut conn = updater::connect(pkg, target, path, false, &mut |m| {
        emit(WorkerEvent::Log(m.to_string()))
    })?;
    if op == Op::Probe {
        return Ok(format!(
            "Device check passed (product ID {}). Nothing was written. \
             Unplug the device and power it off to leave update mode.",
            conn.status.pid.as_deref().unwrap_or("unknown")
        ));
    }
    if let Some(w) = conn.check_product(force)? {
        emit(WorkerEvent::Log(format!("Warning: {w}")));
    }
    let plan = conn.plan()?;
    emit(WorkerEvent::Log(format!(
        "Writing {} ({} bytes, for {})…",
        plan.image_name,
        plan.data.len(),
        plan.pid
    )));
    conn.write(&plan, &mut |done, total| {
        emit(WorkerEvent::Progress(done, total))
    })?;
    Ok(match conn.restart() {
        Ok(_) => "Update complete. The device is restarting into the new firmware.".into(),
        Err(e) => format!(
            "Update complete, but the restart command failed ({e:#}). \
             Unplug the device and power it on normally."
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
