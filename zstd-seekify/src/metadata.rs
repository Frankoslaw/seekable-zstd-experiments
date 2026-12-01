use std::{ffi::OsStr, io::Write, os::unix::ffi::OsStrExt};

use anyhow::{anyhow, ensure};

const NAME_FRAME_MAGIC: [u8; 4] = [0x50, 0x2A, 0x4D, 0x18];
const SEEK_TABLE_MAGIC: [u8; 4] = [0x5E, 0x2A, 0x4D, 0x18];
const SEEK_FOOTER_MAGIC: [u8; 4] = [0xB1, 0xEA, 0x92, 0x8F];
const NAME_MARKER: &[u8; 4] = b"FZFN";

pub fn write_tail(
    writer: &mut impl Write,
    tail: &[u8],
    name: Option<&OsStr>,
) -> anyhow::Result<()> {
    let table_start = seek_table_start(tail)?;
    let Some(name) = name else {
        writer.write_all(tail)?;
        return Ok(());
    };
    let name = name.as_bytes();
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && name != b"."
            && name != b".."
            && !name.contains(&0),
        "Invalid payload filename"
    );

    writer.write_all(&tail[..table_start])?;
    writer.write_all(&NAME_FRAME_MAGIC)?;
    writer.write_all(&(NAME_MARKER.len() as u32 + name.len() as u32).to_le_bytes())?;
    writer.write_all(NAME_MARKER)?;
    writer.write_all(name)?;
    writer.write_all(&tail[table_start..])?;
    Ok(())
}

fn seek_table_start(tail: &[u8]) -> anyhow::Result<usize> {
    let footer = tail
        .get(tail.len().saturating_sub(9)..)
        .ok_or_else(|| anyhow!("Missing seek table footer"))?;
    ensure!(
        footer[5..] == SEEK_FOOTER_MAGIC,
        "Incomplete seek table in encoder output"
    );
    let frames = u32::from_le_bytes(footer[..4].try_into()?) as usize;
    let entry_size = if footer[4] & 0x80 != 0 { 12 } else { 8 };
    let table_size = frames
        .checked_mul(entry_size)
        .and_then(|n| n.checked_add(17))
        .ok_or_else(|| anyhow!("Seek table too large"))?;
    let start = tail
        .len()
        .checked_sub(table_size)
        .ok_or_else(|| anyhow!("Incomplete seek table in encoder output"))?;
    ensure!(
        tail[start..].starts_with(&SEEK_TABLE_MAGIC),
        "Incomplete seek table in encoder output"
    );
    Ok(start)
}
