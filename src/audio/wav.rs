use thiserror::Error;

use crate::dictation::Recording;

const SAMPLE_RATE: u32 = Recording::SAMPLE_RATE;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const BYTES_PER_SAMPLE: u32 = 2;
const HEADER_LEN: u32 = 44;

#[derive(Debug, Error)]
#[error("{samples} samples do not fit in a WAV file")]
pub(crate) struct TooLong {
    samples: usize,
}

/// Encodes 16 kHz mono samples as a 16-bit PCM WAV file.
pub(crate) fn encode(samples: &[i16]) -> Result<Vec<u8>, TooLong> {
    let data_len = data_len(samples.len()).ok_or(TooLong {
        samples: samples.len(),
    })?;

    let mut wav = Vec::with_capacity(samples.len() * 2 + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(data_len + HEADER_LEN - 8).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * BYTES_PER_SAMPLE).to_le_bytes());
    wav.extend_from_slice(&(CHANNELS * BITS_PER_SAMPLE / 8).to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(wav)
}

/// The audio of a WAV file of 16-bit PCM, its samples interleaved.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Pcm<'a> {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    /// Whole frames only.
    data: &'a [u8],
}

#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum NotPcm {
    #[error("it is no WAV file: {0}")]
    NotWav(&'static str),
    #[error(
        "its audio is {bits_per_sample}-bit in format {format} with {channels} channels at {sample_rate} Hz"
    )]
    Unsupported {
        format: u16,
        bits_per_sample: u16,
        channels: u16,
        sample_rate: u32,
    },
}

const FORMAT_PCM: u16 = 1;
const FORMAT_EXTENSIBLE: u16 = 0xfffe;

impl Pcm<'_> {
    pub(crate) fn frames(&self) -> usize {
        self.data.len() / (usize::from(self.channels) * 2)
    }

    pub(crate) fn samples(&self) -> impl Iterator<Item = i16> {
        self.data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
    }
}

/// Reads a WAV file of 16-bit PCM in one or two channels at any sample rate.
pub(crate) fn pcm(wav: &[u8]) -> Result<Pcm<'_>, NotPcm> {
    let mut chunks = wav
        .strip_prefix(b"RIFF")
        .and_then(|rest| rest.get(4..))
        .and_then(|rest| rest.strip_prefix(b"WAVE"))
        .ok_or(NotPcm::NotWav("no RIFF WAVE header"))?;
    let mut format = None;
    while let Some((header, rest)) = chunks.split_at_checked(8) {
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        // A writer that streams may leave the size of its last chunk too large.
        let (chunk, after) = rest.split_at(size.min(rest.len()));
        match &header[..4] {
            b"fmt " => format = Some(chunk),
            b"data" => {
                return pcm_of(
                    format.ok_or(NotPcm::NotWav("no fmt chunk before its data chunk"))?,
                    chunk,
                );
            }
            _ => {}
        }
        chunks = after.get(size % 2..).unwrap_or_default();
    }
    Err(NotPcm::NotWav("no data chunk"))
}

fn pcm_of<'a>(format: &[u8], data: &'a [u8]) -> Result<Pcm<'a>, NotPcm> {
    let u16_at = |at: usize| {
        format
            .get(at..at + 2)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u16::from_le_bytes)
    };
    let u32_at = |at: usize| {
        format
            .get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
    };
    let (Some(tag), Some(channels), Some(sample_rate), Some(bits_per_sample)) =
        (u16_at(0), u16_at(2), u32_at(4), u16_at(14))
    else {
        return Err(NotPcm::NotWav("a fmt chunk shorter than 16 bytes"));
    };
    let format = match tag {
        FORMAT_EXTENSIBLE => u16_at(24).unwrap_or(tag),
        tag => tag,
    };
    if format != FORMAT_PCM
        || bits_per_sample != 16
        || !(1..=2).contains(&channels)
        || sample_rate == 0
    {
        return Err(NotPcm::Unsupported {
            format,
            bits_per_sample,
            channels,
            sample_rate,
        });
    }
    let frame = usize::from(channels) * 2;
    Ok(Pcm {
        sample_rate,
        channels,
        data: &data[..data.len() - data.len() % frame],
    })
}

#[cfg(feature = "desktop")]
pub(crate) fn decode(wav: &[u8]) -> Option<Vec<i16>> {
    let (header, data) = wav.split_at_checked(HEADER_LEN as usize)?;
    let empty = encode(&[]).ok()?;
    let data_len = u32::try_from(data.len()).ok()?;
    let lengths_match = header[4..8] == (data_len + HEADER_LEN - 8).to_le_bytes()
        && header[40..44] == data_len.to_le_bytes();
    let same_format = header[..4] == empty[..4] && header[8..40] == empty[8..40];
    let (samples, rest) = data.as_chunks::<2>();
    (lengths_match && same_format && rest.is_empty()).then(|| {
        samples
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
            .collect()
    })
}

fn data_len(samples: usize) -> Option<u32> {
    u32::try_from(samples)
        .ok()
        .and_then(|count| count.checked_mul(BYTES_PER_SAMPLE))
        .filter(|len| len.checked_add(HEADER_LEN).is_some())
}

#[cfg(test)]
mod tests {
    use super::{NotPcm, data_len, encode, pcm};
    use crate::test_support::{Decoded, decode};

    fn fmt(format: u16, channels: u16, sample_rate: u32, bits_per_sample: u16) -> Vec<u8> {
        let block = channels * bits_per_sample / 8;
        [
            &format.to_le_bytes()[..],
            &channels.to_le_bytes(),
            &sample_rate.to_le_bytes(),
            &(sample_rate * u32::from(block)).to_le_bytes(),
            &block.to_le_bytes(),
            &bits_per_sample.to_le_bytes(),
        ]
        .concat()
    }

    fn chunk(id: [u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len()).unwrap();
        let pad = if body.len() % 2 == 1 { &[0][..] } else { &[] };
        [&id[..], &size.to_le_bytes(), body, pad].concat()
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = [b"WAVE".to_vec(), chunks.concat()].concat();
        let size = u32::try_from(body.len()).unwrap();
        [&b"RIFF"[..], &size.to_le_bytes(), &body].concat()
    }

    fn bytes(samples: &[i16]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    #[test]
    fn reads_16_bit_pcm_at_any_rate_in_one_or_two_channels() {
        let mono = encode(&[1, -1, i16::MAX]).unwrap();
        let stereo = riff(&[
            chunk(*b"fmt ", &fmt(1, 2, 44_100, 16)),
            chunk(*b"data", &bytes(&[1, -1, 2, -2])),
        ]);

        let mono = pcm(&mono).unwrap();
        let stereo = pcm(&stereo).unwrap();

        assert_eq!(
            (mono.sample_rate, mono.channels, mono.frames()),
            (16_000, 1, 3)
        );
        assert_eq!(mono.samples().collect::<Vec<_>>(), [1, -1, i16::MAX]);
        assert_eq!(
            (stereo.sample_rate, stereo.channels, stereo.frames()),
            (44_100, 2, 2)
        );
        assert_eq!(stereo.samples().collect::<Vec<_>>(), [1, -1, 2, -2]);
    }

    #[test]
    fn skips_the_chunks_before_the_data_and_the_pad_byte_after_an_odd_one() {
        let wav = riff(&[
            chunk(*b"LIST", b"odd"),
            chunk(*b"fmt ", &fmt(1, 1, 8_000, 16)),
            chunk(*b"fact", &[0; 4]),
            chunk(*b"data", &bytes(&[7, 8])),
        ]);

        assert_eq!(pcm(&wav).unwrap().samples().collect::<Vec<_>>(), [7, 8]);
    }

    #[test]
    fn reads_a_data_chunk_whose_size_runs_past_the_file_to_its_last_whole_frame() {
        let mut wav = riff(&[
            chunk(*b"fmt ", &fmt(1, 2, 48_000, 16)),
            chunk(*b"data", &bytes(&[1, 2, 3])),
        ]);
        let size_at = wav.len() - 10;
        wav[size_at..size_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());

        let read = pcm(&wav).unwrap();

        assert_eq!(read.frames(), 1);
        assert_eq!(read.samples().collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn reads_pcm_in_the_extensible_format() {
        let mut extensible = fmt(0xfffe, 1, 16_000, 16);
        extensible.extend_from_slice(&[22, 0, 16, 0, 4, 0, 0, 0, 1, 0]);
        extensible.extend_from_slice(&[0; 14]);
        let wav = riff(&[chunk(*b"fmt ", &extensible), chunk(*b"data", &bytes(&[5]))]);

        assert_eq!(pcm(&wav).unwrap().samples().collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn refuses_audio_that_is_not_16_bit_pcm_in_one_or_two_channels() {
        let mut extensible_float = fmt(0xfffe, 1, 16_000, 32);
        extensible_float.extend_from_slice(&[22, 0, 32, 0, 4, 0, 0, 0, 3, 0]);
        extensible_float.extend_from_slice(&[0; 14]);
        for (format, wanted) in [
            (fmt(3, 1, 16_000, 32), (3, 32, 1, 16_000)),
            (fmt(1, 1, 16_000, 24), (1, 24, 1, 16_000)),
            (fmt(1, 3, 16_000, 16), (1, 16, 3, 16_000)),
            (fmt(1, 1, 0, 16), (1, 16, 1, 0)),
            (extensible_float, (3, 32, 1, 16_000)),
        ] {
            let wav = riff(&[chunk(*b"fmt ", &format), chunk(*b"data", &[0; 12])]);
            let (format, bits_per_sample, channels, sample_rate) = wanted;

            assert_eq!(
                pcm(&wav),
                Err(NotPcm::Unsupported {
                    format,
                    bits_per_sample,
                    channels,
                    sample_rate
                })
            );
        }
    }

    #[test]
    fn refuses_a_file_that_is_no_wav() {
        let data = chunk(*b"data", &[0; 4]);
        for (file, reason) in [
            (
                b"\0\0\0\x20ftypM4A \0\0\0\0".to_vec(),
                "no RIFF WAVE header",
            ),
            (Vec::new(), "no RIFF WAVE header"),
            (
                riff(std::slice::from_ref(&data)),
                "no fmt chunk before its data chunk",
            ),
            (
                riff(&[chunk(*b"fmt ", &fmt(1, 1, 16_000, 16))]),
                "no data chunk",
            ),
            (
                riff(&[chunk(*b"fmt ", &[1, 0, 1, 0]), data]),
                "a fmt chunk shorter than 16 bytes",
            ),
        ] {
            assert_eq!(pcm(&file), Err(NotPcm::NotWav(reason)), "{reason}");
        }
    }

    #[test]
    fn encodes_16_khz_mono_16_bit_pcm() {
        let samples = [0, 1, -1, i16::MAX, i16::MIN, 1234];

        let decoded = decode(&encode(&samples).unwrap());

        assert_eq!(
            decoded,
            Decoded {
                format: 1,
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                samples: samples.to_vec(),
            }
        );
    }

    #[test]
    fn encodes_an_empty_recording_as_a_header_only() {
        let wav = encode(&[]).unwrap();

        assert_eq!(wav.len(), 44);
        assert_eq!(decode(&wav).samples, Vec::<i16>::new());
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn decodes_what_it_encoded() {
        let samples = [0, 1, -1, i16::MAX, i16::MIN, 1234];

        assert_eq!(
            super::decode(&encode(&samples).unwrap()),
            Some(samples.to_vec())
        );
        assert_eq!(super::decode(&encode(&[]).unwrap()), Some(Vec::new()));
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn decodes_no_other_file() {
        let wav = encode(&[1, 2, 3]).unwrap();
        let mut stereo = wav.clone();
        stereo[22] = 2;
        let mut odd = wav.clone();
        odd.push(0);

        for other in [&b"RIFF"[..], &wav[..wav.len() - 1], &stereo, &odd, &[0; 50]] {
            assert_eq!(super::decode(other), None);
        }
    }

    #[test]
    fn refuses_more_samples_than_a_wav_file_can_hold() {
        let most = (u32::MAX - 44) / 2;

        assert_eq!(data_len(most as usize), Some(most * 2));
        assert_eq!(data_len(most as usize + 1), None);
    }
}
