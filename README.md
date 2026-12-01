# fuse-zstd-experiments

Experiments with Meta's [seekable zstd](https://github.com/facebook/zstd/tree/dev/contrib/seekable_format) format: re-encode archives for random access, then mount them via FUSE without fully decompressing to disk.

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
Mount a seekable `.zst` file as a FUSE filesystem. The decompressed payload is exposed as a single read-only regular file whose name comes from metadata inside the archive, independent of the archive's filename. If the metadata is absent or invalid, the file is named `disk.img`, as with older archives. Large images (e.g. disk backups) can be accessed without storing the full uncompressed size on disk.

**Usage**

```sh
# mount with defaults (mount point: ./.zstd-seekable-mount)
zstd-seekable-mount ~/Documents/dell_latitude_backup/dell_latitude_backup.img.seek.zst

# custom mount point
zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst -m /tmp/dell-mount

# verbose logging via RUST_LOG (defaults to info when unset)
RUST_LOG=debug zstd-seekable-mount ~/backups/dell_latitude_backup.img.seek.zst
```

| Flag | Default | Description |
|------|---------|-------------|
| `-m`, `--mount-point` | `./.zstd-seekable-mount` | directory to mount the FUSE filesystem |
| `--no-auto-create-mount` | off | disable automatic creation of the mount point |
| `--no-auto-unmount` | off | disable automatic unmount when the process exits |

Set `RUST_LOG` (e.g. `debug`, `trace`) to control log verbosity; `pretty_env_logger` is used for output.

### Example archives

| Archive | Filesystem | Filename metadata | File exposed by the mount |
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
