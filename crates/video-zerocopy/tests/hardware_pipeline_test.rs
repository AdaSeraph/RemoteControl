#[cfg(windows)]
#[test]
fn real_gpu_dxgi_zerocopy_encode_and_decode_self_test() {
    use video_zerocopy::{
        EncoderConfig, MfVideoDecoder, QualityPreset, VideoCodec, ZeroCopyVideoPipeline,
    };

    let mut cfg = EncoderConfig::from_preset(QualityPreset::GamingHighBitrate, 0, 0);
    cfg.codec = VideoCodec::H264;
    cfg.bitrate_mbps = 50;
    cfg.fps = 120;

    let mut pipe = ZeroCopyVideoPipeline::new(cfg.clone())
        .expect("Failed to initialize DXGI + Media Foundation zero-copy pipeline");

    let info = pipe.backend_info.clone();
    let w = pipe.config().width;
    let h = pipe.config().height;
    println!(
        "Backend: {} | hardware={} | zero_copy_gpu={} | {}x{}",
        info.name, info.is_hardware, info.zero_copy_gpu, w, h
    );

    let mut decoder =
        MfVideoDecoder::new(cfg.codec, w, h).expect("Failed to initialize Media Foundation decoder");

    pipe.request_keyframe();
    let mut encoded_count = 0u32;
    let mut decoded_count = 0u32;
    let mut total_bytes = 0usize;
    let mut total_enc_us = 0u64;
    let mut total_dec_us = 0u64;

    for _ in 0..30 {
        if let Ok(Some(frame)) = pipe.capture_and_encode(16, true) {
            encoded_count += 1;
            total_bytes += frame.data.len();
            total_enc_us += frame.encode_time_us;

            match decoder.decode(&frame.data, frame.pts_us) {
                Ok(Some(dec)) => {
                    decoded_count += 1;
                    total_dec_us += dec.decode_time_us;
                    assert_eq!(dec.rgba.len(), (dec.width * dec.height * 4) as usize);
                }
                Ok(None) => {}
                Err(e) => {
                    println!("Decode error on frame {encoded_count}: {e:?}");
                }
            }
        }
    }

    println!(
        "Encoded: {encoded_count}/30 | Decoded: {decoded_count} | Bytes: {total_bytes} | AvgEnc: {:.2}ms | AvgDec: {:.2}ms",
        if encoded_count > 0 {
            total_enc_us as f64 / encoded_count as f64 / 1000.0
        } else {
            0.0
        },
        if decoded_count > 0 {
            total_dec_us as f64 / decoded_count as f64 / 1000.0
        } else {
            0.0
        }
    );

    assert!(encoded_count >= 10, "Expected at least 10 encoded frames, got {encoded_count}");
    assert!(decoded_count >= 5, "Expected at least 5 decoded frames, got {decoded_count}");
}
