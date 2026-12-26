//! The encoding and shape of an audio file, and the CD frame unit CUE times are given in.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEncoding {
    Flac,
    PcmWav,
}

impl AudioEncoding {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::PcmWav => "wav",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub encoding: AudioEncoding,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub total_samples: u64,
}

/// A CUE time in `MM:SS:FF` frames: a unit of the CUE format, whatever the audio's sample rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CdFrames(pub u64);

impl CdFrames {
    pub const PER_SECOND: u64 = 75;

    /// Rounds to the nearest frame, so a time that lost a fraction of a nanosecond keeps its frame.
    pub fn from_duration(duration: Duration) -> Self {
        let frames =
            (duration.as_nanos() * u128::from(Self::PER_SECOND) + 500_000_000) / 1_000_000_000;
        Self(u64::try_from(frames).unwrap_or(u64::MAX))
    }

    pub fn to_samples(self, sample_rate: u32) -> u64 {
        let per_second = u128::from(Self::PER_SECOND);
        let doubled = u128::from(self.0) * u128::from(sample_rate) * 2;
        let nearest = (doubled + per_second) / (per_second * 2);
        u64::try_from(nearest).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{AudioEncoding, CdFrames};

    #[test]
    fn each_encoding_names_its_file_extension() {
        assert_eq!(AudioEncoding::Flac.extension(), "flac");
        assert_eq!(AudioEncoding::PcmWav.extension(), "wav");
    }

    #[test]
    fn a_duration_rounds_to_the_nearest_frame() {
        assert_eq!(CdFrames::from_duration(Duration::ZERO), CdFrames(0));
        assert_eq!(
            CdFrames::from_duration(Duration::from_millis(6)),
            CdFrames(0)
        );
        assert_eq!(
            CdFrames::from_duration(Duration::from_millis(7)),
            CdFrames(1)
        );
        assert_eq!(
            CdFrames::from_duration(Duration::new(2, 13_333_332)),
            CdFrames(151)
        );
        assert_eq!(
            CdFrames::from_duration(Duration::from_secs(60)),
            CdFrames(4_500)
        );
    }

    #[test]
    fn converts_exactly_for_the_cd_and_dat_rate_families() {
        let index = CdFrames(3 * 75 + 37);

        assert_eq!(index.to_samples(44_100), 154_056);
        assert_eq!(index.to_samples(88_200), 308_112);
        assert_eq!(index.to_samples(48_000), 167_680);
        assert_eq!(index.to_samples(96_000), 335_360);
        assert_eq!(index.to_samples(192_000), 670_720);
    }

    #[test]
    fn frame_zero_is_sample_zero() {
        assert_eq!(CdFrames(0).to_samples(192_000), 0);
    }

    #[test]
    fn rounds_to_the_nearest_sample_when_the_rate_is_not_a_multiple_of_75() {
        assert_eq!(CdFrames(1).to_samples(8_000), 107);
        assert_eq!(CdFrames(1).to_samples(11_025), 147);
        assert_eq!(CdFrames(1).to_samples(100), 1);
        assert_eq!(CdFrames(1).to_samples(37), 0);
        assert_eq!(CdFrames(1).to_samples(38), 1);
    }

    #[test]
    fn saturates_instead_of_wrapping_on_an_absurd_index() {
        let index = CdFrames::from_duration(Duration::from_secs(4_099_276_460_824_344 * 60 + 49));
        assert_eq!(index, CdFrames(u64::MAX));
        assert_eq!(index.to_samples(44_100), u64::MAX);
        assert_eq!(CdFrames::from_duration(Duration::MAX), index);
    }
}
