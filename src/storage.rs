//! What kind of storage a folder lives on, to pick how many parallel reads
//! it tolerates. Only reads /proc and /sys (kernel memory, not disk).

use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Whether `path` is on a spinning disk. `None` if unknown (network, FUSE
/// without a block device, ...).
pub fn is_rotational(path: &Path) -> Option<bool> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let (dev, source) = mount_for(&mountinfo, path)?;
    // fuseblk (NTFS-3G) and friends report an anonymous 0:N device; use the source.
    let block = if dev.starts_with("0:") {
        let name = Path::new(source).file_name()?;
        fs::canonicalize(Path::new("/sys/class/block").join(name)).ok()?
    } else {
        fs::canonicalize(format!("/sys/dev/block/{dev}")).ok()?
    };
    // A partition's queue settings live on its parent disk.
    let disk: PathBuf = if block.join("partition").exists() {
        block.parent()?.to_path_buf()
    } else {
        block
    };
    let flag = fs::read_to_string(disk.join("queue/rotational")).ok()?;
    Some(flag.trim() == "1")
}

/// The filesystem mounted exactly at `path` ("NTFS", "ext4", ...), or
/// `None` if `path` isn't a mount point. `Some("")` when it is one but the
/// filesystem has no useful name (a FUSE mount of unknown kind).
pub fn filesystem_at(path: &Path) -> Option<String> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let (fs_type, source) = mount_at(&mountinfo, path)?;
    // NTFS-3G and other FUSE block filesystems say "fuseblk", and FAT
    // doesn't say which; udev knows what is on the device.
    let probed = (fs_type.starts_with("fuse") || fs_type == "vfat")
        .then(|| udev_filesystem(source))
        .flatten();
    let (name, version) = match &probed {
        Some((name, version)) => (name.as_str(), version.as_str()),
        None => (fs_type, ""),
    };
    Some(filesystem_name(name, version))
}

/// "NTFS" for "ntfs", "FAT32" for vfat with that version, and so on.
fn filesystem_name(fs_type: &str, version: &str) -> String {
    match fs_type {
        "ntfs" | "ntfs3" => "NTFS".to_owned(),
        "vfat" | "msdos" if version.starts_with("FAT") => version.to_owned(),
        "vfat" | "msdos" => "FAT".to_owned(),
        "exfat" => "exFAT".to_owned(),
        "btrfs" => "Btrfs".to_owned(),
        "xfs" => "XFS".to_owned(),
        "f2fs" => "F2FS".to_owned(),
        "hfsplus" => "HFS+".to_owned(),
        "apfs" => "APFS".to_owned(),
        "iso9660" => "ISO 9660".to_owned(),
        "udf" => "UDF".to_owned(),
        "nfs" | "nfs4" => "NFS".to_owned(),
        "cifs" | "smb3" => "SMB".to_owned(),
        other if other.starts_with("fuse") => String::new(),
        other => other.to_owned(),
    }
}

/// The (filesystem type, source) of the mount at exactly `path`.
fn mount_at<'a>(mountinfo: &'a str, path: &Path) -> Option<(&'a str, &'a str)> {
    // The last one wins: a later mount on the same folder hides earlier ones.
    mountinfo.lines().rev().find_map(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        let dash = fields.iter().position(|f| *f == "-")?;
        (unescape(fields.get(4)?) == path)
            .then(|| Some((*fields.get(dash + 1)?, *fields.get(dash + 2)?)))
            .flatten()
    })
}

/// The filesystem udev found on a block device, and its version ("FAT32").
/// Reads udev's database in /run (memory).
fn udev_filesystem(device: &str) -> Option<(String, String)> {
    use std::os::unix::fs::MetadataExt;
    let rdev = fs::metadata(device).ok()?.rdev();
    // glibc's encoding of major and minor numbers.
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    let data = fs::read_to_string(format!("/run/udev/data/b{major}:{minor}")).ok()?;
    let value = |key: &str| {
        data.lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::to_owned)
    };
    Some((
        value("E:ID_FS_TYPE=")?,
        value("E:ID_FS_VERSION=").unwrap_or_default(),
    ))
}

/// The (major:minor, source) of the deepest mount containing `path`.
fn mount_for<'a>(mountinfo: &'a str, path: &Path) -> Option<(&'a str, &'a str)> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            let mount_point = unescape(fields.get(4)?);
            let dash = fields.iter().position(|f| *f == "-")?;
            let source = fields.get(dash + 2)?;
            path.starts_with(&mount_point).then_some((
                mount_point.as_os_str().len(),
                *fields.get(2)?,
                *source,
            ))
        })
        .max_by_key(|(len, _, _)| *len)
        .map(|(_, dev, source)| (dev, source))
}

/// mountinfo escapes spaces and a few other bytes as \ooo octal.
fn unescape(field: &str) -> PathBuf {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let code = (bytes[i] == b'\\')
            .then(|| bytes.get(i + 1..i + 4))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match code {
            Some(code) => {
                out.push(code);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
24 1 259:3 / / rw,relatime shared:1 - ext4 /dev/nvme1n1p3 rw
90 24 0:52 / /media/user/Photos rw,nosuid shared:50 - fuseblk /dev/sdd1 rw
91 24 0:53 / /media/user/Backup\\040Drive rw shared:51 - fuseblk /dev/sdb1 rw";

    #[test]
    fn finds_deepest_mount() {
        assert_eq!(
            mount_for(SAMPLE, Path::new("/media/user/Photos/Scratch/18")),
            Some(("0:52", "/dev/sdd1"))
        );
        assert_eq!(
            mount_for(SAMPLE, Path::new("/home/user")),
            Some(("259:3", "/dev/nvme1n1p3"))
        );
        assert_eq!(
            mount_for(SAMPLE, Path::new("/media/user/Backup Drive/x")),
            Some(("0:53", "/dev/sdb1"))
        );
    }

    #[test]
    fn finds_mount_points() {
        assert_eq!(
            mount_at(SAMPLE, Path::new("/media/user/Backup Drive")),
            Some(("fuseblk", "/dev/sdb1"))
        );
        assert_eq!(
            mount_at(SAMPLE, Path::new("/")),
            Some(("ext4", "/dev/nvme1n1p3"))
        );
        assert_eq!(
            mount_at(SAMPLE, Path::new("/media/user/Photos/Scratch")),
            None
        );
        assert_eq!(filesystem_name("vfat", "FAT32"), "FAT32");
        assert_eq!(filesystem_name("ntfs", ""), "NTFS");
        assert_eq!(filesystem_name("fuse.gvfsd-fuse", ""), "");
        assert_eq!(filesystem_at(Path::new("/proc")).as_deref(), Some("proc"));
        assert_eq!(filesystem_at(Path::new("/proc/self")), None);
    }
}
