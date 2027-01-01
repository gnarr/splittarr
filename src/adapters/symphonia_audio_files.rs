//! Reads FLAC and PCM WAV sources with symphonia and writes each planned track in its planned format.

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{anyhow, bail, Result};
use flac_codec::encode::{FlacSampleWriter, Options};
use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoderOptions};
use symphonia::core::formats::probe::{Hint, Probe, ProbeOptions};
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;

use crate::adapters::filesystem_cue_input_inspector::is_same_file;
use crate::adapters::flac_stream::open_flac_stream;
use crate::application::ports::{AudioFiles, ExistingTracks, SourceCut, TrackExtraction};
use crate::domain::{AudioEncoding, AudioFormat, PlannedTrack};

const CONTAINER_MARKER_SEARCH_BYTES: u32 = 16;
const WAVE_FORMAT_PCM: u16 = 1;
static PROBE: LazyLock<Probe> = LazyLock::new(|| {
    let mut probe = Probe::new_with_options(&ProbeOptions {
        max_probe_depth: CONTAINER_MARKER_SEARCH_BYTES,
        ..Default::default()
    });
    symphonia::default::register_enabled_formats(&mut probe);
    probe
});

#[derive(Debug, Clone, Default)]
pub struct SymphoniaAudioFiles;

impl SymphoniaAudioFiles {
    pub fn new() -> Self {
        Self
    }
}

impl AudioFiles for SymphoniaAudioFiles {
    async fn audio_format(&self, path: &Path) -> Result<AudioFormat> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || Ok(open_audio(&path)?.format))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))?
    }

    async fn extract_tracks(
        &self,
        cuts: &[SourceCut],
        output_dir: &Path,
        existing_tracks: ExistingTracks,
    ) -> TrackExtraction {
        let cuts = cuts.to_vec();
        let output_dir = output_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            extract_tracks_sync(&cuts, &output_dir, existing_tracks)
        })
        .await
        .unwrap_or_else(|err| TrackExtraction {
            written: Vec::new(),
            error: Some(format!("blocking task failed to join: {err}")),
        })
    }
}

fn open_source(path: &Path) -> Result<(AudioEncoding, Box<dyn MediaSource>)> {
    let unreadable = |err: io::Error| anyhow!("unreadable audio file {}: {err}", path.display());
    if let Some(stream) = open_flac_stream(path).map_err(unreadable)? {
        return Ok((AudioEncoding::Flac, Box::new(ReadOnlySource::new(stream))));
    }
    let mut file = File::open(path).map_err(unreadable)?;
    if !is_pcm_wav(&mut file) {
        bail!(
            "unsupported audio format of {}: FLAC and PCM WAV are supported",
            path.display()
        );
    }
    file.rewind().map_err(unreadable)?;
    Ok((AudioEncoding::PcmWav, Box::new(file)))
}

fn is_pcm_wav(file: &mut File) -> bool {
    let mut file = BufReader::new(file);
    let mut header = [0_u8; 12];
    if file.read_exact(&mut header).is_err() || &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return false;
    }
    let mut chunk = [0_u8; 8];
    while file.read_exact(&mut chunk).is_ok() {
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if &chunk[..4] == b"fmt " {
            let mut tag = [0_u8; 2];
            return file.read_exact(&mut tag).is_ok() && u16::from_le_bytes(tag) == WAVE_FORMAT_PCM;
        }
        let padded = i64::from(size) + i64::from(size % 2);
        if file.seek(SeekFrom::Current(padded)).is_err() {
            break;
        }
    }
    false
}

struct OpenedAudio {
    reader: Box<dyn FormatReader>,
    track_id: u32,
    codec: AudioCodecParameters,
    format: AudioFormat,
}

fn open_audio(path: &Path) -> Result<OpenedAudio> {
    let (encoding, source) = open_source(path)?;
    let stream = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(extension);
    }
    let reader = PROBE
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| anyhow!("unreadable audio file {}: {err}", path.display()))?;

    let track = reader
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("audio file {} has no audio track", path.display()))?;
    let codec = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| {
            anyhow!(
                "audio file {} does not describe its audio track",
                path.display()
            )
        })?
        .clone();
    let missing = |what: &str| anyhow!("audio file {} does not state its {what}", path.display());
    let format = AudioFormat {
        encoding,
        sample_rate: codec.sample_rate.ok_or_else(|| missing("sample rate"))?,
        channels: codec
            .channels
            .as_ref()
            .map(|channels| channels.count())
            .and_then(|count| u32::try_from(count).ok())
            .ok_or_else(|| missing("channels"))?,
        bits_per_sample: codec
            .bits_per_sample
            .ok_or_else(|| missing("sample size"))?,
        total_samples: track.num_frames.ok_or_else(|| missing("length"))?,
    };
    let track_id = track.id;

    Ok(OpenedAudio {
        reader,
        track_id,
        codec,
        format,
    })
}

// Let the destination filesystem apply its own case and Unicode equivalence rules.
fn check_track_names<'a>(output_dir: &Path, names: impl Iterator<Item = &'a str>) -> Result<()> {
    let probe = tempfile::tempdir_in(output_dir)?;
    for name in names {
        match File::create_new(probe.path().join(name)) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                bail!("multiple tracks resolve to the same file on this filesystem: {name}");
            }
            Err(err) => bail!("cannot create track {name}: {err}"),
        }
    }
    probe.close()?;
    Ok(())
}

// Tracks take their names only once all are cut, so a split interrupted while cutting leaves none of them.
fn extract_tracks_sync(
    cuts: &[SourceCut],
    output_dir: &Path,
    existing_tracks: ExistingTracks,
) -> TrackExtraction {
    let mut written = Vec::new();
    let names = cuts
        .iter()
        .flat_map(|cut| &cut.tracks)
        .map(|track| track.file_name.as_str());
    if let Err(err) = check_track_names(output_dir, names) {
        return TrackExtraction {
            written,
            error: Some(err.to_string()),
        };
    }
    for cut in cuts {
        if let Err(err) = extract_into(cut, output_dir, &mut written) {
            return TrackExtraction {
                written,
                error: Some(format!("failed to cut {}: {err:#}", cut.source.display())),
            };
        }
    }
    let planned = cuts.iter().flat_map(|cut| &cut.tracks);
    for (path, track) in written.iter_mut().zip(planned) {
        let named = output_dir.join(&track.file_name);
        if let Err(err) = publish_track(path, &named, existing_tracks) {
            let error = format!("failed to name track {}: {err}", named.display());
            return TrackExtraction {
                written,
                error: Some(error),
            };
        }
        if existing_tracks == ExistingTracks::Keep {
            if let Err(err) = remove_partial_link(path, &named) {
                let error = format!("failed to remove partial {}: {err}", path.display());
                written.push(named);
                return TrackExtraction {
                    written,
                    error: Some(error),
                };
            }
        }
        *path = named;
    }
    TrackExtraction {
        written,
        error: None,
    }
}

fn publish_track(partial: &Path, target: &Path, existing_tracks: ExistingTracks) -> io::Result<()> {
    match existing_tracks {
        ExistingTracks::Overwrite => fs::rename(partial, target),
        ExistingTracks::Keep => {
            let mut path = tempfile::TempPath::try_from_path(partial)?;
            // Failed publications are still tracked for cleanup by the download store.
            path.disable_cleanup(true);
            path.persist_noclobber(target).map_err(|err| err.error)
        }
    }
}

// The Unix hard-link fallback of persist_noclobber can leave both names in place.
fn remove_partial_link(partial: &Path, target: &Path) -> io::Result<()> {
    if is_same_file(partial, target) && !partial.is_symlink() {
        fs::remove_file(partial)?;
    }
    Ok(())
}

// The length of a track's name must not decide whether its partial file can be created.
fn create_partial(output_dir: &Path, mut position: usize) -> Result<(PathBuf, File)> {
    loop {
        let path = output_dir.join(format!(".splittarr-{position}.partial"));
        match File::create_new(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => position += 1,
            Err(err) => bail!("failed to create track {}: {err}", path.display()),
        }
    }
}

fn extract_into(cut: &SourceCut, output_dir: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    let OpenedAudio {
        mut reader,
        track_id,
        codec,
        format,
    } = open_audio(&cut.source)?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec, &AudioDecoderOptions::default())
        .map_err(|err| anyhow!("unsupported audio codec: {err}"))?;

    let channels = format.channels as usize;
    let mut pending = cut.tracks.iter();
    let mut next = pending.next();
    let mut current: Option<(TrackWriter, &PlannedTrack)> = None;
    let mut position = 0_u64;
    let mut samples = Vec::new();

    while current.is_some() || next.is_some() {
        let Some(packet) = reader
            .next_packet()
            .map_err(|err| anyhow!("failed to read audio at sample {position}: {err}"))?
        else {
            break;
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = decoder
            .decode(&packet)
            .map_err(|err| anyhow!("failed to decode audio at sample {position}: {err}"))?;
        interleave_at_native_depth(&decoded, format.bits_per_sample, &mut samples);

        let frames = samples.len() / channels;
        let chunk_end = position + frames as u64;
        let mut offset = 0_usize;
        while offset < frames {
            if current.is_none() {
                let Some(track) = next else { break };
                if track.samples.start >= chunk_end {
                    break;
                }
                let skipped = track.samples.start.saturating_sub(position + offset as u64);
                offset += usize::try_from(skipped)
                    .expect("a track starting inside the decoded chunk is within usize of it");
                let (target, file) = create_partial(output_dir, written.len() + 1)?;
                written.push(target);
                current = Some((
                    start_track(file, cut.track_encoding, &format, track)?,
                    track,
                ));
                next = pending.next();
            }
            let Some((writer, track)) = current.as_mut() else {
                break;
            };
            let at = position + offset as u64;
            let remaining_in_track = track.samples.end.saturating_sub(at);
            let take = usize::try_from(remaining_in_track)
                .unwrap_or(usize::MAX)
                .min(frames - offset);
            writer
                .write(&samples[offset * channels..(offset + take) * channels])
                .map_err(|err| anyhow!("failed to write track {}: {err}", track.file_name))?;
            offset += take;
            if at + take as u64 >= track.samples.end {
                if let Some((writer, track)) = current.take() {
                    writer.finalize().map_err(|err| {
                        anyhow!("failed to finish track {}: {err}", track.file_name)
                    })?;
                }
            }
        }
        position = chunk_end;
    }

    if let Some((_, track)) = current {
        bail!(
            "audio ended at sample {position}, before the end of {} at sample {}",
            track.file_name,
            track.samples.end
        );
    }
    if let Some(track) = next {
        bail!(
            "audio ended at sample {position}, before the start of {} at sample {}",
            track.file_name,
            track.samples.start
        );
    }
    Ok(())
}

fn interleave_at_native_depth(
    decoded: &GenericAudioBufferRef<'_>,
    bits_per_sample: u32,
    samples: &mut Vec<i32>,
) {
    decoded.copy_to_vec_interleaved::<i32>(samples);
    let shift = i32::BITS - bits_per_sample;
    for sample in samples.iter_mut() {
        *sample >>= shift;
    }
}

type TrackWriter = FlacSampleWriter<File>;

fn start_track(
    file: File,
    track_encoding: AudioEncoding,
    format: &AudioFormat,
    track: &PlannedTrack,
) -> Result<TrackWriter> {
    let channels = u8::try_from(format.channels).map_err(|_| {
        anyhow!(
            "audio with {} channels cannot be written as {track_encoding:?}",
            format.channels
        )
    })?;
    let interleaved_samples = (track.samples.end - track.samples.start) * u64::from(channels);
    let writer = match track_encoding {
        AudioEncoding::Flac => FlacSampleWriter::new(
            file,
            Options::best(),
            format.sample_rate,
            format.bits_per_sample,
            channels,
            Some(interleaved_samples),
        ),
        AudioEncoding::PcmWav => bail!(
            "track {} cannot be written: writing PCM WAV tracks is not supported",
            track.file_name
        ),
    };
    writer.map_err(|err| {
        anyhow!(
            "failed to start track {} at {} Hz, {} bit, {channels} channel(s): {err}",
            track.file_name,
            format.sample_rate,
            format.bits_per_sample
        )
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{
        check_track_names, open_source, publish_track, remove_partial_link, ExistingTracks,
    };
    use crate::domain::AudioEncoding;

    #[cfg(unix)]
    #[test]
    fn cleanup_removes_a_surviving_link_but_leaves_a_reused_partial_name_alone() {
        let dir = tempdir().expect("temporary directory");
        let target = dir.path().join("01.flac");
        let partial = dir.path().join(".splittarr-1.partial");
        fs::write(&target, b"track").expect("write track");
        fs::hard_link(&target, &partial).expect("link partial");
        remove_partial_link(&partial, &target).expect("unlink partial");
        assert!(!partial.exists());
        assert_eq!(fs::read(&target).expect("read track"), b"track");

        fs::write(&partial, b"other").expect("reuse name");
        remove_partial_link(&partial, &target).expect("ignore replacement");
        assert_eq!(fs::read(&partial).expect("read replacement"), b"other");
    }

    #[test]
    fn keep_never_replaces_a_track_created_after_preflight() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("01.flac");
        let partial = dir.path().join(".splittarr-1.partial");
        assert!(!target.exists());
        fs::write(&partial, b"ours").unwrap();
        fs::write(&target, b"theirs").unwrap();

        let error = publish_track(&partial, &target, ExistingTracks::Keep).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
        assert_eq!(fs::read(&partial).unwrap(), b"ours");
    }

    #[test]
    fn track_names_must_be_distinct_on_the_destination_filesystem() {
        let dir = tempdir().unwrap();
        let output = dir.path();
        fs::write(output.join("Intro.flac"), b"original").unwrap();
        let aliases = output.join("INTRO.flac").exists();
        let result = check_track_names(output, ["Intro.flac", "INTRO.flac"].into_iter());
        assert_eq!(result.is_err(), aliases);
        let duplicate = check_track_names(output, ["Intro.flac", "Intro.flac"].into_iter());
        assert!(duplicate.unwrap_err().to_string().contains("same file"));
        assert_eq!(fs::read(output.join("Intro.flac")).unwrap(), b"original");
        assert_eq!(fs::read_dir(output).unwrap().count(), 1);
    }

    fn flac_with_blank_stream_info() -> Vec<u8> {
        let mut bytes = b"fLaC\x80\x00\x00\x22".to_vec();
        bytes.extend_from_slice(&[0; 34]);
        bytes
    }

    fn wav_with_format_tag(tag: u16) -> Vec<u8> {
        let mut bytes = b"RIFF\x00\x00\x00\x00WAVE".to_vec();
        bytes.extend_from_slice(b"LIST\x03\x00\x00\x00abc\x00");
        bytes.extend_from_slice(b"fmt \x10\x00\x00\x00");
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&[0; 14]);
        bytes
    }

    #[test]
    fn reads_flac_and_pcm_wav_and_refuses_every_other_source() {
        let dir = tempdir().expect("a temporary directory can be created");
        let cases: [(&str, Vec<u8>, Option<AudioEncoding>); 6] = [
            (
                "a.flac",
                flac_with_blank_stream_info(),
                Some(AudioEncoding::Flac),
            ),
            ("b.wav", wav_with_format_tag(1), Some(AudioEncoding::PcmWav)),
            ("c.wav", wav_with_format_tag(0xfffe), None),
            ("d.wav", wav_with_format_tag(3), None),
            ("e.aiff", b"FORM\x00\x00\x00\x00AIFFCOMM".to_vec(), None),
            (
                "f.ape",
                b"MAC \x96\x0f\x00\x00\x00\x00\x00\x00".to_vec(),
                None,
            ),
        ];

        for (name, bytes, expected) in cases {
            let path = dir.path().join(name);
            fs::write(&path, bytes).expect("a file can be written");
            let encoding = open_source(&path).map(|(encoding, _)| encoding);
            match expected {
                Some(expected) => assert_eq!(encoding.expect(name), expected, "{name}"),
                None => assert!(
                    encoding
                        .expect_err(name)
                        .to_string()
                        .contains("FLAC and PCM WAV are supported"),
                    "{name}"
                ),
            }
        }
    }
}
