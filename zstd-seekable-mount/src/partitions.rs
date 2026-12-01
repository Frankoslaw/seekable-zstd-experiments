use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, bail, ensure};

const SECTOR_SIZE: u64 = 512;

#[derive(Clone)]
pub struct AutoMount {
    pub root: PathBuf,
    pub image_name: OsString,
    pub image_size: u64,
    pub create_dirs: bool,
    pub use_uuid: bool,
}

#[cfg(feature = "fuse")]
pub struct DirectoryGuard {
    path: PathBuf,
    created: bool,
}

#[cfg(feature = "fuse")]
impl DirectoryGuard {
    pub fn new(path: PathBuf, create: bool) -> anyhow::Result<Self> {
        let created = ensure_dir(&path, create)?;
        Ok(Self { path, created })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(feature = "fuse")]
impl Drop for DirectoryGuard {
    fn drop(&mut self) {
        if self.created {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Partition {
    number: u32,
    start: u64,
    sectors: u64,
}

struct PartitionProbe {
    usage: String,
    fs_type: String,
    label: String,
    uuid: String,
}

struct MountedPartition {
    target: PathBuf,
    loop_device: Option<PathBuf>,
    mounted: bool,
    detached: bool,
}

pub struct MountSet {
    root: PathBuf,
    created_root: bool,
    created_dirs: Vec<PathBuf>,
    partitions: Vec<MountedPartition>,
}

impl MountSet {
    pub fn mount(source: &Path, options: &AutoMount) -> anyhow::Result<Self> {
        wait_for_source(source)?;
        let partitions = discover(source, options.image_size)?;
        let multiple_partitions = partitions.len() > 1;
        let created_root = ensure_dir(&options.root, options.create_dirs)?;
        let mut mounted = Self {
            root: options.root.clone(),
            created_root,
            created_dirs: Vec::new(),
            partitions: Vec::new(),
        };
        let image_root = options.root.join(&options.image_name);
        if ensure_dir(&image_root, options.create_dirs)? {
            mounted.created_dirs.push(image_root.clone());
        }
        let mut used_names = HashSet::new();

        for partition in partitions {
            let offset = partition
                .start
                .checked_mul(SECTOR_SIZE)
                .ok_or_else(|| anyhow!("Partition offset overflows"))?;
            let size = partition
                .sectors
                .checked_mul(SECTOR_SIZE)
                .ok_or_else(|| anyhow!("Partition size overflows"))?;
            let probe = probe_partition(source, offset, size)?;
            if probe
                .as_ref()
                .is_none_or(|probe| probe.usage != "filesystem")
            {
                log::info!(
                    "Skipping partition {} ({})",
                    partition.number,
                    probe.as_ref().map_or("no filesystem", |probe| &probe.usage)
                );
                continue;
            }
            let fs_type = &probe.as_ref().unwrap().fs_type;
            ensure!(
                !fs_type.is_empty(),
                "Partition {} has no filesystem type",
                partition.number
            );

            let target = if multiple_partitions {
                let (partition_name, partition_uuid) =
                    partition_identifiers(source, partition.number);
                let identifier = choose_identifier(
                    partition.number,
                    partition_name.as_deref(),
                    &probe.as_ref().unwrap().label,
                    partition_uuid.as_deref(),
                    &probe.as_ref().unwrap().uuid,
                    options.use_uuid,
                );
                let mut unique_identifier = identifier.clone();
                let mut suffix = 0;
                while !used_names.insert(unique_identifier.clone()) {
                    suffix += 1;
                    unique_identifier = if suffix == 1 {
                        format!("{identifier}-p{}", partition.number)
                    } else {
                        format!("{identifier}-p{}-{suffix}", partition.number)
                    };
                }
                image_root.join(unique_identifier)
            } else {
                image_root.clone()
            };
            let created_dir = ensure_dir(&target, options.create_dirs)?;
            if created_dir {
                mounted.created_dirs.push(target.clone());
            }
            ensure!(
                !is_mountpoint(&target)?,
                "{} is already mounted",
                target.display()
            );

            let whole_block_device = offset == 0
                && size == options.image_size
                && fs::metadata(source)?.file_type().is_block_device();
            let loop_device = if whole_block_device {
                None
            } else {
                let output = Command::new("losetup")
                    .args(["--find", "--show", "--read-only", "--offset"])
                    .arg(offset.to_string())
                    .arg("--sizelimit")
                    .arg(size.to_string())
                    .arg(source)
                    .output()
                    .context("Could not run losetup")?;
                check(&output, "losetup")?;
                let loop_device = PathBuf::from(String::from_utf8(output.stdout)?.trim());
                Some(loop_device)
            };
            let mount_source = loop_device.clone().unwrap_or_else(|| source.to_path_buf());
            mounted.partitions.push(MountedPartition {
                target: target.clone(),
                loop_device,
                mounted: false,
                detached: false,
            });
            if let Some(loop_device) = mounted.partitions.last().unwrap().loop_device.as_deref() {
                ensure!(
                    is_loop_device(loop_device),
                    "losetup returned an invalid device path: {}",
                    loop_device.display()
                );
            }

            let output = Command::new("mount")
                .args(["-t", fs_type, "-o", mount_options(fs_type)])
                .arg(&mount_source)
                .arg(&target)
                .output()
                .context("Could not run mount")?;
            check(&output, "mount")?;
            mounted.partitions.last_mut().unwrap().mounted = true;
            log::info!("Mounted {} at {}", mount_source.display(), target.display());
        }
        ensure!(
            !mounted.partitions.is_empty(),
            "No mountable filesystems found in {}",
            source.display()
        );
        Ok(mounted)
    }

    pub fn unmount_all(&mut self) -> anyhow::Result<()> {
        let mut first_error = None;
        for partition in self.partitions.iter_mut().rev() {
            if partition.mounted {
                match Command::new("umount").arg(&partition.target).output() {
                    Ok(output) if output.status.success() => partition.mounted = false,
                    Ok(output) => {
                        first_error.get_or_insert_with(|| command_error(&output, "umount"));
                        continue;
                    }
                    Err(error) => {
                        first_error.get_or_insert_with(|| anyhow!("Could not run umount: {error}"));
                        continue;
                    }
                }
            }
            if let Some(loop_device) = &partition.loop_device {
                match Command::new("losetup")
                    .arg("--detach")
                    .arg(loop_device)
                    .output()
                {
                    Ok(output) if output.status.success() => partition.detached = true,
                    Ok(output) => {
                        first_error
                            .get_or_insert_with(|| command_error(&output, "losetup --detach"));
                        continue;
                    }
                    Err(error) => {
                        first_error
                            .get_or_insert_with(|| anyhow!("Could not run losetup: {error}"));
                        continue;
                    }
                }
            } else {
                partition.detached = true;
            }
        }
        self.partitions.retain(|p| !p.detached);
        for dir in self.created_dirs.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        self.created_dirs.retain(|dir| dir.exists());
        if self.partitions.is_empty()
            && self.created_dirs.is_empty()
            && self.created_root
            && fs::remove_dir(&self.root).is_ok()
        {
            self.created_root = false;
        }
        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }
}

fn probe_partition(
    source: &Path,
    offset: u64,
    size: u64,
) -> anyhow::Result<Option<PartitionProbe>> {
    let output = Command::new("blkid")
        .args(["-p", "-o", "export", "-O"])
        .arg(offset.to_string())
        .arg("-S")
        .arg(size.to_string())
        .arg(source)
        .output()
        .context("Could not run blkid")?;
    match output.status.code() {
        Some(0) => {
            let text = String::from_utf8(output.stdout)?;
            let value = |key| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key).map(str::to_owned))
                    .unwrap_or_default()
            };
            Ok(Some(PartitionProbe {
                usage: value("USAGE="),
                fs_type: value("TYPE="),
                label: value("LABEL="),
                uuid: value("UUID="),
            }))
        }
        Some(2) => Ok(None),
        _ => Err(command_error(&output, "blkid")),
    }
}

fn partition_identifiers(source: &Path, number: u32) -> (Option<String>, Option<String>) {
    let output = Command::new("partx")
        .args(["--pairs", "--output", "NAME,UUID", "--nr"])
        .arg(number.to_string())
        .arg(source)
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            (pair_value(&text, "NAME"), pair_value(&text, "UUID"))
        }
        _ => (None, None),
    }
}

fn pair_value(line: &str, key: &str) -> Option<String> {
    let start = line.find(&format!("{key}=\""))? + key.len() + 2;
    let value = line[start..].split_once('"')?.0;
    let mut decoded = Vec::new();
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'\\' && bytes.clone().next() == Some(b'x') {
            let _ = bytes.next();
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            decoded.push(((high << 4) | low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded)
        .ok()
        .filter(|value| !value.is_empty())
}

fn safe_name(value: &str) -> Option<String> {
    let mut result = String::new();
    for ch in value.chars() {
        let ch = if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            ch
        } else {
            '-'
        };
        if ch == '-' && result.ends_with('-') {
            continue;
        }
        if result.len() + ch.len_utf8() > 80 {
            break;
        }
        result.push(ch);
    }
    let result = result.trim_matches(['-', '.']);
    (!result.is_empty()).then(|| result.to_owned())
}

fn choose_identifier(
    number: u32,
    partition_name: Option<&str>,
    filesystem_label: &str,
    partition_uuid: Option<&str>,
    filesystem_uuid: &str,
    use_uuid: bool,
) -> String {
    let candidates = if use_uuid {
        [partition_uuid, Some(filesystem_uuid), None, None]
    } else {
        [
            partition_name,
            Some(filesystem_label),
            partition_uuid,
            Some(filesystem_uuid),
        ]
    };
    candidates
        .into_iter()
        .flatten()
        .find_map(safe_name)
        .unwrap_or_else(|| format!("p{number}"))
}

fn mount_options(fs_type: &str) -> &'static str {
    match fs_type {
        "xfs" => "ro,nosuid,nodev,norecovery,nouuid",
        "ext3" | "ext4" => "ro,nosuid,nodev,noload",
        _ => "ro,nosuid,nodev",
    }
}

fn is_loop_device(path: &Path) -> bool {
    path.parent() == Some(Path::new("/dev"))
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("loop"))
            .is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
}

impl Drop for MountSet {
    fn drop(&mut self) {
        if let Err(error) = self.unmount_all() {
            log::warn!("Failed to clean up partition mounts: {error}");
        }
    }
}

pub fn ensure_dir(path: &Path, create: bool) -> anyhow::Result<bool> {
    if path.is_dir() {
        return Ok(false);
    }
    ensure!(
        create,
        "{} does not exist; omit --no-create-mount-dir",
        path.display()
    );
    fs::create_dir_all(path).with_context(|| format!("Could not create {}", path.display()))?;
    Ok(true)
}

fn wait_for_source(source: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !source.exists() {
        ensure!(
            Instant::now() < deadline,
            "{} did not appear",
            source.display()
        );
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn discover(source: &Path, image_size: u64) -> anyhow::Result<Vec<Partition>> {
    let output = Command::new("partx")
        .args(["--raw", "--noheadings", "--output", "NR,START,SECTORS"])
        .arg(source)
        .output()
        .context("Could not run partx")?;
    if output.status.success() && !output.stdout.is_empty() {
        return parse_partx(&output.stdout, image_size);
    }
    let probe = Command::new("blkid")
        .args(["-p", "-o", "value", "-s", "TYPE"])
        .arg(source)
        .output()
        .context("Could not run blkid")?;
    if probe.status.success() && !probe.stdout.is_empty() {
        ensure!(
            image_size > 0 && image_size.is_multiple_of(SECTOR_SIZE),
            "Filesystem image size must be a nonzero multiple of 512 bytes"
        );
        return Ok(vec![Partition {
            number: 1,
            start: 0,
            sectors: image_size / SECTOR_SIZE,
        }]);
    }
    bail!("No partitions or filesystem found in {}", source.display())
}

fn parse_partx(bytes: &[u8], image_size: u64) -> anyhow::Result<Vec<Partition>> {
    let text = std::str::from_utf8(bytes).context("partx output is not UTF-8")?;
    let mut numbers = HashSet::new();
    let mut partitions = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let columns: Vec<_> = line.split_whitespace().collect();
        ensure!(columns.len() == 3, "Unexpected partx output: {line}");
        let number = columns[0].parse::<u32>()?;
        let start = columns[1].parse::<u64>()?;
        let sectors = columns[2].parse::<u64>()?;
        ensure!(
            number > 0 && sectors > 0 && numbers.insert(number),
            "Invalid partition: {line}"
        );
        let end = start
            .checked_add(sectors)
            .ok_or_else(|| anyhow!("Partition range overflows"))?;
        ensure!(
            end <= image_size / SECTOR_SIZE,
            "Partition extends beyond image: {line}"
        );
        partitions.push(Partition {
            number,
            start,
            sectors,
        });
    }
    ensure!(!partitions.is_empty(), "No partitions found");
    partitions.sort_by_key(|partition| partition.number);
    Ok(partitions)
}

fn is_mountpoint(path: &Path) -> anyhow::Result<bool> {
    let status = Command::new("mountpoint")
        .arg("--quiet")
        .arg(path)
        .status()
        .context("Could not run mountpoint")?;
    Ok(status.success())
}

fn check(output: &Output, command: &str) -> anyhow::Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error(output, command))
    }
}

fn command_error(output: &Output, command: &str) -> anyhow::Error {
    anyhow!(
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Partition, choose_identifier, is_loop_device, mount_options, pair_value, parse_partx,
        safe_name,
    };
    use std::path::Path;

    #[test]
    fn accepts_losetup_device_path() {
        assert!(is_loop_device(Path::new("/dev/loop2")));
        assert!(!is_loop_device(Path::new("/dev/loop/2")));
    }

    #[test]
    fn image_mounts_do_not_replay_filesystem_journals() {
        assert!(mount_options("xfs").contains("norecovery"));
        assert!(mount_options("xfs").contains("nouuid"));
        assert!(mount_options("ext4").contains("noload"));
    }

    #[test]
    fn partition_names_are_safe_and_readable() {
        let line = r#"NAME="EFI System Partition" UUID="1234""#;
        assert_eq!(
            pair_value(line, "NAME").as_deref(),
            Some("EFI System Partition")
        );
        assert_eq!(
            safe_name("EFI System Partition").as_deref(),
            Some("EFI-System-Partition")
        );
        assert_eq!(safe_name("../"), None);
        assert_eq!(
            pair_value(r#"NAME="Root \x22system\x22""#, "NAME").as_deref(),
            Some("Root \"system\"")
        );
        assert_eq!(
            choose_identifier(
                2,
                Some("EFI System Partition"),
                "BOOT",
                Some("part-id"),
                "fs-id",
                false
            ),
            "EFI-System-Partition"
        );
        assert_eq!(
            choose_identifier(3, None, "boot", None, "fs-id", false),
            "boot"
        );
        assert_eq!(
            choose_identifier(4, None, "", Some("part-id"), "fs-id", false),
            "part-id"
        );
        assert_eq!(choose_identifier(5, None, "", None, "", false), "p5");
        assert_eq!(
            choose_identifier(2, Some("EFI"), "BOOT", Some("1234abcd-01"), "fs-id", true),
            "1234abcd-01"
        );
        assert_eq!(
            choose_identifier(3, None, "boot", None, "fs-id", true),
            "fs-id"
        );
        assert_eq!(choose_identifier(4, None, "boot", None, "", true), "p4");
        assert_eq!(
            pair_value(r#"NAME="" UUID="1234abcd-01""#, "UUID").as_deref(),
            Some("1234abcd-01")
        );
    }

    #[test]
    fn parses_and_bounds_partitions() {
        let input = b"2 4096 2048\n1 2048 2048\n";
        assert_eq!(
            parse_partx(input, 8192 * 512).unwrap(),
            vec![
                Partition {
                    number: 1,
                    start: 2048,
                    sectors: 2048
                },
                Partition {
                    number: 2,
                    start: 4096,
                    sectors: 2048
                },
            ]
        );
        assert!(parse_partx(b"1 2048 9000\n", 8192 * 512).is_err());
    }
}
