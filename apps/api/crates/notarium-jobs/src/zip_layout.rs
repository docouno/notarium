use std::io::{Read, Seek, SeekFrom};

use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
};
use zip::read::{ArchiveOffset, Config, ZipArchive};

const END_SIZE: usize = 22;
const LOCATOR_SIZE: usize = 20;
const ZIP64_END_SIZE: usize = 56;
const CENTRAL_SIZE: usize = 46;
const LOCAL_SIZE: usize = 30;
const MAX_EXTRA_FIELDS_PER_HEADER: usize = 32;
const MAX_TOTAL_EXTRA_FIELDS: usize = 256_000;

const END: u32 = 0x0605_4b50;
const END64: u32 = 0x0606_4b50;
const LOCATOR: u32 = 0x0706_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const LOCAL: u32 = 0x0403_4b50;
const DESCRIPTOR: u32 = 0x0807_4b50;

pub(crate) struct ZipLimits {
    pub bytes: u64,
    pub metadata_bytes: u64,
    pub entries: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct EntrySpan {
    pub offset: u64,
    pub len: u64,
}

struct Directory {
    start: u64,
    end: u64,
    entries: usize,
    comment: Vec<u8>,
}

struct CentralEntry {
    local: u64,
    flags: u16,
    method: u16,
    crc: u32,
    stored: u64,
    expanded: u64,
    name: Vec<u8>,
}

/// Validate the physical layout before zip allocates the central directory or
/// opens a decoder. The returned spans are in central-directory order.
pub(crate) fn open_zip<R: Read + Seek>(
    mut source: R,
    limits: ZipLimits,
) -> Result<(ZipArchive<R>, Vec<EntrySpan>), PortError> {
    let directory = read_directory(&mut source, &limits)?;
    let entries = read_layout(&mut source, &directory, limits.metadata_bytes)?;
    let archive = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        source,
    )
    .map_err(|_| invalid_zip())?;
    if archive.len() != directory.entries
        || archive.central_directory_start() != directory.start
        || archive.offset() != 0
        || archive.comment() != directory.comment.as_slice()
        || archive.raw_zip64_extensible_data_sector().is_some()
        || archive.has_duplicate_names()
    {
        return Err(invalid_zip());
    }
    Ok((archive, entries))
}

fn read_directory(
    source: &mut (impl Read + Seek),
    limits: &ZipLimits,
) -> Result<Directory, PortError> {
    let len = source.seek(SeekFrom::End(0)).map_err(|_| invalid_zip())?;
    if len > limits.bytes {
        return Err(limit_exceeded());
    }
    let tail_start = len.saturating_sub((END_SIZE + usize::from(u16::MAX)) as u64);
    let mut tail = vec![0; (len - tail_start) as usize];
    read_at(source, tail_start, &mut tail)?;
    let end_pos = tail
        .windows(END_SIZE)
        .enumerate()
        .rev()
        .find(|&(pos, entry)| {
            le32(entry, 0) == END && tail.len() - pos == END_SIZE + usize::from(le16(entry, 20))
        })
        .map(|(pos, _)| pos)
        .ok_or_else(invalid_zip)?;
    let end = &tail[end_pos..];
    // Reject any nested EOCD signature inside the archive comment so `zip`
    // cannot select a forged trailing EOCD before the verified footer.
    if (1..=end.len() - END_SIZE).any(|pos| le32(end, pos) == END) {
        return Err(invalid_zip());
    }
    if le16(end, 4) != 0 || le16(end, 6) != 0 || le16(end, 8) != le16(end, 10) {
        return Err(invalid_zip());
    }
    let end_offset = tail_start + end_pos as u64;
    let count32 = le16(end, 10);
    let size32 = le32(end, 12);
    let start32 = le32(end, 16);
    let mut locator = [0; LOCATOR_SIZE];
    let has_zip64 = if let Some(locator_at) = end_offset.checked_sub(LOCATOR_SIZE as u64) {
        read_at(source, locator_at, &mut locator)?;
        le32(&locator, 0) == LOCATOR
    } else {
        false
    };
    let (entries, size, start, stop) = if has_zip64 {
        let zip64_at = le64(&locator, 8);
        let mut end64 = [0; ZIP64_END_SIZE];
        if le32(&locator, 4) != 0
            || le32(&locator, 16) != 1
            || zip64_at.checked_add(ZIP64_END_SIZE as u64 + LOCATOR_SIZE as u64) != Some(end_offset)
        {
            return Err(invalid_zip());
        }
        read_at(source, zip64_at, &mut end64)?;
        let entries = le64(&end64, 32);
        let size = le64(&end64, 40);
        let start = le64(&end64, 48);
        if le32(&end64, 0) != END64
            || le64(&end64, 4) != 44
            || le32(&end64, 16) != 0
            || le32(&end64, 20) != 0
            || le64(&end64, 24) != entries
            || (count32 != u16::MAX && size32 != u32::MAX && start32 != u32::MAX)
            || (count32 != u16::MAX && entries != u64::from(count32))
            || (size32 != u32::MAX && size != u64::from(size32))
            || (start32 != u32::MAX && start != u64::from(start32))
        {
            return Err(invalid_zip());
        }
        (entries, size, start, zip64_at)
    } else {
        // Without a locator, 65,535 can be the exact entry count. read_layout
        // requires those entries to fill the directory up to this footer.
        if size32 == u32::MAX || start32 == u32::MAX {
            return Err(invalid_zip());
        }
        (
            u64::from(count32),
            u64::from(size32),
            u64::from(start32),
            end_offset,
        )
    };
    if size > limits.metadata_bytes || entries > limits.entries as u64 {
        return Err(limit_exceeded());
    }
    if start.checked_add(size) != Some(stop) || size / (CENTRAL_SIZE as u64) < entries {
        return Err(invalid_zip());
    }
    Ok(Directory {
        start,
        end: stop,
        entries: entries as usize,
        comment: end[END_SIZE..].to_vec(),
    })
}

fn read_layout(
    source: &mut (impl Read + Seek),
    directory: &Directory,
    max_local_metadata: u64,
) -> Result<Vec<EntrySpan>, PortError> {
    let mut order = Vec::with_capacity(directory.entries);
    let mut entries = Vec::with_capacity(directory.entries);
    let mut position = directory.start;
    let mut total_central_extra = 0usize;
    for index in 0..directory.entries {
        let (entry, next, extra_count) = central_entry(source, directory.end, position)?;
        total_central_extra = total_central_extra.saturating_add(extra_count);
        if total_central_extra > MAX_TOTAL_EXTRA_FIELDS {
            return Err(limit_exceeded());
        }
        position = next;
        order.push((entry.local, index));
        entries.push(entry);
    }
    if position != directory.end {
        return Err(invalid_zip());
    }
    order.sort_unstable();
    if order.first().map_or(directory.start, |(offset, _)| *offset) != 0 {
        return Err(invalid_zip());
    }
    let mut spans = vec![EntrySpan { offset: 0, len: 0 }; entries.len()];
    let mut metadata = 0u64;
    for (index, &(start, central_index)) in order.iter().enumerate() {
        let stop = order
            .get(index + 1)
            .map_or(directory.start, |(offset, _)| *offset);
        // Local header + name + extra + optional data descriptor equals
        // (stop - start) - stored. Enforce budget before reading/allocating them.
        let entry_meta = stop
            .checked_sub(start)
            .and_then(|total| total.checked_sub(entries[central_index].stored))
            .ok_or_else(invalid_zip)?;
        metadata = metadata
            .checked_add(entry_meta)
            .ok_or_else(limit_exceeded)?;
        if metadata > max_local_metadata {
            return Err(limit_exceeded());
        }
        let span = local_entry(source, start, stop, &entries[central_index])?;
        spans[central_index] = span;
    }
    Ok(spans)
}

fn central_entry(
    source: &mut (impl Read + Seek),
    limit: u64,
    position: u64,
) -> Result<(CentralEntry, u64, usize), PortError> {
    bounded_end(position, CENTRAL_SIZE as u64, limit)?;
    let mut header = [0; CENTRAL_SIZE];
    read_at(source, position, &mut header)?;
    if le32(&header, 0) != CENTRAL || le16(&header, 34) != 0 {
        return Err(invalid_zip());
    }
    let flags = le16(&header, 8);
    let method = le16(&header, 10);
    let allowed_flags = if method == 8 { 0x080e } else { 0x0808 };
    if flags & !allowed_flags != 0 || !matches!(method, 0 | 8 | 93) {
        return Err(DomainError::validation(ValidationReason::UnsupportedArchiveEntry).into());
    }
    let name_len = usize::from(le16(&header, 28));
    let extra_len = usize::from(le16(&header, 30));
    let comment_len = usize::from(le16(&header, 32));
    let variable = (name_len + extra_len + comment_len) as u64;
    let next = bounded_end(position + CENTRAL_SIZE as u64, variable, limit)?;
    let mut name = vec![0; name_len];
    let mut extra = vec![0; extra_len];
    let mut comment = vec![0; comment_len];
    source.read_exact(&mut name).map_err(|_| invalid_zip())?;
    source.read_exact(&mut extra).map_err(|_| invalid_zip())?;
    source.read_exact(&mut comment).map_err(|_| invalid_zip())?;
    let ([expanded, stored, local], extra_count) = validate_extra_fields(
        [le32(&header, 24), le32(&header, 20), le32(&header, 42)],
        &extra,
        &name,
        Some(&comment),
    )?;
    if method == 0 && stored != expanded {
        return Err(invalid_zip());
    }
    Ok((
        CentralEntry {
            local,
            flags,
            method,
            crc: le32(&header, 16),
            stored,
            expanded,
            name,
        },
        next,
        extra_count,
    ))
}

fn local_entry(
    source: &mut (impl Read + Seek),
    start: u64,
    stop: u64,
    entry: &CentralEntry,
) -> Result<EntrySpan, PortError> {
    let metadata_stop = stop.checked_sub(entry.stored).ok_or_else(invalid_zip)?;
    let variable_at = bounded_end(start, LOCAL_SIZE as u64, metadata_stop)?;
    let mut header = [0; LOCAL_SIZE];
    read_at(source, start, &mut header)?;
    if le32(&header, 0) != LOCAL
        || le16(&header, 6) != entry.flags
        || le16(&header, 8) != entry.method
        || usize::from(le16(&header, 26)) != entry.name.len()
    {
        return Err(invalid_zip());
    }
    let extra_len = usize::from(le16(&header, 28));
    let offset = bounded_end(
        variable_at,
        (entry.name.len() + extra_len) as u64,
        metadata_stop,
    )?;
    let trailer = metadata_stop - offset;
    if (entry.flags & 8 == 0 && trailer != 0)
        || (entry.flags & 8 != 0 && !matches!(trailer, 12 | 16 | 20 | 24))
    {
        return Err(invalid_zip());
    }
    let mut name = vec![0; entry.name.len()];
    let mut extra = vec![0; extra_len];
    source.read_exact(&mut name).map_err(|_| invalid_zip())?;
    source.read_exact(&mut extra).map_err(|_| invalid_zip())?;
    if name != entry.name {
        return Err(invalid_zip());
    }
    let payload_end = bounded_end(offset, entry.stored, stop)?;
    let local_crc = le32(&header, 14);
    let ([expanded, stored], _) =
        validate_extra_fields([le32(&header, 22), le32(&header, 18)], &extra, &name, None)?;
    if entry.flags & 8 == 0 {
        if stop != payload_end
            || local_crc != entry.crc
            || stored != entry.stored
            || expanded != entry.expanded
        {
            return Err(invalid_zip());
        }
    } else {
        if (local_crc != 0 && local_crc != entry.crc)
            || (stored != 0 && stored != entry.stored)
            || (expanded != 0 && expanded != entry.expanded)
        {
            return Err(invalid_zip());
        }
        verify_descriptor(source, payload_end, stop - payload_end, entry)?;
    }
    Ok(EntrySpan {
        offset,
        len: entry.stored,
    })
}

fn verify_descriptor(
    source: &mut (impl Read + Seek),
    offset: u64,
    len: u64,
    entry: &CentralEntry,
) -> Result<(), PortError> {
    if !matches!(len, 12 | 16 | 20 | 24) {
        return Err(invalid_zip());
    }
    let mut buffer = [0; 24];
    let mut raw = &mut buffer[..len as usize];
    read_at(source, offset, raw)?;
    if matches!(len, 16 | 24) {
        if le32(raw, 0) != DESCRIPTOR {
            return Err(invalid_zip());
        }
        raw = &mut raw[4..];
    }
    let (stored, expanded) = if raw.len() == 20 {
        (le64(raw, 4), le64(raw, 12))
    } else {
        (u64::from(le32(raw, 4)), u64::from(le32(raw, 8)))
    };
    if le32(raw, 0) != entry.crc || stored != entry.stored || expanded != entry.expanded {
        return Err(invalid_zip());
    }
    Ok(())
}

fn validate_extra_fields<const N: usize>(
    sizes: [u32; N],
    extra: &[u8],
    name: &[u8],
    comment: Option<&[u8]>,
) -> Result<([u64; N], usize), PortError> {
    let mut fields = extra;
    let mut count = 0usize;
    let mut zip64 = None;
    let mut unicode_path = false;
    let mut unicode_comment = false;
    while !fields.is_empty() {
        if count >= MAX_EXTRA_FIELDS_PER_HEADER {
            return Err(limit_exceeded());
        }
        count += 1;
        if fields.len() < 4 {
            return Err(invalid_zip());
        }
        let id = le16(fields, 0);
        let len = usize::from(le16(fields, 2));
        let data = fields.get(4..4 + len).ok_or_else(invalid_zip)?;
        if id == 1 && zip64.replace(data).is_some() {
            return Err(invalid_zip());
        }
        // Info-ZIP Unicode Path may replace even name_raw() in the decoder.
        // Compare the spelling after the version and CRC in each header.
        if id == 0x7075 {
            if unicode_path || data.first() != Some(&1) || data.get(5..) != Some(name) {
                return Err(invalid_zip());
            }
            unicode_path = true;
        }
        // Info-ZIP Unicode Comment may replace entry.comment() in the decoder.
        // Reject it in local headers and require exact byte equality in central headers.
        if id == 0x6375 {
            let Some(expected) = comment else {
                return Err(invalid_zip());
            };
            if unicode_comment || data.first() != Some(&1) || data.get(5..) != Some(expected) {
                return Err(invalid_zip());
            }
            unicode_comment = true;
        }
        fields = &fields[4 + len..];
    }
    let mut output = sizes.map(u64::from);
    let mut values = zip64.unwrap_or_default();
    for (size, output) in sizes.into_iter().zip(output.iter_mut()) {
        if size == u32::MAX {
            let (value, rest) = values.split_at_checked(8).ok_or_else(invalid_zip)?;
            *output = le64(value, 0);
            values = rest;
        }
    }
    Ok((output, count))
}

fn read_at(
    source: &mut (impl Read + Seek),
    offset: u64,
    bytes: &mut [u8],
) -> Result<(), PortError> {
    source
        .seek(SeekFrom::Start(offset))
        .map_err(|_| invalid_zip())?;
    source.read_exact(bytes).map_err(|_| invalid_zip())
}

fn bounded_end(start: u64, len: u64, limit: u64) -> Result<u64, PortError> {
    start
        .checked_add(len)
        .filter(|end| *end <= limit)
        .ok_or_else(invalid_zip)
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn invalid_zip() -> PortError {
    DomainError::validation(ValidationReason::InvalidArchive).into()
}

fn limit_exceeded() -> PortError {
    DomainError::validation(ValidationReason::BudgetExceeded).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    #[test]
    fn classic_zip_counts_are_exact_up_to_the_zip64_boundary() {
        let max = usize::from(u16::MAX);
        let limits = || ZipLimits {
            bytes: 8 * 1024 * 1024,
            metadata_bytes: 4 * 1024 * 1024,
            entries: 100_000,
        };
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for count in [max - 1, max, max + 1] {
            let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
            for index in 0..count {
                writer.start_file(format!("{index}.md"), options).unwrap();
                writer.write_all(b"x").unwrap();
            }
            let mut bytes = writer.finish().unwrap().into_inner();
            let footer = bytes.len() - END_SIZE;
            assert_eq!(le32(&bytes, footer - LOCATOR_SIZE) == LOCATOR, count > max);
            {
                let (mut archive, spans) = open_zip(Cursor::new(&bytes), limits()).unwrap();
                assert_eq!(archive.len(), count);
                assert_eq!(spans.len(), count);
                let mut last = String::new();
                archive
                    .by_index(count - 1)
                    .unwrap()
                    .read_to_string(&mut last)
                    .unwrap();
                assert_eq!(last, "x");
            }
            if count <= max {
                // Change both counts together, leaving the directory intact.
                let wrong = if count == max { u16::MAX - 1 } else { u16::MAX };
                for offset in [footer + 8, footer + 10] {
                    bytes[offset..offset + 2].copy_from_slice(&wrong.to_le_bytes());
                }
                assert_eq!(
                    open_zip(Cursor::new(bytes), limits()).err(),
                    Some(invalid_zip())
                );
            }
        }
    }

    fn ieee_crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff_u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn rejects_forged_eocd_inside_archive_comment() {
        let limits = ZipLimits {
            bytes: 1024 * 1024,
            metadata_bytes: 1024 * 1024,
            entries: 16,
        };
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("note.md", options).unwrap();
        writer.write_all(b"hello").unwrap();
        let mut bytes = writer.finish().unwrap().into_inner();
        let footer = bytes.len() - END_SIZE;
        let forged_eocd = bytes[footer..].to_vec();
        let trailing = b"SMUGG";
        let comment_len = (forged_eocd.len() + trailing.len()) as u16;
        bytes[footer + 20..footer + 22].copy_from_slice(&comment_len.to_le_bytes());
        bytes.extend_from_slice(&forged_eocd);
        bytes.extend_from_slice(trailing);

        // Raw `ZipArchive` accepts the forged inner EOCD and reports an empty comment.
        let raw = ZipArchive::with_config(
            Config {
                archive_offset: ArchiveOffset::Known(0),
            },
            Cursor::new(&bytes),
        )
        .unwrap();
        assert!(raw.comment().is_empty());

        // `open_zip` must reject the EOCD comment differential.
        assert_eq!(
            open_zip(Cursor::new(bytes), limits).err(),
            Some(invalid_zip())
        );
    }

    #[test]
    fn rejects_unicode_comment_extra_field_mismatch_and_local_usage() {
        let limits = || ZipLimits {
            bytes: 1024 * 1024,
            metadata_bytes: 1024 * 1024,
            entries: 16,
        };
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("note.md", options).unwrap();
        writer.write_all(b"hello").unwrap();
        let base = writer.finish().unwrap().into_inner();

        let footer = base.len() - END_SIZE;
        let cd_start = le32(&base, footer + 16) as usize;
        let cd_size = le32(&base, footer + 12) as usize;
        let name_len = usize::from(le16(&base, cd_start + 28));
        let extra_len = usize::from(le16(&base, cd_start + 30));
        let comment_len = usize::from(le16(&base, cd_start + 32));
        assert_eq!(comment_len, 0);

        let raw_comment = b"smuggled";
        let crc = ieee_crc32(raw_comment);

        // 1. Forged empty 0x6375 field clears `entry.comment()` in raw `ZipArchive`,
        //    so `open_zip` must reject the mismatch.
        let build_with_central_unicode_comment = |unicode_bytes: &[u8]| {
            let mut field = Vec::with_capacity(9 + unicode_bytes.len());
            field.extend_from_slice(&0x6375_u16.to_le_bytes());
            field.extend_from_slice(&((5 + unicode_bytes.len()) as u16).to_le_bytes());
            field.push(1);
            field.extend_from_slice(&crc.to_le_bytes());
            field.extend_from_slice(unicode_bytes);

            let mut out = base[..cd_start].to_vec();
            let mut cdfh = base[cd_start..cd_start + CENTRAL_SIZE + name_len + extra_len].to_vec();
            let new_extra_len = (extra_len + field.len()) as u16;
            cdfh[30..32].copy_from_slice(&new_extra_len.to_le_bytes());
            cdfh[32..34].copy_from_slice(&(raw_comment.len() as u16).to_le_bytes());
            cdfh.extend_from_slice(&field);
            cdfh.extend_from_slice(raw_comment);
            out.extend_from_slice(&cdfh);

            let mut eocd = base[footer..].to_vec();
            let new_cd_size = (cd_size + field.len() + raw_comment.len()) as u32;
            eocd[12..16].copy_from_slice(&new_cd_size.to_le_bytes());
            out.extend_from_slice(&eocd);
            out
        };

        let masked = build_with_central_unicode_comment(b"");
        let mut raw = ZipArchive::with_config(
            Config {
                archive_offset: ArchiveOffset::Known(0),
            },
            Cursor::new(&masked),
        )
        .unwrap();
        assert_eq!(raw.by_index(0).unwrap().comment(), "");
        assert_eq!(
            open_zip(Cursor::new(masked), limits()).err(),
            Some(invalid_zip())
        );

        // 2. Exact-matching 0x6375 field preserves the raw comment and is accepted.
        let matching = build_with_central_unicode_comment(raw_comment);
        let (mut ok_archive, _) = open_zip(Cursor::new(matching), limits()).unwrap();
        assert_eq!(ok_archive.by_index(0).unwrap().comment(), "smuggled");

        // 3. 0x6375 in a local header is always rejected.
        let local_name_len = usize::from(le16(&base, 26));
        let local_extra_len = usize::from(le16(&base, 28));
        let mut local_field = Vec::new();
        local_field.extend_from_slice(&0x6375_u16.to_le_bytes());
        local_field.extend_from_slice(&5_u16.to_le_bytes());
        local_field.push(1);
        local_field.extend_from_slice(&ieee_crc32(b"").to_le_bytes());

        let mut local_bad = base[..LOCAL_SIZE + local_name_len + local_extra_len].to_vec();
        local_bad[28..30]
            .copy_from_slice(&((local_extra_len + local_field.len()) as u16).to_le_bytes());
        local_bad.extend_from_slice(&local_field);
        local_bad.extend_from_slice(&base[LOCAL_SIZE + local_name_len + local_extra_len..]);
        let shifted_cd_start = (cd_start + local_field.len()) as u32;
        let new_footer = local_bad.len() - END_SIZE;
        local_bad[new_footer + 16..new_footer + 20]
            .copy_from_slice(&shifted_cd_start.to_le_bytes());
        assert_eq!(
            open_zip(Cursor::new(local_bad), limits()).err(),
            Some(invalid_zip())
        );
    }

    #[test]
    fn rejects_excessive_extra_field_records_before_zip_allocation() {
        let mut base = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut base));
            zip.start_file("note.md", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"# ok\n").unwrap();
            zip.finish().unwrap();
        }
        let footer = base.len() - END_SIZE;
        let cd_size = le32(&base, footer + 12) as usize;
        let cd_start = le32(&base, footer + 16) as usize;
        let name_len = usize::from(le16(&base, cd_start + 28));
        let orig_extra_len = usize::from(le16(&base, cd_start + 30));
        let orig_extra_count = validate_extra_fields(
            [0u32],
            &base[cd_start + CENTRAL_SIZE + name_len
                ..cd_start + CENTRAL_SIZE + name_len + orig_extra_len],
            b"note.md",
            Some(b""),
        )
        .unwrap()
        .1;

        let build_with_custom_extras = |extra_records: usize| {
            let mut custom = Vec::with_capacity(extra_records * 4);
            for _ in 0..extra_records {
                custom.extend_from_slice(&0x9999_u16.to_le_bytes());
                custom.extend_from_slice(&0_u16.to_le_bytes());
            }
            let mut out = base[..cd_start].to_vec();
            let mut cdfh =
                base[cd_start..cd_start + CENTRAL_SIZE + name_len + orig_extra_len].to_vec();
            let new_extra_len = (orig_extra_len + custom.len()) as u16;
            cdfh[30..32].copy_from_slice(&new_extra_len.to_le_bytes());
            cdfh.extend_from_slice(&custom);
            out.extend_from_slice(&cdfh);
            let mut eocd = base[footer..].to_vec();
            let new_cd_size = (cd_size + custom.len()) as u32;
            eocd[12..16].copy_from_slice(&new_cd_size.to_le_bytes());
            out.extend_from_slice(&eocd);
            out
        };

        let limits = || ZipLimits {
            bytes: 1024 * 1024,
            metadata_bytes: 1024 * 1024,
            entries: 16,
        };

        let at_cap = build_with_custom_extras(MAX_EXTRA_FIELDS_PER_HEADER - orig_extra_count);
        assert!(open_zip(Cursor::new(at_cap), limits()).is_ok());

        let over_cap = build_with_custom_extras(MAX_EXTRA_FIELDS_PER_HEADER - orig_extra_count + 1);
        assert_eq!(
            open_zip(Cursor::new(over_cap), limits()).err(),
            Some(limit_exceeded())
        );
    }

    #[test]
    fn rejects_local_metadata_budget_before_reading_local_header() {
        let mut bytes = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut bytes));
            zip.start_file("a.md", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"hello").unwrap();
            zip.start_file("b.md", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"world").unwrap();
            zip.finish().unwrap();
        }
        let footer = bytes.len() - END_SIZE;
        let cd_start = le32(&bytes, footer + 16) as u64;
        let directory = read_directory(
            &mut Cursor::new(&bytes),
            &ZipLimits {
                bytes: 1024 * 1024,
                metadata_bytes: 1024 * 1024,
                entries: 16,
            },
        )
        .unwrap();
        // Local metadata for the first entry is >= 34 bytes; cap at 16 so
        // read_layout rejects before reading any local header byte.
        struct RejectLocalRead {
            inner: Cursor<Vec<u8>>,
            cd_start: u64,
            read_below_cd: bool,
        }
        impl Read for RejectLocalRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.inner.position() < self.cd_start {
                    self.read_below_cd = true;
                }
                self.inner.read(buf)
            }
        }
        impl Seek for RejectLocalRead {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }
        let mut source = RejectLocalRead {
            inner: Cursor::new(bytes),
            cd_start,
            read_below_cd: false,
        };
        let err = read_layout(&mut source, &directory, 16)
            .err()
            .expect("over-budget local metadata must be rejected");
        assert_eq!(err, limit_exceeded());
        assert!(
            !source.read_below_cd,
            "local header bytes must not be read once local metadata budget is exceeded"
        );
    }

    #[test]
    fn local_entry_rejects_extra_len_past_metadata_stop_before_reading_extra() {
        let mut bytes = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut bytes));
            zip.start_file(
                "a.md",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(&[b'x'; 6000]).unwrap();
            zip.finish().unwrap();
        }
        // Corrupt local extra_len to 5000 so offset + stored > stop while offset <= stop.
        bytes[28..30].copy_from_slice(&5000u16.to_le_bytes());

        struct MaxReadGuard {
            inner: Cursor<Vec<u8>>,
            max_single_read: usize,
        }
        impl Read for MaxReadGuard {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.max_single_read = self.max_single_read.max(buf.len());
                self.inner.read(buf)
            }
        }
        impl Seek for MaxReadGuard {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        let directory = read_directory(
            &mut Cursor::new(&bytes),
            &ZipLimits {
                bytes: 1024 * 1024,
                metadata_bytes: 1024 * 1024,
                entries: 16,
            },
        )
        .unwrap();
        let mut source = MaxReadGuard {
            inner: Cursor::new(bytes),
            max_single_read: 0,
        };
        let err = read_layout(&mut source, &directory, 1024 * 1024)
            .err()
            .expect("oversized local extra_len must be rejected");
        assert_eq!(err, invalid_zip());
        assert!(
            source.max_single_read <= CENTRAL_SIZE,
            "local_entry must reject oversized extra_len before reading/allocating extra (max_read={})",
            source.max_single_read
        );
    }

    #[test]
    fn rejects_nested_eocd_in_comment_and_non_sentinel_zip64_before_zip_open() {
        // 1. Vector A: forged ZIP64 Locator + EOCD hidden inside archive comment
        //    with 1 trailing byte so `zip` crate's trailing-tolerant EOCD finder
        //    would pick it before the real footer if `read_directory` allowed it.
        let mut forged_comment = Vec::new();
        // Fake ZIP64 Locator (20 bytes) pointing at a bogus offset inside the payload.
        forged_comment.extend_from_slice(&LOCATOR.to_le_bytes());
        forged_comment.extend_from_slice(&0u32.to_le_bytes());
        forged_comment.extend_from_slice(&34u64.to_le_bytes());
        forged_comment.extend_from_slice(&1u32.to_le_bytes());
        // Fake Zip32 EOCD (22 bytes) with ZIP64 sentinels and comment_len = 0.
        forged_comment.extend_from_slice(&END.to_le_bytes());
        forged_comment.extend_from_slice(&0u16.to_le_bytes());
        forged_comment.extend_from_slice(&0u16.to_le_bytes());
        forged_comment.extend_from_slice(&u16::MAX.to_le_bytes());
        forged_comment.extend_from_slice(&u16::MAX.to_le_bytes());
        forged_comment.extend_from_slice(&u32::MAX.to_le_bytes());
        forged_comment.extend_from_slice(&u32::MAX.to_le_bytes());
        forged_comment.extend_from_slice(&0u16.to_le_bytes());
        // Trailing byte so our exact-EOF matcher skips the fake EOCD.
        forged_comment.push(b'X');

        let mut bytes = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut bytes));
            zip.start_file(
                "a.md",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            // Fake ZIP64 EOCD inside payload claiming a huge 1 GiB extensible data sector.
            let mut payload = vec![0u8; 64];
            payload[0..4].copy_from_slice(&END64.to_le_bytes());
            payload[4..12].copy_from_slice(&(1024_u64 * 1024 * 1024).to_le_bytes());
            zip.write_all(&payload).unwrap();
            zip.set_raw_comment(forged_comment.into_boxed_slice())
                .unwrap();
            zip.finish().unwrap();
        }
        let limits = || ZipLimits {
            bytes: 1024 * 1024,
            metadata_bytes: 1024 * 1024,
            entries: 16,
        };
        assert_eq!(
            read_directory(&mut Cursor::new(&bytes), &limits()).err(),
            Some(invalid_zip()),
            "nested EOCD inside archive comment must be rejected directly by read_directory"
        );
        let err = open_zip(Cursor::new(bytes), limits())
            .err()
            .expect("nested EOCD inside archive comment must be rejected before zip::ZipArchive");
        assert_eq!(err, invalid_zip());

        // 2. Vector B: ZIP64 EOCD + Locator with non-sentinel EOCD32 fields
        //    (count32 < u16::MAX, size32 < u32::MAX, start32 < u32::MAX) must be
        //    rejected so `zip`'s `may_be_zip64()` cannot disagree and backtrack.
        let mut classic = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut classic));
            zip.start_file(
                "a.md",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(b"hello").unwrap();
            zip.finish().unwrap();
        }
        let eocd_at = classic.len() - END_SIZE;
        let cd_size = u64::from(le32(&classic, eocd_at + 12));
        let cd_start = u64::from(le32(&classic, eocd_at + 16));
        let eocd32 = classic[eocd_at..].to_vec();
        let mut non_sentinel_zip64 = classic[..eocd_at].to_vec();
        let zip64_eocd_at = non_sentinel_zip64.len() as u64;
        // 56-byte ZIP64 EOCD matching the 1-entry archive.
        non_sentinel_zip64.extend_from_slice(&END64.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&44u64.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&45u16.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&45u16.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&0u32.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&0u32.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&1u64.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&1u64.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&cd_size.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&cd_start.to_le_bytes());
        // 20-byte ZIP64 Locator pointing to zip64_eocd_at.
        non_sentinel_zip64.extend_from_slice(&LOCATOR.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&0u32.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&zip64_eocd_at.to_le_bytes());
        non_sentinel_zip64.extend_from_slice(&1u32.to_le_bytes());
        // Original non-sentinel EOCD32.
        non_sentinel_zip64.extend_from_slice(&eocd32);

        assert_eq!(
            read_directory(&mut Cursor::new(&non_sentinel_zip64), &limits()).err(),
            Some(invalid_zip()),
            "non-sentinel ZIP64 footer must be rejected directly by read_directory"
        );
        let err = open_zip(Cursor::new(non_sentinel_zip64), limits())
            .err()
            .expect("ZIP64 footer without any EOCD32 sentinel must be rejected");
        assert_eq!(err, invalid_zip());

        // 3. Data-descriptor entry (`flags & 8 != 0`) with invalid trailer length
        //    must be rejected before allocating/reading local name and extra.
        let mut dd_bytes = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut dd_bytes));
            zip.start_file(
                "a.md",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(&[b'y'; 2000]).unwrap();
            zip.finish().unwrap();
        }
        // Flip bit 3 (data descriptor flag) in both local header and central directory
        // without adding a 12/16/20/24-byte descriptor, so trailer == 0 (invalid).
        let cd_off = le32(&dd_bytes, dd_bytes.len() - END_SIZE + 16) as usize;
        dd_bytes[6] |= 0x08;
        dd_bytes[cd_off + 8] |= 0x08;
        let dir = read_directory(&mut Cursor::new(&dd_bytes), &limits()).unwrap();
        // Wrap the reader to track the highest local-header byte read during read_layout
        // (ignoring central-directory reads at `cd_off..`).
        struct LocalEndTracker<'a> {
            inner: Cursor<&'a [u8]>,
            cd_start: u64,
            max_local_end: u64,
        }
        impl Read for LocalEndTracker<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let start = self.inner.position();
                let n = self.inner.read(buf)?;
                if start < self.cd_start {
                    self.max_local_end = self.max_local_end.max(start + n as u64);
                }
                Ok(n)
            }
        }
        impl Seek for LocalEndTracker<'_> {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }
        let mut tracker = LocalEndTracker {
            inner: Cursor::new(&dd_bytes),
            cd_start: cd_off as u64,
            max_local_end: 0,
        };
        assert_eq!(
            read_layout(&mut tracker, &dir, 1024 * 1024).err(),
            Some(invalid_zip())
        );
        assert_eq!(
            tracker.max_local_end, LOCAL_SIZE as u64,
            "local_entry must reject invalid data-descriptor trailer before reading name/extra"
        );
    }
}
