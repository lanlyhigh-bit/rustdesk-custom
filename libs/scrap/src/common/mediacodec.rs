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

    // rgb [in/out] fmt and stride must be set in ImageRgb
    pub fn decode(&mut self, data: &[u8], rgb: &mut ImageRgb) -> ResultType<bool> {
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

        return match self.dequeue_output_buffer(Duration::from_millis(100))? {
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
                Ok(true)
            }
            None => {
                log::debug!("Failed to dequeue_output: No available dequeue_output");
                Ok(false)
            }
        };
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
    });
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
