//! splash-installer - the SplashOS installer GUI (live ISO).
//!
//! A libadwaita app shown fullscreen by cage on the live medium: pick a
//! disk, erase it or install next to the systems on it, pick the file
//! system (bcachefs or Btrfs), watch the copy, restart. The work is done by
//! the `splashos-install` backend, whose `PROGRESS` lines drive the
//! progress page.

use crate::fs::Filesystem;
use crate::layout::Mode;
use crate::probe::{self, Disk};
use crate::protocol::{self, Event};
use crate::sys::Sys;
use crate::units::{disk_size, human};
use adw::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;

pub const APP_ID: &str = "com.splashos.Installer";

const CSS: &str = r#"
.installer-title { font-size: 28pt; font-weight: 800; }
.progress-big progress, .progress-big trough { min-height: 10px; border-radius: 5px; }
"#;

/// Where the GUI reaches outside itself.
pub struct Config {
    pub sys: Rc<dyn Sys>,
    /// the backend command
    pub backend: String,
    /// extra backend arguments (test images, --no-nvram)
    pub backend_args: Vec<String>,
    /// power command, the verb (reboot / poweroff) is appended
    pub power: Vec<String>,
}

impl Config {
    /// The live system's configuration; development overrides come from
    /// the environment (see the README).
    pub fn from_env(sys: Rc<dyn Sys>) -> Config {
        let mut backend_args = Vec::new();
        if sys.env("SPLASH_INSTALLER_NO_NVRAM").is_some() {
            backend_args.push("--no-nvram".into());
        }
        for (env, flag) in [("SPLASH_INSTALLER_ROOT_IMAGE", "--root-image"), ("SPLASH_INSTALLER_BM_IMAGE", "--bootmanager-image")] {
            if let Some(v) = sys.env(env) {
                backend_args.extend([flag.to_string(), v]);
            }
        }
        let backend = sys.env("SPLASH_INSTALLER_BACKEND").unwrap_or_else(|| "splashos-install".into());
        let power = sys.env("SPLASH_INSTALLER_POWER").unwrap_or_else(|| "systemctl".into());
        Config { sys, backend, backend_args, power: power.split_whitespace().map(String::from).collect() }
    }
}

pub struct State {
    pub disks: Vec<Disk>,
    pub disk: Option<Disk>,
    pub mode: Mode,
    pub fs: Filesystem,
}

/// The widgets the flow (and the tests) work with.
pub struct Ui {
    pub cfg: Config,
    pub window: adw::ApplicationWindow,
    pub nav: adw::NavigationView,
    pub state: RefCell<State>,
    pub start: gtk::Button,
    pub disk_list: gtk::ListBox,
    pub disk_checks: RefCell<Vec<gtk::CheckButton>>,
    pub rescan: gtk::Button,
    pub disk_next: gtk::Button,
    pub mode_wipe: gtk::CheckButton,
    pub mode_free: gtk::CheckButton,
    pub mode_wipe_row: adw::ActionRow,
    pub mode_free_row: adw::ActionRow,
    pub fs_group: adw::PreferencesGroup,
    pub fs_checks: Vec<(Filesystem, gtk::CheckButton, adw::ActionRow)>,
    pub mode_next: gtk::Button,
    pub summary: adw::PreferencesGroup,
    pub summary_rows: RefCell<Vec<adw::ActionRow>>,
    pub install_btn: gtk::Button,
    pub dialog: RefCell<Option<adw::AlertDialog>>,
    pub progress: gtk::ProgressBar,
    pub progress_label: gtk::Label,
    /// the last page's main button (Restart Now / Start Over)
    pub end_button: RefCell<Option<gtk::Button>>,
    pub error_label: RefCell<Option<String>>,
}

impl Ui {
    pub fn page_tag(&self) -> String {
        self.nav.visible_page().and_then(|p| p.tag()).map(|t| t.to_string()).unwrap_or_default()
    }

    fn power(&self, verb: &str) {
        if let Some((cmd, args)) = self.cfg.power.split_first() {
            let _ = Command::new(cmd).args(args).arg(verb).spawn();
        }
    }
}

/// Run the installer app; SIGTERM ends it cleanly.
pub fn run(cfg: impl Fn() -> Config + 'static) -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).flags(gio::ApplicationFlags::NON_UNIQUE).build();
    app.connect_activate(move |app| {
        build(app, cfg());
    });
    let a = app.clone();
    glib::unix_signal_add_local(libc::SIGTERM, move || {
        a.quit();
        glib::ControlFlow::Break
    });
    app.run_with_args::<&str>(&[])
}

pub fn build(app: &adw::Application, cfg: Config) -> Rc<Ui> {
    adw::StyleManager::default().set_color_scheme(adw::ColorScheme::PreferDark);
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    let display = gtk::gdk::Display::default().expect("GTK is initialized");
    gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let window = adw::ApplicationWindow::builder().application(app).title("Install SplashOS").default_width(1000).default_height(720).build();
    let nav = adw::NavigationView::new();
    window.set_content(Some(&nav));

    let pill = |label: &str, suggested: bool| {
        let b = gtk::Button::with_label(label);
        b.add_css_class("pill");
        if suggested {
            b.add_css_class("suggested-action");
        }
        b
    };
    let radio_row = |title: &str, group: Option<&gtk::CheckButton>| {
        let check = gtk::CheckButton::new();
        check.set_group(group);
        let row = adw::ActionRow::builder().title(title).activatable_widget(&check).build();
        row.add_prefix(&check);
        (check, row)
    };
    let disk_list = gtk::ListBox::new();
    disk_list.add_css_class("boxed-list");
    disk_list.set_selection_mode(gtk::SelectionMode::None);
    let disk_next = pill("Next", true);
    disk_next.set_sensitive(false);

    let (mode_wipe, mode_wipe_row) = radio_row("Erase disk and install SplashOS", None);
    let (mode_free, mode_free_row) = radio_row("Install SplashOS alongside", Some(&mode_wipe));

    let fs_group = adw::PreferencesGroup::builder().title("File System").build();
    let mut fs_checks: Vec<(Filesystem, gtk::CheckButton, adw::ActionRow)> = Vec::new();
    for f in Filesystem::ALL {
        let first = fs_checks.first().map(|(_, c, _)| c.clone());
        let (check, row) = radio_row(f.title(), first.as_ref());
        fs_group.add(&row);
        fs_checks.push((f, check, row));
    }

    let ui = Rc::new(Ui {
        cfg,
        window: window.clone(),
        nav: nav.clone(),
        state: RefCell::new(State { disks: Vec::new(), disk: None, mode: Mode::Wipe, fs: Filesystem::DEFAULT }),
        start: pill("Get Started", true),
        disk_list,
        disk_checks: RefCell::default(),
        rescan: pill("Rescan", false),
        disk_next,
        mode_wipe,
        mode_free,
        mode_wipe_row,
        mode_free_row,
        fs_group,
        fs_checks,
        mode_next: pill("Next", true),
        summary: adw::PreferencesGroup::new(),
        summary_rows: RefCell::default(),
        install_btn: pill("Install", false),
        dialog: RefCell::default(),
        progress: gtk::ProgressBar::new(),
        progress_label: gtk::Label::new(Some("Starting")),
        end_button: RefCell::default(),
        error_label: RefCell::default(),
    });
    ui.progress.add_css_class("progress-big");
    ui.progress_label.add_css_class("dim-label");

    for (name, verb) in [("restart", "reboot"), ("poweroff", "poweroff")] {
        let a = gio::SimpleAction::new(name, None);
        let u = ui.clone();
        a.connect_activate(move |_, _| u.power(verb));
        window.add_action(&a);
    }

    for p in [welcome_page(&ui), disk_page(&ui), mode_page(&ui), confirm_page(&ui), progress_page(&ui)] {
        nav.add(&p);
    }
    nav.replace_with_tags(&["welcome"]);
    window.present();
    ui
}

/// A page with a header bar (no window buttons: kiosk) + power menu.
fn page(title: &str, tag: &str, content: &impl IsA<gtk::Widget>, can_pop: bool) -> adw::NavigationPage {
    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    header.set_show_back_button(can_pop);
    let menu = gio::Menu::new();
    menu.append(Some("Restart"), Some("win.restart"));
    menu.append(Some("Shut Down"), Some("win.poweroff"));
    header.pack_end(&gtk::MenuButton::builder().icon_name("system-shutdown-symbolic").menu_model(&menu).tooltip_text("Power").build());
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(content));
    let p = adw::NavigationPage::with_tag(&view, title, tag);
    p.set_can_pop(can_pop);
    p
}

fn clamp(child: &impl IsA<gtk::Widget>) -> adw::Clamp {
    adw::Clamp::builder().maximum_size(640).child(child).build()
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(spacing)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(16)
        .margin_end(16)
        .build()
}

fn heading(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("title-1");
    l
}

// ---------------------------------------------------------------------------
// welcome
// ---------------------------------------------------------------------------
fn welcome_page(ui: &Rc<Ui>) -> adw::NavigationPage {
    let status = adw::StatusPage::builder()
        .icon_name("system-software-install-symbolic")
        .title("Install SplashOS")
        .description(
            "SplashOS and the Splash Boot Manager will be installed on this computer. \
             The boot manager starts first and lets you pick SplashOS or any other \
             system that is installed.",
        )
        .vexpand(true)
        .build();
    ui.start.set_halign(gtk::Align::Center);
    if probe::uefi(&*ui.cfg.sys) {
        status.set_child(Some(&ui.start));
    } else {
        status.set_icon_name(Some("dialog-warning-symbolic"));
        status.set_title("UEFI Required");
        status.set_description(Some(
            "This computer was started in legacy BIOS mode. SplashOS boots through UEFI: \
             enable UEFI boot in the firmware settings and start the installer again.",
        ));
    }
    let u = ui.clone();
    ui.start.connect_clicked(move |_| {
        refresh_disks(&u);
        u.nav.push_by_tag("disk");
    });
    page("Welcome", "welcome", &status, false)
}

// ---------------------------------------------------------------------------
// disk selection
// ---------------------------------------------------------------------------
fn disk_page(ui: &Rc<Ui>) -> adw::NavigationPage {
    let content = vbox(18);
    let sub = gtk::Label::new(Some("Choose the disk to install SplashOS on."));
    sub.add_css_class("dim-label");
    content.append(&heading("Where should SplashOS go?"));
    content.append(&sub);
    content.append(&ui.disk_list);

    let u = ui.clone();
    ui.rescan.connect_clicked(move |_| refresh_disks(&u));
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    buttons.set_halign(gtk::Align::Center);
    buttons.set_margin_top(12);
    buttons.append(&ui.rescan);
    buttons.append(&ui.disk_next);
    content.append(&buttons);

    let u = ui.clone();
    ui.disk_next.connect_clicked(move |_| u.nav.push_by_tag("mode"));
    let scroll = gtk::ScrolledWindow::builder().child(&clamp(&content)).vexpand(true).build();
    page("Disk", "disk", &scroll, true)
}

pub fn refresh_disks(ui: &Rc<Ui>) {
    let disks = probe::disks(&*ui.cfg.sys);
    while let Some(row) = ui.disk_list.first_child() {
        ui.disk_list.remove(&row);
    }
    ui.state.borrow_mut().disk = None;
    ui.disk_next.set_sensitive(false);
    let mut checks: Vec<gtk::CheckButton> = Vec::new();
    for d in &disks {
        let check = gtk::CheckButton::new();
        check.set_group(checks.first());
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&d.title()))
            .subtitle(glib::markup_escape_text(&d.subtitle()))
            .activatable_widget(&check)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(d.icon()));
        row.add_suffix(&check);
        if let Some(why) = d.unusable() {
            row.set_sensitive(false);
            row.set_subtitle(&glib::markup_escape_text(&format!("{}  ·  {}  ·  {why}", disk_size(d.size), d.path)));
        }
        let u = ui.clone();
        let disk = d.clone();
        check.connect_toggled(move |c| {
            if c.is_active() {
                u.state.borrow_mut().disk = Some(disk.clone());
                u.disk_next.set_sensitive(true);
            }
        });
        ui.disk_list.append(&row);
        checks.push(check);
    }
    if disks.is_empty() {
        let row = adw::ActionRow::builder().title("No disks found").subtitle("Connect a disk and press Rescan").build();
        ui.disk_list.append(&row);
    }
    *ui.disk_checks.borrow_mut() = checks;
    ui.state.borrow_mut().disks = disks;
}

// ---------------------------------------------------------------------------
// installation type + file system
// ---------------------------------------------------------------------------
fn mode_page(ui: &Rc<Ui>) -> adw::NavigationPage {
    let content = vbox(18);
    content.append(&heading("Installation Type"));
    let group = adw::PreferencesGroup::new();
    group.add(&ui.mode_wipe_row);
    group.add(&ui.mode_free_row);
    content.append(&group);
    content.append(&ui.fs_group);

    ui.mode_next.set_halign(gtk::Align::Center);
    ui.mode_next.set_margin_top(12);
    content.append(&ui.mode_next);

    let u = ui.clone();
    ui.mode_next.connect_clicked(move |_| {
        let mode = if u.mode_free.is_active() { Mode::Free } else { Mode::Wipe };
        let fs = u.fs_checks.iter().find(|(_, c, _)| c.is_active()).map(|(f, _, _)| *f).unwrap_or(Filesystem::DEFAULT);
        {
            let mut st = u.state.borrow_mut();
            st.mode = mode;
            st.fs = fs;
        }
        fill_summary(&u);
        u.nav.push_by_tag("confirm");
    });

    let scroll = gtk::ScrolledWindow::builder().child(&clamp(&content)).vexpand(true).build();
    let p = page("Installation Type", "mode", &scroll, true);
    let u = ui.clone();
    p.connect_showing(move |_| update_modes(&u));
    p
}

pub fn update_modes(ui: &Rc<Ui>) {
    let st = ui.state.borrow();
    let Some(d) = st.disk.as_ref() else { return };
    let wipe_sub = if d.partitions == 0 {
        format!("{} will be set up for SplashOS", d.title())
    } else {
        format!("Everything on {} ({}) will be deleted", d.title(), d.summary())
    };
    ui.mode_wipe_row.set_subtitle(&glib::markup_escape_text(&wipe_sub));
    match d.free_unavailable() {
        Some(why) => {
            ui.mode_free_row.set_sensitive(false);
            ui.mode_free_row.set_subtitle(&glib::markup_escape_text(&why));
            ui.mode_wipe.set_active(true);
        }
        None => {
            ui.mode_free_row.set_sensitive(true);
            ui.mode_free_row.set_subtitle(&glib::markup_escape_text(&format!(
                "Uses {} of free space; {} stay untouched and selectable in the boot manager",
                human(d.free_bytes()),
                if d.contents.is_empty() { "the existing systems".to_string() } else { d.contents.join(", ") }
            )));
            // installing next to what is there is the safer default
            ui.mode_free.set_active(true);
        }
    }

    // file systems: the chosen one (bcachefs by default) if this medium can
    // create it, else the first one it can
    let mut usable = Vec::new();
    for (f, check, row) in &ui.fs_checks {
        let why = f.unavailable(&*ui.cfg.sys);
        row.set_sensitive(why.is_none());
        let sub = match &why {
            Some(w) => w.clone(),
            None if *f == Filesystem::DEFAULT => format!("{} (recommended)", f.description()),
            None => f.description().to_string(),
        };
        row.set_subtitle(&glib::markup_escape_text(&sub));
        if why.is_none() {
            usable.push((*f, check.clone()));
        }
    }
    let pick = usable.iter().find(|(f, _)| *f == st.fs).or(usable.first());
    match pick {
        Some((_, check)) => {
            check.set_active(true);
            ui.fs_group.set_description(Some("Used for SplashOS, its logs and your data. The boot manager partition stays ext4."));
            ui.mode_next.set_sensitive(true);
        }
        None => {
            ui.fs_group.set_description(Some("This installation medium cannot create any supported file system."));
            ui.mode_next.set_sensitive(false);
        }
    }
}

// ---------------------------------------------------------------------------
// confirm
// ---------------------------------------------------------------------------
pub fn fill_summary(ui: &Rc<Ui>) {
    for w in ui.summary_rows.borrow_mut().drain(..) {
        ui.summary.remove(&w);
    }
    let st = ui.state.borrow();
    let Some(d) = st.disk.as_ref() else { return };
    let fs = st.fs;
    let mut rows: Vec<(String, String)> = vec![("Disk".into(), format!("{} ({}, {})", d.title(), disk_size(d.size), d.path))];
    match st.mode {
        Mode::Wipe => {
            rows.push(("Type".into(), "Erase the whole disk".into()));
            rows.push((
                "Partitions".into(),
                format!("EFI 512 MiB, Boot Manager 8 GiB (ext4), SplashOS 20 GiB, Logs 2 GiB, Data: the rest ({})", fs.title()),
            ));
        }
        Mode::Free => {
            rows.push(("Type".into(), format!("Alongside, in {} of free space", human(d.free_bytes()))));
            rows.push((
                "EFI".into(),
                if d.has_esp { "The disk's existing EFI System Partition".into() } else { "A new 512 MiB EFI System Partition".into() },
            ));
        }
    }
    rows.push(("File System".into(), format!("{} for SplashOS, logs and data", fs.title())));
    rows.push(("Startup".into(), "The Splash Boot Manager becomes the default; other systems stay in its menu".into()));
    let mut added = Vec::new();
    for (k, v) in rows {
        let r = adw::ActionRow::builder().title(k).subtitle(glib::markup_escape_text(&v)).subtitle_selectable(true).build();
        r.add_css_class("property");
        ui.summary.add(&r);
        added.push(r);
    }
    *ui.summary_rows.borrow_mut() = added;
    let wipe = st.mode == Mode::Wipe;
    ui.install_btn.set_label(if wipe { "Erase Disk and Install" } else { "Install" });
    ui.install_btn.remove_css_class("destructive-action");
    ui.install_btn.remove_css_class("suggested-action");
    ui.install_btn.add_css_class(if wipe { "destructive-action" } else { "suggested-action" });
}

fn confirm_page(ui: &Rc<Ui>) -> adw::NavigationPage {
    let content = vbox(18);
    content.append(&heading("Ready to Install"));
    content.append(&ui.summary);
    ui.install_btn.set_halign(gtk::Align::Center);
    ui.install_btn.set_margin_top(12);
    content.append(&ui.install_btn);
    let u = ui.clone();
    ui.install_btn.connect_clicked(move |_| confirm_and_install(&u));
    page("Ready", "confirm", &clamp(&content), true)
}

fn confirm_and_install(ui: &Rc<Ui>) {
    let (disk, mode) = {
        let st = ui.state.borrow();
        (st.disk.clone(), st.mode)
    };
    let Some(disk) = disk else { return };
    if mode == Mode::Free {
        start_install(ui);
        return;
    }
    let dialog = adw::AlertDialog::new(
        Some("Erase the Disk?"),
        Some(&format!("All data on {} ({}) will be permanently deleted. This cannot be undone.", disk.title(), disk_size(disk.size))),
    );
    dialog.add_responses(&[("cancel", "Cancel"), ("erase", "Erase and Install")]);
    dialog.set_response_appearance("erase", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let u = ui.clone();
    dialog.connect_response(None, move |_, r| {
        if r == "erase" {
            start_install(&u);
        }
    });
    dialog.present(Some(&ui.window));
    *ui.dialog.borrow_mut() = Some(dialog);
}

// ---------------------------------------------------------------------------
// progress / finish
// ---------------------------------------------------------------------------
fn progress_page(ui: &Rc<Ui>) -> adw::NavigationPage {
    let content = vbox(18);
    content.set_valign(gtk::Align::Center);
    content.set_vexpand(true);
    content.append(&heading("Installing SplashOS"));
    content.append(&ui.progress);
    content.append(&ui.progress_label);
    page("Installing", "progress", &clamp(&content), false)
}

/// The backend's command line for the current choices.
pub fn backend_args(st: &State, extra: &[String]) -> Vec<String> {
    let disk = st.disk.as_ref().expect("a disk is chosen before installing");
    let mut args: Vec<String> =
        vec!["--disk".into(), disk.path.clone(), "--mode".into(), st.mode.name().into(), "--filesystem".into(), st.fs.name().into(), "--yes".into()];
    if st.mode == Mode::Free {
        if let Some((start, n)) = disk.free {
            args.extend(["--free-start".into(), start.to_string(), "--free-sectors".into(), n.to_string()]);
        }
    }
    args.extend(extra.iter().cloned());
    args
}

enum Msg {
    Event(Event),
    Exit(bool),
}

pub fn start_install(ui: &Rc<Ui>) {
    ui.progress.set_fraction(0.0);
    ui.progress_label.set_label("Starting");
    ui.nav.replace_with_tags(&["progress"]);
    let args = backend_args(&ui.state.borrow(), &ui.cfg.backend_args);
    let backend = ui.cfg.backend.clone();

    let (tx, rx) = mpsc::channel::<Msg>();
    std::thread::spawn(move || run_backend(&backend, &args, tx));

    let u = ui.clone();
    let log: Rc<RefCell<Vec<String>>> = Rc::default();
    let done = Rc::new(RefCell::new(false));
    glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Event(Event::Progress(f, text)) => {
                    u.progress.set_fraction(f);
                    u.progress_label.set_label(&text);
                }
                Msg::Event(Event::Log(l)) => {
                    let mut log = log.borrow_mut();
                    log.push(l);
                    if log.len() > 40 {
                        log.remove(0);
                    }
                }
                Msg::Event(Event::Error(e)) => *u.error_label.borrow_mut() = Some(e),
                Msg::Event(Event::Done) => *done.borrow_mut() = true,
                Msg::Exit(ok) => {
                    if ok && *done.borrow() {
                        finish_page(&u);
                    } else {
                        let e = u.error_label.borrow().clone().unwrap_or_else(|| "The installer stopped unexpectedly.".into());
                        let tail = log.borrow().iter().rev().take(12).rev().cloned().collect::<Vec<_>>().join("\n");
                        failed_page(&u, &e, &tail);
                    }
                    return glib::ControlFlow::Break;
                }
            }
        }
        glib::ControlFlow::Continue
    });
}

fn run_backend(backend: &str, args: &[String], tx: mpsc::Sender<Msg>) {
    let child = Command::new(backend).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::Event(Event::Error(format!("Could not start {backend}: {e}"))));
            let _ = tx.send(Msg::Exit(false));
            return;
        }
    };
    let err = child.stderr.take().expect("piped stderr");
    let etx = tx.clone();
    let errs = std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            eprintln!("{line}");
            let _ = etx.send(Msg::Event(Event::Log(line)));
        }
    });
    for line in BufReader::new(child.stdout.take().expect("piped stdout")).lines().map_while(Result::ok) {
        eprintln!("{line}");
        let _ = tx.send(Msg::Event(protocol::parse(&line)));
    }
    let _ = errs.join();
    let ok = child.wait().is_ok_and(|s| s.success());
    let _ = tx.send(Msg::Exit(ok));
}

fn finish_page(ui: &Rc<Ui>) {
    let status = adw::StatusPage::builder()
        .icon_name("emblem-ok-symbolic")
        .title("SplashOS Is Installed")
        .description("Remove the installation medium and restart. The Splash Boot Manager starts SplashOS; hold the Super key while it starts to choose another system.")
        .vexpand(true)
        .build();
    let restart = gtk::Button::with_label("Restart Now");
    restart.add_css_class("suggested-action");
    restart.add_css_class("pill");
    restart.set_halign(gtk::Align::Center);
    let u = ui.clone();
    restart.connect_clicked(move |_| u.power("reboot"));
    status.set_child(Some(&restart));
    *ui.end_button.borrow_mut() = Some(restart);
    ui.nav.replace(&[page("Done", "done", &status, false)]);
}

fn failed_page(ui: &Rc<Ui>, error: &str, log: &str) {
    let content = vbox(12);
    let status = adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title("Installation Failed")
        .description(glib::markup_escape_text(error))
        .build();
    content.append(&status);
    if !log.is_empty() {
        let text = gtk::Label::new(Some(log));
        text.set_wrap(true);
        text.set_selectable(true);
        text.set_xalign(0.0);
        text.add_css_class("monospace");
        text.add_css_class("dim-label");
        content.append(&text);
    }
    let again = gtk::Button::with_label("Start Over");
    again.add_css_class("pill");
    again.set_halign(gtk::Align::Center);
    let u = ui.clone();
    again.connect_clicked(move |_| {
        *u.error_label.borrow_mut() = None;
        refresh_disks(&u);
        u.nav.replace_with_tags(&["welcome"]);
    });
    content.append(&again);
    *ui.end_button.borrow_mut() = Some(again);
    let scroll = gtk::ScrolledWindow::builder().child(&clamp(&content)).vexpand(true).build();
    ui.nav.replace(&[page("Failed", "failed", &scroll, false)]);
}
