//! Finds the FLAC stream inside a file and reads only its STREAMINFO and audio frames.

use std::fs::File;
use std::io::{self, BufReader, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

const STREAM_MARKER: &[u8; 4] = b"fLaC";
const STREAMINFO_BYTES: usize = 34;
const LAST_BLOCK: u8 = 0x80;
const STREAMINFO: u8 = 0;

const ID3V2_HEADER_BYTES: u64 = 10;
const ID3V2_HAS_FOOTER: u8 = 0x10;
const ID3V1_BYTES: u64 = 128;
const APEV2_FOOTER_BYTES: u64 = 32;
const APEV2_HAS_HEADER: u32 = 1 << 31;

/// `None` when the file holds no FLAC stream. Tags around the stream and every metadata block but
/// STREAMINFO are left out: a decoder that rejects one of them would reject intact audio.
pub(crate) fn open_flac_stream(path: &Path) -> io::Result<Option<impl Read + Send + Sync>> {
    let mut file = BufReader::new(File::open(path)?);
    let marker_at = skip_id3v2_tags(&mut file)?;
    if read_at::<4>(&mut file, marker_at)?.as_ref() != Some(STREAM_MARKER) {
        return Ok(None);
    }
    let stream_info = read_stream_info(&mut file)?;
    let frames_start = file.stream_position()?;
    let frames_end = end_before_trailing_tags(&mut file, frames_start)?;
    file.seek(SeekFrom::Start(frames_start))?;

    let mut header = STREAM_MARKER.to_vec();
    header.extend_from_slice(&[LAST_BLOCK | STREAMINFO, 0, 0, STREAMINFO_BYTES as u8]);
    header.extend_from_slice(&stream_info);
    Ok(Some(
        Cursor::new(header).chain(file.take(frames_end - frames_start)),
    ))
}

fn read_at<const N: usize>(file: &mut BufReader<File>, at: u64) -> io::Result<Option<[u8; N]>> {
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(at))?;
    match file.read_exact(&mut bytes) {
        Ok(()) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(err),
    }
}

fn skip_id3v2_tags(file: &mut BufReader<File>) -> io::Result<u64> {
    let mut at = 0;
    while let Some([b'I', b'D', b'3', _, _, flags, size @ ..]) = read_at::<10>(file, at)? {
        let body = size
            .iter()
            .fold(0, |total, byte| total << 7 | u64::from(byte & 0x7f));
        let footer = if flags & ID3V2_HAS_FOOTER == 0 {
            0
        } else {
            ID3V2_HEADER_BYTES
        };
        at += ID3V2_HEADER_BYTES + body + footer;
    }
    Ok(at)
}

/// Leaves `file` at the first audio frame.
fn read_stream_info(file: &mut BufReader<File>) -> io::Result<[u8; STREAMINFO_BYTES]> {
    let mut stream_info = None;
    loop {
        let mut header = [0; 4];
        file.read_exact(&mut header)?;
        let [kind, size @ ..] = header;
        let size = u32::from_be_bytes([0, size[0], size[1], size[2]]);
        if kind & !LAST_BLOCK == STREAMINFO && size as usize == STREAMINFO_BYTES {
            let mut block = [0; STREAMINFO_BYTES];
            file.read_exact(&mut block)?;
            stream_info = Some(block);
        } else {
            file.seek_relative(i64::from(size))?;
        }
        if kind & LAST_BLOCK != 0 {
            break;
        }
    }
    stream_info.ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            "the FLAC stream has no STREAMINFO block",
        )
    })
}

fn end_before_trailing_tags(file: &mut BufReader<File>, frames_start: u64) -> io::Result<u64> {
    let mut end = file.get_ref().metadata()?.len().max(frames_start);
    while let Some(tag_start) = trailing_tag_start(file, end)?.filter(|at| *at >= frames_start) {
        end = tag_start;
    }
    Ok(end)
}

fn trailing_tag_start(file: &mut BufReader<File>, end: u64) -> io::Result<Option<u64>> {
    if let Some(at) = end.checked_sub(ID3V1_BYTES) {
        if read_at::<3>(file, at)?.as_ref() == Some(b"TAG") {
            return Ok(Some(at));
        }
    }
    let Some(footer_at) = end.checked_sub(APEV2_FOOTER_BYTES) else {
        return Ok(None);
    };
    let Some(footer) = read_at::<24>(file, footer_at)? else {
        return Ok(None);
    };
    if !footer.starts_with(b"APETAGEX") {
        return Ok(None);
    }
    let field = |at: usize| {
        u32::from_le_bytes([footer[at], footer[at + 1], footer[at + 2], footer[at + 3]])
    };
    let items_and_footer = u64::from(field(12)).max(APEV2_FOOTER_BYTES);
    let header = if field(20) & APEV2_HAS_HEADER == 0 {
        0
    } else {
        APEV2_FOOTER_BYTES
    };
    Ok(end.checked_sub(items_and_footer + header))
}
