use std::{
    ffi::OsStr,
    fs::File,
    io::{BufWriter, Read, Write},
    path::Path,
};

use anyhow::{Context, anyhow, ensure};
use indicatif::ProgressBar;
use zstd_seekable::{DStream, SeekableCStream};

use crate::metadata;

pub struct EncodeOptions<'a> {
    pub level: usize,
    pub frame_size: usize,
    pub input_buffer: usize,
    pub payload_name: Option<&'a OsStr>,
}

pub fn encode(
    input: &Path,
    output: &Path,
    compressed_input: bool,
    options: EncodeOptions<'_>,
    progress: &ProgressBar,
) -> anyhow::Result<()> {
    ensure!(options.frame_size > 0, "Frame size must be positive");
    ensure!(
        options.input_buffer > 0,
        "Input buffer size must be positive"
    );
    let buffer_size = options
        .input_buffer
        .checked_add(1024)
        .ok_or_else(|| anyhow!("Input buffer size is too large"))?;

    let mut source = File::open(input)?;
    let writer = BufWriter::with_capacity(4 * 1024 * 1024, File::create(output)?);
    let mut encoder = Encoder::new(writer, options.level, options.frame_size, buffer_size)?;

    if compressed_input {
        encode_zstd(&mut source, &mut encoder, options.input_buffer, progress)?;
    } else {
        encode_plain(&mut source, &mut encoder, options.input_buffer, progress)?;
    }
    encoder.finish(options.payload_name)
}

struct Encoder {
    writer: BufWriter<File>,
    stream: SeekableCStream,
    output: Vec<u8>,
}

impl Encoder {
    fn new(
        writer: BufWriter<File>,
        level: usize,
        frame_size: usize,
        buffer_size: usize,
    ) -> anyhow::Result<Self> {
        let stream = SeekableCStream::new(level, frame_size)
            .map_err(|e| anyhow!("Failed to initialize seekable encoder: {e:?}"))?;
        Ok(Self {
            writer,
            stream,
            output: vec![0; buffer_size],
        })
    }

    fn write_chunk(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            let (written, consumed) = self
                .stream
                .compress(&mut self.output, &data[offset..])
                .map_err(|e| anyhow!("Compression failed: {e:?}"))?;
            ensure!(written > 0 || consumed > 0, "Encoder made no progress");
            self.writer.write_all(&self.output[..written])?;
            offset += consumed;
        }
        Ok(())
    }

    fn finish(mut self, name: Option<&OsStr>) -> anyhow::Result<()> {
        let mut tail = Vec::new();
        loop {
            let written = self
                .stream
                .end_stream(&mut self.output)
                .map_err(|e| anyhow!("Failed to finish seekable stream: {e:?}"))?;
            tail.extend_from_slice(&self.output[..written]);
            if written < self.output.len() {
                break;
            }
        }
        metadata::write_tail(&mut self.writer, &tail, name)?;
        self.writer.flush()?;
        Ok(())
    }
}

fn encode_plain(
    source: &mut File,
    encoder: &mut Encoder,
    buffer_size: usize,
    progress: &ProgressBar,
) -> anyhow::Result<()> {
    let mut input = vec![0; buffer_size];
    loop {
        let read = source.read(&mut input)?;
        if read == 0 {
            break;
        }
        progress.inc(read as u64);
        encoder.write_chunk(&input[..read])?;
    }
    Ok(())
}

fn encode_zstd(
    source: &mut File,
    encoder: &mut Encoder,
    buffer_size: usize,
    progress: &ProgressBar,
) -> anyhow::Result<()> {
    let mut decoder =
        DStream::new().map_err(|e| anyhow!("Failed to initialize zstd decoder: {e:?}"))?;
    let mut compressed = vec![0; buffer_size];
    let mut decoded = vec![0; buffer_size];

    loop {
        let read = source.read(&mut compressed)?;
        if read == 0 {
            break;
        }
        progress.inc(read as u64);
        let mut offset = 0;
        while offset < read {
            let (produced, consumed) = decoder
                .decompress(&mut decoded, &compressed[offset..read])
                .map_err(|e| anyhow!("Decompression failed: {e:?}"))?;
            ensure!(produced > 0 || consumed > 0, "Decoder made no progress");
            offset += consumed;
            encoder
                .write_chunk(&decoded[..produced])
                .context("Failed to re-encode decompressed data")?;
        }
    }
    Ok(())
}
