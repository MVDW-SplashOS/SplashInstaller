//! The SplashOS partition layout and the arithmetic around it, shared by the
//! GUI (what fits where) and the backend (what gets written).
//!
//! ```text
//! ESP          512 MiB  vfat      EFI               \EFI\SplashOS\splashbm.efi
//! boot manager   8 GiB  ext4      SplashBootloader  boot manager root + BLS tree
//! SplashOS      20 GiB  <fs>      SplashOS          read-only image root
//! logs           2 GiB  <fs>      splashos-logs     /var/log
//! data         rest     <fs>      splashos-data     /var (+ /home), >= 16 GiB
//! ```
//! `<fs>` is the chosen [`crate::fs::Filesystem`].

use crate::units::{GIB, MIB};
use serde_json::Value;

pub const ESP_SIZE: u64 = 512 * MIB;
pub const BM_SIZE: u64 = 8 * GIB;
pub const ROOT_SIZE: u64 = 20 * GIB;
pub const LOGS_SIZE: u64 = 2 * GIB;
pub const DATA_MIN: u64 = 16 * GIB;
/// free space needed on a reused ESP (the boot manager kernel)
pub const ESP_NEED: u64 = 64 * MIB;

pub const ESP_TYPE: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const LINUX_TYPE: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

pub const LABEL_ESP: &str = "EFI";
pub const LABEL_BM: &str = "SplashBootloader";
pub const LABEL_ROOT: &str = "SplashOS";
pub const LABEL_LOGS: &str = "splashos-logs";
pub const LABEL_DATA: &str = "splashos-data";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// a new GPT on the whole disk
    Wipe,
    /// into unpartitioned space of an existing GPT disk
    Free,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Wipe => "wipe",
            Mode::Free => "free",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        [Mode::Wipe, Mode::Free].into_iter().find(|m| m.name() == s)
    }
}

/// Smallest disk an erase install fits on.
pub fn wipe_needed() -> u64 {
    ESP_SIZE + BM_SIZE + ROOT_SIZE + LOGS_SIZE + DATA_MIN + 2 * MIB
}

/// Free space an alongside install needs.
pub fn free_needed(has_esp: bool) -> u64 {
    BM_SIZE + ROOT_SIZE + LOGS_SIZE + DATA_MIN + if has_esp { 0 } else { ESP_SIZE }
}

pub fn is_esp(parttype: &str) -> bool {
    parttype.eq_ignore_ascii_case(ESP_TYPE)
}

/// One partition to create. Sizes and starts are in sectors.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    /// None: right after the previous one (sfdisk decides)
    pub start: Option<u64>,
    /// None: the rest of the region / disk
    pub size: Option<u64>,
    pub ty: &'static str,
    pub name: &'static str,
}

/// bytes -> sectors, rounded up to whole MiB
fn sectors(bytes: u64, sector: u64) -> u64 {
    let align = MIB / sector;
    bytes.div_ceil(sector).div_ceil(align) * align
}

/// The five partitions of an erase install.
pub fn wipe_parts(sector: u64) -> Vec<Part> {
    let p = |size: Option<u64>, ty, name| Part { start: None, size: size.map(|b| sectors(b, sector)), ty, name };
    vec![
        p(Some(ESP_SIZE), ESP_TYPE, "EFI System"),
        p(Some(BM_SIZE), LINUX_TYPE, "SplashOS Boot Manager"),
        p(Some(ROOT_SIZE), LINUX_TYPE, "SplashOS"),
        p(Some(LOGS_SIZE), LINUX_TYPE, "SplashOS logs"),
        p(None, LINUX_TYPE, "SplashOS data"),
    ]
}

/// Align a free region: start up to 1 MiB, length down to whole MiB.
pub fn align_region(start: u64, len: u64, sector: u64) -> (u64, u64) {
    let align = MIB / sector;
    let s = start.div_ceil(align) * align;
    let n = len.saturating_sub(s - start) / align * align;
    (s, n)
}

/// Partitions of an alongside install in the (aligned) region, with an
/// ESP first when the disk has none.
pub fn free_parts(start: u64, len: u64, sector: u64, new_esp: bool) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut at = start;
    let mut add = |bytes: Option<u64>, ty, name| {
        let size = bytes.map(|b| sectors(b, sector)).unwrap_or(start + len - at);
        parts.push(Part { start: Some(at), size: Some(size), ty, name });
        at += size;
    };
    if new_esp {
        add(Some(ESP_SIZE), ESP_TYPE, "EFI System");
    }
    add(Some(BM_SIZE), LINUX_TYPE, "SplashOS Boot Manager");
    add(Some(ROOT_SIZE), LINUX_TYPE, "SplashOS");
    add(Some(LOGS_SIZE), LINUX_TYPE, "SplashOS logs");
    add(None, LINUX_TYPE, "SplashOS data");
    parts
}

/// The sfdisk script for `parts` (with a `label: gpt` header for a new table).
pub fn sfdisk_script(parts: &[Part], new_table: bool) -> String {
    let mut s = String::new();
    if new_table {
        s.push_str("label: gpt\n");
    }
    for p in parts {
        let mut f = Vec::new();
        if let Some(st) = p.start {
            f.push(format!("start={st}"));
        }
        if let Some(n) = p.size {
            f.push(format!("size={n}"));
        }
        f.push(format!("type={}", p.ty));
        f.push(format!("name=\"{}\"", p.name));
        s.push_str(&f.join(", "));
        s.push('\n');
    }
    s
}

/// A partition as `sfdisk -J` reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct TablePart {
    pub node: String,
    pub start: u64,
    pub size: u64,
    pub ty: String,
}

impl TablePart {
    /// /dev/nvme0n1p3 -> 3
    pub fn number(&self) -> Option<u32> {
        let digits: String = self.node.chars().rev().take_while(char::is_ascii_digit).collect();
        digits.chars().rev().collect::<String>().parse().ok()
    }
}

/// `sfdisk -J` output.
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    /// gpt, dos
    pub label: String,
    pub sector: u64,
    pub first: u64,
    pub last: u64,
    pub parts: Vec<TablePart>,
}

pub fn num(v: &Value, k: &str) -> u64 {
    match v.get(k) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

impl Table {
    pub fn parse(json: &str) -> Option<Table> {
        let v: Value = serde_json::from_str(json).ok()?;
        let t = v.get("partitiontable")?;
        let parts = t["partitions"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|p| TablePart { node: text(p, "node"), start: num(p, "start"), size: num(p, "size"), ty: text(p, "type") })
                    .collect()
            })
            .unwrap_or_default();
        Some(Table {
            label: text(t, "label"),
            sector: num(t, "sectorsize").max(512),
            first: num(t, "firstlba"),
            last: num(t, "lastlba"),
            parts,
        })
    }

    pub fn by_start(&self, start: u64) -> Option<&TablePart> {
        self.parts.iter().find(|p| p.start == start)
    }

    /// Largest unpartitioned region (GPT only), aligned: (start, sectors).
    pub fn largest_free(&self) -> Option<(u64, u64)> {
        if self.label != "gpt" || self.last == 0 {
            return None;
        }
        let mut used: Vec<(u64, u64)> = self.parts.iter().map(|p| (p.start, p.start + p.size)).collect();
        used.sort();
        let mut gaps = Vec::new();
        let mut cursor = self.first;
        for (s, e) in used {
            if s > cursor {
                gaps.push((cursor, s - cursor));
            }
            cursor = cursor.max(e);
        }
        if self.last + 1 > cursor {
            gaps.push((cursor, self.last + 1 - cursor));
        }
        gaps.into_iter()
            .map(|(s, n)| align_region(s, n, self.sector))
            .filter(|&(_, n)| n > 0)
            .fold(None, |best: Option<(u64, u64)>, g| if best.is_some_and(|b| b.1 >= g.1) { best } else { Some(g) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(Mode::parse("wipe"), Some(Mode::Wipe));
        assert_eq!(Mode::parse("free"), Some(Mode::Free));
        assert_eq!(Mode::parse("x"), None);
    }

    #[test]
    fn needs() {
        assert_eq!(wipe_needed(), 46 * GIB + 514 * MIB);
        assert_eq!(free_needed(true), 46 * GIB);
        assert_eq!(free_needed(false), 46 * GIB + 512 * MIB);
        assert!(is_esp("c12a7328-f81f-11d2-ba4b-00a0c93ec93b"));
        assert!(!is_esp(LINUX_TYPE));
    }

    #[test]
    fn wipe_script() {
        let s = sfdisk_script(&wipe_parts(512), true);
        assert_eq!(
            s,
            format!(
                "label: gpt\nsize=1048576, type={ESP_TYPE}, name=\"EFI System\"\nsize=16777216, type={LINUX_TYPE}, name=\"SplashOS Boot Manager\"\n\
                 size=41943040, type={LINUX_TYPE}, name=\"SplashOS\"\nsize=4194304, type={LINUX_TYPE}, name=\"SplashOS logs\"\n\
                 type={LINUX_TYPE}, name=\"SplashOS data\"\n"
            )
        );
        // 4K sectors
        assert_eq!(wipe_parts(4096)[0].size, Some(131072));
    }

    #[test]
    fn regions() {
        assert_eq!(align_region(2048, 4096, 512), (2048, 4096));
        assert_eq!(align_region(2049, 4096, 512), (4096, 2048));
        assert_eq!(align_region(2049, 100, 512), (4096, 0));
        assert_eq!(align_region(1, 1000, 4096), (256, 512));
    }

    #[test]
    fn free_layout() {
        let start = 1 << 20;
        let len = 100 * GIB / 512;
        let p = free_parts(start, len, 512, true);
        assert_eq!(p.len(), 5);
        assert_eq!(p[0].start, Some(start));
        assert_eq!(p[1].start, Some(start + 1048576));
        let last = p.last().unwrap();
        assert_eq!(last.start.unwrap() + last.size.unwrap(), start + len);
        let p = free_parts(start, len, 512, false);
        assert_eq!(p.len(), 4);
        assert_eq!(p[0].name, "SplashOS Boot Manager");
        let s = sfdisk_script(&p, false);
        assert!(s.starts_with(&format!("start={start}, size=16777216, type={LINUX_TYPE}")));
    }

    const GPT: &str = r#"{"partitiontable": {"label": "gpt", "device": "/dev/sda", "unit": "sectors",
        "firstlba": 34, "lastlba": 209715166, "sectorsize": 512, "partitions": [
        {"node": "/dev/sda1", "start": 2048, "size": 1048576, "type": "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"},
        {"node": "/dev/sda2", "start": 1050624, "size": "62914560", "type": "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"},
        {"node": "/dev/sda3", "start": 167772160, "size": 1048576, "type": "x"}]}}"#;

    #[test]
    fn table() {
        let t = Table::parse(GPT).unwrap();
        assert_eq!(t.label, "gpt");
        assert_eq!(t.parts.len(), 3);
        assert_eq!(t.parts[1].size, 62914560);
        assert_eq!(t.parts[2].number(), Some(3));
        assert_eq!(t.by_start(2048).unwrap().node, "/dev/sda1");
        assert!(t.by_start(1).is_none());
        // gap between sda2 and sda3 (~50 GiB) beats the tail (~20 GiB)
        assert_eq!(t.largest_free(), Some((63965184, 103806976)));

        // the tail is the largest region; a partition overlapping an earlier one
        let t = Table::parse(
            r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 209715166, "sectorsize": 512, "partitions": [
            {"node": "/dev/vda1", "start": 2048, "size": 4096}, {"node": "/dev/vda2", "start": 3000, "size": 100},
            {"node": "/dev/vda3", "start": 8192, "size": 2048}]}}"#,
        )
        .unwrap();
        assert_eq!(t.largest_free(), Some((10240, 209702912)));

        // full disk, MBR, no last LBA, junk
        let full = r#"{"partitiontable": {"label": "gpt", "firstlba": 2048, "lastlba": 4095, "partitions": [{"node": "/dev/x1", "start": 2048, "size": 2048}]}}"#;
        assert_eq!(Table::parse(full).unwrap().largest_free(), None);
        let tiny = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 2000, "partitions": []}}"#;
        assert_eq!(Table::parse(tiny).unwrap().largest_free(), None);
        let dos = r#"{"partitiontable": {"label": "dos", "partitions": [{"node": "/dev/sdb1", "start": 2048, "size": 1}]}}"#;
        let t = Table::parse(dos).unwrap();
        assert_eq!((t.sector, t.largest_free()), (512, None));
        let nolast = r#"{"partitiontable": {"label": "gpt"}}"#;
        assert_eq!(Table::parse(nolast).unwrap().largest_free(), None);
        assert!(Table::parse("{}").is_none());
        assert!(Table::parse("not json").is_none());
        let odd = TablePart { node: "/dev/sda".into(), start: 0, size: 0, ty: String::new() };
        assert_eq!(odd.number(), None);
        let v: Value = serde_json::from_str(r#"{"a": true}"#).unwrap();
        assert_eq!(num(&v, "a"), 0);
        assert_eq!(text(&v, "a"), "");
    }
}
