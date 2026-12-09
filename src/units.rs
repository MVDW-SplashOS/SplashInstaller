//! Sizes as people read them.
//!
//! Everything is shown in binary units (MiB/GiB/TiB): that is what lsblk,
//! fdisk, GNOME Disks' partition view, QEMU (`-drive size=64G`) and the
//! partition layout itself (512 MiB, 8 GiB, ...) use. A disk additionally
//! gets its decimal size, the number printed on the box ("477 GiB (512 GB)"),
//! so neither reading looks wrong.

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * KIB;
pub const GIB: u64 = 1024 * MIB;
pub const TIB: u64 = 1024 * GIB;

fn trim(v: f64, unit: &str) -> String {
    let s = format!("{v:.1}");
    let s = s.strip_suffix(".0").unwrap_or(&s);
    format!("{s} {unit}")
}

/// 512 MiB, 8 GiB, 31 GiB, 1.8 TiB
pub fn human(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes >= TIB {
        trim(b / TIB as f64, "TiB")
    } else if bytes >= 10 * GIB {
        format!("{:.0} GiB", b / GIB as f64)
    } else if bytes >= GIB {
        trim(b / GIB as f64, "GiB")
    } else {
        format!("{:.0} MiB", b / MIB as f64)
    }
}

/// 512 GB, 2 TB, 8 GB: the marketing size
pub fn decimal(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 1000.0 {
        trim(gb / 1000.0, "TB")
    } else if gb >= 10.0 {
        format!("{gb:.0} GB")
    } else {
        trim(gb, "GB")
    }
}

/// "477 GiB (512 GB)"
pub fn disk_size(bytes: u64) -> String {
    format!("{} ({})", human(bytes), decimal(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary() {
        assert_eq!(human(512 * MIB), "512 MiB");
        assert_eq!(human(GIB), "1 GiB");
        assert_eq!(human(GIB + GIB / 2), "1.5 GiB");
        assert_eq!(human(8 * GIB), "8 GiB");
        assert_eq!(human(128 * GIB), "128 GiB");
        assert_eq!(human(32_963_000_000), "31 GiB");
        assert_eq!(human(2 * TIB), "2 TiB");
        assert_eq!(human(2_000_398_934_016), "1.8 TiB");
    }

    #[test]
    fn decimal_sizes() {
        assert_eq!(decimal(512_110_190_592), "512 GB");
        assert_eq!(decimal(2_000_398_934_016), "2 TB");
        assert_eq!(decimal(8_000_000_000), "8 GB");
        assert_eq!(decimal(7_500_000_000), "7.5 GB");
    }

    #[test]
    fn disks() {
        // a 512 GB NVMe drive, a 128G QEMU disk, a 2 TiB disk, a 1 GB stick
        assert_eq!(disk_size(512_110_190_592), "477 GiB (512 GB)");
        assert_eq!(disk_size(137_438_953_472), "128 GiB (137 GB)");
        assert_eq!(disk_size(2 * TIB), "2 TiB (2.2 TB)");
        assert_eq!(disk_size(1_000_000_000), "954 MiB (1 GB)");
        assert_eq!(disk_size(5 * GIB), "5 GiB (5.4 GB)");
    }
}
