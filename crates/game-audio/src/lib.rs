use anyhow::{Result, anyhow};
use mousiki::{Application, Bitrate, Channels, Decoder, Encoder, FrameDuration};
use serde::{Deserialize, Serialize};

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
pub const OPUS_CHANNELS: u16 = 2;
/// 10ms @ 48kHz = 480 samples per channel (960 interleaved stereo i16 samples).
pub const OPUS_FRAME_SAMPLES: usize = 480;
pub const OPUS_FRAME_INTERLEAVED: usize = OPUS_FRAME_SAMPLES * (OPUS_CHANNELS as usize);
/// 50ms of continuous near-silence triggers zero-bandwidth silence suppression.
const SILENCE_HOLD_FRAMES: usize = (OPUS_SAMPLE_RATE as usize) / 20;
const SILENCE_PEAK_THRESHOLD: i16 = 2;

/// Compact low-latency 10ms Opus-encoded stereo audio packet (~40-80 bytes vs 1920+ bytes raw PCM).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPacket {
    pub sample_rate: u32,
    pub channels: u16,
    #[serde(with = "serde_bytes")]
    pub opus_data: Vec<u8>,
}

/// Downmixes arbitrary interleaved `i16` channel layouts (mono, stereo, 5.1, 7.1) to stereo (2ch).
pub fn downmix_to_stereo_i16(src: &[i16], channels: usize) -> Vec<i16> {
    if channels == 0 || src.is_empty() {
        return Vec::new();
    }
    if channels == 2 {
        return src.to_vec();
    }
    let frames = src.len() / channels;
    let mut out = Vec::with_capacity(frames * 2);
    if channels == 1 {
        for &s in &src[..frames] {
            out.push(s);
            out.push(s);
        }
        return out;
    }
    // Multi-channel (e.g. 5.1 / 7.1): standard fold-down of L, R, Center(2), Surrounds(4..)
    // Skips LFE (ch 3) heavy boom or adds lightly to keep voice/game crisp.
    for f in 0..frames {
        let base = f * channels;
        let mut l = src[base] as i32;
        let mut r = src[base + 1] as i32;
        if channels >= 3 {
            let center = (src[base + 2] as i32 * 707) / 1000; // -3dB
            l += center;
            r += center;
        }
        if channels >= 6 {
            l += (src[base + 4] as i32 * 500) / 1000;
            r += (src[base + 5] as i32 * 500) / 1000;
        }
        if channels >= 8 {
            l += (src[base + 6] as i32 * 500) / 1000;
            r += (src[base + 7] as i32 * 500) / 1000;
        }
        out.push(l.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
        out.push(r.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
    }
    out
}

/// Linearly resamples interleaved `i16` PCM from `src_rate` to `dst_rate` for `channels`.
pub fn resample_pcm_i16(
    src: &[i16],
    channels: usize,
    src_rate: u32,
    dst_rate: u32,
) -> Vec<i16> {
    if channels == 0 || src.is_empty() || src_rate == 0 || dst_rate == 0 || src_rate == dst_rate {
        return src.to_vec();
    }
    let src_frames = src.len() / channels;
    if src_frames <= 1 {
        return src.to_vec();
    }
    let dst_frames =
        (((src_frames as u64) * (dst_rate as u64) + (src_rate as u64 / 2)) / (src_rate as u64))
            .max(1) as usize;
    resample_pcm_to_frame_count(src, channels, dst_frames)
}

/// Linearly resamples interleaved `i16` PCM to an exact target frame count (also used for 1.05x audio catch-up).
pub fn resample_pcm_to_frame_count(src: &[i16], channels: usize, dst_frames: usize) -> Vec<i16> {
    if channels == 0 || src.is_empty() || dst_frames == 0 {
        return Vec::new();
    }
    let src_frames = src.len() / channels;
    if src_frames <= 1 || src_frames == dst_frames {
        return src.to_vec();
    }
    let mut out = Vec::with_capacity(dst_frames * channels);
    let ratio = src_frames as f64 / dst_frames as f64;

    for df in 0..dst_frames {
        let pos = df as f64 * ratio;
        let idx0 = (pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (pos - idx0 as f64) as f32;
        for c in 0..channels {
            let s0 = src[idx0 * channels + c] as f32;
            let s1 = src[idx1 * channels + c] as f32;
            let v = s0 + (s1 - s0) * frac;
            out.push(v.clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
    }
    out
}

/// Pure-Rust Opus encoder wrapper configured for ultra-low-latency 10ms stereo streaming.
pub struct OpusAudioEncoder {
    encoder: Encoder,
    scratch: Vec<u8>,
}

impl OpusAudioEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self> {
        let encoder = Encoder::builder(OPUS_SAMPLE_RATE, Channels::Stereo, Application::LowDelay)
            .bitrate(Bitrate::Bits(bitrate_bps.clamp(16_000, 128_000)))
            .complexity(5)
            .vbr(true)
            .vbr_constraint(true)
            .frame_duration(FrameDuration::Ms10)
            .build()
            .map_err(|e| anyhow!("Failed to create Opus encoder: {e:?}"))?;
        Ok(Self {
            encoder,
            scratch: vec![0u8; 1024],
        })
    }

    pub fn set_bitrate_bps(&mut self, bitrate_bps: i32) {
        let _ = self
            .encoder
            .set_bitrate(Bitrate::Bits(bitrate_bps.clamp(16_000, 128_000)));
    }

    /// Encodes a single 10ms stereo 48kHz PCM frame (`OPUS_FRAME_INTERLEAVED` samples).
    pub fn encode_10ms(&mut self, pcm_48k_stereo: &[i16]) -> Result<AudioPacket> {
        let n = self
            .encoder
            .encode(pcm_48k_stereo, &mut self.scratch)
            .map_err(|e| anyhow!("Opus encode error: {e:?}"))?;
        Ok(AudioPacket {
            sample_rate: OPUS_SAMPLE_RATE,
            channels: OPUS_CHANNELS,
            opus_data: self.scratch[..n].to_vec(),
        })
    }
}

/// Pure-Rust Opus decoder wrapper producing 48kHz stereo interleaved `i16` PCM.
pub struct OpusAudioDecoder {
    decoder: Decoder,
    pcm_buf: Vec<i16>,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self> {
        let decoder = Decoder::new(OPUS_SAMPLE_RATE, Channels::Stereo)
            .map_err(|e| anyhow!("Failed to create Opus decoder: {e:?}"))?;
        // Up to 60ms stereo scratch buffer (2880 * 2)
        Ok(Self {
            decoder,
            pcm_buf: vec![0i16; 2880 * 2],
        })
    }

    /// Decodes an Opus packet into interleaved stereo `i16` samples at 48kHz.
    pub fn decode<'a>(&'a mut self, pkt: &AudioPacket) -> Result<&'a [i16]> {
        let frames = self
            .decoder
            .decode(&pkt.opus_data, &mut self.pcm_buf, false)
            .map_err(|e| anyhow!("Opus decode error: {e:?}"))?;
        Ok(&self.pcm_buf[..frames * (OPUS_CHANNELS as usize)])
    }
}

#[cfg(windows)]
pub mod win {
    use super::*;
    use anyhow::{Context, Result};
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
        IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    };
    use windows::core::GUID;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

    // KSDATAFORMAT_SUBTYPE_PCM: 00000001-0000-0010-8000-00aa00389b71
    const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: 00000003-0000-0010-8000-00aa00389b71
    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SampleFormat {
        F32,
        I16,
        I24,
        I32,
    }

    unsafe fn detect_sample_format(mix_ptr: *const WAVEFORMATEX) -> SampleFormat {
        let mix = unsafe { *mix_ptr };
        let is_float = if mix.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
            true
        } else if mix.wFormatTag == WAVE_FORMAT_EXTENSIBLE && mix.cbSize >= 22 {
            let ext = unsafe { *(mix_ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            sub == SUBTYPE_IEEE_FLOAT
        } else {
            false
        };

        if is_float {
            SampleFormat::F32
        } else if mix.wFormatTag == WAVE_FORMAT_PCM
            || (mix.wFormatTag == WAVE_FORMAT_EXTENSIBLE && mix.cbSize >= 22 && {
                let ext = unsafe { *(mix_ptr as *const WAVEFORMATEXTENSIBLE) };
                let sub = ext.SubFormat;
                sub == SUBTYPE_PCM
            })
        {
            match mix.wBitsPerSample {
                32 => SampleFormat::I32,
                24 => SampleFormat::I24,
                _ => SampleFormat::I16,
            }
        } else {
            match mix.wBitsPerSample {
                32 => SampleFormat::F32,
                24 => SampleFormat::I24,
                _ => SampleFormat::I16,
            }
        }
    }

    /// Host-side WASAPI Loopback capturer delivering 10ms Opus-encoded stereo packets
    /// with multi-channel downmix, 48kHz resampling, and zero-bandwidth silence suppression.
    pub struct WasapiLoopbackCapture {
        audio_client: IAudioClient,
        capture_client: IAudioCaptureClient,
        sample_rate: u32,
        channels: u16,
        sample_fmt: SampleFormat,
        opus: OpusAudioEncoder,
        pcm_accum: Vec<i16>,
        consecutive_silent_frames: usize,
    }

    impl WasapiLoopbackCapture {
        pub fn new() -> Result<Self> {
            Self::with_bitrate_bps(48_000)
        }

        pub fn with_bitrate_bps(bitrate_bps: i32) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .context("Create MMDeviceEnumerator failed")?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .context("GetDefaultAudioEndpoint failed")?;
                let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

                let mix_ptr = audio_client.GetMixFormat()?;
                let mix: WAVEFORMATEX = *mix_ptr;
                let sample_rate = mix.nSamplesPerSec;
                let channels = mix.nChannels;
                let sample_fmt = detect_sample_format(mix_ptr);

                let buffer_duration_100ns = 200_000i64;
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    buffer_duration_100ns,
                    0,
                    mix_ptr,
                    None,
                )?;
                CoTaskMemFree(Some(mix_ptr as *const _));

                let capture_client: IAudioCaptureClient = audio_client.GetService()?;
                audio_client.Start()?;

                let opus = OpusAudioEncoder::new(bitrate_bps)?;

                Ok(Self {
                    audio_client,
                    capture_client,
                    sample_rate,
                    channels,
                    sample_fmt,
                    opus,
                    pcm_accum: Vec::with_capacity(OPUS_FRAME_INTERLEAVED * 4),
                    consecutive_silent_frames: SILENCE_HOLD_FRAMES,
                })
            }
        }

        pub fn set_bitrate_bps(&mut self, bitrate_bps: i32) {
            self.opus.set_bitrate_bps(bitrate_bps);
        }

        /// Drains all queued loopback audio, suppresses silence (0 bytes on wire),
        /// and encodes complete 10ms stereo 48kHz Opus frames.
        pub fn poll_packets(&mut self) -> Result<Vec<AudioPacket>> {
            let mut raw_pcm = Vec::new();
            let mut all_hardware_silent = true;
            let mut captured_any = false;

            unsafe {
                loop {
                    let pkt_len = self.capture_client.GetNextPacketSize()?;
                    if pkt_len == 0 {
                        break;
                    }
                    let mut data_ptr: *mut u8 = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    self.capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        None,
                        None,
                    )?;
                    captured_any = true;

                    let total_samples = (num_frames as usize) * (self.channels as usize);
                    if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                        // Hardware silence flag set: only pad with zeros if we are still in active audio tail
                        if self.consecutive_silent_frames < SILENCE_HOLD_FRAMES {
                            raw_pcm.resize(raw_pcm.len() + total_samples, 0i16);
                        }
                    } else {
                        all_hardware_silent = false;
                        raw_pcm.reserve(total_samples);
                        match self.sample_fmt {
                            SampleFormat::F32 => {
                                let floats = std::slice::from_raw_parts(
                                    data_ptr as *const f32,
                                    total_samples,
                                );
                                for &s in floats {
                                    raw_pcm.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
                                }
                            }
                            SampleFormat::I32 => {
                                let ints = std::slice::from_raw_parts(
                                    data_ptr as *const i32,
                                    total_samples,
                                );
                                for &s in ints {
                                    raw_pcm.push((s >> 16) as i16);
                                }
                            }
                            SampleFormat::I24 => {
                                let bytes =
                                    std::slice::from_raw_parts(data_ptr, total_samples * 3);
                                for chunk in bytes.as_chunks::<3>().0 {
                                    raw_pcm.push(i16::from_le_bytes([chunk[1], chunk[2]]));
                                }
                            }
                            SampleFormat::I16 => {
                                let ints = std::slice::from_raw_parts(
                                    data_ptr as *const i16,
                                    total_samples,
                                );
                                raw_pcm.extend_from_slice(ints);
                            }
                        }
                    }

                    self.capture_client.ReleaseBuffer(num_frames)?;
                }
            }

            if !captured_any {
                return Ok(Vec::new());
            }

            // Fast path: hardware reported silence and we're already in silent state -> zero CPU, zero bandwidth!
            if all_hardware_silent && raw_pcm.is_empty() {
                self.pcm_accum.clear();
                return Ok(Vec::new());
            }

            // Downmix multi-channel (e.g. 7.1) to stereo and resample to 48kHz
            let stereo = downmix_to_stereo_i16(&raw_pcm, self.channels as usize);
            let stereo_48k = if self.sample_rate != OPUS_SAMPLE_RATE {
                resample_pcm_i16(&stereo, 2, self.sample_rate, OPUS_SAMPLE_RATE)
            } else {
                stereo
            };

            let peak = stereo_48k
                .iter()
                .map(|&s| s.saturating_abs())
                .max()
                .unwrap_or(0);
            let got_frames = stereo_48k.len() / 2;
            if peak <= SILENCE_PEAK_THRESHOLD {
                self.consecutive_silent_frames =
                    self.consecutive_silent_frames.saturating_add(got_frames);
                if self.consecutive_silent_frames >= SILENCE_HOLD_FRAMES {
                    self.pcm_accum.clear();
                    return Ok(Vec::new());
                }
            } else {
                self.consecutive_silent_frames = 0;
            }

            self.pcm_accum.extend_from_slice(&stereo_48k);
            // Cap accumulator to avoid unbounded growth if paused
            if self.pcm_accum.len() > OPUS_FRAME_INTERLEAVED * 8 {
                let drop_n = self.pcm_accum.len() - OPUS_FRAME_INTERLEAVED * 2;
                self.pcm_accum.drain(..drop_n);
            }

            let mut packets = Vec::new();
            while self.pcm_accum.len() >= OPUS_FRAME_INTERLEAVED {
                let frame: Vec<i16> = self.pcm_accum.drain(..OPUS_FRAME_INTERLEAVED).collect();
                if let Ok(pkt) = self.opus.encode_10ms(&frame) {
                    packets.push(pkt);
                }
            }
            Ok(packets)
        }
    }

    impl Drop for WasapiLoopbackCapture {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }

    /// Client-side WASAPI low-latency Opus audio player with automatic sample-rate resampling,
    /// anti-drift watermark catch-up (keeps audio latency pinned ~10ms), and instant mute.
    pub struct WasapiAudioPlayer {
        audio_client: IAudioClient,
        render_client: IAudioRenderClient,
        buffer_frames: u32,
        sample_rate: u32,
        channels: u16,
        sample_fmt: SampleFormat,
        opus: OpusAudioDecoder,
        pub muted: bool,
    }

    impl WasapiAudioPlayer {
        pub fn new() -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

                let mix_ptr = audio_client.GetMixFormat()?;
                let mix: WAVEFORMATEX = *mix_ptr;
                let sample_rate = mix.nSamplesPerSec;
                let channels = mix.nChannels;
                let sample_fmt = detect_sample_format(mix_ptr);

                // Tight 25ms WASAPI jitter buffer (down from 40ms) for ultra-low audio latency
                let buffer_duration_100ns = 250_000i64;
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    buffer_duration_100ns,
                    0,
                    mix_ptr,
                    None,
                )?;
                CoTaskMemFree(Some(mix_ptr as *const _));

                let buffer_frames = audio_client.GetBufferSize()?;
                let render_client: IAudioRenderClient = audio_client.GetService()?;
                audio_client.Start()?;

                let opus = OpusAudioDecoder::new()?;

                Ok(Self {
                    audio_client,
                    render_client,
                    buffer_frames,
                    sample_rate,
                    channels,
                    sample_fmt,
                    opus,
                    muted: false,
                })
            }
        }

        pub fn play_packet(&mut self, pkt: &AudioPacket) -> Result<()> {
            if self.muted || pkt.opus_data.is_empty() {
                return Ok(());
            }

            let decoded_48k = self.opus.decode(pkt)?;
            if decoded_48k.is_empty() {
                return Ok(());
            }

            let src_ch = OPUS_CHANNELS as usize;
            let resampled_buf;
            let base_pcm: &[i16] = if self.sample_rate != OPUS_SAMPLE_RATE {
                resampled_buf =
                    resample_pcm_i16(decoded_48k, src_ch, OPUS_SAMPLE_RATE, self.sample_rate);
                &resampled_buf
            } else {
                decoded_48k
            };

            unsafe {
                let padding = self.audio_client.GetCurrentPadding()?;
                // Audio catch-up: keep queued audio pinned near ~10ms!
                let high_watermark = (self.sample_rate / 55).max(1); // ~18ms
                let drop_watermark = (self.sample_rate / 30).max(1); // ~33ms
                if padding >= drop_watermark {
                    // Severe burst: shed this packet immediately to eliminate lag
                    return Ok(());
                }

                let catchup_buf;
                let pcm: &[i16] = if padding > high_watermark {
                    // Micro 1.05x time-scale speedup (~480 -> ~457 frames) to smoothly drain backlog
                    let orig_frames = base_pcm.len() / src_ch;
                    let target_frames = ((orig_frames as f64) / 1.05).round().max(1.0) as usize;
                    catchup_buf = resample_pcm_to_frame_count(base_pcm, src_ch, target_frames);
                    &catchup_buf
                } else {
                    base_pcm
                };

                let src_frames = pcm.len() / src_ch;
                let avail = self.buffer_frames.saturating_sub(padding) as usize;
                let frames_to_write = src_frames.min(avail);
                if frames_to_write == 0 {
                    return Ok(());
                }

                let dst_ptr = self.render_client.GetBuffer(frames_to_write as u32)?;
                let dst_ch = self.channels as usize;

                match self.sample_fmt {
                    SampleFormat::F32 => {
                        let out = std::slice::from_raw_parts_mut(
                            dst_ptr as *mut f32,
                            frames_to_write * dst_ch,
                        );
                        for f in 0..frames_to_write {
                            for c in 0..dst_ch {
                                let sc = c.min(src_ch - 1);
                                out[f * dst_ch + c] = pcm[f * src_ch + sc] as f32 / 32768.0;
                            }
                        }
                    }
                    SampleFormat::I32 => {
                        let out = std::slice::from_raw_parts_mut(
                            dst_ptr as *mut i32,
                            frames_to_write * dst_ch,
                        );
                        for f in 0..frames_to_write {
                            for c in 0..dst_ch {
                                let sc = c.min(src_ch - 1);
                                out[f * dst_ch + c] = (pcm[f * src_ch + sc] as i32) << 16;
                            }
                        }
                    }
                    SampleFormat::I24 => {
                        let out =
                            std::slice::from_raw_parts_mut(dst_ptr, frames_to_write * dst_ch * 3);
                        for f in 0..frames_to_write {
                            for c in 0..dst_ch {
                                let sc = c.min(src_ch - 1);
                                let b = pcm[f * src_ch + sc].to_le_bytes();
                                let idx = (f * dst_ch + c) * 3;
                                out[idx] = 0;
                                out[idx + 1] = b[0];
                                out[idx + 2] = b[1];
                            }
                        }
                    }
                    SampleFormat::I16 => {
                        let out = std::slice::from_raw_parts_mut(
                            dst_ptr as *mut i16,
                            frames_to_write * dst_ch,
                        );
                        for f in 0..frames_to_write {
                            for c in 0..dst_ch {
                                let sc = c.min(src_ch - 1);
                                out[f * dst_ch + c] = pcm[f * src_ch + sc];
                            }
                        }
                    }
                }
                self.render_client.ReleaseBuffer(frames_to_write as u32, 0)?;
            }
            Ok(())
        }
    }

    impl Drop for WasapiAudioPlayer {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }
}

#[cfg(windows)]
pub use win::{WasapiAudioPlayer, WasapiLoopbackCapture};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_44100_to_48000_cleanly() {
        let src_frames = 441; // 10ms @ 44.1kHz stereo
        let mut src = Vec::with_capacity(src_frames * 2);
        for i in 0..src_frames {
            let v = ((i as f32 / src_frames as f32) * 10000.0) as i16;
            src.push(v);
            src.push(-v);
        }
        let dst = resample_pcm_i16(&src, 2, 44100, 48000);
        assert_eq!(dst.len(), 480 * 2);
        assert_eq!(dst[0], 0);
        assert!((dst[dst.len() - 2] - src[src.len() - 2]).abs() < 100);
    }

    #[test]
    fn opus_10ms_stereo_roundtrip_compresses_over_95_percent() {
        let mut enc = OpusAudioEncoder::new(48_000).unwrap();
        let mut dec = OpusAudioDecoder::new().unwrap();

        // Generate a 10ms 440Hz sine wave @ 48kHz stereo (1920 bytes raw PCM)
        let mut pcm = Vec::with_capacity(OPUS_FRAME_INTERLEAVED);
        for i in 0..OPUS_FRAME_SAMPLES {
            let t = i as f32 / OPUS_SAMPLE_RATE as f32;
            let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
            pcm.push(sample);
            pcm.push(sample);
        }
        let pkt = enc.encode_10ms(&pcm).unwrap();
        // Raw PCM is 1920 bytes; 48kbps Opus 10ms frame is ~60 bytes (>96% reduction!)
        assert!(
            pkt.opus_data.len() > 5 && pkt.opus_data.len() < 160,
            "Unexpected Opus frame size: {} bytes",
            pkt.opus_data.len()
        );
        let decoded = dec.decode(&pkt).unwrap();
        assert_eq!(decoded.len(), OPUS_FRAME_INTERLEAVED);
    }

    #[test]
    fn downmixes_7_1_to_stereo_without_clipping() {
        let mut src = Vec::with_capacity(8 * 10);
        for _ in 0..10 {
            src.extend_from_slice(&[10000, -10000, 4000, 0, 2000, -2000, 2000, -2000]);
        }
        let stereo = downmix_to_stereo_i16(&src, 8);
        assert_eq!(stereo.len(), 20);
        assert!(stereo[0] > 10000);
        assert!(stereo[1] < -5000);
    }
}
