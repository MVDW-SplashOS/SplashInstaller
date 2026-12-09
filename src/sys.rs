//! Everything the installer asks of the running system goes through [`Sys`]:
//! running tools (lsblk, sfdisk, mkfs.*, mount, ...), reading /proc and
//! /sys, and a few file tests. [`RealSys`] is the machine; [`FakeSys`]
//! answers from a script, so the probe, the GUI and the backend can be
//! exercised without disks or root.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileTypeExt;
use std::process::{Command, Stdio};

/// What a command left behind.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Out {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(stdout: &str) -> Out {
        Out { ok: true, stdout: stdout.into(), stderr: String::new() }
    }

    pub fn fail(stderr: &str) -> Out {
        Out { ok: false, stdout: String::new(), stderr: stderr.into() }
    }

    /// stdout, trimmed
    pub fn text(&self) -> &str {
        self.stdout.trim()
    }
}

pub trait Sys {
    /// Run a command, capture stdout and stderr.
    fn run(&self, cmd: &str, args: &[&str]) -> Out;
    /// Run a command with `input` on stdin.
    fn run_input(&self, cmd: &str, args: &[&str], input: &str) -> Out;
    /// Run a command and hand every stdout line to `line` as it arrives.
    fn run_stream(&self, cmd: &str, args: &[&str], line: &mut dyn FnMut(&str)) -> Out;
    fn read(&self, path: &str) -> Option<String>;
    fn exists(&self, path: &str) -> bool;
    fn is_block(&self, path: &str) -> bool;
    /// Is `name` an executable on PATH (the sbin directories included)?
    fn which(&self, name: &str) -> bool;
    fn env(&self, key: &str) -> Option<String>;
    fn euid(&self) -> u32;
    fn canonicalize(&self, path: &str) -> String;
    /// Bytes available to root on the filesystem mounted at `path`.
    fn free_bytes(&self, path: &str) -> Option<u64>;
}

/// PATH plus the sbin directories: the GUI may start with a user's PATH,
/// and mkfs.*, sfdisk, blkid, ... live in sbin.
pub fn search_path(path: Option<String>) -> String {
    let mut dirs: Vec<String> =
        path.unwrap_or_default().split(':').filter(|d| !d.is_empty()).map(String::from).collect();
    for d in ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"] {
        if !dirs.iter().any(|x| x == d) {
            dirs.push(d.into());
        }
    }
    dirs.join(":")
}

pub struct RealSys {
    path: String,
}

impl Default for RealSys {
    fn default() -> Self {
        RealSys { path: search_path(std::env::var("PATH").ok()) }
    }
}

impl RealSys {
    fn command(&self, cmd: &str, args: &[&str]) -> Command {
        let mut c = Command::new(cmd);
        c.args(args).env("PATH", &self.path).stdin(Stdio::null());
        c
    }
}

fn finish(child: std::io::Result<std::process::Output>) -> Out {
    match child {
        Ok(o) => Out {
            ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).into(),
            stderr: String::from_utf8_lossy(&o.stderr).into(),
        },
        Err(e) => Out::fail(&e.to_string()),
    }
}

impl Sys for RealSys {
    fn run(&self, cmd: &str, args: &[&str]) -> Out {
        finish(self.command(cmd, args).output())
    }

    fn run_input(&self, cmd: &str, args: &[&str], input: &str) -> Out {
        let mut c = self.command(cmd, args);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = c.spawn().and_then(|mut child| {
            // a tool that exits without reading its stdin is not an error here
            let _ = child.stdin.take().expect("piped stdin").write_all(input.as_bytes());
            child.wait_with_output()
        });
        finish(child)
    }

    fn run_stream(&self, cmd: &str, args: &[&str], line: &mut dyn FnMut(&str)) -> Out {
        let mut c = self.command(cmd, args);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match c.spawn() {
            Ok(c) => c,
            Err(e) => return Out::fail(&e.to_string()),
        };
        let err = child.stderr.take().expect("piped stderr");
        let errs = std::thread::spawn(move || std::io::read_to_string(err).unwrap_or_default());
        let mut stdout = String::new();
        for l in BufReader::new(child.stdout.take().expect("piped stdout")).lines().map_while(Result::ok) {
            line(&l);
            stdout.push_str(&l);
            stdout.push('\n');
        }
        let ok = child.wait().map(|s| s.success()).unwrap_or(false);
        Out { ok, stdout, stderr: errs.join().unwrap_or_default() }
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn exists(&self, path: &str) -> bool {
        std::path::Path::new(path).exists()
    }

    fn is_block(&self, path: &str) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
    }

    fn which(&self, name: &str) -> bool {
        use std::os::unix::fs::PermissionsExt;
        self.path.split(':').any(|d| {
            std::fs::metadata(format!("{d}/{name}")).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn euid(&self) -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail
        unsafe { libc::geteuid() }
    }

    fn canonicalize(&self, path: &str) -> String {
        std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string())
    }

    fn free_bytes(&self, path: &str) -> Option<u64> {
        let c = std::ffi::CString::new(path).ok()?;
        // SAFETY: c is a valid C string, st a properly sized out buffer
        unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut st) != 0 {
                return None;
            }
            Some(st.f_bavail * st.f_frsize)
        }
    }
}

// ---------------------------------------------------------------------------
// FakeSys
// ---------------------------------------------------------------------------

struct Rule {
    pattern: String,
    out: Out,
    once: bool,
}

/// A scripted system. A command line (`cmd arg arg ...`) is answered by the
/// first rule whose pattern it starts with; `once` rules are used up.
/// Unmatched commands succeed with no output. Every call is recorded.
#[derive(Default)]
pub struct FakeSys {
    rules: RefCell<Vec<Rule>>,
    pub files: RefCell<HashMap<String, String>>,
    pub paths: RefCell<HashSet<String>>,
    pub blocks: RefCell<HashSet<String>>,
    pub commands: RefCell<HashSet<String>>,
    pub envs: RefCell<HashMap<String, String>>,
    pub links: RefCell<HashMap<String, String>>,
    pub uid: Cell<u32>,
    pub free: Cell<Option<u64>>,
    /// command lines run, in order
    pub calls: RefCell<Vec<String>>,
    /// stdin of run_input calls, in order
    pub inputs: RefCell<Vec<String>>,
}

impl FakeSys {
    pub fn new() -> FakeSys {
        FakeSys::default()
    }

    /// Answer commands starting with `pattern` with `out` (after earlier rules).
    pub fn on(&self, pattern: &str, out: Out) -> &Self {
        self.rules.borrow_mut().push(Rule { pattern: pattern.into(), out, once: false });
        self
    }

    /// Answer the next command starting with `pattern` once, before any other rule.
    pub fn once(&self, pattern: &str, out: Out) -> &Self {
        let mut rules = self.rules.borrow_mut();
        let at = rules.iter().position(|r| !r.once).unwrap_or(rules.len());
        rules.insert(at, Rule { pattern: pattern.into(), out, once: true });
        self
    }

    /// Answer commands starting with `pattern` with `out`, before every earlier rule.
    pub fn first(&self, pattern: &str, out: Out) -> &Self {
        self.rules.borrow_mut().insert(0, Rule { pattern: pattern.into(), out, once: false });
        self
    }

    pub fn file(&self, path: &str, content: &str) -> &Self {
        self.files.borrow_mut().insert(path.into(), content.into());
        self
    }

    pub fn path(&self, path: &str) -> &Self {
        self.paths.borrow_mut().insert(path.into());
        self
    }

    pub fn block(&self, path: &str) -> &Self {
        self.blocks.borrow_mut().insert(path.into());
        self
    }

    pub fn command(&self, name: &str) -> &Self {
        self.commands.borrow_mut().insert(name.into());
        self
    }

    pub fn set_env(&self, key: &str, value: &str) -> &Self {
        self.envs.borrow_mut().insert(key.into(), value.into());
        self
    }

    pub fn link(&self, from: &str, to: &str) -> &Self {
        self.links.borrow_mut().insert(from.into(), to.into());
        self
    }

    /// Did a command line starting with `prefix` run?
    pub fn ran(&self, prefix: &str) -> bool {
        self.calls.borrow().iter().any(|c| c.starts_with(prefix))
    }

    fn answer(&self, cmd: &str, args: &[&str]) -> Out {
        let line = std::iter::once(cmd).chain(args.iter().copied()).collect::<Vec<_>>().join(" ");
        self.calls.borrow_mut().push(line.clone());
        let mut rules = self.rules.borrow_mut();
        let Some(i) = rules.iter().position(|r| line.starts_with(&r.pattern)) else {
            return Out::ok("");
        };
        if rules[i].once {
            rules.remove(i).out
        } else {
            rules[i].out.clone()
        }
    }
}

impl Sys for FakeSys {
    fn run(&self, cmd: &str, args: &[&str]) -> Out {
        self.answer(cmd, args)
    }

    fn run_input(&self, cmd: &str, args: &[&str], input: &str) -> Out {
        self.inputs.borrow_mut().push(input.into());
        self.answer(cmd, args)
    }

    fn run_stream(&self, cmd: &str, args: &[&str], line: &mut dyn FnMut(&str)) -> Out {
        let out = self.answer(cmd, args);
        out.stdout.lines().for_each(line);
        out
    }

    fn read(&self, path: &str) -> Option<String> {
        self.files.borrow().get(path).cloned()
    }

    fn exists(&self, path: &str) -> bool {
        self.paths.borrow().contains(path) || self.files.borrow().contains_key(path) || self.blocks.borrow().contains(path)
    }

    fn is_block(&self, path: &str) -> bool {
        self.blocks.borrow().contains(path)
    }

    fn which(&self, name: &str) -> bool {
        self.commands.borrow().contains(name)
    }

    fn env(&self, key: &str) -> Option<String> {
        self.envs.borrow().get(key).cloned()
    }

    fn euid(&self) -> u32 {
        self.uid.get()
    }

    fn canonicalize(&self, path: &str) -> String {
        self.links.borrow().get(path).cloned().unwrap_or_else(|| path.to_string())
    }

    fn free_bytes(&self, _path: &str) -> Option<u64> {
        self.free.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_path_adds_sbin_once() {
        assert_eq!(search_path(Some("/opt/x::/usr/bin".into())), "/opt/x:/usr/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/bin");
        assert!(search_path(None).starts_with("/usr/local/sbin:"));
    }

    #[test]
    fn real_run_variants() {
        let s = RealSys::default();
        let o = s.run("sh", &["-c", "echo out; echo err >&2; exit 3"]);
        assert!(!o.ok);
        assert_eq!(o.text(), "out");
        assert_eq!(o.stderr.trim(), "err");
        assert!(!s.run("/nonexistent/tool", &[]).ok);

        let o = s.run_input("sh", &["-c", "cat; echo done"], "in\n");
        assert!(o.ok);
        assert_eq!(o.stdout, "in\ndone\n");
        // the tool exits without reading stdin: still fine
        assert!(s.run_input("true", &[], &"x".repeat(1 << 20)).ok);
        assert!(!s.run_input("/nonexistent/tool", &[], "").ok);

        let mut seen = Vec::new();
        let o = s.run_stream("sh", &["-c", "echo 1; echo 2; echo e >&2"], &mut |l| seen.push(l.to_string()));
        assert!(o.ok);
        assert_eq!(seen, ["1", "2"]);
        assert_eq!(o.stdout, "1\n2\n");
        assert_eq!(o.stderr, "e\n");
        let mut never = |l: &str| seen.push(l.to_string());
        assert!(!s.run_stream("/nonexistent/tool", &[], &mut never).ok);
        never("x");
    }

    #[test]
    fn real_files_and_env() {
        let s = RealSys::default();
        assert!(s.read("/proc/self/status").is_some());
        assert!(s.read("/nonexistent").is_none());
        assert!(s.exists("/proc"));
        assert!(!s.exists("/nonexistent"));
        assert!(!s.is_block("/proc/self/status"));
        assert!(s.which("sh"));
        assert!(!s.which("no-such-tool-here"));
        assert!(!s.which("."), "directories are not commands");
        assert!(s.env("PATH").is_some());
        assert_eq!(s.euid(), unsafe { libc::geteuid() });
        assert_eq!(s.canonicalize("/proc/self/../self"), s.canonicalize("/proc/self"));
        assert_eq!(s.canonicalize("/nonexistent/x"), "/nonexistent/x");
        assert!(s.free_bytes("/").is_some());
        assert!(s.free_bytes("/nonexistent").is_none());
        assert!(s.free_bytes("a\0b").is_none());
    }

    #[test]
    fn fake_rules() {
        let f = FakeSys::new();
        f.on("lsblk", Out::ok("all"));
        f.once("lsblk -d", Out::ok("first"));
        f.once("lsblk -d", Out::ok("second"));
        f.first("lsblk -x", Out::fail("bad"));
        assert_eq!(f.run("lsblk", &["-d"]).stdout, "first");
        assert_eq!(f.run("lsblk", &["-d"]).stdout, "second");
        assert_eq!(f.run("lsblk", &["-d"]).stdout, "all");
        assert!(!f.run("lsblk", &["-x"]).ok);
        assert_eq!(f.run("other", &[]), Out::ok(""));
        assert!(f.ran("lsblk -d"));
        assert!(!f.ran("mount"));
        assert_eq!(f.run_input("sfdisk", &["/dev/x"], "spec").stdout, "");
        assert_eq!(f.inputs.borrow().as_slice(), ["spec"]);
        f.on("unsquashfs", Out::ok("10\n20\n"));
        let mut seen = Vec::new();
        f.run_stream("unsquashfs", &[], &mut |l| seen.push(l.to_string()));
        assert_eq!(seen, ["10", "20"]);
    }

    #[test]
    fn fake_state() {
        let f = FakeSys::new();
        f.file("/a", "x").path("/dir").block("/dev/sda").command("mkfs.btrfs").set_env("K", "V").link("/l", "/t");
        f.uid.set(7);
        f.free.set(Some(5));
        assert_eq!(f.read("/a").as_deref(), Some("x"));
        assert!(f.read("/b").is_none());
        assert!(f.exists("/a") && f.exists("/dir") && f.exists("/dev/sda") && !f.exists("/b"));
        assert!(f.is_block("/dev/sda") && !f.is_block("/a"));
        assert!(f.which("mkfs.btrfs") && !f.which("mkfs.bcachefs"));
        assert_eq!(f.env("K").as_deref(), Some("V"));
        assert_eq!(f.euid(), 7);
        assert_eq!(f.canonicalize("/l"), "/t");
        assert_eq!(f.canonicalize("/m"), "/m");
        assert_eq!(f.free_bytes("/"), Some(5));
        assert_eq!(Out::fail("e").text(), "");
    }
}
