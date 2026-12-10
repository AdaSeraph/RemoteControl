#[cfg(windows)]
pub mod win {
    use crate::config::CursorKind;
    use anyhow::{Context, Result, anyhow};
    use windows::Win32::Foundation::{HMODULE, HWND, RECT};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RESOURCE_MISC_GDI_COMPATIBLE, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
        D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
        ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGISurface1,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR,
        ICONINFO, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
        IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
    };
    use windows::core::Interface;

    struct SystemCursors {
        arrow: HCURSOR,
        ibeam: HCURSOR,
        hand: HCURSOR,
        wait: HCURSOR,
        cross: HCURSOR,
        size_ns: HCURSOR,
        size_we: HCURSOR,
        size_nwse: HCURSOR,
        size_nesw: HCURSOR,
        size_all: HCURSOR,
        no: HCURSOR,
    }

    impl SystemCursors {
        fn load() -> Self {
            unsafe {
                Self {
                    arrow: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    ibeam: LoadCursorW(None, IDC_IBEAM).unwrap_or_default(),
                    hand: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                    wait: LoadCursorW(None, IDC_WAIT).unwrap_or_default(),
                    cross: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
                    size_ns: LoadCursorW(None, IDC_SIZENS).unwrap_or_default(),
                    size_we: LoadCursorW(None, IDC_SIZEWE).unwrap_or_default(),
                    size_nwse: LoadCursorW(None, IDC_SIZENWSE).unwrap_or_default(),
                    size_nesw: LoadCursorW(None, IDC_SIZENESW).unwrap_or_default(),
                    size_all: LoadCursorW(None, IDC_SIZEALL).unwrap_or_default(),
                    no: LoadCursorW(None, IDC_NO).unwrap_or_default(),
                }
            }
        }
    }

    pub struct DxgiGpuCapturer {
        pub device: ID3D11Device,
        pub context: ID3D11DeviceContext,
        duplication: Option<IDXGIOutputDuplication>,
        pub width: u32,
        pub height: u32,
        pub origin_x: i32,
        pub origin_y: i32,
        pub adapter_name: String,
        bgra_copy: ID3D11Texture2D,
        gdi_scratch: Vec<u8>,
        /// When false (default), cursor is NOT baked into video so client renders 0ms local hardware cursor.
        pub composite_cursor: bool,
        sys_cursors: SystemCursors,
    }

    impl DxgiGpuCapturer {
        pub fn new(display_index: u32) -> Result<Self> {
            unsafe {
                // Ensure per-monitor DPI awareness so DXGI DuplicateOutput succeeds on scaled Windows 11 desktops
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;

                // Locate the adapter owning `display_index`
                let mut current_output_idx = 0u32;
                let mut found_adapter = None;
                let mut found_output = None;
                let mut adapter_name = String::new();

                let mut adapter_idx = 0u32;
                while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                    let desc = adapter.GetDesc1()?;
                    let name = String::from_utf16_lossy(
                        &desc.Description[..desc
                            .Description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.Description.len())],
                    );

                    let mut out_idx = 0u32;
                    while let Ok(output) = adapter.EnumOutputs(out_idx) {
                        if current_output_idx == display_index {
                            found_adapter = Some(adapter);
                            found_output = Some(output);
                            adapter_name = name;
                            break;
                        }
                        current_output_idx += 1;
                        out_idx += 1;
                    }
                    if found_output.is_some() {
                        break;
                    }
                    adapter_idx += 1;
                }

                let adapter = found_adapter
                    .ok_or_else(|| anyhow!("Display index {display_index} not found"))?;
                let output = found_output.unwrap();
                let out_desc = output.GetDesc()?;
                let output1: IDXGIOutput1 = output.cast()?;

                let origin_x = out_desc.DesktopCoordinates.left;
                let origin_y = out_desc.DesktopCoordinates.top;
                let width = (out_desc.DesktopCoordinates.right - out_desc.DesktopCoordinates.left)
                    .unsigned_abs();
                let height = (out_desc.DesktopCoordinates.bottom - out_desc.DesktopCoordinates.top)
                    .unsigned_abs();

                let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("D3D11CreateDevice failed")?;

                let device = device.unwrap();
                let context = context.unwrap();

                // Required for Media Foundation IMFDXGIDeviceManager zero-copy sharing
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }

                // Prefer DXGI Desktop Duplication (true GPU zero-copy); gracefully fall back to GDI BitBlt
                // if DuplicateOutput returns E_ACCESSDENIED (e.g. locked screen / UAC / non-interactive session).
                let duplication = output1.DuplicateOutput(&device).ok();

                let tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32,
                };
                let mut bgra_copy = None;
                device.CreateTexture2D(&tex_desc, None, Some(&mut bgra_copy))?;
                let bgra_copy = bgra_copy.unwrap();

                let gdi_scratch = if duplication.is_none() {
                    vec![0u8; (width * height * 4) as usize]
                } else {
                    Vec::new()
                };

                Ok(Self {
                    device,
                    context,
                    duplication,
                    width,
                    height,
                    origin_x,
                    origin_y,
                    adapter_name,
                    bgra_copy,
                    gdi_scratch,
                    composite_cursor: false,
                    sys_cursors: SystemCursors::load(),
                })
            }
        }

        pub fn is_dxgi_zero_copy(&self) -> bool {
            self.duplication.is_some()
        }

        /// Queries the current Windows hardware cursor shape without copying any bitmap,
        /// allowing the client to render a 0ms local hardware cursor.
        pub fn poll_cursor_kind(&self) -> CursorKind {
            unsafe {
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_err()
                    || (ci.flags.0 & CURSOR_SHOWING.0) == 0
                    || ci.hCursor.is_invalid()
                {
                    return CursorKind::Hidden;
                }
                let h = ci.hCursor;
                if h == self.sys_cursors.arrow {
                    CursorKind::Arrow
                } else if h == self.sys_cursors.ibeam {
                    CursorKind::IBeam
                } else if h == self.sys_cursors.hand {
                    CursorKind::Hand
                } else if h == self.sys_cursors.wait {
                    CursorKind::Wait
                } else if h == self.sys_cursors.cross {
                    CursorKind::Crosshair
                } else if h == self.sys_cursors.size_ns {
                    CursorKind::SizeNS
                } else if h == self.sys_cursors.size_we {
                    CursorKind::SizeWE
                } else if h == self.sys_cursors.size_nwse {
                    CursorKind::SizeNWSE
                } else if h == self.sys_cursors.size_nesw {
                    CursorKind::SizeNESW
                } else if h == self.sys_cursors.size_all {
                    CursorKind::SizeAll
                } else if h == self.sys_cursors.no {
                    CursorKind::No
                } else {
                    CursorKind::Arrow
                }
            }
        }

        /// Acquires the latest desktop frame directly into a GPU `ID3D11Texture2D` (zero CPU copy when DXGI is active,
        /// or GDI BitBlt -> D3D11 GPU texture upload fallback under restricted/locked desktop sessions).
        pub fn acquire_gpu_frame(&mut self, timeout_ms: u32) -> Result<Option<&ID3D11Texture2D>> {
            unsafe {
                if let Some(dupl) = &self.duplication {
                    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut resource = None;
                    match dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) {
                        Ok(()) => {
                            let res = resource.unwrap();
                            let src_tex: ID3D11Texture2D = res.cast()?;
                            // GPU-to-GPU VRAM copy so we can immediately release the duplication frame
                            self.context.CopyResource(&self.bgra_copy, &src_tex);
                            let _ = dupl.ReleaseFrame();
                            // Only composite hardware cursor onto VRAM when explicitly requested (e.g. FPS locked mode)
                            if self.composite_cursor {
                                self.composite_cursor_on_gpu_surface();
                            }
                            Ok(Some(&self.bgra_copy))
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(None),
                        Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                            Err(anyhow!("DXGI_ERROR_ACCESS_LOST"))
                        }
                        Err(e) => Err(e.into()),
                    }
                } else {
                    self.capture_gdi_fallback()?;
                    Ok(Some(&self.bgra_copy))
                }
            }
        }

        /// Composites the real Windows hardware mouse cursor (arrow, I-beam, resize, custom)
        /// directly onto `bgra_copy` in VRAM via `IDXGISurface1::GetDC`, avoiding any full-frame CPU copy.
        unsafe fn composite_cursor_on_gpu_surface(&self) {
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetCursorInfo(&mut ci) }.is_err()
                || (ci.flags.0 & CURSOR_SHOWING.0) == 0
                || ci.hCursor.is_invalid()
            {
                return;
            }
            let rel_x = ci.ptScreenPos.x - self.origin_x;
            let rel_y = ci.ptScreenPos.y - self.origin_y;
            if rel_x < -64
                || rel_y < -64
                || rel_x >= self.width as i32 + 64
                || rel_y >= self.height as i32 + 64
            {
                return;
            }
            if let Ok(surf) = self.bgra_copy.cast::<IDXGISurface1>()
                && let Ok(hdc) = unsafe { surf.GetDC(false) } {
                    let mut ii = ICONINFO::default();
                    let (hot_x, hot_y) =
                        if unsafe { GetIconInfo(ci.hCursor.into(), &mut ii) }.is_ok() {
                            unsafe {
                                if !ii.hbmColor.is_invalid() {
                                    let _ = DeleteObject(ii.hbmColor.into());
                                }
                                if !ii.hbmMask.is_invalid() {
                                    let _ = DeleteObject(ii.hbmMask.into());
                                }
                            }
                            (ii.xHotspot as i32, ii.yHotspot as i32)
                        } else {
                            (0, 0)
                        };
                    let _ = unsafe {
                        DrawIconEx(
                            hdc,
                            rel_x - hot_x,
                            rel_y - hot_y,
                            ci.hCursor.into(),
                            0,
                            0,
                            0,
                            None,
                            DI_NORMAL,
                        )
                    };
                    let _ = unsafe { surf.ReleaseDC(None) };
                }
        }

        unsafe fn capture_gdi_fallback(&mut self) -> Result<()> {
            let w = self.width as i32;
            let h = self.height as i32;
            if self.gdi_scratch.len() != (self.width * self.height * 4) as usize {
                self.gdi_scratch.resize((self.width * self.height * 4) as usize, 0);
            }

            let screen_dc = unsafe { GetDC(Some(HWND::default())) };
            if !screen_dc.is_invalid() {
                let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
                let bmp = unsafe { CreateCompatibleBitmap(screen_dc, w, h) };
                let old = unsafe { SelectObject(mem_dc, bmp.into()) };
                let _ = unsafe {
                    BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), self.origin_x, self.origin_y, SRCCOPY)
                };

                // Only composite hardware cursor when explicitly requested (e.g. FPS locked mode)
                if self.composite_cursor {
                    let mut ci = CURSORINFO {
                        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    if unsafe { GetCursorInfo(&mut ci) }.is_ok()
                        && (ci.flags.0 & CURSOR_SHOWING.0) != 0
                        && !ci.hCursor.is_invalid()
                    {
                        let mut ii = ICONINFO::default();
                        let (hot_x, hot_y) =
                            if unsafe { GetIconInfo(ci.hCursor.into(), &mut ii) }.is_ok() {
                                unsafe {
                                    if !ii.hbmColor.is_invalid() {
                                        let _ = DeleteObject(ii.hbmColor.into());
                                    }
                                    if !ii.hbmMask.is_invalid() {
                                        let _ = DeleteObject(ii.hbmMask.into());
                                    }
                                }
                                (ii.xHotspot as i32, ii.yHotspot as i32)
                            } else {
                                (0, 0)
                            };
                        let cx = ci.ptScreenPos.x - self.origin_x - hot_x;
                        let cy = ci.ptScreenPos.y - self.origin_y - hot_y;
                        let _ = unsafe {
                            DrawIconEx(mem_dc, cx, cy, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL)
                        };
                    }
                }

                let mut bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h, // top-down DIB
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let _ = unsafe {
                    GetDIBits(
                        mem_dc,
                        bmp,
                        0,
                        self.height,
                        Some(self.gdi_scratch.as_mut_ptr() as *mut _),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    )
                };

                unsafe {
                    SelectObject(mem_dc, old);
                    let _ = DeleteObject(bmp.into());
                    let _ = DeleteDC(mem_dc);
                    ReleaseDC(Some(HWND::default()), screen_dc);
                }
            }

            unsafe {
                self.context.UpdateSubresource(
                    &self.bgra_copy,
                    0,
                    None,
                    self.gdi_scratch.as_ptr() as *const _,
                    self.width * 4,
                    0,
                );
            }
            Ok(())
        }

        /// Returns the last captured BGRA GPU texture (useful for keeping steady FPS on static desktop).
        pub fn last_gpu_frame(&self) -> &ID3D11Texture2D {
            &self.bgra_copy
        }
    }

    /// 100% GPU-side BGRA -> NV12 color converter + optional scaler using D3D11 VideoProcessor.
    pub struct D3D11BgraToNv12 {
        video_context: ID3D11VideoContext,
        processor: ID3D11VideoProcessor,
        output_view: ID3D11VideoProcessorOutputView,
        input_view: ID3D11VideoProcessorInputView,
        nv12_texture: ID3D11Texture2D,
        pub out_width: u32,
        pub out_height: u32,
    }

    impl D3D11BgraToNv12 {
        pub fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            src_bgra: &ID3D11Texture2D,
            in_w: u32,
            in_h: u32,
            out_w: u32,
            out_h: u32,
        ) -> Result<Self> {
            // Ensure even dimensions for NV12
            let out_w = out_w & !1;
            let out_h = out_h & !1;

            unsafe {
                let video_device: ID3D11VideoDevice = device.cast()?;
                let video_context: ID3D11VideoContext = context.cast()?;

                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 120,
                        Denominator: 1,
                    },
                    InputWidth: in_w,
                    InputHeight: in_h,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 120,
                        Denominator: 1,
                    },
                    OutputWidth: out_w,
                    OutputHeight: out_h,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };

                let enumerator: ID3D11VideoProcessorEnumerator =
                    video_device.CreateVideoProcessorEnumerator(&content_desc)?;
                let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;

                let src_rect = RECT {
                    left: 0,
                    top: 0,
                    right: in_w as i32,
                    bottom: in_h as i32,
                };
                let dst_rect = RECT {
                    left: 0,
                    top: 0,
                    right: out_w as i32,
                    bottom: out_h as i32,
                };
                video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
                video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
                video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));

                let nv12_desc = D3D11_TEXTURE2D_DESC {
                    Width: out_w,
                    Height: out_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut nv12_texture = None;
                device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_texture))?;
                let nv12_texture = nv12_texture.unwrap();

                let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut input_view = None;
                video_device.CreateVideoProcessorInputView(
                    src_bgra,
                    &enumerator,
                    &in_view_desc,
                    Some(&mut input_view),
                )?;

                let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV {
                            MipSlice: 0,
                        },
                    },
                };
                let mut output_view = None;
                video_device.CreateVideoProcessorOutputView(
                    &nv12_texture,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut output_view),
                )?;

                Ok(Self {
                    video_context,
                    processor,
                    output_view: output_view.unwrap(),
                    input_view: input_view.unwrap(),
                    nv12_texture,
                    out_width: out_w,
                    out_height: out_h,
                })
            }
        }

        /// Executes the BGRA -> NV12 conversion completely on the GPU.
        pub fn convert(&self) -> Result<&ID3D11Texture2D> {
            unsafe {
                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: std::ptr::null_mut(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(self.input_view.clone())),
                    ppFutureSurfaces: std::ptr::null_mut(),
                    ppPastSurfacesRight: std::ptr::null_mut(),
                    pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                    ppFutureSurfacesRight: std::ptr::null_mut(),
                };
                let res = self.video_context.VideoProcessorBlt(
                    &self.processor,
                    &self.output_view,
                    0,
                    std::slice::from_ref(&stream),
                );
                std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
                res?;
                Ok(&self.nv12_texture)
            }
        }

        pub fn nv12_texture(&self) -> &ID3D11Texture2D {
            &self.nv12_texture
        }
    }
}
