//! Generated PCM held in memory and written as FLAC, WAV or AIFF, so every cut track can be compared with its source.

use std::fs;
use std::fs::File;
use std::io;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

use flac_codec::encode::{FlacSampleWriter, Options};

pub(crate) const CD_FRAMES_PER_SECOND: u64 = 75;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioFormat {
    pub(crate) bits_per_sample: u32,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u32,
}

impl AudioFormat {
    pub(crate) const CD: Self = Self {
        bits_per_sample: 16,
        sample_rate: 44_100,
        channels: 2,
    };

    pub(crate) fn samples_per_cd_frame(&self) -> u64 {
        let rate = u64::from(self.sample_rate);
        assert!(
            rate.is_multiple_of(CD_FRAMES_PER_SECOND),
            "test audio must hold a whole number of samples per CD frame, got {rate} Hz"
        );
        rate / CD_FRAMES_PER_SECOND
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WavHeader {
    Pcm,
    Extensible,
}

/// Interleaved samples, one `i32` per channel per frame.
#[derive(Debug, Clone)]
pub(crate) struct Audio {
    pub(crate) format: AudioFormat,
    pub(crate) samples: Vec<i32>,
}

impl Audio {
    /// Noise over the whole sample range, seeded so a shifted or swapped track cannot match its source.
    pub(crate) fn noise(format: AudioFormat, cd_frames: u64, seed: u64) -> Self {
        let frames = cd_frames * format.samples_per_cd_frame();
        let count = usize::try_from(frames * u64::from(format.channels))
            .expect("test audio fits in memory");
        let shift = 64 - format.bits_per_sample;
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let samples = (0..count)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                i32::try_from((state as i64) >> shift)
                    .expect("the shift leaves bits_per_sample bits")
            })
            .collect();
        Self { format, samples }
    }

    pub(crate) fn frames(&self) -> u64 {
        self.samples.len() as u64 / u64::from(self.format.channels)
    }

    pub(crate) fn slice(&self, frames: Range<u64>) -> &[i32] {
        let channels = self.format.channels as usize;
        &self.samples[frames.start as usize * channels..frames.end as usize * channels]
    }

    pub(crate) fn cd_frame_to_sample(&self, cd_frame: u64) -> u64 {
        cd_frame * self.format.samples_per_cd_frame()
    }

    pub(crate) fn write_flac(&self, path: &Path) {
        let format = self.format;
        let mut writer = FlacSampleWriter::create(
            path,
            Options::default(),
            format.sample_rate,
            format.bits_per_sample,
            u8::try_from(format.channels).expect("FLAC holds at most 8 channels"),
            Some(self.samples.len() as u64),
        )
        .unwrap_or_else(|err| panic!("cannot create {}: {err}", path.display()));
        writer
            .write(&self.samples)
            .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
        writer
            .finalize()
            .unwrap_or_else(|err| panic!("cannot finish {}: {err}", path.display()));
    }

    pub(crate) fn write_wav(&self, path: &Path, header: WavHeader) {
        let format = self.format;
        let bytes_per_sample = format.bits_per_sample.div_ceil(8) as usize;
        let mut data = Vec::with_capacity(self.samples.len() * bytes_per_sample);
        for sample in &self.samples {
            data.extend_from_slice(&sample.to_le_bytes()[..bytes_per_sample]);
        }
        write_riff_wave(path, wav_fmt(format, header), &data);
    }

    pub(crate) fn write_float_wav(&self, path: &Path) {
        let format = self.format;
        let scale = f64::from(1_u32 << (format.bits_per_sample - 1));
        let mut data = Vec::with_capacity(self.samples.len() * 4);
        for sample in &self.samples {
            data.extend_from_slice(&((f64::from(*sample) / scale) as f32).to_le_bytes());
        }
        let float = AudioFormat {
            bits_per_sample: 32,
            ..format
        };
        let mut fmt = wav_fmt(float, WavHeader::Pcm);
        fmt[..2].copy_from_slice(&3_u16.to_le_bytes());
        write_riff_wave(path, fmt, &data);
    }

    pub(crate) fn write_aiff(&self, path: &Path) {
        let format = self.format;
        let bytes_per_sample = format.bits_per_sample.div_ceil(8) as usize;
        let mut data = Vec::with_capacity(self.samples.len() * bytes_per_sample);
        for sample in &self.samples {
            data.extend_from_slice(&sample.to_be_bytes()[4 - bytes_per_sample..]);
        }
        let exponent = 16_383 + (31 - format.sample_rate.leading_zeros()) as u16;
        let mantissa = u64::from(format.sample_rate) << (32 + format.sample_rate.leading_zeros());
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"FORM");
        bytes.extend_from_slice(&((4 + 8 + 18 + 8 + 8 + data.len()) as u32).to_be_bytes());
        bytes.extend_from_slice(b"AIFFCOMM");
        bytes.extend_from_slice(&18_u32.to_be_bytes());
        bytes.extend_from_slice(&(format.channels as u16).to_be_bytes());
        bytes.extend_from_slice(&(self.frames() as u32).to_be_bytes());
        bytes.extend_from_slice(&(format.bits_per_sample as u16).to_be_bytes());
        bytes.extend_from_slice(&exponent.to_be_bytes());
        bytes.extend_from_slice(&mantissa.to_be_bytes());
        bytes.extend_from_slice(b"SSND");
        bytes.extend_from_slice(&((8 + data.len()) as u32).to_be_bytes());
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&data);
        write_file(path, &bytes);
    }
}

fn wav_fmt(format: AudioFormat, header: WavHeader) -> Vec<u8> {
    let block_align = format.bits_per_sample.div_ceil(8) * format.channels;
    let tag: u16 = match header {
        WavHeader::Pcm => 1,
        WavHeader::Extensible => 0xfffe,
    };
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&tag.to_le_bytes());
    fmt.extend_from_slice(&(format.channels as u16).to_le_bytes());
    fmt.extend_from_slice(&format.sample_rate.to_le_bytes());
    fmt.extend_from_slice(&(format.sample_rate * block_align).to_le_bytes());
    fmt.extend_from_slice(&(block_align as u16).to_le_bytes());
    fmt.extend_from_slice(&(format.bits_per_sample as u16).to_le_bytes());
    if header == WavHeader::Extensible {
        fmt.extend_from_slice(&22_u16.to_le_bytes());
        fmt.extend_from_slice(&(format.bits_per_sample as u16).to_le_bytes());
        fmt.extend_from_slice(&3_u32.to_le_bytes());
        fmt.extend_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38,
            0x9b, 0x71,
        ]);
    }
    fmt
}

fn write_riff_wave(path: &Path, fmt: Vec<u8>, data: &[u8]) {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((4 + 8 + fmt.len() + 8 + data.len()) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&fmt);
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
    write_file(path, &bytes);
}

/// The format and the sample bytes of a WAV or AIFF file; AIFF's format leaves out its frame count.
#[derive(Debug, Clone)]
pub(crate) struct Uncompressed {
    pub(crate) format: Vec<u8>,
    pub(crate) data: Vec<u8>,
}

pub(crate) fn uncompressed(path: &Path) -> io::Result<Uncompressed> {
    let bytes = fs::read(path)?;
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {reason}", path.display()),
        )
    };
    let big_endian = match (bytes.get(..4), bytes.get(8..12)) {
        (Some(b"RIFF"), Some(b"WAVE")) => false,
        (Some(b"FORM"), Some(b"AIFF")) => true,
        _ => return Err(invalid("neither RIFF WAVE nor FORM AIFF")),
    };
    let mut format = None;
    let mut data = None;
    let mut rest = &bytes[12..];
    while let (Some(id), Some(size)) = (rest.get(..4), rest.get(4..8)) {
        let size: [u8; 4] = size.try_into().expect("the range holds four bytes");
        let size = if big_endian {
            u32::from_be_bytes(size)
        } else {
            u32::from_le_bytes(size)
        } as usize;
        let body = rest
            .get(8..8 + size)
            .ok_or_else(|| invalid("a chunk runs past the end"))?;
        match id {
            b"fmt " => format = Some(body.to_vec()),
            b"COMM" => {
                let comm = body.get(..18).ok_or_else(|| invalid("short COMM"))?;
                format = Some([&comm[..2], &comm[6..]].concat());
            }
            b"data" => data = Some(body.to_vec()),
            b"SSND" => {
                let offset: [u8; 4] = body
                    .get(..4)
                    .and_then(|offset| offset.try_into().ok())
                    .ok_or_else(|| invalid("short SSND"))?;
                let samples = body
                    .get(8 + u32::from_be_bytes(offset) as usize..)
                    .ok_or_else(|| invalid("SSND offset past its end"))?;
                data = Some(samples.to_vec());
            }
            _ => {}
        }
        rest = rest.get(8 + size + size % 2..).unwrap_or_default();
    }
    match (format, data) {
        (Some(format), Some(data)) => Ok(Uncompressed { format, data }),
        _ => Err(invalid("no format or no sample data")),
    }
}

/// An ID3v2.4 tag, long enough that its size spans more than one 7-bit byte.
pub(crate) fn id3v2_tag() -> Vec<u8> {
    let body = [0_u8; 300];
    let mut tag = b"ID3\x04\x00\x00".to_vec();
    tag.extend_from_slice(&[0, 0, (body.len() >> 7) as u8, (body.len() & 0x7f) as u8]);
    tag.extend_from_slice(&body);
    tag
}

pub(crate) fn id3v2_tag_with_footer() -> Vec<u8> {
    const HAS_FOOTER: u8 = 0x10;
    let mut tag = id3v2_tag();
    tag[5] = HAS_FOOTER;
    let mut footer = tag[..10].to_vec();
    footer[..3].copy_from_slice(b"3DI");
    tag.extend_from_slice(&footer);
    tag
}

pub(crate) fn id3v1_tag() -> Vec<u8> {
    let mut tag = b"TAGTitle".to_vec();
    tag.resize(128, 0);
    tag
}

const APEV2_ITEM: &[u8] = b"\x05\0\0\0\0\0\0\0Title\0Album";

fn apev2_marker(flags: u32) -> Vec<u8> {
    let mut bytes = b"APETAGEX".to_vec();
    bytes.extend_from_slice(&2_000_u32.to_le_bytes());
    bytes.extend_from_slice(&((APEV2_ITEM.len() + 32) as u32).to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&flags.to_le_bytes());
    bytes.extend_from_slice(&[0; 8]);
    bytes
}

/// An APEv2 tag with a header, one item and a footer.
pub(crate) fn apev2_tag() -> Vec<u8> {
    const HAS_HEADER: u32 = 1 << 31;
    const IS_HEADER: u32 = 1 << 29;
    let header = apev2_marker(HAS_HEADER | IS_HEADER);
    [header.as_slice(), APEV2_ITEM, &apev2_marker(HAS_HEADER)].concat()
}

pub(crate) fn apev2_tag_without_header() -> Vec<u8> {
    [APEV2_ITEM, &apev2_marker(0)].concat()
}

/// `flac` with its STREAMINFO block relabelled as padding.
pub(crate) fn without_stream_info(mut flac: Vec<u8>) -> Vec<u8> {
    const PADDING: u8 = 1;
    flac[4] |= PADDING;
    flac
}

/// `flac` with the CUESHEET block `flac --cuesheet` writes for an image that is not CD-aligned.
pub(crate) fn with_non_cd_cuesheet(flac: &[u8]) -> Vec<u8> {
    const STREAMINFO_END: usize = 4 + 4 + 34;
    const LAST_BLOCK: u8 = 0x80;
    const CUESHEET: u8 = 5;
    let cue_track = |offset: u64, number: u8, indices: u8| {
        let mut track = offset.to_be_bytes().to_vec();
        track.push(number);
        track.extend_from_slice(&[0; 12 + 14]);
        track.push(indices);
        track.extend(std::iter::repeat_n(0, usize::from(indices) * 12));
        track
    };
    let mut block = vec![0; 128];
    block.extend_from_slice(&88_200_u64.to_be_bytes());
    block.extend_from_slice(&[0; 1 + 258]);
    block.push(2);
    block.extend(cue_track(0, 1, 1));
    block.extend(cue_track(264_700, 255, 0));

    let mut bytes = flac[..STREAMINFO_END].to_vec();
    let last = bytes[4] & LAST_BLOCK;
    bytes[4] &= !LAST_BLOCK;
    bytes.push(CUESHEET | last);
    bytes.extend_from_slice(&(block.len() as u32).to_be_bytes()[1..]);
    bytes.extend_from_slice(&block);
    bytes.extend_from_slice(&flac[STREAMINFO_END..]);
    bytes
}

pub(crate) fn write_file(path: &Path, bytes: &[u8]) {
    File::create(path)
        .and_then(|mut file| file.write_all(bytes))
        .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
}
