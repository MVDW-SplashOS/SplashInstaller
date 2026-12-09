//! SplashOS installer: the libadwaita GUI ([`gui`]) and its backend
//! ([`install`], the `splashos-install` binary), sharing the disk probe, the
//! partition layout and the live-medium detection.

pub mod fs;
pub mod gui;
pub mod install;
pub mod layout;
pub mod medium;
pub mod probe;
pub mod protocol;
pub mod sys;
pub mod units;
