use std::mem::ManuallyDrop;
use std::sync::{Mutex, OnceLock};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaType, IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFStartup, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFSTARTUP_LITE, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

static MF_INIT: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_mf_startup() -> Result<(), String> {
    MF_INIT
        .get_or_init(|| unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| format!("MFStartup failed: {e}"))
        })
        .clone()
}

struct SharedD3d11 {
    device: ID3D11Device,
    context: Mutex<ID3D11DeviceContext>,
    manager: IMFDXGIDeviceManager,
}

// ID3D11Device (with MultithreadProtected), IMFDXGIDeviceManager, and Mutex-guarded context are safe to share across MTA worker threads.
unsafe impl Send for SharedD3d11 {}
unsafe impl Sync for SharedD3d11 {}

static SHARED_D3D11: OnceLock<Option<SharedD3d11>> = OnceLock::new();

fn global_d3d11() -> Option<&'static SharedD3d11> {
    SHARED_D3D11
        .get_or_init(|| unsafe {
            let feature_levels = [
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;

            let device = device?;
            let context = context?;

            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let mut reset_token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager).ok()?;
            let manager = manager?;
            manager.ResetDevice(&device, reset_token).ok()?;

            Some(SharedD3d11 {
                device,
                context: Mutex::new(context),
                manager,
            })
        })
        .as_ref()
}

pub struct H264Decoder {
    transform: IMFTransform,
    d3d: Option<&'static SharedD3d11>,
    staging: Option<ID3D11Texture2D>,
    staging_width: u32,
    staging_height: u32,
    hw_active: bool,
    provider_samples: bool,
    coded_width: u32,
    coded_height: u32,
    width: u32,
    height: u32,
    crop_x: u32,
    crop_y: u32,
    default_stride: i32,
    output_sample_size: u32,
    pending_config: Vec<u8>,
    input_scratch: Vec<u8>,
}

impl H264Decoder {
    pub fn new(initial_width: u32, initial_height: u32, prefer_hw: bool) -> Result<Self, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            ensure_mf_startup()?;

            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("Failed creating H.264 MFT decoder: {e}"))?;

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
            }

            let mut d3d = None;
            let mut hw_active = false;
            if prefer_hw {
                if let Some(shared) = global_d3d11() {
                    let manager_ptr = shared.manager.as_raw() as usize;
                    if transform
                        .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager_ptr)
                        .is_ok()
                    {
                        d3d = Some(shared);
                        hw_active = true;
                    }
                }
            }

            let w = initial_width.max(16);
            let h = initial_height.max(16);

            let input_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID major failed: {e}"))?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("SetGUID H264 failed: {e}"))?;
            let packed_size = ((w as u64) << 32) | (h as u64);
            let _ = input_type.SetUINT64(&MF_MT_FRAME_SIZE, packed_size);

            transform
                .SetInputType(0, &input_type, 0)
                .map_err(|e| format!("SetInputType H264 failed: {e}"))?;

            let mut decoder = Self {
                transform,
                d3d,
                staging: None,
                staging_width: 0,
                staging_height: 0,
                hw_active,
                provider_samples: false,
                coded_width: w,
                coded_height: h,
                width: w,
                height: h,
                crop_x: 0,
                crop_y: 0,
                default_stride: w as i32,
                output_sample_size: w * h * 3 / 2,
                pending_config: Vec::new(),
                input_scratch: Vec::new(),
            };

            decoder.select_nv12_output_type()?;
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            Ok(decoder)
        }
    }

    pub fn is_hw_active(&self) -> bool {
        self.hw_active
    }

    pub fn decode(
        &mut self,
        packet: &[u8],
        pts_us: u64,
        is_config: bool,
        out_y: &mut Vec<u8>,
        out_uv: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32)>, String> {
        if is_config {
            self.pending_config.clear();
            self.pending_config.extend_from_slice(packet);
            return Ok(None);
        }

        let payload = if self.pending_config.is_empty() {
            packet
        } else {
            self.input_scratch.clear();
            self.input_scratch.reserve(self.pending_config.len() + packet.len());
            self.input_scratch.extend_from_slice(&self.pending_config);
            self.input_scratch.extend_from_slice(packet);
            self.pending_config.clear();
            &self.input_scratch
        };

        let sample = create_input_sample(payload, pts_us)?;
        let mut latest_dims = None;

        let hr = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        if let Err(err) = hr {
            if err.code() == MF_E_NOTACCEPTING {
                latest_dims = self.drain_outputs(out_y, out_uv)?;
                unsafe {
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(|e| format!("ProcessInput retry failed: {e}"))?;
                }
            } else {
                return Err(format!("ProcessInput failed: {err}"));
            }
        }

        if let Some(dims) = self.drain_outputs(out_y, out_uv)? {
            latest_dims = Some(dims);
        }

        Ok(latest_dims)
    }

    fn select_nv12_output_type(&mut self) -> Result<(), String> {
        unsafe {
            let mut idx = 0u32;
            loop {
                let candidate = match self.transform.GetOutputAvailableType(0, idx) {
                    Ok(t) => t,
                    Err(_) => break,
                };
                idx += 1;

                let subtype = match candidate.GetGUID(&MF_MT_SUBTYPE) {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if subtype != MFVideoFormat_NV12 {
                    continue;
                }

                self.transform
                    .SetOutputType(0, &candidate, 0)
                    .map_err(|e| format!("SetOutputType NV12 failed: {e}"))?;
                self.update_output_geometry(&candidate);
                return Ok(());
            }
        }
        Err("NV12 output type not offered by H.264 MFT".to_string())
    }

    fn update_output_geometry(&mut self, media_type: &IMFMediaType) {
        unsafe {
            if let Ok(packed) = media_type.GetUINT64(&MF_MT_FRAME_SIZE) {
                let w = (packed >> 32) as u32;
                let h = (packed & 0xFFFF_FFFF) as u32;
                if w > 0 && h > 0 {
                    self.coded_width = w;
                    self.coded_height = h;
                    self.width = w;
                    self.height = h;
                    self.crop_x = 0;
                    self.crop_y = 0;
                }
            }

            let mut area = [0u8; 16];
            if media_type
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None)
                .is_ok()
            {
                let off_x = i16::from_le_bytes([area[2], area[3]]).max(0) as u32;
                let off_y = i16::from_le_bytes([area[6], area[7]]).max(0) as u32;
                let cw = i32::from_le_bytes([area[8], area[9], area[10], area[11]]).max(0) as u32;
                let ch = i32::from_le_bytes([area[12], area[13], area[14], area[15]]).max(0) as u32;
                if cw > 0 && ch > 0 && off_x + cw <= self.coded_width && off_y + ch <= self.coded_height
                {
                    self.crop_x = off_x;
                    self.crop_y = off_y;
                    self.width = cw & !1;
                    self.height = ch & !1;
                }
            }

            if let Ok(stride_u32) = media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                self.default_stride = stride_u32 as i32;
            } else {
                self.default_stride = self.coded_width as i32;
            }

            if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                let flags = info.dwFlags;
                self.provider_samples = (flags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0
                    || (flags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;
                if info.cbSize > 0 {
                    self.output_sample_size = info.cbSize;
                } else {
                    self.output_sample_size = self.coded_width * self.coded_height * 3 / 2;
                }
            }
        }
    }

    fn drain_outputs(
        &mut self,
        out_y: &mut Vec<u8>,
        out_uv: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32)>, String> {
        let mut latest_dims = None;

        loop {
            let client_sample = if self.provider_samples {
                None
            } else {
                Some(create_output_sample(self.output_sample_size)?)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(client_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;

            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            let sample = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            unsafe {
                ManuallyDrop::drop(&mut out_buf.pEvents);
            }

            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        let dims = self.extract_nv12(&sample, out_y, out_uv)?;
                        latest_dims = Some(dims);
                    }
                }
                Err(err) => {
                    let code = err.code();
                    if code == MF_E_TRANSFORM_NEED_MORE_INPUT {
                        break;
                    }
                    if code == MF_E_TRANSFORM_STREAM_CHANGE {
                        self.select_nv12_output_type()?;
                        continue;
                    }
                    return Err(format!("ProcessOutput failed: {err}"));
                }
            }
        }

        Ok(latest_dims)
    }

    fn extract_nv12(
        &mut self,
        sample: &IMFSample,
        out_y: &mut Vec<u8>,
        out_uv: &mut Vec<u8>,
    ) -> Result<(u32, u32), String> {
        let buffer: IMFMediaBuffer = unsafe {
            sample
                .GetBufferByIndex(0)
                .or_else(|_| sample.ConvertToContiguousBuffer())
                .map_err(|e| format!("Failed getting output buffer: {e}"))?
        };

        if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>() {
            if self.d3d.is_some() {
                if self.extract_from_dxgi(&dxgi_buf, out_y, out_uv).is_ok() {
                    return Ok((self.width, self.height));
                }
            }
        }

        self.extract_from_cpu_buffer(&buffer, out_y, out_uv)?;
        Ok((self.width, self.height))
    }

    fn ensure_staging(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, String> {
        if let Some(tex) = &self.staging {
            if self.staging_width == width && self.staging_height == height {
                return Ok(tex.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
        }
        let tex = tex.ok_or_else(|| "CreateTexture2D returned null".to_string())?;
        self.staging = Some(tex.clone());
        self.staging_width = width;
        self.staging_height = height;
        Ok(tex)
    }

    fn extract_from_dxgi(
        &mut self,
        dxgi_buf: &IMFDXGIBuffer,
        out_y: &mut Vec<u8>,
        out_uv: &mut Vec<u8>,
    ) -> Result<(), String> {
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            dxgi_buf
                .GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)
                .map_err(|e| format!("GetResource ID3D11Texture2D failed: {e}"))?;
        }
        let src_tex = tex.ok_or_else(|| "DXGI buffer returned null texture".to_string())?;
        let subresource = unsafe {
            dxgi_buf
                .GetSubresourceIndex()
                .map_err(|e| format!("GetSubresourceIndex failed: {e}"))?
        };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };

        let d3d = self.d3d.ok_or_else(|| "No shared D3D11 device".to_string())?;
        let staging = self.ensure_staging(&d3d.device, src_desc.Width, src_desc.Height)?;

        let ctx = d3d
            .context
            .lock()
            .map_err(|_| "D3D11 context mutex poisoned".to_string())?;

        unsafe {
            ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, &src_tex, subresource, None);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging texture failed: {e}"))?;

            let pitch = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(
                mapped.pData as *const u8,
                pitch * (src_desc.Height as usize * 3 / 2),
            );
            copy_nv12_rows(
                data,
                pitch,
                src_desc.Height,
                self.width,
                self.height,
                self.crop_x,
                self.crop_y,
                out_y,
                out_uv,
            );
            ctx.Unmap(&staging, 0);
        }

        Ok(())
    }

    fn extract_from_cpu_buffer(
        &self,
        buffer: &IMFMediaBuffer,
        out_y: &mut Vec<u8>,
        out_uv: &mut Vec<u8>,
    ) -> Result<(), String> {
        unsafe {
            if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                    let abs_pitch = pitch.unsigned_abs() as usize;
                    let total = abs_pitch * (self.coded_height as usize * 3 / 2);
                    let slice = std::slice::from_raw_parts(scan0, total);
                    copy_nv12_rows(
                        slice,
                        abs_pitch,
                        self.coded_height,
                        self.width,
                        self.height,
                        self.crop_x,
                        self.crop_y,
                        out_y,
                        out_uv,
                    );
                    let _ = buf2d.Unlock2D();
                    return Ok(());
                }
            }

            let mut ptr = std::ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            buffer
                .Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
            let pitch = self.default_stride.unsigned_abs() as usize;
            let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
            copy_nv12_rows(
                slice,
                pitch,
                self.coded_height,
                self.width,
                self.height,
                self.crop_x,
                self.crop_y,
                out_y,
                out_uv,
            );
            let _ = buffer.Unlock();
        }

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_nv12_rows(
    src: &[u8],
    pitch: usize,
    coded_height: u32,
    width: u32,
    height: u32,
    crop_x: u32,
    crop_y: u32,
    out_y: &mut Vec<u8>,
    out_uv: &mut Vec<u8>,
) {
    let w = width as usize;
    let h = height as usize;
    let uv_h = h / 2;
    let cx = crop_x as usize;
    let cy = crop_y as usize;
    let uv_cx = cx & !1;
    let uv_cy = cy / 2;
    let uv_base = (coded_height as usize) * pitch;

    out_y.resize(w * h, 0);
    for row in 0..h {
        let src_start = (cy + row) * pitch + cx;
        let dst_start = row * w;
        if src_start + w <= src.len() {
            out_y[dst_start..dst_start + w].copy_from_slice(&src[src_start..src_start + w]);
        }
    }

    out_uv.resize(w * uv_h, 128);
    for row in 0..uv_h {
        let src_start = uv_base + (uv_cy + row) * pitch + uv_cx;
        let dst_start = row * w;
        if src_start + w <= src.len() {
            out_uv[dst_start..dst_start + w].copy_from_slice(&src[src_start..src_start + w]);
        }
    }
}

fn create_input_sample(data: &[u8], pts_us: u64) -> Result<IMFSample, String> {
    unsafe {
        let sample: IMFSample =
            MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))?;
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(data.len() as u32)
            .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?;
        let mut ptr = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(|e| format!("Lock input buffer failed: {e}"))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer
            .Unlock()
            .map_err(|e| format!("Unlock input buffer failed: {e}"))?;
        buffer
            .SetCurrentLength(data.len() as u32)
            .map_err(|e| format!("SetCurrentLength failed: {e}"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| format!("AddBuffer failed: {e}"))?;
        let _ = sample.SetSampleTime((pts_us.saturating_mul(10)) as i64);
        Ok(sample)
    }
}

fn create_output_sample(size: u32) -> Result<IMFSample, String> {
    unsafe {
        let sample: IMFSample =
            MFCreateSample().map_err(|e| format!("MFCreateSample output failed: {e}"))?;
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(size.max(1024))
            .map_err(|e| format!("MFCreateMemoryBuffer output failed: {e}"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| format!("AddBuffer output failed: {e}"))?;
        Ok(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mf_h264_decoder_init() {
        let decoder = H264Decoder::new(360, 640, true).expect("MF H.264 decoder init failed");
        let _ = decoder.is_hw_active();
    }
}
