//! splash-installer: the SplashOS installer GUI; `--probe` prints what it
//! sees (disks, installation medium, file systems) and exits.

use splash_installer::gui::{self, Config};
use splash_installer::probe;
use splash_installer::sys::RealSys;
use std::rc::Rc;

fn main() -> gtk::glib::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--probe") {
        print!("{}", probe::report(&RealSys::default()));
        return gtk::glib::ExitCode::SUCCESS;
    }
    gui::run(|| Config::from_env(Rc::new(RealSys::default())))
}
