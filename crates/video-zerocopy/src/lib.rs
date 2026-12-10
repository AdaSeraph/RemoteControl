pub mod config;
pub mod dxgi_capture;
pub mod mf_decoder;
pub mod mf_encoder;

pub use config::{
    CursorKind, DecodedFrame, EncodedFrame, EncoderBackendInfo, EncoderConfig, QualityPreset,
    VideoCodec,
};

#[cfg(windows)]
pub use mf_decoder::win::MfVideoDecoder;
#[cfg(windows)]
pub use mf_encoder::win::ZeroCopyVideoPipeline;
