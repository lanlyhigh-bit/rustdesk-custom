use hbb_common::{anyhow::Error, bail, log, ResultType};
use ndk::media::media_codec::{MediaCodec, MediaCodecDirection, MediaFormat};
use std::ops::Deref;
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::ImageFormat;
use crate::{convert::*, CodecFormat, ImageRgb};

/// MediaCodec mime type name
const H264_MIME_TYPE: &str = "video/avc";
const H265_MIME_TYPE: &str = "video/hevc";
// const VP8_MIME_TYPE: &str = "video/x-vnd.on2.vp8";
// const VP9_MIME_TYPE: &str = "video/x-vnd.on2.vp9";

// TODO MediaCodecEncoder

pub static H264_DECODER_SUPPORT: AtomicBool = AtomicBool::new(false);
pub static H265_DECODER_SUPPORT: AtomicBool = AtomicBool::new(false);
/// 硬解探测是否仍在进行中。探测完成前不能把解码能力清零，
/// 否则会误报「不支持解码」，让服务端降级到更差的编码格式。
pub static H264_DECODER_PENDING: AtomicBool = AtomicBool::new(true);
pub static H265_DECODER_PENDING: AtomicBool = AtomicBool::new(true);

/// 探测到的 MediaCodec 硬解器。
pub struct MediaCodecDecoders {
    pub h264: Option<MediaCodecDecoder>,
    pub h265: Option<MediaCodecDecoder>,
}

pub struct MediaCodecDecoder {
    decoder: MediaCodec,
    name: String,
    logged_first: bool,
    /// 是否已用带 csd-0 的格式完成 configure。
    ///
    /// MediaCodec 的 H264/H265 解码器必须拿到 codec-specific data（VPS/SPS/PPS）
    /// 才能解析码流，否则首个关键帧就会返回 `AMEDIA_ERROR_MALFORMED`(-2)。
    /// RustDesk 传输的是编码器原始输出（Annex-B，参数集内嵌在关键帧里），
    /// 因此这里从首个关键帧里解析出参数集，作为 csd-0 重新 configure。
    configured_with_csd: bool,
    /// 已尝试过配置（含失败），避免对同一帧反复 configure。
    configure_attempted: bool,
}

impl Deref for MediaCodecDecoder {
    type Target = MediaCodec;

    fn deref(&self) -> &Self::Target {
        &self.decoder
    }
}

impl MediaCodecDecoder {
    pub fn new(format: CodecFormat) -> Option<MediaCodecDecoder> {
        match format {
            CodecFormat::H264 => create_media_codec(H264_MIME_TYPE, MediaCodecDirection::Decoder),
            CodecFormat::H265 => create_media_codec(H265_MIME_TYPE, MediaCodecDirection::Decoder),
            _ => {
                log::error!("Unsupported codec format: {:?}", format);
                None
            }
        }
    }

    /// 探测本机是否具备 H264 / H265 的 MediaCodec 硬件解码器。
    ///
    /// 解码器在此处创建并保持已启动状态，调用方探测结束后会 stop 掉。
    pub fn new_decoders() -> MediaCodecDecoders {
        let h264 = MediaCodecDecoder::new(CodecFormat::H264);
        if h264.is_none() {
            log::warn!("No MediaCodec H264 decoder available");
        }
        let h265 = MediaCodecDecoder::new(CodecFormat::H265);
        if h265.is_none() {
            log::warn!("No MediaCodec H265 decoder available");
        }
        MediaCodecDecoders { h264, h265 }
    }

    /// 用带 csd-0 的格式重新配置解码器。
    ///
    /// MediaCodec 在 start 之后不能直接改 configure，因此这里 stop 后重建
    /// MediaCodec 实例再 configure（保持同一个实例的生命周期由调用方管理）。
    fn reconfigure_with_csd(&mut self, csd: &[u8]) -> ResultType<()> {
        let media_format = MediaFormat::new();
        media_format.set_str("mime", &self.name);
        // 定制（3.0.15）：尺寸必须与码流一致，否则解码器按错误尺寸分配缓冲 → 报错。
        // 原实现硬编码 1920x1080，而实际码流是 3840x2160（Retina）⇒ 解码失败。
        // 这里从 SPS 解析真实宽高；解析不出时不设尺寸，让解码器自适应。
        match self.name.as_str() {
            H265_MIME_TYPE => {
                if let Some((w, h)) = parse_h265_sps_size(csd) {
                    log::info!("MediaCodec H265 SPS size: {}x{}", w, h);
                    media_format.set_i32("width", w as i32);
                    media_format.set_i32("height", h as i32);
                } else {
                    log::warn!("MediaCodec: failed to parse H265 SPS size, omit width/height");
                }
            }
            H264_MIME_TYPE => {
                if let Some((w, h)) = parse_h264_sps_size(csd) {
                    log::info!("MediaCodec H264 SPS size: {}x{}", w, h);
                    media_format.set_i32("width", w as i32);
                    media_format.set_i32("height", h as i32);
                } else {
                    log::warn!("MediaCodec: failed to parse H264 SPS size, omit width/height");
                }
            }
            _ => {}
        }
        media_format.set_i32("color-format", 19); // COLOR_FormatYUV420Planar
        media_format.set_buffer("csd-0", csd);
        let codec = MediaCodec::from_decoder_type(&self.name)
            .ok_or_else(|| Error::msg("failed to recreate MediaCodec"))?;
        codec
            .configure(&media_format, None, MediaCodecDirection::Decoder)
            .map_err(|e| Error::msg(format!("configure failed: {:?}", e)))?;
        codec
            .start()
            .map_err(|e| Error::msg(format!("start failed: {:?}", e)))?;
        self.decoder = codec;
        log::info!("MediaCodec reconfigured with csd-0 ({} bytes)", csd.len());
        Ok(())
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    pub fn decode(&mut self, data: &[u8], rgb: &mut ImageRgb) -> ResultType<bool> {
        // 定制（3.0.13 诊断）：首次调用时打印码流首字节与长度，用于判定
        // RustDesk 传输的 H265/H264 是 Annex-B（带 start code）还是 AVCC（长度前缀）。
        if !self.logged_first {
            self.logged_first = true;
            let head: Vec<String> = data.iter().take(16).map(|b| format!("{:02x}", b)).collect();
            log::info!(
                "MediaCodec first frame: {} bytes, head=[{}]",
                data.len(),
                head.join(" ")
            );
        }
        // MediaCodec 的 H264/H265 解码器需要 csd-0（参数集）。RustDesk 传的是
        // Annex-B 原始码流，参数集内嵌在关键帧里，因此首次收到关键帧时解析出
        // VPS/SPS/PPS 并带 csd-0 重新 configure，否则解码器直接报 MALFORMED(-2)。
        if !self.configured_with_csd && !self.configure_attempted {
            if let Some(csd) = extract_parameter_sets(&self.name, data) {
                self.configure_attempted = true;
                match self.reconfigure_with_csd(&csd) {
                    Ok(()) => {
                        self.configured_with_csd = true;
                    }
                    Err(e) => {
                        log::error!("Failed to configure MediaCodec with csd: {}", e);
                    }
                }
            }
        }
        match self.dequeue_input_buffer(Duration::from_millis(10))? {
            Some(mut input_buffer) => {
                let mut buf = input_buffer.buffer_mut();
                if data.len() > buf.len() {
                    log::error!("Failed to decode, the input data size is bigger than input buf");
                    bail!("The input data size is bigger than input buf");
                }
                buf.write_all(&data)?;
                self.queue_input_buffer(input_buffer, 0, data.len(), 0, 0)?;
            }
            None => {
                log::debug!("Failed to dequeue_input_buffer: No available input_buffer");
            }
        };

        // 定制（3.0.13）：MediaCodec 是异步流水线——投帧后输出可能还没就绪。
        // 原实现只 dequeue 一次，拿不到输出就返回 Ok(false)，而客户端把 Ok(false)
        // 计为解码失败；首帧失败会直接把 fail_counter 顶到上限并判定该编码不支持，
        // 于是硬解被误杀、降级到更慢的格式。这里循环排空输出，直到拿到帧或超时。
        let deadline = std::time::Instant::now() + Duration::from_millis(100);
        loop {
            let got = match self.dequeue_output_buffer(Duration::from_millis(10))? {
                Some(output_buffer) => {
                    let res_format = self.output_format();
                    let w = res_format
                        .i32("width")
                        .ok_or(Error::msg("Failed to dequeue_output_buffer, width is None"))?
                        as usize;
                    let h = res_format.i32("height").ok_or(Error::msg(
                        "Failed to dequeue_output_buffer, height is None",
                    ))? as usize;
                    // MediaCodec 输出的色彩格式随机型而异：19 = 平面 I420，21 = 半平面 NV12。
                    // 原实现固定按 I420 取偏移，在半平面机型上会花屏，这里按实际格式分派。
                    let color_format = res_format.i32("color-format").unwrap_or(19);
                    let buf = output_buffer.buffer();
                    let bps = 4;
                    let dst_align = rgb.align();
                    let bytes_per_row = (w * bps + dst_align - 1) & !(dst_align - 1);
                    rgb.raw.resize(h * bytes_per_row, 0);
                    let stride = res_format.i32("stride").unwrap_or(w as i32);
                    unsafe {
                        match rgb.fmt() {
                            ImageFormat::ARGB | ImageFormat::ABGR => {
                                if color_format == 21 {
                                    // 半平面：Y 平面之后是交错的 UV
                                    let uv = buf.len() * 2 / 3;
                                    let f = match rgb.fmt() {
                                        ImageFormat::ARGB => NV12ToARGB,
                                        ImageFormat::ABGR => NV12ToABGR,
                                        _ => unreachable!(),
                                    };
                                    f(
                                        buf.as_ptr(),
                                        stride,
                                        buf[uv..].as_ptr(),
                                        stride,
                                        rgb.raw.as_mut_ptr(),
                                        bytes_per_row as _,
                                        w as _,
                                        h as _,
                                    );
                                } else {
                                    let f = match rgb.fmt() {
                                        ImageFormat::ARGB => I420ToARGB,
                                        ImageFormat::ABGR => I420ToABGR,
                                        _ => unreachable!(),
                                    };
                                    let u = buf.len() * 2 / 3;
                                    let v = buf.len() * 5 / 6;
                                    f(
                                        buf.as_ptr(),
                                        stride,
                                        buf[u..].as_ptr(),
                                        stride / 2,
                                        buf[v..].as_ptr(),
                                        stride / 2,
                                        rgb.raw.as_mut_ptr(),
                                        bytes_per_row as _,
                                        w as _,
                                        h as _,
                                    );
                                }
                            }
                            _ => {
                                bail!("Unsupported image format");
                            }
                        }
                    }
                    self.release_output_buffer(output_buffer, false)?;
                    true
                }
                None => false,
            };
            if got {
                return Ok(true);
            }
            if std::time::Instant::now() >= deadline {
                // 输出始终未就绪：这是流水线正常状态（上一帧还在解码），不是解码失败。
                log::debug!("MediaCodec output not ready within budget");
                return Ok(false);
            }
        }
    }
}

fn create_media_codec(name: &str, direction: MediaCodecDirection) -> Option<MediaCodecDecoder> {
    let codec = MediaCodec::from_decoder_type(name)?;
    let media_format = MediaFormat::new();
    media_format.set_str("mime", name);
    // 解码器的尺寸由输入码流决定，configure 阶段填 0 会被部分机型拒绝，
    // 这里给一个保守的起始值，真正的宽高在 output_format 里读回。
    media_format.set_i32("width", 1920);
    media_format.set_i32("height", 1080);
    media_format.set_i32("color-format", 19); // COLOR_FormatYUV420Planar
    if let Err(e) = codec.configure(&media_format, None, direction) {
        log::error!("Failed to init decoder: {:?}", e);
        return None;
    };
    log::info!("decoder init success: {}", name);
    if let Err(e) = codec.start() {
        log::error!("Failed to start decoder: {:?}", e);
        return None;
    };
    log::debug!("Init decoder succeeded!: {:?}", name);
    return Some(MediaCodecDecoder {
        decoder: codec,
        name: name.to_owned(),
        logged_first: false,
        configured_with_csd: false,
        configure_attempted: false,
    });
}

/// 从 Annex-B 码流中提取 H264/H265 的参数集，作为 MediaCodec 的 csd-0。
///
/// - H264: nal_unit_type 7 = SPS、8 = PPS
/// - H265: nal_unit_type 32 = VPS、33 = SPS、34 = PPS
///
/// 只在同时取到 SPS 与 PPS 时才返回（缺一不可，否则解码器仍会拒绝）。
fn extract_parameter_sets(mime: &str, data: &[u8]) -> Option<Vec<u8>> {
    let is_h265 = mime == H265_MIME_TYPE;
    // Annex-B 起始码：00 00 01 或 00 00 00 01
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push(i + 3);
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push(i + 4);
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    if starts.is_empty() {
        log::warn!("MediaCodec: no Annex-B start code found, csd-0 unavailable");
        return None;
    }
    let mut csd: Vec<u8> = Vec::new();
    let mut got_sps = false;
    let mut got_pps = false;
    for (idx, &s) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(data.len());
        // 下一个起始码之前的 0x00 属于防竞争字节，不计入 NAL
        let mut e = end;
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e <= s {
            continue;
        }
        let nal_type = if is_h265 {
            // H265: (byte0 >> 1) & 0x3F
            (data[s] >> 1) & 0x3F
        } else {
            // H264: byte0 & 0x1F
            data[s] & 0x1F
        };
        let want = if is_h265 {
            matches!(nal_type, 32 | 33 | 34)
        } else {
            matches!(nal_type, 7 | 8)
        };
        if !want {
            continue;
        }
        if nal_type == 7 || nal_type == 33 {
            got_sps = true;
        } else if nal_type == 8 || nal_type == 34 {
            got_pps = true;
        }
        // csd-0 里每个参数集都要带自己的起始码
        csd.extend_from_slice(&[0, 0, 0, 1]);
        csd.extend_from_slice(&data[s..e]);
    }
    if got_sps && got_pps && !csd.is_empty() {
        log::info!(
            "MediaCodec: extracted parameter sets, csd-0 {} bytes (h265={})",
            csd.len(),
            is_h265
        );
        Some(csd)
    } else {
        log::warn!(
            "MediaCodec: parameter sets incomplete (sps={}, pps={}), csd-0 unavailable",
            got_sps,
            got_pps
        );
        None
    }
}

/// 从 Annex-B 码流里取出 SPS 的 NAL 负载（不含起始码）。
fn find_sps_payload(mime: &str, data: &[u8]) -> Option<Vec<u8>> {
    let is_h265 = mime == H265_MIME_TYPE;
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push(i + 3);
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push(i + 4);
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    for (idx, &s) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(data.len());
        let mut e = end;
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e <= s {
            continue;
        }
        let nal_type = if is_h265 {
            (data[s] >> 1) & 0x3F
        } else {
            data[s] & 0x1F
        };
        let is_sps = if is_h265 { nal_type == 33 } else { nal_type == 7 };
        if is_sps {
            return Some(data[s..e].to_vec());
        }
    }
    None
}

/// 位读取器，用于解析 SPS。
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        // 跳过 NAL header 两字节
        let start = if data.len() > 2 { 2 } else { 0 };
        BitReader {
            data,
            bit_pos: start * 8,
        }
    }
    fn bit(&mut self) -> Option<u32> {
        let byte = self.bit_pos / 8;
        if byte >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte] >> shift) & 1) as u32)
    }
    fn bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    /// 无符号指数哥伦布编码（ue(v)）
    fn ue(&mut self) -> Option<u32> {
        let mut leading = 0usize;
        while self.bit()? == 0 {
            leading += 1;
            if leading > 32 {
                return None;
            }
        }
        if leading == 0 {
            return Some(0);
        }
        let rest = self.bits(leading)?;
        Some(((1u32 << leading) - 1) + rest)
    }
    /// 有符号指数哥伦布编码（se(v)）
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()?;
        let sign = v & 1;
        let mag = ((v + 1) >> 1) as i32;
        Some(if sign == 1 { -mag } else { mag })
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.bit_pos += n;
        if self.bit_pos / 8 > self.data.len() {
            return None;
        }
        Some(())
    }
}

/// 解析 H265 SPS 得到图像尺寸（width, height）。
fn parse_h265_sps_size(csd: &[u8]) -> Option<(usize, usize)> {
    let sps = find_sps_payload(H265_MIME_TYPE, csd)?;
    let mut r = BitReader::new(&sps);
    // sps_video_parameter_set_id: u(4)
    r.skip(4)?;
    // sps_max_sub_layers_minus1: u(3)
    let max_sub_layers = r.bits(3)? as usize;
    // sps_temporal_id_nesting_flag: u(1)
    r.skip(1)?;
    // profile_tier_level(1, max_sub_layers_minus1)
    skip_profile_tier_level(&mut r, max_sub_layers)?;
    // sps_seq_parameter_set_id: ue(v)
    r.ue()?;
    // chroma_format_idc: ue(v)
    let chroma = r.ue()?;
    if chroma == 3 {
        // separate_colour_plane_flag: u(1)
        r.skip(1)?;
    }
    // pic_width_in_luma_samples: ue(v)
    let width = r.ue()? as usize;
    // pic_height_in_luma_samples: ue(v)
    let height = r.ue()? as usize;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// 跳过 H264/H265 的 profile_tier_level 结构。
fn skip_profile_tier_level(r: &mut BitReader, max_sub_layers_minus1: usize) -> Option<()> {
    // general_profile_space u(2), general_tier_flag u(1), general_profile_idc u(5)
    r.skip(8)?;
    // general_profile_compatibility_flag[32]
    r.skip(32)?;
    // general_progressive/interlaced/non_packed/frame_only_constraint_flags: 4 bits
    r.skip(4)?;
    // general_reserved_zero_44bits (H264) 或 constraint flags (H265)
    r.skip(44)?;
    // general_level_idc u(8)
    r.skip(8)?;
    let mut i = 0;
    while i < max_sub_layers_minus1 {
        // sub_layer_profile_present_flag / reserved_zero_2bits: u(1)
        r.skip(1)?;
        // sub_layer_level_present_flag / reserved_zero_2bits: u(1)
        r.skip(1)?;
        i += 1;
    }
    if max_sub_layers_minus1 > 0 {
        // for(i = max_sub_layers_minus1; i < 8; i++) reserved_zero_2bits
        r.skip((8 - max_sub_layers_minus1) * 2)?;
    }
    Some(())
}

/// 解析 H264 SPS 得到图像尺寸（width, height）。
fn parse_h264_sps_size(csd: &[u8]) -> Option<(usize, usize)> {
    let sps = find_sps_payload(H264_MIME_TYPE, csd)?;
    let mut r = BitReader::new(&sps);
    // profile_idc u(8), constraint flags u(8), level_idc u(8)
    r.skip(24)?;
    // sps_id ue(v)
    r.ue()?;
    // 常见的 chroma_format_idc / log2_max_frame_num_minus4 / pic_order_cnt_type 分支
    let profile_idc = sps[1];
    let mut chroma_format_idc = 1u32;
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.skip(1)?;
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.skip(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? != 0 {
            // seq_scaling_matrix_present_flag
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.bit()? != 0 {
                    let size = if i < 6 { 16 } else { 64 };
                    let _ = r.se();
                    for _ in 0..size {
                        if r.se()? < 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
    // log2_max_frame_num_minus4 ue(v)
    r.ue()?;
    // pic_order_cnt_type ue(v)
    let poc_type = r.ue()?;
    if poc_type == 0 {
        r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
    } else if poc_type == 1 {
        r.skip(1)?;
        r.se()?;
        r.se()?;
        let n = r.ue()? as usize;
        for _ in 0..n {
            r.se()?;
        }
    }
    // max_num_ref_frames ue(v)
    r.ue()?;
    // gaps_in_frame_num_value_allowed_flag u(1)
    r.skip(1)?;
    // pic_width_in_mbs_minus1 ue(v)
    let width_mbs = r.ue()? as usize + 1;
    // pic_height_in_map_units_minus1 ue(v)
    let height_map = r.ue()? as usize + 1;
    // frame_mbs_only_flag u(1)
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        // mb_adaptive_frame_field_flag u(1)
        r.skip(1)?;
    }
    // direct_8x8_inference_flag u(1)
    r.skip(1)?;
    let mut crop_left = 0u32;
    let mut crop_right = 0u32;
    let mut crop_top = 0u32;
    let mut crop_bottom = 0u32;
    if r.bit()? != 0 {
        // frame_cropping_flag
        crop_left = r.ue()?;
        crop_right = r.ue()?;
        crop_top = r.ue()?;
        crop_bottom = r.ue()?;
    }
    let sub_width = if chroma_format_idc == 3 { 1usize } else { 2usize };
    let sub_height = if chroma_format_idc == 0 { 1usize } else { 2usize };
    let crop_unit_x = sub_width;
    let crop_unit_y = sub_height * if frame_mbs_only == 1 { 1usize } else { 2usize };
    let width = width_mbs * 16 - crop_unit_x * (crop_left + crop_right) as usize;
    let height =
        height_map * 16 * (2 - frame_mbs_only as usize) - crop_unit_y * (crop_top + crop_bottom) as usize;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

pub fn check_mediacodec() {
    std::thread::spawn(move || {
        // check decoders
        let decoders = MediaCodecDecoder::new_decoders();
        H264_DECODER_SUPPORT.swap(decoders.h264.is_some(), Ordering::SeqCst);
        H265_DECODER_SUPPORT.swap(decoders.h265.is_some(), Ordering::SeqCst);
        H264_DECODER_PENDING.store(false, Ordering::SeqCst);
        H265_DECODER_PENDING.store(false, Ordering::SeqCst);
        decoders.h264.map(|d| d.stop());
        decoders.h265.map(|d| d.stop());
        // TODO encoders
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实 H265 码流（libx265 编码，3840x2160）的 VPS+SPS+PPS，
    /// 用于验证 csd-0 提取与 SPS 尺寸解析。
    const H265_CSD_3840x2160: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03,
        0x00, 0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x96, 0x95, 0x98, 0x09, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e,
        0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x96, 0x90, 0x00, 0x3c, 0x04, 0x00, 0x43, 0x8b, 0x2c,
        0xac, 0xd2, 0x49, 0x95, 0xe0, 0x2d, 0xc0, 0x80, 0x08, 0x00, 0x10, 0x00, 0x00, 0x03, 0x00,
        0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x80, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x44,
        0x01, 0xc1, 0x72, 0x86, 0x0c, 0x46, 0x24,
    ];

    #[test]
    fn h265_sps_size_3840x2160() {
        let (w, h) = parse_h265_sps_size(H265_CSD_3840x2160).expect("should parse H265 SPS size");
        assert_eq!((w, h), (3840, 2160), "H265 SPS size mismatch");
    }

    #[test]
    fn h265_parameter_sets_extracted() {
        let csd = extract_parameter_sets(H265_MIME_TYPE, H265_CSD_3840x2160)
            .expect("should extract parameter sets");
        // VPS(32) + SPS(33) + PPS(34) 三个 NAL，各带 4 字节起始码
        let nals = csd.windows(4).filter(|w| *w == [0, 0, 0, 1]).count();
        assert_eq!(nals, 3, "expected VPS+SPS+PPS in csd-0");
    }

    #[test]
    fn h265_sps_payload_found() {
        let sps = find_sps_payload(H265_MIME_TYPE, H265_CSD_3840x2160).expect("SPS should be found");
        // NAL header 两字节：0x42 0x01 → type 33
        assert_eq!((sps[0] >> 1) & 0x3F, 33, "expected H265 SPS NAL type");
    }
}
