use ffmpeg_next::ffi;
use std::ptr;
use std::sync::OnceLock;

static FFMPEG_INIT: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_ffmpeg_init() -> Result<(), String> {
    FFMPEG_INIT
        .get_or_init(|| ffmpeg_next::init().map_err(|e| format!("FFmpeg init failed: {e}")))
        .clone()
}

pub struct H264Decoder {
    ctx: *mut ffi::AVCodecContext,
    frame: *mut ffi::AVFrame,
    sw_frame: *mut ffi::AVFrame,
    pkt: *mut ffi::AVPacket,
    hw_active: bool,
    pending_config: Vec<u8>,
    input_scratch: Vec<u8>,
}

unsafe impl Send for H264Decoder {}

impl H264Decoder {
    pub fn new(initial_width: u32, initial_height: u32, prefer_hw: bool) -> Result<Self, String> {
        ensure_ffmpeg_init()?;

        unsafe {
            let codec = ffi::avcodec_find_decoder(ffi::AVCodecID::AV_CODEC_ID_H264);
            if codec.is_null() {
                return Err("FFmpeg H.264 decoder not found".to_string());
            }

            let ctx = ffi::avcodec_alloc_context3(codec);
            if ctx.is_null() {
                return Err("avcodec_alloc_context3 failed".to_string());
            }

            (*ctx).width = initial_width.max(16) as i32;
            (*ctx).height = initial_height.max(16) as i32;
            (*ctx).thread_count = 1;
            (*ctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx).flags2 |= ffi::AV_CODEC_FLAG2_FAST as i32;

            let mut hw_active = false;
            if prefer_hw {
                for hw_type in [
                    ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                ] {
                    let mut hw_ctx: *mut ffi::AVBufferRef = ptr::null_mut();
                    let ret = ffi::av_hwdevice_ctx_create(
                        &mut hw_ctx,
                        hw_type,
                        ptr::null(),
                        ptr::null_mut(),
                        0,
                    );
                    if ret == 0 && !hw_ctx.is_null() {
                        (*ctx).hw_device_ctx = hw_ctx;
                        hw_active = true;
                        break;
                    }
                }
            }

            let open_ret = ffi::avcodec_open2(ctx, codec, ptr::null_mut());
            if open_ret < 0 {
                ffi::avcodec_free_context(&mut (ctx as *mut _));
                return Err(format!("avcodec_open2 failed: {open_ret}"));
            }

            let frame = ffi::av_frame_alloc();
            let sw_frame = ffi::av_frame_alloc();
            let pkt = ffi::av_packet_alloc();
            if frame.is_null() || sw_frame.is_null() || pkt.is_null() {
                if !frame.is_null() {
                    ffi::av_frame_free(&mut (frame as *mut _));
                }
                if !sw_frame.is_null() {
                    ffi::av_frame_free(&mut (sw_frame as *mut _));
                }
                if !pkt.is_null() {
                    ffi::av_packet_free(&mut (pkt as *mut _));
                }
                ffi::avcodec_free_context(&mut (ctx as *mut _));
                return Err("Failed allocating FFmpeg frame/packet".to_string());
            }

            Ok(Self {
                ctx,
                frame,
                sw_frame,
                pkt,
                hw_active,
                pending_config: Vec::new(),
                input_scratch: Vec::new(),
            })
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
            self.input_scratch
                .reserve(self.pending_config.len() + packet.len());
            self.input_scratch.extend_from_slice(&self.pending_config);
            self.input_scratch.extend_from_slice(packet);
            self.pending_config.clear();
            &self.input_scratch
        };

        unsafe {
            ffi::av_packet_unref(self.pkt);
            (*self.pkt).data = payload.as_ptr() as *mut u8;
            (*self.pkt).size = payload.len() as i32;
            (*self.pkt).pts = pts_us as i64;

            let send_ret = ffi::avcodec_send_packet(self.ctx, self.pkt);
            if send_ret < 0 {
                return Err(format!("avcodec_send_packet failed: {send_ret}"));
            }

            let mut latest_dims = None;
            loop {
                ffi::av_frame_unref(self.frame);
                let recv_ret = ffi::avcodec_receive_frame(self.ctx, self.frame);
                if recv_ret == ffi::AVERROR(ffi::EAGAIN) || recv_ret == ffi::AVERROR_EOF {
                    break;
                }
                if recv_ret < 0 {
                    return Err(format!("avcodec_receive_frame failed: {recv_ret}"));
                }

                let src_frame = if !(*self.frame).hw_frames_ctx.is_null() {
                    ffi::av_frame_unref(self.sw_frame);
                    let xfer = ffi::av_hwframe_transfer_data(self.sw_frame, self.frame, 0);
                    if xfer < 0 {
                        return Err(format!("av_hwframe_transfer_data failed: {xfer}"));
                    }
                    self.sw_frame
                } else {
                    self.frame
                };

                let w = ((*src_frame).width.max(0) as u32) & !1;
                let h = ((*src_frame).height.max(0) as u32) & !1;
                if w >= 2 && h >= 2 {
                    extract_frame_nv12(src_frame, w, h, out_y, out_uv)?;
                    latest_dims = Some((w, h));
                }
            }

            Ok(latest_dims)
        }
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        unsafe {
            if !self.pkt.is_null() {
                ffi::av_packet_free(&mut self.pkt);
            }
            if !self.sw_frame.is_null() {
                ffi::av_frame_free(&mut self.sw_frame);
            }
            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
            }
            if !self.ctx.is_null() {
                ffi::avcodec_free_context(&mut self.ctx);
            }
        }
    }
}

unsafe fn extract_frame_nv12(
    frame: *const ffi::AVFrame,
    width: u32,
    height: u32,
    out_y: &mut Vec<u8>,
    out_uv: &mut Vec<u8>,
) -> Result<(), String> {
    let w = width as usize;
    let h = height as usize;
    let uv_h = h / 2;
    let uv_w = w / 2;
    let fmt = std::mem::transmute::<i32, ffi::AVPixelFormat>((*frame).format);

    let y_ptr = (*frame).data[0];
    let y_stride = (*frame).linesize[0] as usize;
    if y_ptr.is_null() || y_stride < w {
        return Err("Invalid Y plane in decoded frame".to_string());
    }

    out_y.resize(w * h, 0);
    for row in 0..h {
        let src = std::slice::from_raw_parts(y_ptr.add(row * y_stride), w);
        out_y[row * w..(row + 1) * w].copy_from_slice(src);
    }

    out_uv.resize(w * uv_h, 128);
    if fmt == ffi::AVPixelFormat::AV_PIX_FMT_NV12 {
        let uv_ptr = (*frame).data[1];
        let uv_stride = (*frame).linesize[1] as usize;
        if uv_ptr.is_null() || uv_stride < w {
            return Err("Invalid NV12 UV plane".to_string());
        }
        for row in 0..uv_h {
            let src = std::slice::from_raw_parts(uv_ptr.add(row * uv_stride), w);
            out_uv[row * w..(row + 1) * w].copy_from_slice(src);
        }
    } else if fmt == ffi::AVPixelFormat::AV_PIX_FMT_YUV420P
        || fmt == ffi::AVPixelFormat::AV_PIX_FMT_YUVJ420P
    {
        let u_ptr = (*frame).data[1];
        let v_ptr = (*frame).data[2];
        let u_stride = (*frame).linesize[1] as usize;
        let v_stride = (*frame).linesize[2] as usize;
        if u_ptr.is_null() || v_ptr.is_null() || u_stride < uv_w || v_stride < uv_w {
            return Err("Invalid YUV420P chroma planes".to_string());
        }
        for row in 0..uv_h {
            let u_row = std::slice::from_raw_parts(u_ptr.add(row * u_stride), uv_w);
            let v_row = std::slice::from_raw_parts(v_ptr.add(row * v_stride), uv_w);
            let dst = &mut out_uv[row * w..(row + 1) * w];
            for col in 0..uv_w {
                dst[col * 2] = u_row[col];
                dst[col * 2 + 1] = v_row[col];
            }
        }
    } else {
        return Err(format!("Unsupported pixel format from decoder: {:?}", fmt));
    }

    Ok(())
}
