//! WAV 解析与重采样。
//!
//! 前端采集的是 24kHz PCM，`sherpa-onnx` 的中文模型期望 16kHz，
//! 所以在送进引擎前重采样。用线性插值 —— 对这个频段足够，
//! 不值得引入 DSP 依赖。
//!
//! ⚠️ 只支持 **PCM 单声道 16-bit**（前端 `pcmRecorder.ts` 的产出正是这个）。
//!   立体声或多声道明确报错，不做静默降级。

use crate::error::LocalAsrError;

/// 目标采样率。
const TARGET_SAMPLE_RATE: u32 = 16_000;

/// 解析 WAV 头，返回 `(sample_rate, channels, bits, data_offset, data_len)`。
fn parse_header(bytes: &[u8]) -> Result<(u32, u16, u16, usize, usize), LocalAsrError> {
    if bytes.len() < 12 {
        return Err(LocalAsrError::InvalidRequest("not a WAV (too short)".into()));
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(LocalAsrError::InvalidRequest("not a WAV (bad magic)".into()));
    }

    let mut fmt: Option<(u32, u16, u16)> = None;
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let body = offset + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            let channels = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().unwrap());
            let sample_rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().unwrap());
            let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().unwrap());
            fmt = Some((sample_rate, channels, bits));
        }
        if id == b"data" {
            let data_offset = body;
            let data_len = size.min(bytes.len().saturating_sub(data_offset));
            let (sample_rate, channels, bits) =
                fmt.ok_or_else(|| LocalAsrError::InvalidRequest("WAV has no fmt chunk".into()))?;
            return Ok((sample_rate, channels, bits, data_offset, data_len));
        }
        offset = body + size + (size % 2); // chunk 按偶数字节对齐
    }
    Err(LocalAsrError::InvalidRequest("WAV has no data chunk".into()))
}

/// 把 PCM WAV 重采样到 16kHz 单声道，输出规范的 44 字节头 + 数据。
///
/// 已是 16kHz 时数据原样保留（只重建头）。
pub fn resample_to_16k(input: &[u8]) -> Result<Vec<u8>, LocalAsrError> {
    let (sample_rate, channels, bits, data_offset, data_len) = parse_header(input)?;
    if bits != 16 {
        return Err(LocalAsrError::InvalidRequest(format!(
            "only 16-bit PCM supported, got {bits}"
        )));
    }
    if channels != 1 {
        return Err(LocalAsrError::InvalidRequest(format!(
            "only mono supported, got {channels} channels"
        )));
    }
    let data = &input[data_offset..data_offset + data_len];
    if data.is_empty() {
        return Err(LocalAsrError::InvalidRequest("WAV has no audio data".into()));
    }

    let pcm: Vec<i16> = data.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();

    let out_pcm = if sample_rate == TARGET_SAMPLE_RATE {
        pcm
    } else {
        let ratio = sample_rate as f64 / TARGET_SAMPLE_RATE as f64;
        let out_len = (pcm.len() as f64 / ratio) as usize;
        (0..out_len)
            .map(|i| {
                let pos = i as f64 * ratio;
                let idx = pos as usize;
                let frac = pos - idx as f64;
                let a = pcm[idx.min(pcm.len() - 1)] as f64;
                let b = pcm[(idx + 1).min(pcm.len() - 1)] as f64;
                (a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16
            })
            .collect()
    };

    Ok(wav_from_pcm(&out_pcm))
}

/// 用 44 字节头 + 16kHz 单声道 PCM 拼出一个 WAV。
pub fn wav_from_pcm(pcm: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + pcm.len() * 2) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(TARGET_SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&((pcm.len() * 2) as u32).to_le_bytes());
    for sample in pcm {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// 从 WAV 头读出时长（毫秒）。
pub fn wav_duration_ms(input: &[u8]) -> Result<i64, LocalAsrError> {
    let (sample_rate, channels, bits, _data_offset, data_len) = parse_header(input)?;
    let bytes_per_sample = (bits as usize * channels as usize) / 8;
    if bytes_per_sample == 0 || sample_rate == 0 {
        return Err(LocalAsrError::InvalidRequest("bad WAV header".into()));
    }
    let frames = data_len / bytes_per_sample;
    Ok((frames as i64 * 1000 + sample_rate as i64 - 1) / sample_rate as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个指定采样率的 440Hz 正弦波 WAV。
    fn sine(sample_rate: u32, duration_ms: u32) -> Vec<u8> {
        let n = (sample_rate as f64 * duration_ms as f64 / 1000.0) as usize;
        let pcm: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f64 / sample_rate as f64;
                let v = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * i16::MAX as f64 * 0.5;
                v as i16
            })
            .collect();
        wav_from_pcm_at(&pcm, sample_rate)
    }

    /// 用任意采样率拼 WAV（测试用）。
    fn wav_from_pcm_at(pcm: &[i16], sample_rate: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(44 + pcm.len() * 2);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + pcm.len() * 2) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&((pcm.len() * 2) as u32).to_le_bytes());
        for s in pcm {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn a_24k_mono_wav_is_downsampled_to_16k() {
        let input = sine(24_000, 1000);
        let out = resample_to_16k(&input).expect("resample must succeed");
        let data_len = out.len() - 44;
        // 16kHz × 1s × 2 bytes = 32000 字节数据。
        assert!((data_len as i64 - 32_000).abs() <= 200, "got {data_len}");
        assert_eq!(&out[24..28], &16_000u32.to_le_bytes());
    }

    #[test]
    fn a_16k_wav_keeps_its_length() {
        let input = sine(16_000, 1000);
        let out = resample_to_16k(&input).unwrap();
        assert_eq!(out.len() - 44, 32_000);
    }

    #[test]
    fn an_empty_or_short_input_is_rejected() {
        assert!(resample_to_16k(&[]).is_err());
        assert!(resample_to_16k(b"RIFF").is_err());
    }

    #[test]
    fn a_non_wav_input_is_rejected() {
        assert!(resample_to_16k(b"not a wav file at all, really").is_err());
    }

    #[test]
    fn duration_is_read_from_the_header() {
        let wav = sine(16_000, 1000);
        let ms = wav_duration_ms(&wav).unwrap();
        assert!((ms - 1000).abs() < 50, "got {ms}");
    }
}
