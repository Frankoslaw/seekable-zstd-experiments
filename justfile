# Build both CLI tools in release mode. Set CARGO_NO_DEFAULT_FEATURES=1 and
# CARGO_FEATURES=ublk or fuse to build with only one backend.
build:
    #!/usr/bin/env bash
    set -euo pipefail
    flags=()
    if [ "${CARGO_NO_DEFAULT_FEATURES:-0}" = 1 ]; then
        flags+=(--no-default-features)
    fi
    if [ -n "${CARGO_FEATURES:-}" ]; then
        flags+=(--features "$CARGO_FEATURES")
    fi
    cargo build --release --workspace "${flags[@]}"

# Rebuild the two checked-in sample archives (requires dd, mkfs.ext2, mkfs.vfat, mcopy).
build-examples: build
    #!/usr/bin/env bash
    set -euo pipefail
    temp_dir=$(mktemp -d)
    trap 'rm -rf "$temp_dir"' EXIT

    mkdir "$temp_dir/ext2-root"
    printf 'ext2 example: this archive stores named-ext2.img as metadata.\n' > "$temp_dir/ext2-root/README.txt"
    dd if=/dev/zero of="$temp_dir/named-ext2.img" bs=1M count=16 status=none
    mkfs.ext2 -F -q -L NAMED -d "$temp_dir/ext2-root" "$temp_dir/named-ext2.img"
    target/release/zstd-seekify "$temp_dir/named-ext2.img" --quiet

    printf 'FAT16 example: this archive has no filename metadata and mounts as disk.img.\n' > "$temp_dir/README.TXT"
    dd if=/dev/zero of="$temp_dir/legacy-fat16.img" bs=1M count=16 status=none
    mkfs.vfat -F 16 -n LEGACY "$temp_dir/legacy-fat16.img"
    mcopy -i "$temp_dir/legacy-fat16.img" "$temp_dir/README.TXT" ::README.TXT
    target/release/zstd-seekify "$temp_dir/legacy-fat16.img" --skip-meta --quiet

    install -m 644 "$temp_dir/named-ext2.img.seek.zst" examples/named-ext2.img.seek.zst
    install -m 644 "$temp_dir/legacy-fat16.img.seek.zst" examples/legacy-fat16.img.seek.zst

# Remove compiled artifacts.
clean:
    cargo clean

# Install both tools into INSTALL_DIR (defaults to ~/.local/bin).
# Existing executables are reported and require confirmation before replacement.
install: build
    #!/usr/bin/env bash
    install_dir="${INSTALL_DIR:-$HOME/.local/bin}"
    mkdir -p "$install_dir"
    existing=()
    for tool in zstd-seekify zstd-seekable-mount; do
        if [ -e "$install_dir/$tool" ]; then
            existing+=("$install_dir/$tool")
        fi
    done
    if ((${#existing[@]})); then
        printf 'Warning: these files already exist and will be overwritten:\n'
        printf '  %s\n' "${existing[@]}"
        read -r -p 'Continue? [y/N] ' answer
        case "$answer" in
            y|Y|yes|YES) ;;
            *) echo 'Installation cancelled.'; exit 1 ;;
        esac
    fi
    install -m 755 target/release/zstd-seekify target/release/zstd-seekable-mount "$install_dir/"
    echo "Installed zstd-seekify and zstd-seekable-mount to $install_dir"

# Install shell completions for the detected shell, or COMPLETION_SHELL.
install-completions: build
    #!/usr/bin/env bash
    shell="${COMPLETION_SHELL:-${SHELL##*/}}"
    case "$shell" in
        bash)
            completion_dir="${XDG_DATA_HOME:-$HOME/.local/share}/bash-completion/completions"
            zstd_completion="$completion_dir/zstd-seekify"
            mount_completion="$completion_dir/zstd-seekable-mount"
            ;;
        fish)
            completion_dir="${XDG_CONFIG_HOME:-$HOME/.config}/fish/completions"
            zstd_completion="$completion_dir/zstd-seekify.fish"
            mount_completion="$completion_dir/zstd-seekable-mount.fish"
            ;;
        zsh)
            completion_dir="${ZSH_COMPLETION_DIR:-$HOME/.zfunc}"
            zstd_completion="$completion_dir/_zstd-seekify"
            mount_completion="$completion_dir/_zstd-seekable-mount"
            ;;
        *)
            echo "Unsupported shell '$shell'. Set COMPLETION_SHELL to bash, fish, or zsh." >&2
            exit 1
            ;;
    esac
    mkdir -p "$completion_dir"
    existing=()
    for path in "$zstd_completion" "$mount_completion"; do
        if [ -e "$path" ]; then existing+=("$path"); fi
    done
    if ((${#existing[@]})); then
        printf 'Warning: these completion files already exist and will be overwritten:\n'
        printf '  %s\n' "${existing[@]}"
        read -r -p 'Continue? [y/N] ' answer
        case "$answer" in
            y|Y|yes|YES) ;;
            *) echo 'Completion installation cancelled.'; exit 1 ;;
        esac
    fi
    target/release/zstd-seekify --generate-completion "$shell" > "$zstd_completion"
    target/release/zstd-seekable-mount --generate-completion "$shell" > "$mount_completion"
    echo "Installed $shell completions to $completion_dir"
    if [ "$shell" = zsh ]; then
        echo 'For zsh, ensure this directory is on fpath (for example: fpath=(~/.zfunc $fpath)).'
    fi

# Remove the installed tools from INSTALL_DIR.
uninstall:
    rm -f "${INSTALL_DIR:-$HOME/.local/bin}/zstd-seekify" "${INSTALL_DIR:-$HOME/.local/bin}/zstd-seekable-mount"
