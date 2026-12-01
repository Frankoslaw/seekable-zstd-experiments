use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, anyhow};
use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use indicatif_log_bridge::LogWrapper;
use log::LevelFilter;

use crate::{
    encode::EncodeOptions,
    helper::{is_zst_file, is_zst_seekable},
};

mod encode;
mod helper;
mod metadata;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Tool to re-encode files or zstd archives into Meta's seekable zstd variant"
)]
struct Args {
    file: PathBuf,
    #[arg(short, long, default_value_t = 3)]
    level: i32,
    #[arg(short, long, default_value_t = 4 * 1024 * 1024)]
    frame_size: usize,
    #[arg(short, long, default_value_t = 16 * 1024 * 1024)]
    input_buffer: usize,
    #[arg(long, help = "Omit the embedded filename (mounts as disk.img)")]
    skip_meta: bool,
    #[arg(short, long)]
    quiet: bool,
}

fn main() -> anyhow::Result<()> {
    if let Some(shell) = completion_shell()? {
        generate(
            shell,
            &mut Args::command(),
            "zstd-seekify",
            &mut io::stdout(),
        );
        return Ok(());
    }

    let args = Args::parse();
    let multi = init_logging(args.quiet)?;
    let is_zst = is_zst_file(&args.file)?;
    if is_zst && is_zst_seekable(&args.file)? {
        return Err(anyhow!("File is already in seekable format"));
    }

    let name = payload_name(&args.file, is_zst)?;
    let mut out_path = args.file.clone();
    let mut out_name = name.to_os_string();
    out_name.push(".seek.zst");
    out_path.set_file_name(out_name);

    let file_size = std::fs::metadata(&args.file)?.len();
    let progress = progress_bar(&multi, file_size, args.quiet);
    let options = EncodeOptions {
        level: args
            .level
            .try_into()
            .context("Compression level must be nonnegative")?,
        frame_size: args.frame_size,
        input_buffer: args.input_buffer,
        payload_name: (!args.skip_meta).then_some(name),
    };

    log::info!("Starting re-encode for: {:?}", args.file);
    encode::encode(&args.file, &out_path, is_zst, options, &progress)?;
    progress.finish_with_message("Encoding complete");
    log::info!("Successfully re-encoded to: {:?}", out_path);
    Ok(())
}

fn payload_name(path: &Path, is_zst: bool) -> anyhow::Result<&OsStr> {
    if is_zst && path.extension().is_some_and(|ext| ext == "zst") {
        path.file_stem()
            .ok_or_else(|| anyhow!("Invalid zstd filename"))
    } else {
        path.file_name().ok_or_else(|| anyhow!("Invalid filename"))
    }
}

fn init_logging(quiet: bool) -> anyhow::Result<MultiProgress> {
    let level = if quiet {
        LevelFilter::Off
    } else {
        LevelFilter::Info
    };
    let logger = pretty_env_logger::formatted_builder()
        .filter_level(level)
        .build();
    let multi = MultiProgress::new();
    LogWrapper::new(multi.clone(), logger)
        .try_init()
        .map_err(|e| anyhow!("Failed to initialize logger/indicatif bridge: {e}"))?;
    Ok(multi)
}

fn progress_bar(multi: &MultiProgress, size: u64, quiet: bool) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let progress = multi.add(ProgressBar::new(size));
    progress.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})")
            .expect("valid progress template")
            .progress_chars("#>-"),
    );
    progress
}

fn completion_shell() -> anyhow::Result<Option<Shell>> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--generate-completion" {
            let shell = args
                .next()
                .ok_or_else(|| anyhow!("--generate-completion requires bash, fish, or zsh"))?;
            let shell = shell
                .to_str()
                .ok_or_else(|| anyhow!("completion shell name must be valid UTF-8"))?
                .parse::<Shell>()
                .map_err(|_| anyhow!("unsupported completion shell; use bash, fish, or zsh"))?;
            if !matches!(shell, Shell::Bash | Shell::Fish | Shell::Zsh) {
                return Err(anyhow!(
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
    use super::payload_name;
    use std::path::Path;

    #[test]
    fn payload_name_preserves_extension() {
        assert_eq!(
            payload_name(Path::new("backup.v1.img"), false).unwrap(),
            "backup.v1.img"
        );
        assert_eq!(
            payload_name(Path::new("backup.v1.img.zst"), true).unwrap(),
            "backup.v1.img"
        );
    }
}
