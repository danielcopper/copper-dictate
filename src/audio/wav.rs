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
    use super::{data_len, encode};
    use crate::test_support::{Decoded, decode};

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
