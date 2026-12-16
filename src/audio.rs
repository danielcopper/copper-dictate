#[cfg(feature = "desktop")]
pub(crate) mod kept;
#[cfg(feature = "desktop")]
pub(crate) mod microphone;
pub(crate) mod resample;
pub(crate) mod speech;
pub(crate) mod wav;

/// The RMS loudness of the samples; `None` without samples.
#[cfg(any(test, feature = "desktop"))]
pub(crate) fn dbfs(samples: &[i16]) -> Option<f64> {
    let count = u32::try_from(samples.len())
        .ok()
        .filter(|count| *count > 0)?;
    let full_scale = f64::from(i16::MAX) + 1.0;
    let power = samples
        .iter()
        .map(|sample| (f64::from(*sample) / full_scale).powi(2))
        .sum::<f64>()
        / f64::from(count);
    Some(10.0 * power.log10())
}
