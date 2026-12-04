//! Just enough WAV to render a recording through the chain.
//!
//! Scope is deliberate: **16-bit PCM only**, mono or stereo, and a sample rate
//! the chain accepts (48 kHz). Anything else is refused with the format named,
//! because silently resampling somebody's recording would make every number this
//! project prints a measurement of the resampler.
//!
//! Writing is always mono 16-bit at the requested rate, which is exactly what
//! Discord's encoder is fed, so a rendered file and a live frame are the same
//! shape.
//!
//! Handles both `RIFF` and `RF64` headers being absent; it does not attempt
//! WAVE_FORMAT_EXTENSIBLE's extra channel mask beyond reading past it, and it
//! does not follow `data` chunks that appear before `fmt ` (illegal in every
//! encoder that matters).

#[derive(Clone, Debug, PartialEq)]
pub struct Wav {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved as stored.
    pub samples: Vec<i16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WavError {
    NotRiff,
    NotWave,
    Truncated,
    MissingFmt,
    MissingData,
    /// Only 1 (PCM) is accepted; float and companded formats are refused rather
    /// than guessed at.
    UnsupportedFormat(u16),
    UnsupportedBits(u16),
    UnsupportedChannels(u16),
    /// The chain only runs at 48 kHz, and a render at any other rate would be a
    /// measurement of a resampler that does not exist here.
    UnsupportedRate(u32),
    OddDataSize,
}

impl std::fmt::Display for WavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WavError::NotRiff => write!(f, "not a RIFF file"),
            WavError::NotWave => write!(f, "RIFF file is not WAVE"),
            WavError::Truncated => write!(f, "file ends inside a chunk"),
            WavError::MissingFmt => write!(f, "no fmt chunk"),
            WavError::MissingData => write!(f, "no data chunk"),
            WavError::UnsupportedFormat(tag) => {
                write!(f, "format tag {tag} is not PCM (only 16-bit PCM is accepted)")
            }
            WavError::UnsupportedBits(bits) => {
                write!(f, "{bits}-bit samples are not accepted; only 16-bit")
            }
            WavError::UnsupportedChannels(ch) => {
                write!(f, "{ch} channels; only mono and stereo are accepted")
            }
            WavError::UnsupportedRate(rate) => write!(
                f,
                "sample rate {rate} Hz; nukevoice runs at 48000 only. \
                 Convert first (ffmpeg -i in.wav -ar 48000 -ac 1 out.wav)"
            ),
            WavError::OddDataSize => write!(f, "data chunk has an odd byte count"),
        }
    }
}

impl std::error::Error for WavError {}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

impl Wav {
    pub fn parse(bytes: &[u8]) -> Result<Self, WavError> {
        if bytes.len() < 12 {
            return Err(WavError::Truncated);
        }
        if &bytes[0..4] != b"RIFF" {
            return Err(WavError::NotRiff);
        }
        if &bytes[8..12] != b"WAVE" {
            return Err(WavError::NotWave);
        }

        let mut at = 12;
        let mut format: Option<(u16, u16, u16, u32)> = None;
        while at + 8 <= bytes.len() {
            let id = &bytes[at..at + 4];
            let size = u32_at(bytes, at + 4).ok_or(WavError::Truncated)? as usize;
            let body = at + 8;
            let end = body.checked_add(size).ok_or(WavError::Truncated)?;
            if end > bytes.len() {
                return Err(WavError::Truncated);
            }

            if id == b"fmt " {
                if size < 16 {
                    return Err(WavError::Truncated);
                }
                let tag = u16_at(bytes, body).ok_or(WavError::Truncated)?;
                let channels = u16_at(bytes, body + 2).ok_or(WavError::Truncated)?;
                let rate = u32_at(bytes, body + 4).ok_or(WavError::Truncated)?;
                let bits = u16_at(bytes, body + 14).ok_or(WavError::Truncated)?;
                format = Some((tag, channels, bits, rate));
            } else if id == b"data" {
                let Some((tag, channels, bits, rate)) = format else {
                    // `data` before `fmt ` is illegal; refuse rather than hunt.
                    return Err(WavError::MissingFmt);
                };
                if tag != 1 {
                    return Err(WavError::UnsupportedFormat(tag));
                }
                if bits != 16 {
                    return Err(WavError::UnsupportedBits(bits));
                }
                if channels != 1 && channels != 2 {
                    return Err(WavError::UnsupportedChannels(channels));
                }
                if rate != crate::SAMPLE_RATE {
                    return Err(WavError::UnsupportedRate(rate));
                }
                if size % 2 != 0 {
                    return Err(WavError::OddDataSize);
                }
                let samples = bytes[body..end]
                    .chunks_exact(2)
                    .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                return Ok(Self {
                    sample_rate: rate,
                    channels,
                    samples,
                });
            }

            // Chunks are word-aligned: an odd size is followed by one pad byte.
            at = end + (size & 1);
        }

        if format.is_some() {
            Err(WavError::MissingData)
        } else {
            Err(WavError::MissingFmt)
        }
    }

    /// Downmix to mono by averaging, which is what a stereo mic capture reduces
    /// to before it reaches the chain. Mono passes through untouched.
    pub fn to_mono(&self) -> Vec<i16> {
        if self.channels == 1 {
            return self.samples.clone();
        }
        self.samples
            .chunks_exact(2)
            .map(|pair| {
                let sum = pair[0] as i32 + pair[1] as i32;
                // Integer average, rounded toward zero; no widening of the peak.
                (sum / 2) as i16
            })
            .collect()
    }

    /// A canonical 44-byte-header mono 16-bit file, the same shape the encoder
    /// is handed.
    pub fn write_mono(samples: &[i16], sample_rate: u32) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(44 + samples.len() * 2);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(n: usize, amplitude: f32) -> Vec<i16> {
        (0..n)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * 440.0 * i as f32 / crate::SAMPLE_RATE as f32;
                (phase.sin() * amplitude) as i16
            })
            .collect()
    }

    #[test]
    fn a_written_file_reads_back_identical() {
        let samples = sine(4800, 12_000.0);
        let bytes = Wav::write_mono(&samples, 48_000);
        let back = Wav::parse(&bytes).unwrap();
        assert_eq!(back.sample_rate, 48_000);
        assert_eq!(back.channels, 1);
        assert_eq!(back.samples, samples);
    }

    #[test]
    fn a_written_file_has_the_canonical_header() {
        let bytes = Wav::write_mono(&[0i16; 10], 48_000);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 20);
        assert_eq!(bytes.len(), 44 + 20);
    }

    #[test]
    fn stereo_downmixes_by_average() {
        let wav = Wav {
            sample_rate: 48_000,
            channels: 2,
            samples: vec![10_000, 10_000, -4_000, -6_000, 1, 0],
        };
        assert_eq!(wav.to_mono(), vec![10_000, -5_000, 0]);
    }

    #[test]
    fn mono_is_returned_as_is() {
        let wav = Wav {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![-1, 0, 1],
        };
        assert_eq!(wav.to_mono(), wav.samples);
    }

    #[test]
    fn extra_chunks_before_and_after_data_are_skipped() {
        let mut bytes = Wav::write_mono(&[1i16, 2, 3], 48_000);
        // Insert a LIST chunk right after the fmt chunk.
        let insert_at = 36;
        let mut list = Vec::new();
        list.extend_from_slice(b"LIST");
        list.extend_from_slice(&4u32.to_le_bytes());
        list.extend_from_slice(b"INFO");
        bytes.splice(insert_at..insert_at, list.iter().copied());
        // The RIFF size field is now wrong, which the parser does not read.
        let back = Wav::parse(&bytes).unwrap();
        assert_eq!(back.samples, vec![1, 2, 3]);
    }

    #[test]
    fn odd_sized_chunks_are_padded() {
        // A 3-byte JUNK chunk is followed by a pad byte; the data chunk must
        // still be found.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"JUNK");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0x00]);
        bytes.extend_from_slice(&Wav::write_mono(&[7i16], 48_000)[12..]);
        let back = Wav::parse(&bytes).unwrap();
        assert_eq!(back.samples, vec![7]);
    }

    #[test]
    fn the_wrong_rate_is_refused_with_advice() {
        let mut bytes = Wav::write_mono(&[0i16; 100], 44_100);
        // Patch the rate in fmt and the byte rate, which the parser ignores.
        bytes[24..28].copy_from_slice(&44_100u32.to_le_bytes());
        let err = Wav::parse(&bytes).unwrap_err();
        assert!(matches!(err, WavError::UnsupportedRate(44_100)));
        assert!(err.to_string().contains("ffmpeg"), "{err}");
    }

    #[test]
    fn float_and_8_bit_are_refused() {
        let mut bytes = Wav::write_mono(&[0i16; 8], 48_000);
        bytes[20..22].copy_from_slice(&3u16.to_le_bytes()); // IEEE float
        assert!(matches!(
            Wav::parse(&bytes).unwrap_err(),
            WavError::UnsupportedFormat(3)
        ));

        let mut bytes = Wav::write_mono(&[0i16; 8], 48_000);
        bytes[34..36].copy_from_slice(&8u16.to_le_bytes());
        assert!(matches!(
            Wav::parse(&bytes).unwrap_err(),
            WavError::UnsupportedBits(8)
        ));
    }

    #[test]
    fn a_truncated_file_is_refused_not_half_read() {
        let bytes = Wav::write_mono(&sine(1000, 10_000.0), 48_000);
        let cut = &bytes[..bytes.len() - 10];
        assert!(matches!(
            Wav::parse(cut).unwrap_err(),
            WavError::Truncated
        ));
    }

    #[test]
    fn a_file_that_is_not_a_wav_is_refused() {
        assert!(matches!(
            Wav::parse(b"not a wav file at all").unwrap_err(),
            WavError::NotRiff
        ));
        let mut bytes = Wav::write_mono(&[0i16; 4], 48_000);
        bytes[8..12].copy_from_slice(b"AVI ");
        assert!(matches!(Wav::parse(&bytes).unwrap_err(), WavError::NotWave));
    }

    #[test]
    fn data_before_fmt_is_refused() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 0]);
        assert!(matches!(
            Wav::parse(&bytes).unwrap_err(),
            WavError::MissingFmt
        ));
    }
}
