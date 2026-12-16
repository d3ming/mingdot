//! PCM16LE linear resampler shared by the bridge and the voice backends.

pub fn resample_pcm16_linear(pcm: &[u8], src_rate: u32, dst_rate: u32) -> Vec<u8> {
    if src_rate == dst_rate || pcm.len() < 2 {
        return pcm.to_vec();
    }
    let in_samples: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c))
        .collect();
    if in_samples.is_empty() {
        return Vec::new();
    }
    let out_len = ((in_samples.len() as u64 * dst_rate as u64) / src_rate as u64).max(1) as usize;
    let ratio = src_rate as f64 / dst_rate as f64;
    let mut out = Vec::with_capacity(out_len * 2);
    let last = in_samples.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos.floor() as usize).min(last);
        let next = (idx + 1).min(last);
        let frac = pos - idx as f64;
        let s0 = in_samples[idx] as f64;
        let s1 = in_samples[next] as f64;
        let val = (s0 + (s1 - s0) * frac)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_16k_and_24k_proportionally() {
        let pcm16 = vec![0u8; 640 * 2]; // 40ms @ 16kHz
        let pcm24 = resample_pcm16_linear(&pcm16, 16_000, 24_000);
        assert_eq!(pcm24.len(), 960 * 2); // 40ms @ 24kHz
        let back16 = resample_pcm16_linear(&pcm24, 24_000, 16_000);
        assert_eq!(back16.len(), 640 * 2);
    }
}
