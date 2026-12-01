# fuse-zstd-experiments

Experiments with Meta's [seekable zstd](https://github.com/facebook/zstd/tree/dev/contrib/seekable_format) format: re-encode archives for random access, then expose disk images as read-only ublk block devices without fully decompressing them to disk. A FUSE file mount is also available.

## Build and install

The `justfile` provides tasks for building and installing both tools:

```sh
just build
just build-examples
just install
just install-completions
just clean
```

`just install` puts the binaries in `~/.local/bin` by default. Set `INSTALL_DIR`
to choose another destination. `just install-completions` detects Bash, Fish, or
Zsh from `$SHELL`; set `COMPLETION_SHELL` to override detection. Completions are
installed separately from the binaries. For Zsh, add `~/.zfunc` to `fpath` in
your `.zshrc` (or set `ZSH_COMPLETION_DIR` to a directory already on `fpath`).
Both install tasks warn and ask before replacing existing files. `just clean`
removes the workspace build artifacts.

`just build` and `just install` include both backends. To omit one, set
`CARGO_NO_DEFAULT_FEATURES=1` and `CARGO_FEATURES=ublk` or `CARGO_FEATURES=fuse`
with either command. The mount tool requires at least one backend.
The ublk build uses `libublk` and needs Linux ublk headers and libclang.

`just build-examples` regenerates two seekable images in `examples/` using
`dd`, `mkfs.ext2`, `mkfs.vfat`, and `mcopy`. The source images are temporary; only
the compressed examples are kept.

## Description of the tools

zstd-seekify
---
Re-encode a plain file or a standard `.zst` archive into Meta's seekable zstd variant. The output is written next to the input as `<original filename>.seek.zst` (for example, `disk.img.seek.zst`). The source filename is also stored inside the archive in a zstd skippable frame immediately before the seek table. This metadata is separate from the compressed filesystem image bytes. Already-seekable inputs are rejected.

**Usage**

```sh
# compress a raw disk image (writes dell_latitude_backup.img.seek.zst)
zstd-seekify ~/backups/dell_latitude_backup.img

# re-encode an existing .zst archive at level 5 with 8 MiB frames
zstd-seekify ~/backups/dell_latitude_backup.zst -l 5 -f 8388608

# quiet mode (no log output, no progress bar)
zstd-seekify ~/backups/dell_latitude_backup.img -q

# use the legacy format without embedded filename metadata
zstd-seekify ~/backups/dell_latitude_backup.img --skip-meta
```

| Flag | Default | Description |
|------|---------|-------------|
| `-l`, `--level` | `3` | zstd compression level |
| `-f`, `--frame-size` | `4194304` (4 MiB) | seekable frame size in bytes |
| `-i`, `--input-buffer` | `16777216` (16 MiB) | read/compress buffer size |
| `-q`, `--quiet` | off | disable logging and progress bar |
| `--skip-meta` | off | omit the embedded filename; the mount exposes `disk.img` |

zstd-seekable-mount
---
By default, expose the image as a read-only ublk block device and mount its
filesystem at `./.zstd-seekable-mount/<image-name>`. Images with multiple
partitions use named subdirectories such as
`./.zstd-seekable-mount/disk.img/boot`. Names come from the GPT partition
name, filesystem label, partition UUID, or filesystem UUID, in that order.
Use `--use-uuid` to prefer the partition UUID, then filesystem UUID, for
subdirectories. Both GPT and MBR partition tables are supported; MBR has no
partition names, so normal mode starts with the filesystem label. If no
identifier exists, the subdirectory uses `pN`. Names are made safe for paths,
and duplicates get a partition-number suffix.
Keep the process running while using the mounts; Ctrl+C unmounts them and removes the device.
Partitions without a directly mountable filesystem, such as BIOS boot, swap,
encrypted, or LVM partitions, are skipped; remaining mounts keep their
original partition numbers.
XFS and ext3/ext4 partitions mount without journal recovery to keep the image
read-only. A filesystem captured without a clean shutdown may therefore show
an inconsistent view or refuse to mount.

The tool prompts through `sudo` when a command needs administrator privileges.
It relaunches the installed binary by its absolute path, so a per-user install
in `~/.local/bin` works without adding that directory to root's `PATH`.
Ublk devices and filesystem mounts need administrator privileges; FUSE file-only
mode does not. Load `ublk_drv` first if `/dev/ublk-control` is missing. The
decompressed image size must be a nonzero multiple of 512 bytes. Automatic
mounting also needs `partx`, `blkid`, `losetup`, `mount`, `umount`, and
`mountpoint`.

Select `--backend fuse` to expose the image through FUSE. Its visible filename
comes from archive metadata, or `disk.img` if metadata is absent or invalid.
With automatic mounting, FUSE keeps that file at
`.zstd-seekable-mount/.source/<image-name>`. Use `--no-auto-mount` to expose
only the ublk device or FUSE image file.

**Usage**

```sh
# mount the example ext2 filesystem at .zstd-seekable-mount/named-ext2.img
zstd-seekable-mount examples/named-ext2.img.seek.zst

# use partition UUIDs for a partitioned image
zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst --use-uuid

# expose only the read-only block device
zstd-seekable-mount examples/named-ext2.img.seek.zst --no-auto-mount

# mount partitions beneath a custom directory
zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst -m /mnt/dell-mount

# FUSE image file only
zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst --backend fuse --no-auto-mount -m /tmp/dell-mount

# FUSE with named partition mounts in /tmp/dell-mount
zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst --backend fuse -m /tmp/dell-mount

# verbose logging via RUST_LOG (defaults to info when unset)
RUST_LOG=debug zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst --backend fuse --no-auto-mount
```

| Flag | Default | Description |
|------|---------|-------------|
| `--backend` | `ublk` when compiled in, otherwise `fuse` | Select a compiled backend |
| `--no-auto-mount` | off | expose the device or FUSE image without mounting filesystems |
| `--use-uuid` | off | use partition or filesystem UUIDs for subdirectory names |
| `-m`, `--mount-dir` | `./.zstd-seekable-mount` | FUSE file mount or parent for partition mounts; `--mount-point` is an alias |
| `--no-create-mount-dir` | off | require mount directories to exist |
| `--no-auto-unmount` | off | disable automatic FUSE unmount; requires `--no-auto-mount` |

Set `RUST_LOG` (e.g. `debug`, `trace`) to control log verbosity; `pretty_env_logger` is used for output.

### Example archives

| Archive | Filesystem | Filename metadata | File exposed by FUSE |
|---------|------------|-------------------|---------------------------|
| `examples/named-ext2.img.seek.zst` | ext2 | yes | `named-ext2.img` |
| `examples/legacy-fat16.img.seek.zst` | FAT16 | no (`--skip-meta`) | `disk.img` |

Both archives decompress to 16 MiB filesystem images. The ext2 image contains
`README.txt`; the FAT16 image contains `README.TXT`. The metadata is a zstd
skippable frame before the seek table, outside the decompressed image data.

## LICENSE

Copyright (c) 2026 Franciszek Łopuszański

Licensed under GNU Affero General Public License as stated in the [LICENSE](LICENSE):

```text
Copyright (c) 2026 Franciszek Łopuszański

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU Affero General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version.

This program is distributed in the hope that it will be useful, but WITHOUT
ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
details.

You should have received a copy of the GNU Affero General Public License along
with this program. If not, see https://www.gnu.org/licenses/
```
