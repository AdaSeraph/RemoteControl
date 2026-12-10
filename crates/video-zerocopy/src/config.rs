use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn display_name(&self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264 (AVC)",
            VideoCodec::Hevc => "H.265 (HEVC)",
            VideoCodec::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    /// Office mode: crisp text, low bandwidth (1080p, 60fps, 6 Mbps)
    OfficeLowBandwidth,
    /// Gaming mode: ultra-low latency, high bitrate (native/2K/4K, 120fps, 50 Mbps)
    GamingHighBitrate,
    /// Custom user parameters
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CursorKind {
    #[default]
    Arrow,
    IBeam,
    Hand,
    Wait,
    Crosshair,
    SizeNS,
    SizeWE,
    SizeNWSE,
    SizeNESW,
    SizeAll,
    No,
    Hidden,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Target bitrate in Mbps (1..=80), used when `bitrate_bps_override` is None
    pub bitrate_mbps: u32,
    /// Optional fine-grained bitrate in bps (e.g. 800_000 for 0.8 Mbps ABR floor)
    #[serde(default)]
    pub bitrate_bps_override: Option<u32>,
    pub codec: VideoCodec,
    pub low_latency: bool,
    pub zero_b_frames: bool,
    pub gop_frames: u32,
    pub display_index: u32,
}

impl EncoderConfig {
    pub fn from_preset(preset: QualityPreset, native_w: u32, native_h: u32) -> Self {
        match preset {
            QualityPreset::OfficeLowBandwidth => Self {
                width: native_w.min(1920),
                height: native_h.min(1080),
                fps: 60,
                bitrate_mbps: 6,
                bitrate_bps_override: None,
                codec: VideoCodec::H264,
                low_latency: true,
                zero_b_frames: true,
                gop_frames: u32::MAX, // Infinite GOP: On-Demand IDR eliminates periodic 2s bitrate spikes
                display_index: 0,
            },
            QualityPreset::GamingHighBitrate | QualityPreset::Custom => Self {
                width: native_w,
                height: native_h,
                fps: 120,
                bitrate_mbps: 50,
                bitrate_bps_override: None,
                codec: VideoCodec::H264,
                low_latency: true,
                zero_b_frames: true,
                gop_frames: u32::MAX,
                display_index: 0,
            },
        }
    }

    pub fn bitrate_bps(&self) -> u32 {
        if let Some(bps) = self.bitrate_bps_override {
            return bps.clamp(350_000, 80_000_000);
        }
        self.bitrate_mbps.clamp(1, 80) * 1_000_000
    }
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub pts_us: u64,
    pub encode_time_us: u64,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub decode_time_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderBackendInfo {
    pub name: String,
    pub is_hardware: bool,
    pub codec: VideoCodec,
    pub zero_copy_gpu: bool,
}
