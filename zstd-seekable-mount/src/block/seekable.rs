use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::ffi::OsStringExt,
    path::Path,
    sync::Mutex,
};

use anyhow::anyhow;
use zstd_seekable::Seekable;

use crate::{
    block::BlockDevice,
    helper::{is_zst_file, is_zst_seekable},
};

const NAME_FRAME_MAGIC: [u8; 4] = [0x50, 0x2A, 0x4D, 0x18];
const NAME_MARKER: &[u8; 4] = b"FZFN";
const FALLBACK_FILE_NAME: &str = "disk.img";

pub struct ZstdSeekableBackend {
    inner: Mutex<Seekable<'static, File>>,
    file_name: OsString,
}

impl ZstdSeekableBackend {
    pub fn from_zstd_file(path: &Path) -> anyhow::Result<Self> {
        let mut file = File::open(path)?;

        if !is_zst_file(path)? || !is_zst_seekable(path)? {
            return Err(anyhow!(
                "ZstdSeekableBackend only supports seekable .zst files"
            ));
        }

        let seekable = zstd_seekable::Seekable::init(Box::new(file.try_clone()?))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let frames = seekable.get_num_frames();
        if frames == 0 {
            return Err(anyhow!("Seekable archive contains no data frames"));
        }
        let last = frames - 1;
        let metadata_offset = seekable.get_frame_compressed_offset(last)
            + seekable.get_frame_compressed_size(last) as u64;
        let file_name = embedded_file_name(&mut file, metadata_offset)?
            .unwrap_or_else(|| OsString::from(FALLBACK_FILE_NAME));

        Ok(Self {
            inner: Mutex::new(seekable),
            file_name,
        })
    }

    pub fn file_name(&self) -> &std::ffi::OsStr {
        &self.file_name
    }
}

fn embedded_file_name(file: &mut File, offset: u64) -> io::Result<Option<OsString>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut header = [0u8; 8];
    if file.read_exact(&mut header).is_err() || header[..4] != NAME_FRAME_MAGIC {
        return Ok(None);
    }
    let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if !(5..=259).contains(&size) {
        return Ok(None);
    }
    let mut payload = vec![0u8; size];
    if file.read_exact(&mut payload).is_err() {
        return Ok(None);
    }
    let name = &payload[4..];
    if &payload[..4] != NAME_MARKER
        || name == b"."
        || name == b".."
        || name.contains(&b'/')
        || name.contains(&0)
    {
        return Ok(None);
    }
    Ok(Some(OsString::from_vec(name.to_vec())))
}

// TODO: make this per thread to speedup fuse and decrease lock congestion
// TODO: move to file per backend
impl BlockDevice for ZstdSeekableBackend {
    fn len(&self) -> u64 {
        let guard = self.inner.lock().unwrap();
        guard.get_frame_decompressed_offset(guard.get_num_frames() - 1)
            + guard.get_frame_decompressed_size(guard.get_num_frames() - 1) as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap();

        match guard.decompress(buf, offset) {
            Ok(n) => Ok(n),
            Err(e) => Err(io::Error::other(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ZstdSeekableBackend;
    use std::path::Path;

    #[test]
    fn legacy_archive_uses_disk_img() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/legacy-fat16.img.seek.zst");
        let backend = ZstdSeekableBackend::from_zstd_file(&path).unwrap();
        assert_eq!(backend.file_name(), "disk.img");
    }

    #[test]
    fn named_archive_uses_embedded_name() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/named-ext2.img.seek.zst");
        let backend = ZstdSeekableBackend::from_zstd_file(&path).unwrap();
        assert_eq!(backend.file_name(), "named-ext2.img");
    }
}
