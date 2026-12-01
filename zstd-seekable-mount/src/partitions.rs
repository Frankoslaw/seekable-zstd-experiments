use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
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

struct MountedPartition {
    target: PathBuf,
    loop_device: PathBuf,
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
        let created_root = ensure_dir(&options.root, options.create_dirs)?;
        let mut mounted = Self {
            root: options.root.clone(),
            created_root,
            created_dirs: Vec::new(),
            partitions: Vec::new(),
        };

        for partition in partitions {
            let mut name = options.image_name.clone();
            name.push(format!("p{}", partition.number));
            let target = options.root.join(name);
            let created_dir = ensure_dir(&target, options.create_dirs)?;
            if created_dir {
                mounted.created_dirs.push(target.clone());
            }
            ensure!(
                !is_mountpoint(&target)?,
                "{} is already mounted",
                target.display()
            );

            let offset = partition
                .start
                .checked_mul(SECTOR_SIZE)
                .ok_or_else(|| anyhow!("Partition offset overflows"))?;
            let size = partition
                .sectors
                .checked_mul(SECTOR_SIZE)
                .ok_or_else(|| anyhow!("Partition size overflows"))?;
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
            ensure!(
                loop_device.starts_with("/dev/loop"),
                "losetup returned an invalid device path"
            );
            mounted.partitions.push(MountedPartition {
                target: target.clone(),
                loop_device: loop_device.clone(),
                mounted: false,
                detached: false,
            });

            let output = Command::new("mount")
                .args(["-o", "ro,nosuid,nodev"])
                .arg(&loop_device)
                .arg(&target)
                .output()
                .context("Could not run mount")?;
            check(&output, "mount")?;
            mounted.partitions.last_mut().unwrap().mounted = true;
            log::info!("Mounted {} at {}", loop_device.display(), target.display());
        }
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
            match Command::new("losetup")
                .arg("--detach")
                .arg(&partition.loop_device)
                .output()
            {
                Ok(output) if output.status.success() => partition.detached = true,
                Ok(output) => {
                    first_error.get_or_insert_with(|| command_error(&output, "losetup --detach"));
                    continue;
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| anyhow!("Could not run losetup: {error}"));
                    continue;
                }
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
    use super::{Partition, parse_partx};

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
