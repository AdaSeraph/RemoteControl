#[cfg(windows)]
pub mod win {
    use crate::config::{CursorKind, EncodedFrame, EncoderBackendInfo, EncoderConfig, VideoCodec};
    use crate::dxgi_capture::win::{D3D11BgraToNv12, DxgiGpuCapturer};
    use anyhow::{Context, Result, anyhow};
    use std::sync::Once;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
        CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
        CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMaxNumRefFrame,
        CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEvent,
        IMFMediaEventGenerator, IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
        MEError, METransformHaveOutput, METransformNeedInput, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
        MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
        MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
        MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
        MFCreateMemoryBuffer, MFCreateSample, MFSampleExtension_CleanPoint, MFSTARTUP_NOSOCKET,
        MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFMediaType_Video,
        MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive,
    };
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{GUID, Interface};

    static MF_INIT: Once = Once::new();

    pub fn ensure_mf_started() {
        MF_INIT.call_once(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        });
    }

    fn codec_subtype(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::Av1 => MFVideoFormat_AV1,
        }
    }

    fn pack_u32_pair(high: u32, low: u32) -> u64 {
        ((high as u64) << 32) | (low as u64)
    }

    fn get_activate_name(act: &IMFActivate) -> String {
        unsafe {
            let mut len = 0u32;
            if act
                .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
                .map(|l| len = l)
                .is_ok()
                && len > 0
            {
                let mut buf = vec![0u16; (len + 1) as usize];
                if act
                    .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
                    .is_ok()
                {
                    return String::from_utf16_lossy(&buf[..len as usize]);
                }
            }
        }
        "Unknown MFT Encoder".to_string()
    }

    fn enumerate_encoder_candidates(
        codec: VideoCodec,
        adapter_name: &str,
    ) -> Vec<(IMFTransform, String, bool)> {
        ensure_mf_started();
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec_subtype(codec),
        };
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        let adapter_lower = adapter_name.to_lowercase();
        let preferred_vendor = if adapter_lower.contains("nvidia") {
            Some("nvidia")
        } else if adapter_lower.contains("amd") || adapter_lower.contains("radeon") {
            Some("amd")
        } else if adapter_lower.contains("intel") {
            Some("intel")
        } else {
            None
        };

        let mut hw_matched = Vec::new();
        let mut hw_other = Vec::new();
        let mut sw_fallback = Vec::new();

        for (flags, is_hw) in [
            (MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, true),
            (MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, false),
        ] {
            unsafe {
                let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count: u32 = 0;
                if MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    Some(&in_info),
                    Some(&out_info),
                    &mut activates,
                    &mut count,
                )
                .is_ok()
                    && count > 0
                    && !activates.is_null()
                {
                    let slice = std::slice::from_raw_parts(activates, count as usize);
                    for act in slice.iter().flatten() {
                        let name = get_activate_name(act);
                        if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                            if is_hw {
                                let name_l = name.to_lowercase();
                                if preferred_vendor.is_some_and(|v| name_l.contains(v)) {
                                    hw_matched.push((mft, name, true));
                                } else {
                                    hw_other.push((mft, name, true));
                                }
                            } else {
                                sw_fallback.push((mft, name, false));
                            }
                        }
                    }
                    for i in 0..count as usize {
                        std::ptr::drop_in_place(activates.add(i));
                    }
                    CoTaskMemFree(Some(activates as *const _));
                }
            }
        }

        hw_matched.extend(hw_other);
        hw_matched.extend(sw_fallback);
        hw_matched
    }

    type MftInitParts = (
        IMFTransform,
        Option<IMFMediaEventGenerator>,
        Option<IMFDXGIDeviceManager>,
        bool,
        bool,
        u32,
        EncoderBackendInfo,
    );

    /// Full GPU zero-copy capture + hardware encode pipeline:
    /// DXGI Desktop Duplication -> D3D11 VideoProcessor (BGRA->NV12) -> MF Hardware MFT (NVENC/AMF/QSV)
    pub struct ZeroCopyVideoPipeline {
        capturer: DxgiGpuCapturer,
        converter: D3D11BgraToNv12,
        mft: IMFTransform,
        event_gen: Option<IMFMediaEventGenerator>,
        _dxgi_mgr: Option<IMFDXGIDeviceManager>,
        is_async: bool,
        provides_samples: bool,
        output_buf_size: u32,
        config: EncoderConfig,
        pub backend_info: EncoderBackendInfo,
        frame_count: u64,
        pending_need_input: u32,
        stream_epoch: Instant,
        last_pts_us: u64,
    }

    impl ZeroCopyVideoPipeline {
        pub fn new(mut config: EncoderConfig) -> Result<Self> {
            ensure_mf_started();
            let capturer = DxgiGpuCapturer::new(config.display_index)?;
            if config.width == 0 || config.height == 0 {
                config.width = capturer.width;
                config.height = capturer.height;
            }
            // NV12 requires even dimensions
            config.width &= !1;
            config.height &= !1;

            let converter = D3D11BgraToNv12::new(
                &capturer.device,
                &capturer.context,
                capturer.last_gpu_frame(),
                capturer.width,
                capturer.height,
                config.width,
                config.height,
            )?;

            let candidates = enumerate_encoder_candidates(config.codec, &capturer.adapter_name);
            if candidates.is_empty() {
                return Err(anyhow!(
                    "No Windows Media Foundation encoder found for {:?}",
                    config.codec
                ));
            }

            let mut last_err = anyhow!("All encoder candidates failed");
            for (mft, name, is_hw) in candidates {
                match Self::try_init_mft(&capturer, &config, mft, name, is_hw) {
                    Ok((
                        mft,
                        event_gen,
                        dxgi_mgr,
                        is_async,
                        provides_samples,
                        output_buf_size,
                        backend_info,
                    )) => {
                        return Ok(Self {
                            capturer,
                            converter,
                            mft,
                            event_gen,
                            _dxgi_mgr: dxgi_mgr,
                            is_async,
                            provides_samples,
                            output_buf_size,
                            config,
                            backend_info,
                            frame_count: 0,
                            pending_need_input: 0,
                            stream_epoch: Instant::now(),
                            last_pts_us: 0,
                        });
                    }
                    Err(e) => {
                        last_err = e;
                    }
                }
            }
            Err(last_err)
        }

        fn try_init_mft(
            capturer: &DxgiGpuCapturer,
            config: &EncoderConfig,
            mft: IMFTransform,
            name: String,
            is_hw: bool,
        ) -> Result<MftInitParts> {
            unsafe {
                // Unlock async MFT + set MF_LOW_LATENCY attribute on hardware encoder
                let mut is_async = false;
                if let Ok(attrs) = mft.GetAttributes() {
                    if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                        is_async = true;
                    }
                    if config.low_latency {
                        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                    }
                }

                // Bind D3D11 device manager for zero-copy VRAM texture submission
                let mut dxgi_mgr = None;
                let mut zero_copy_gpu = false;
                if is_hw {
                    let mut reset_token = 0u32;
                    let mut mgr = None;
                    if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr).is_ok()
                        && let Some(m) = mgr
                            && m.ResetDevice(&capturer.device, reset_token).is_ok()
                                && mft
                                    .ProcessMessage(
                                        MFT_MESSAGE_SET_D3D_MANAGER,
                                        m.as_raw() as usize,
                                    )
                                    .is_ok()
                                {
                                    zero_copy_gpu = true;
                                    dxgi_mgr = Some(m);
                                }
                }

                // Configure ultra-low-latency codec parameters via ICodecAPI
                if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                    if config.low_latency {
                        let _ = codec_api
                            .SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                    }
                    if config.zero_b_frames {
                        let _ = codec_api.SetValue(
                            &CODECAPI_AVEncMPVDefaultBPictureCount,
                            &VARIANT::from(0u32),
                        );
                    }
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(0u32), // eAVEncCommonRateControlMode_CBR
                    );
                    let bitrate_bps = config.bitrate_bps();
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonMeanBitRate,
                        &VARIANT::from(bitrate_bps),
                    );
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonMaxBitRate,
                        &VARIANT::from(bitrate_bps),
                    );
                    // Tight 2-frame VBV buffer flattens IDR/P-frame spikes on 1-2Mbps cloud relays
                    let vbv_bytes =
                        ((bitrate_bps as u64 / config.fps.max(1) as u64 / 8) * 2).max(16_384) as u32;
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonBufferSize,
                        &VARIANT::from(vbv_bytes),
                    );
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonQualityVsSpeed,
                        &VARIANT::from(0u32), // Ultra-fast low-latency preset
                    );
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncVideoMaxNumRefFrame,
                        &VARIANT::from(1u32),
                    );
                    if config.gop_frames > 0 {
                        let _ = codec_api.SetValue(
                            &CODECAPI_AVEncMPVGOPSize,
                            &VARIANT::from(config.gop_frames),
                        );
                    }
                }

                // Set Output Media Type (H.264 / HEVC / AV1)
                let out_type = MFCreateMediaType()?;
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &codec_subtype(config.codec))?;
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps())?;
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out_type.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u32_pair(config.width, config.height),
                )?;
                out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps, 1))?;
                out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
                mft.SetOutputType(0, &out_type, 0)
                    .with_context(|| format!("SetOutputType failed on MFT '{name}'"))?;

                // Set Input Media Type (NV12)
                let in_type = MFCreateMediaType()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                in_type.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u32_pair(config.width, config.height),
                )?;
                in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps, 1))?;
                in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
                mft.SetInputType(0, &in_type, 0)
                    .with_context(|| format!("SetInputType(NV12) failed on MFT '{name}'"))?;

                let out_stream_info = mft.GetOutputStreamInfo(0)?;
                let provides_samples =
                    (out_stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                let output_buf_size = out_stream_info.cbSize.max(1024 * 1024);

                let event_gen = if is_async {
                    Some(mft.cast::<IMFMediaEventGenerator>()?)
                } else {
                    None
                };

                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

                let backend_info = EncoderBackendInfo {
                    name: format!(
                        "{name} ({}, {})",
                        capturer.adapter_name,
                        if capturer.is_dxgi_zero_copy() {
                            "DXGI"
                        } else {
                            "GDI->D3D11"
                        }
                    ),
                    is_hardware: is_hw,
                    codec: config.codec,
                    zero_copy_gpu: zero_copy_gpu && capturer.is_dxgi_zero_copy(),
                };

                Ok((
                    mft,
                    event_gen,
                    dxgi_mgr,
                    is_async,
                    provides_samples,
                    output_buf_size,
                    backend_info,
                ))
            }
        }

        pub fn request_keyframe(&self) {
            unsafe {
                if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncVideoForceKeyFrame,
                        &VARIANT::from(1u32),
                    );
                }
            }
        }

        /// Zero-hitch online bitrate & FPS update via `ICodecAPI` (no DXGI/MFT teardown!).
        pub fn update_bitrate_bps(&mut self, bitrate_bps: u32, fps: u32) {
            let clamped_bps = bitrate_bps.clamp(350_000, 80_000_000);
            let clamped_fps = fps.clamp(15, 240);
            self.config.bitrate_bps_override = Some(clamped_bps);
            self.config.bitrate_mbps = (clamped_bps / 1_000_000).max(1);
            self.config.fps = clamped_fps;

            let vbv_bytes =
                ((clamped_bps as u64 / clamped_fps as u64 / 8) * 2).max(16_384) as u32;
            unsafe {
                if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonMeanBitRate,
                        &VARIANT::from(clamped_bps),
                    );
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonMaxBitRate,
                        &VARIANT::from(clamped_bps),
                    );
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonBufferSize,
                        &VARIANT::from(vbv_bytes),
                    );
                }
            }
        }

        pub fn set_cursor_overlay(&mut self, enable: bool) {
            self.capturer.composite_cursor = enable;
        }

        pub fn poll_cursor_kind(&self) -> CursorKind {
            self.capturer.poll_cursor_kind()
        }

        pub fn config(&self) -> &EncoderConfig {
            &self.config
        }

        pub fn monitor_rect(&self) -> (i32, i32, u32, u32) {
            (
                self.capturer.origin_x,
                self.capturer.origin_y,
                self.capturer.width,
                self.capturer.height,
            )
        }

        /// Captures a desktop frame on GPU, converts BGRA->NV12 on GPU, and encodes it via hardware MFT.
        pub fn capture_and_encode(
            &mut self,
            timeout_ms: u32,
            force_encode_static: bool,
        ) -> Result<Option<EncodedFrame>> {
            let start = Instant::now();
            let got_new = self.capturer.acquire_gpu_frame(timeout_ms)?.is_some();
            if !got_new && !force_encode_static && self.frame_count > 0 {
                return Ok(None);
            }

            let nv12_tex: ID3D11Texture2D = self.converter.convert()?.clone();
            // Real monotonic wall-clock PTS so hardware CBR/VBV rate control stays accurate
            // even under static frame skip or dynamic FPS/network pacing!
            let now_us = self.stream_epoch.elapsed().as_micros() as u64;
            let pts_us = if self.frame_count == 0 {
                0
            } else {
                now_us.max(self.last_pts_us.saturating_add(1_000))
            };
            let delta_us = if self.frame_count == 0 {
                1_000_000 / self.config.fps.max(1) as u64
            } else {
                pts_us.saturating_sub(self.last_pts_us).clamp(4_000, 100_000)
            };
            self.last_pts_us = pts_us;
            let pts_100ns = (pts_us * 10) as i64;
            let dur_100ns = (delta_us * 10) as i64;

            unsafe {
                let sample: IMFSample = MFCreateSample()?;
                let buffer =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12_tex, 0, false)?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(pts_100ns)?;
                sample.SetSampleDuration(dur_100ns)?;

                if self.is_async {
                    self.wait_for_need_input()?;
                    self.mft.ProcessInput(0, &sample, 0)?;
                    self.frame_count += 1;
                    let encoded = self.drain_async_output(pts_us, start)?;
                    Ok(encoded)
                } else {
                    self.mft.ProcessInput(0, &sample, 0)?;
                    self.frame_count += 1;
                    let encoded = self.drain_sync_output(pts_us, start)?;
                    Ok(encoded)
                }
            }
        }

        /// Zero-sleep blocking kernel wait for async MFT events (<0.05ms wakeup vs 15.6ms Windows sleep!).
        unsafe fn get_event_blocking(eg: &IMFMediaEventGenerator) -> Result<IMFMediaEvent> {
            let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
            if unsafe { ev.GetType().unwrap_or(0) } == MEError.0 as u32 {
                return Err(anyhow!("Async MFT reported MEError (GPU/driver reset)"));
            }
            Ok(ev)
        }

        unsafe fn wait_for_need_input(&mut self) -> Result<()> {
            if self.pending_need_input > 0 {
                self.pending_need_input -= 1;
                return Ok(());
            }
            let eg = self.event_gen.as_ref().unwrap().clone();
            for _ in 0..32 {
                let ev = unsafe { Self::get_event_blocking(&eg)? };
                let ev_type = unsafe { ev.GetType()? };
                if ev_type == METransformNeedInput.0 as u32 {
                    return Ok(());
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    let _ = unsafe { self.pull_one_output_sample() };
                }
            }
            Err(anyhow!("Timed out waiting for METransformNeedInput"))
        }

        unsafe fn drain_async_output(
            &mut self,
            pts_us: u64,
            start: Instant,
        ) -> Result<Option<EncodedFrame>> {
            let eg = self.event_gen.as_ref().unwrap().clone();
            for _ in 0..16 {
                let ev = unsafe { Self::get_event_blocking(&eg)? };
                let ev_type = unsafe { ev.GetType()? };
                if ev_type == METransformHaveOutput.0 as u32 {
                    if let Some((data, is_keyframe)) = unsafe { self.pull_one_output_sample()? } {
                        while let Ok(nev) = unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                            if unsafe { nev.GetType().unwrap_or(0) } == METransformNeedInput.0 as u32
                            {
                                self.pending_need_input += 1;
                            }
                        }
                        return Ok(Some(EncodedFrame {
                            data,
                            is_keyframe,
                            pts_us,
                            encode_time_us: start.elapsed().as_micros() as u64,
                            width: self.config.width,
                            height: self.config.height,
                            codec: self.config.codec,
                        }));
                    }
                } else if ev_type == METransformNeedInput.0 as u32 {
                    self.pending_need_input += 1;
                    return Ok(None);
                }
            }
            Ok(None)
        }

        unsafe fn drain_sync_output(
            &mut self,
            pts_us: u64,
            start: Instant,
        ) -> Result<Option<EncodedFrame>> {
            match unsafe { self.pull_one_output_sample() } {
                Ok(Some((data, is_keyframe))) => Ok(Some(EncodedFrame {
                    data,
                    is_keyframe,
                    pts_us,
                    encode_time_us: start.elapsed().as_micros() as u64,
                    width: self.config.width,
                    height: self.config.height,
                    codec: self.config.codec,
                })),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        }

        unsafe fn pull_one_output_sample(&self) -> Result<Option<(Vec<u8>, bool)>> {
            let pre_sample = if !self.provides_samples {
                let s = unsafe { MFCreateSample()? };
                let b = unsafe { MFCreateMemoryBuffer(self.output_buf_size)? };
                unsafe { s.AddBuffer(&b)? };
                Some(s)
            } else {
                None
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(pre_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let res = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };
            let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _events_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt {
                        let is_keyframe = unsafe {
                            sample
                                .GetUINT32(&MFSampleExtension_CleanPoint)
                                .unwrap_or(0)
                                != 0
                        };
                        let buf = unsafe { sample.ConvertToContiguousBuffer()? };
                        let mut ptr: *mut u8 = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len))? };
                        let data =
                            unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec();
                        unsafe { buf.Unlock()? };
                        return Ok(Some((data, is_keyframe)));
                    }
                    Ok(None)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
    }

    impl Drop for ZeroCopyVideoPipeline {
        fn drop(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }
}
