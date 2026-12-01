use clap::{CommandFactory, Parser, ValueEnum};
use clap_complete::{Shell, generate};
use std::io;
use std::{path::PathBuf, sync::Arc};
#[cfg(feature = "fuse")]
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use crate::block::{BlockDevice, seekable::ZstdSeekableBackend};
#[cfg(feature = "fuse")]
use crate::fuse::{FuseImageFS, default_config};

#[cfg(not(any(feature = "ublk", feature = "fuse")))]
compile_error!("Enable at least one backend feature: ublk or fuse");

mod block;
#[cfg(feature = "fuse")]
mod fuse;
mod helper;
#[cfg(any(feature = "ublk", feature = "fuse"))]
mod partitions;
#[cfg(feature = "ublk")]
mod ublk;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum Backend {
    #[cfg(feature = "ublk")]
    #[default]
    Ublk,
    #[cfg(feature = "fuse")]
    #[cfg_attr(not(feature = "ublk"), default)]
    Fuse,
    #[cfg(not(any(feature = "ublk", feature = "fuse")))]
    #[default]
    NoBackend,
}

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Expose a seekable zstd image as a read-only ublk device or FUSE file"
)]
struct Args {
    file: PathBuf,

    #[arg(long, value_enum, default_value_t = Backend::default())]
    backend: Backend,

    #[arg(
        short = 'm',
        long = "mount-dir",
        alias = "mount-point",
        help = "Directory for FUSE or auto-mounted partitions"
    )]
    mount_dir: Option<PathBuf>,

    #[arg(
        long,
        help = "Mount every partition read-only under the mount directory"
    )]
    auto_mount: bool,

    #[arg(
        long,
        help = "Require mount directories to exist instead of creating them"
    )]
    no_create_mount_dir: bool,

    #[cfg(feature = "fuse")]
    #[arg(long, help = "Do not unmount automatically when the process exits")]
    no_auto_unmount: bool,
}

fn main() -> anyhow::Result<()> {
    if let Some(shell) = completion_shell()? {
        generate(
            shell,
            &mut Args::command(),
            "zstd-seekable-mount",
            &mut io::stdout(),
        );
        return Ok(());
    }

    let args = Args::parse();
    validate_args(&args)?;

    if std::env::var("RUST_LOG").is_err() {
        unsafe { std::env::set_var("RUST_LOG", "info") };
    }
    pretty_env_logger::init();

    log::info!("Loading seekable image: {}", args.file.to_string_lossy());

    let backend = Arc::new(ZstdSeekableBackend::from_zstd_file(&args.file)?);

    log::info!(
        "Decompressed image size: {} MiB",
        backend.len() / 1024 / 1024
    );
    log::info!("Image filename: {}", backend.file_name().to_string_lossy());

    match args.backend {
        #[cfg(feature = "ublk")]
        Backend::Ublk => {
            let mounts = args.auto_mount.then(|| partitions::AutoMount {
                root: mount_dir(&args),
                image_name: backend.file_name().to_os_string(),
                image_size: backend.len(),
                create_dirs: !args.no_create_mount_dir,
            });
            ublk::serve(backend, mounts)
        }
        #[cfg(feature = "fuse")]
        Backend::Fuse => run_fuse(backend, &args),
        #[cfg(not(any(feature = "ublk", feature = "fuse")))]
        Backend::NoBackend => anyhow::bail!("Enable at least one backend feature: ublk or fuse"),
    }
}

fn validate_args(args: &Args) -> anyhow::Result<()> {
    #[cfg(feature = "ublk")]
    if args.backend == Backend::Ublk {
        #[cfg(feature = "fuse")]
        if args.no_auto_unmount {
            anyhow::bail!("--no-auto-unmount requires --backend fuse");
        }
        if !args.auto_mount && (args.mount_dir.is_some() || args.no_create_mount_dir) {
            anyhow::bail!("--mount-dir and --no-create-mount-dir require --auto-mount with ublk");
        }
    }
    #[cfg(feature = "fuse")]
    if args.backend == Backend::Fuse && args.auto_mount && args.no_auto_unmount {
        anyhow::bail!("--auto-mount requires automatic FUSE unmount");
    }
    Ok(())
}

fn mount_dir(args: &Args) -> PathBuf {
    args.mount_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("./.zstd-seekable-mount"))
}

#[cfg(feature = "fuse")]
fn run_fuse(backend: Arc<ZstdSeekableBackend>, args: &Args) -> anyhow::Result<()> {
    use fuser::MountOption;

    let file_name = backend.file_name().to_os_string();
    log::info!("Exposing image as: {}", file_name.to_string_lossy());
    let image_size = backend.len();
    let fs = FuseImageFS {
        backend,
        file_name: file_name.clone(),
    };
    let root = partitions::DirectoryGuard::new(mount_dir(args), !args.no_create_mount_dir)?;
    let mut config = default_config();
    if !args.no_auto_unmount {
        config.mount_options.push(MountOption::AutoUnmount);
    }
    if !args.auto_mount {
        return fuser::mount2(fs, root.path(), &config).map_err(Into::into);
    }

    let source_mount =
        partitions::DirectoryGuard::new(root.path().join(".source"), !args.no_create_mount_dir)?;
    let session = fuser::spawn_mount2(fs, source_mount.path(), &config)?;
    let source = source_mount.path().join(&file_name);
    let options = partitions::AutoMount {
        root: root.path().to_path_buf(),
        image_name: file_name,
        image_size,
        create_dirs: !args.no_create_mount_dir,
    };
    let result = run_fuse_partitions(&session, &source, &options);
    let fuse_result = session.umount_and_join();
    result?;
    fuse_result?;
    Ok(())
}

#[cfg(feature = "fuse")]
fn run_fuse_partitions(
    session: &fuser::BackgroundSession,
    source: &std::path::Path,
    options: &partitions::AutoMount,
) -> anyhow::Result<()> {
    let stopped = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stopped);
    ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))?;
    let mut mounts = partitions::MountSet::mount(source, options)?;
    while !stopped.load(Ordering::SeqCst) && !session.guard.is_finished() {
        thread::sleep(Duration::from_millis(100));
    }
    mounts.unmount_all()
}

fn completion_shell() -> anyhow::Result<Option<Shell>> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--generate-completion" {
            let shell = args.next().ok_or_else(|| {
                anyhow::anyhow!("--generate-completion requires bash, fish, or zsh")
            })?;
            let shell = shell
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("completion shell name must be valid UTF-8"))?
                .parse::<Shell>()
                .map_err(|_| {
                    anyhow::anyhow!("unsupported completion shell; use bash, fish, or zsh")
                })?;
            if !matches!(shell, Shell::Bash | Shell::Fish | Shell::Zsh) {
                return Err(anyhow::anyhow!(
                    "unsupported completion shell; use bash, fish, or zsh"
                ));
            }
            return Ok(Some(shell));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{Args, Backend, validate_args};
    use clap::Parser;

    #[cfg(feature = "fuse")]
    #[test]
    fn fuse_directory_creation_can_be_disabled() {
        let defaults = Args::try_parse_from(["mount", "image.seek.zst"]).unwrap();
        #[cfg(feature = "ublk")]
        assert_eq!(defaults.backend, Backend::Ublk);
        #[cfg(not(feature = "ublk"))]
        assert_eq!(defaults.backend, Backend::Fuse);
        assert!(!defaults.auto_mount);
        assert!(!defaults.no_create_mount_dir);
        assert!(!defaults.no_auto_unmount);

        let disabled = Args::try_parse_from([
            "mount",
            "image.seek.zst",
            "--no-create-mount-dir",
            "--no-auto-unmount",
        ])
        .unwrap();
        assert!(disabled.no_create_mount_dir);
        assert!(disabled.no_auto_unmount);
    }

    #[cfg(all(feature = "ublk", not(feature = "fuse")))]
    #[test]
    fn ublk_only_build_selects_ublk() {
        let defaults = Args::try_parse_from(["mount", "image.seek.zst"]).unwrap();
        assert_eq!(defaults.backend, Backend::Ublk);
    }

    #[test]
    fn auto_mount_accepts_a_mount_directory() {
        let args = Args::try_parse_from([
            "mount",
            "image.seek.zst",
            "--auto-mount",
            "--mount-dir",
            "/tmp/partitions",
        ])
        .unwrap();
        assert!(args.auto_mount);
        assert!(validate_args(&args).is_ok());
    }

    #[cfg(feature = "ublk")]
    #[test]
    fn mount_directory_requires_auto_mount_for_ublk() {
        let args = Args::try_parse_from([
            "mount",
            "image.seek.zst",
            "--backend",
            "ublk",
            "--mount-dir",
            "/tmp/partitions",
        ])
        .unwrap();
        assert!(validate_args(&args).is_err());
    }
}
