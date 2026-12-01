use clap::{CommandFactory, Parser, ValueEnum};
use clap_complete::{Shell, generate};
use std::io;
use std::{path::PathBuf, sync::Arc};

use crate::block::{BlockDevice, seekable::ZstdSeekableBackend};
#[cfg(feature = "fuse")]
use crate::fuse::{FuseImageFS, default_config};

#[cfg(not(any(feature = "ublk", feature = "fuse")))]
compile_error!("Enable at least one backend feature: ublk or fuse");

mod block;
#[cfg(feature = "fuse")]
mod fuse;
mod helper;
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

    #[cfg(feature = "fuse")]
    #[arg(short, long, help = "FUSE mount point (requires --backend fuse)")]
    mount_point: Option<PathBuf>,

    #[cfg(feature = "fuse")]
    #[arg(long, help = "Do not create the mount point if it is missing")]
    no_auto_create_mount: bool,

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
            #[cfg(feature = "fuse")]
            if args.mount_point.is_some() || args.no_auto_create_mount || args.no_auto_unmount {
                anyhow::bail!("--mount-point and --no-auto-* options require --backend fuse");
            }
            ublk::serve(backend)
        }
        #[cfg(feature = "fuse")]
        Backend::Fuse => run_fuse(backend, &args),
        #[cfg(not(any(feature = "ublk", feature = "fuse")))]
        Backend::NoBackend => anyhow::bail!("Enable at least one backend feature: ublk or fuse"),
    }
}

#[cfg(feature = "fuse")]
fn run_fuse(backend: Arc<ZstdSeekableBackend>, args: &Args) -> anyhow::Result<()> {
    use fuser::MountOption;

    let file_name = backend.file_name().to_os_string();
    log::info!("Exposing image as: {}", file_name.to_string_lossy());
    let fs = FuseImageFS { backend, file_name };
    let mount_point = args
        .mount_point
        .clone()
        .unwrap_or_else(|| PathBuf::from("./.zstd-seekable-mount"));
    if !args.no_auto_create_mount {
        std::fs::create_dir_all(&mount_point)?;
    }
    let mut config = default_config();
    if !args.no_auto_unmount {
        config.mount_options.push(MountOption::AutoUnmount);
    }
    fuser::mount2(fs, &mount_point, &config)?;
    Ok(())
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
    use super::{Args, Backend};
    use clap::Parser;

    #[cfg(feature = "fuse")]
    #[test]
    fn auto_mount_behaviors_are_enabled_until_disabled() {
        let defaults = Args::try_parse_from(["mount", "image.seek.zst"]).unwrap();
        #[cfg(feature = "ublk")]
        assert_eq!(defaults.backend, Backend::Ublk);
        #[cfg(not(feature = "ublk"))]
        assert_eq!(defaults.backend, Backend::Fuse);
        assert!(!defaults.no_auto_create_mount);
        assert!(!defaults.no_auto_unmount);

        let disabled = Args::try_parse_from([
            "mount",
            "image.seek.zst",
            "--no-auto-create-mount",
            "--no-auto-unmount",
        ])
        .unwrap();
        assert!(disabled.no_auto_create_mount);
        assert!(disabled.no_auto_unmount);
    }

    #[cfg(all(feature = "ublk", not(feature = "fuse")))]
    #[test]
    fn ublk_only_build_selects_ublk() {
        let defaults = Args::try_parse_from(["mount", "image.seek.zst"]).unwrap();
        assert_eq!(defaults.backend, Backend::Ublk);
    }
}
