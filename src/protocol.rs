//! The line protocol between splashos-install (stdout) and the GUI:
//!
//! ```text
//! PROGRESS <percent> <message>
//! ERROR <message>              (then exit 1)
//! DONE
//! ```
//! Anything else is log output.

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// fraction 0..=1, message
    Progress(f64, String),
    Error(String),
    Done,
    Log(String),
}

pub fn parse(line: &str) -> Event {
    if let Some(rest) = line.strip_prefix("PROGRESS ") {
        let (pct, text) = rest.split_once(' ').unwrap_or((rest, ""));
        match pct.parse::<f64>() {
            Ok(p) => Event::Progress((p / 100.0).clamp(0.0, 1.0), text.to_string()),
            Err(_) => Event::Log(line.to_string()),
        }
    } else if let Some(e) = line.strip_prefix("ERROR ") {
        Event::Error(e.to_string())
    } else if line == "DONE" {
        Event::Done
    } else {
        Event::Log(line.to_string())
    }
}

pub fn progress(pct: u32, msg: &str) -> String {
    format!("PROGRESS {pct} {msg}")
}

pub fn error(msg: &str) -> String {
    format!("ERROR {msg}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        assert_eq!(parse(&progress(42, "Copying SplashOS")), Event::Progress(0.42, "Copying SplashOS".into()));
        assert_eq!(parse("PROGRESS 100"), Event::Progress(1.0, String::new()));
        assert_eq!(parse("PROGRESS 250 x"), Event::Progress(1.0, "x".into()));
        assert_eq!(parse("PROGRESS abc x"), Event::Log("PROGRESS abc x".into()));
        assert_eq!(parse(&error("disk gone")), Event::Error("disk gone".into()));
        assert_eq!(parse("DONE"), Event::Done);
        assert_eq!(parse("mkfs.btrfs: ok"), Event::Log("mkfs.btrfs: ok".into()));
    }
}
