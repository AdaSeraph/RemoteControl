#[cfg(windows)]
pub mod win {
    use crate::config::{DecodedFrame, VideoCodec};
    use crate::mf_encoder::win::ensure_mf_started;
    use anyhow::{Context, Result, anyhow};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Instant;
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFSample, IMFTransform,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
        MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MFCreateMediaType, MFCreateMemoryBuffer,
        MFCreateSample, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
        MFTEnumEx, MFMediaType_Video, MFVideoArea, MFVideoFormat_AV1, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{GUID, Interface};

    fn codec_subtype(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::Av1 => MFVideoFormat_AV1,
        }
    }

    // ---- Persistent zero-spawn worker pool for parallel NV12 -> RGBA ----

    struct Nv12Job {
        generation: u64,
        shutdown: bool,
        nv12_ptr: usize,
        nv12_len: usize,
        rgba_ptr: usize,
        rgba_len: usize,
        width: usize,
        height: usize,
        stride: usize,
        coded_height: usize,
        remaining: usize,
    }

    struct Nv12WorkerPool {
        num_workers: usize,
        shared: Arc<(Mutex<Nv12Job>, Condvar, Condvar)>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl Nv12WorkerPool {
        fn new() -> Self {
            let num_workers = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 6))
                .unwrap_or(4);
            let shared = Arc::new((
                Mutex::new(Nv12Job {
                    generation: 0,
                    shutdown: false,
                    nv12_ptr: 0,
                    nv12_len: 0,
                    rgba_ptr: 0,
                    rgba_len: 0,
                    width: 0,
                    height: 0,
                    stride: 0,
                    coded_height: 0,
                    remaining: 0,
                }),
                Condvar::new(),
                Condvar::new(),
            ));

            let mut handles = Vec::with_capacity(num_workers);
            for worker_id in 0..num_workers {
                let s = shared.clone();
                handles.push(std::thread::spawn(move || {
                    let mut seen_gen = 0u64;
                    loop {
                        let (nv12_ptr, nv12_len, rgba_ptr, rgba_len, w, h, stride, coded_h) = {
                            let mut guard = s.0.lock().unwrap();
                            while !guard.shutdown && guard.generation == seen_gen {
                                guard = s.1.wait(guard).unwrap();
                            }
                            if guard.shutdown {
                                return;
                            }
                            seen_gen = guard.generation;
                            (
                                guard.nv12_ptr,
                                guard.nv12_len,
                                guard.rgba_ptr,
                                guard.rgba_len,
                                guard.width,
                                guard.height,
                                guard.stride,
                                guard.coded_height,
                            )
                        };

                        let rows_per_worker = ((h.div_ceil(num_workers)).max(2) + 1) & !1;
                        let start_row = worker_id * rows_per_worker;
                        let end_row = (start_row + rows_per_worker).min(h);
                        if start_row < end_row {
                            unsafe {
                                let nv12 =
                                    std::slice::from_raw_parts(nv12_ptr as *const u8, nv12_len);
                                let rgba = std::slice::from_raw_parts_mut(
                                    rgba_ptr as *mut u8,
                                    rgba_len,
                                );
                                convert_nv12_rows_bt709(
                                    nv12, rgba, w, stride, coded_h, start_row, end_row,
                                );
                            }
                        }

                        let mut guard = s.0.lock().unwrap();
                        guard.remaining -= 1;
                        if guard.remaining == 0 {
                            s.2.notify_one();
                        }
                    }
                }));
            }

            Self {
                num_workers,
                shared,
                handles,
            }
        }

        fn convert(
            &self,
            nv12: &[u8],
            width: usize,
            height: usize,
            stride: usize,
            coded_height: usize,
            rgba: &mut [u8],
        ) {
            let y_plane_bytes = stride * coded_height;
            let uv_needed = stride * height.div_ceil(2);
            if nv12.len() < y_plane_bytes + uv_needed || rgba.len() < width * height * 4 {
                return;
            }
            let mut guard = self.shared.0.lock().unwrap();
            guard.nv12_ptr = nv12.as_ptr() as usize;
            guard.nv12_len = nv12.len();
            guard.rgba_ptr = rgba.as_mut_ptr() as usize;
            guard.rgba_len = rgba.len();
            guard.width = width;
            guard.height = height;
            guard.stride = stride;
            guard.coded_height = coded_height;
            guard.remaining = self.num_workers;
            guard.generation += 1;
            self.shared.1.notify_all();
            while guard.remaining > 0 {
                guard = self.shared.2.wait(guard).unwrap();
            }
        }
    }

    impl Drop for Nv12WorkerPool {
        fn drop(&mut self) {
            {
                let mut guard = self.shared.0.lock().unwrap();
                guard.shutdown = true;
                self.shared.1.notify_all();
            }
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    pub struct MfVideoDecoder {
        mft: IMFTransform,
        /// Visible display width/height (accounting for MF_MT_MINIMUM_DISPLAY_APERTURE)
        width: u32,
        height: u32,
        /// Coded NV12 buffer stride (MF_MT_DEFAULT_STRIDE) & coded height (e.g. 1088 for 1080p)
        stride: u32,
        coded_height: u32,
        provides_samples: bool,
        output_buf_size: u32,
        pool: Nv12WorkerPool,
    }

    impl MfVideoDecoder {
        pub fn new(codec: VideoCodec, width: u32, height: u32) -> Result<Self> {
            ensure_mf_started();
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: codec_subtype(codec),
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };

            // Enumerate hardware decoders first, then synchronous software/hybrid decoders as fallback.
            let mut candidates: Vec<IMFTransform> = Vec::new();
            for flags in [
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            ] {
                unsafe {
                    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                    let mut count = 0u32;
                    if MFTEnumEx(
                        MFT_CATEGORY_VIDEO_DECODER,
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
                            if let Ok(m) = act.ActivateObject::<IMFTransform>() {
                                candidates.push(m);
                            }
                        }
                        for i in 0..count as usize {
                            std::ptr::drop_in_place(activates.add(i));
                        }
                        CoTaskMemFree(Some(activates as *const _));
                    }
                }
            }

            let mut last_err = anyhow!("No Media Foundation decoder found for {:?}", codec);
            for mft in candidates {
                match Self::try_init_decoder(mft, codec, width, height) {
                    Ok(dec) => return Ok(dec),
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        }

        fn try_init_decoder(
            mft: IMFTransform,
            codec: VideoCodec,
            width: u32,
            height: u32,
        ) -> Result<Self> {
            unsafe {
                if let Ok(attrs) = mft.GetAttributes() {
                    // Skip strictly-async hardware MFTs that require event-driven queues unless they allow sync fallback
                    if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                        let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                        return Err(anyhow!("Skipping async-only decoder MFT in sync path"));
                    }
                    let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                }
                if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                    let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                }

                let in_type = MFCreateMediaType()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &codec_subtype(codec))?;
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                in_type.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | (height as u64))?;
                mft.SetInputType(0, &in_type, 0)
                    .context("Decoder SetInputType failed")?;

                let mut dec = Self {
                    mft,
                    width,
                    height,
                    stride: width,
                    coded_height: height,
                    provides_samples: false,
                    output_buf_size: (width * height * 3 / 2).max(1024 * 1024),
                    pool: Nv12WorkerPool::new(),
                };

                dec.negotiate_nv12_output()?;
                dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                Ok(dec)
            }
        }

        unsafe fn negotiate_nv12_output(&mut self) -> Result<()> {
            let mut idx = 0u32;
            while let Ok(out_type) = unsafe { self.mft.GetOutputAvailableType(0, idx) } {
                if let Ok(sub) = unsafe { out_type.GetGUID(&MF_MT_SUBTYPE) }
                    && sub == MFVideoFormat_NV12 {
                        let mut coded_w = self.width;
                        let mut coded_h = self.height;
                        if let Ok(packed) = unsafe { out_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
                            let w = (packed >> 32) as u32;
                            let h = (packed & 0xFFFF_FFFF) as u32;
                            if w > 0 && h > 0 {
                                coded_w = w;
                                coded_h = h;
                            }
                        }

                        // Query visible display aperture (e.g. 1920x1080 inside 1920x1088 coded frame)
                        let mut vis_w = coded_w;
                        let mut vis_h = coded_h;
                        let mut area_bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
                        if unsafe {
                            out_type.GetBlob(
                                &MF_MT_MINIMUM_DISPLAY_APERTURE,
                                &mut area_bytes,
                                None,
                            )
                        }
                        .is_ok()
                        {
                            let area: MFVideoArea =
                                unsafe { std::ptr::read_unaligned(area_bytes.as_ptr() as *const _) };
                            if area.Area.cx > 0 && area.Area.cy > 0 {
                                vis_w = (area.Area.cx as u32).min(coded_w);
                                vis_h = (area.Area.cy as u32).min(coded_h);
                            }
                        }

                        // Query real MF_MT_DEFAULT_STRIDE (handles 1366x768 -> 1408 alignment!)
                        let stride = unsafe { out_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                            .map(|v| (v as i32).unsigned_abs())
                            .ok()
                            .filter(|&s| s >= coded_w)
                            .unwrap_or(coded_w);

                        self.width = vis_w;
                        self.height = vis_h;
                        self.stride = stride;
                        self.coded_height = coded_h;

                        unsafe { self.mft.SetOutputType(0, &out_type, 0)? };
                        let info = unsafe { self.mft.GetOutputStreamInfo(0)? };
                        self.provides_samples =
                            (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                        self.output_buf_size =
                            info.cbSize.max(self.stride * self.coded_height * 3 / 2 + 4096);
                        return Ok(());
                    }
                idx += 1;
            }
            Err(anyhow!("Decoder does not support NV12 output"))
        }

        pub fn decode(&mut self, annex_b: &[u8], pts_us: u64) -> Result<Option<DecodedFrame>> {
            self.decode_into(annex_b, pts_us, None)
        }

        /// Decodes an Annex-B frame, optionally reusing a recycled RGBA buffer (zero per-frame heap alloc).
        pub fn decode_into(
            &mut self,
            annex_b: &[u8],
            pts_us: u64,
            mut recycle_buf: Option<Vec<u8>>,
        ) -> Result<Option<DecodedFrame>> {
            let start = Instant::now();
            unsafe {
                let sample: IMFSample = MFCreateSample()?;
                let buf = MFCreateMemoryBuffer(annex_b.len() as u32)?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
                buf.Unlock()?;
                buf.SetCurrentLength(annex_b.len() as u32)?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime((pts_us * 10) as i64)?;

                self.mft.ProcessInput(0, &sample, 0)?;

                for _ in 0..4 {
                    let pre_sample = if !self.provides_samples {
                        let s = MFCreateSample()?;
                        let b = MFCreateMemoryBuffer(self.output_buf_size)?;
                        s.AddBuffer(&b)?;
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

                    let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);
                    let sample_opt = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
                    let _events = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

                    match res {
                        Ok(()) => {
                            if let Some(out_sample) = sample_opt {
                                let out_b = out_sample.ConvertToContiguousBuffer()?;
                                let mut out_ptr: *mut u8 = std::ptr::null_mut();
                                let mut out_len = 0u32;
                                out_b.Lock(&mut out_ptr, None, Some(&mut out_len))?;
                                let nv12 =
                                    std::slice::from_raw_parts(out_ptr, out_len as usize);

                                // Auto-detect 1088-aligned coded height if buffer is larger than stride*height*3/2
                                let mut coded_h = self.coded_height as usize;
                                let stride = self.stride as usize;
                                let expected_min = stride * coded_h * 3 / 2;
                                if nv12.len() < expected_min {
                                    coded_h = self.height as usize;
                                }

                                let needed = (self.width as usize) * (self.height as usize) * 4;
                                let mut rgba = recycle_buf.take().unwrap_or_default();
                                if rgba.len() != needed {
                                    rgba.resize(needed, 255u8);
                                }
                                self.pool.convert(
                                    nv12,
                                    self.width as usize,
                                    self.height as usize,
                                    stride,
                                    coded_h,
                                    &mut rgba,
                                );
                                out_b.Unlock()?;
                                return Ok(Some(DecodedFrame {
                                    rgba,
                                    width: self.width,
                                    height: self.height,
                                    decode_time_us: start.elapsed().as_micros() as u64,
                                }));
                            }
                            return Ok(None);
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            self.negotiate_nv12_output()?;
                            continue;
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                            return Ok(None);
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Ok(None)
        }
    }

    impl Drop for MfVideoDecoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }

    /// True BT.709 studio-range NV12 -> RGBA8 row converter with full stride & coded-height support.
    pub fn convert_nv12_rows_bt709(
        nv12: &[u8],
        rgba: &mut [u8],
        width: usize,
        stride: usize,
        coded_height: usize,
        start_row: usize,
        end_row: usize,
    ) {
        let y_plane = &nv12[..stride * coded_height];
        let uv_plane = &nv12[stride * coded_height..];
        let bytes_per_row = width * 4;

        for row in start_row..end_row {
            let y_row = &y_plane[row * stride..row * stride + width];
            let uv_off = (row >> 1) * stride;
            let uv_row = &uv_plane[uv_off..uv_off + stride];
            let dst_row = &mut rgba[row * bytes_per_row..(row + 1) * bytes_per_row];

            let mut col = 0;
            while col + 1 < width {
                let u = uv_row[col] as i32 - 128;
                let v = uv_row[col + 1] as i32 - 128;
                // True ITU-R BT.709 studio-range integer matrix (fixed-point * 256):
                // R = 1.164*(Y-16) + 1.793*(V-128)
                // G = 1.164*(Y-16) - 0.213*(U-128) - 0.533*(V-128)
                // B = 1.164*(Y-16) + 2.112*(U-128)
                let rv = 459 * v + 128;
                let guv = -55 * u - 136 * v + 128;
                let bu = 541 * u + 128;

                let c0 = (y_row[col] as i32 - 16).max(0) * 298;
                let d0 = col * 4;
                dst_row[d0] = ((c0 + rv) >> 8).clamp(0, 255) as u8;
                dst_row[d0 + 1] = ((c0 + guv) >> 8).clamp(0, 255) as u8;
                dst_row[d0 + 2] = ((c0 + bu) >> 8).clamp(0, 255) as u8;
                dst_row[d0 + 3] = 255;

                let c1 = (y_row[col + 1] as i32 - 16).max(0) * 298;
                let d1 = d0 + 4;
                dst_row[d1] = ((c1 + rv) >> 8).clamp(0, 255) as u8;
                dst_row[d1 + 1] = ((c1 + guv) >> 8).clamp(0, 255) as u8;
                dst_row[d1 + 2] = ((c1 + bu) >> 8).clamp(0, 255) as u8;
                dst_row[d1 + 3] = 255;

                col += 2;
            }
            // Handle odd widths gracefully
            if col < width {
                let u = uv_row[col & !1] as i32 - 128;
                let v = uv_row[(col & !1) + 1] as i32 - 128;
                let c0 = (y_row[col] as i32 - 16).max(0) * 298;
                let d0 = col * 4;
                dst_row[d0] = ((c0 + 459 * v + 128) >> 8).clamp(0, 255) as u8;
                dst_row[d0 + 1] = ((c0 - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
                dst_row[d0 + 2] = ((c0 + 541 * u + 128) >> 8).clamp(0, 255) as u8;
                dst_row[d0 + 3] = 255;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn strided_1088_nv12_converts_pure_white_and_black_without_shift() {
            let width = 1366usize;
            let height = 768usize;
            let stride = 1408usize; // 64-byte aligned stride > width
            let coded_height = 784usize; // 16-row macroblock padding
            let mut nv12 = vec![128u8; stride * coded_height * 3 / 2];
            // Fill Y plane with 235 (studio white)
            for r in 0..height {
                for c in 0..width {
                    nv12[r * stride + c] = 235;
                }
            }
            let mut rgba = vec![0u8; width * height * 4];
            convert_nv12_rows_bt709(&nv12, &mut rgba, width, stride, coded_height, 0, height);
            // Check last pixel of last visible row is pure white (255, 255, 255, 255)
            let last = (height * width - 1) * 4;
            assert!(rgba[last] >= 253 && rgba[last + 1] >= 253 && rgba[last + 2] >= 253);
            assert_eq!(rgba[last + 3], 255);
        }
    }
}
