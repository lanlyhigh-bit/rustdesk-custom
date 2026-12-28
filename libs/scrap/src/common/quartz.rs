use crate::{quartz, Frame, Pixfmt};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, TryLockError};
use std::{io, mem};

pub struct Capturer {
    inner: quartz::Capturer,
    frame: Arc<Mutex<Option<quartz::Frame>>>,
    saved_raw_data: Vec<u8>, // for faster compare and copy
    /// 兜底帧的像素数据（BGRA）与行跨度。
    ///
    /// CGDisplayStream 只在屏幕内容变化时回调，屏幕静止时不会再有新帧。
    /// 原实现里 bootstrap 帧被 `frame()` 取走后就丢弃了，之后缓冲恒空，
    /// 编码循环只能拿到空输入 → "no valid frame"，视频流停摆。
    /// 这里保留一份副本，缓冲为空时继续供给，保证控制端至少有画面。
    /// 用 Arc 共享：兜底帧在静止时会被反复供给（4K 约 16MB/帧），
    /// 逐帧深拷贝代价过高。
    fallback_bgra: Option<(Arc<Vec<u8>>, usize)>,
}

impl Capturer {
    pub fn new(display: Display) -> io::Result<Capturer> {
        let frame = Arc::new(Mutex::new(None));
        let display_id = display.0.id();

        let f = frame.clone();
        let inner = quartz::Capturer::new(
            display.0,
            display.width(),
            display.height(),
            quartz::PixelFormat::Argb8888,
            Default::default(),
            move |inner| {
                if let Ok(mut f) = f.lock() {
                    *f = Some(inner);
                }
            },
        )
        .map_err(|_| io::Error::from(io::ErrorKind::Other))?;

        // 定制：采集器建立后立即抓一帧静态画面塞进帧缓冲（bootstrap frame）。
        // CGDisplayStream 只在屏幕内容变化时回调；显示器常亮且桌面静止时
        // （典型场景：控制端最小化恢复触发的采集重建）stream 不会有任何回调，
        // 帧缓冲保持为空，编码循环只能报 "no valid frame"，控制端表现为画面
        // 永远停在最后一帧（假死、点击无反馈）。新连接通常因唤醒屏幕/用户
        // 立即操作而侥幸出帧，恢复重建则必踩此坑。
        // CGDisplayCreateIOSurface 是半私有 API 且新 macOS 已不导出，改走
        // 公开的 CGDisplayCreateImage → DataProvider，提取 BGRA 后构造内存帧。
        // ⚠️ 必须先过 CGPreflightScreenCaptureAccess：无授权时 CGDisplayCreateImage
        // 可能提前触发系统 TCC 弹窗，打乱首页「屏幕录制→辅助功能→输入监控」的
        // 链式权限申请（2026-10-16 实测：差分装机后 ScreenCapture 授权被清、
        // 弹窗被提前消耗，用户看到"只有第一个权限申请"）；且无授权时采集器
        // 本来就拿不到内容，bootstrap 无意义。
        // 定制：截图尺寸/格式必须与采集器完全一致才使用。Retina、缩放分辨率、刚换显示器
        // 时两者可能不同，而下游按采集器的宽高读取缓冲，尺寸不符会越界或画面错乱。
        let (want_w, want_h) = (inner.width(), inner.height());
        // 定制（3.0.14）：bootstrap 帧同时存一份副本作为兜底帧。
        // 原实现只把它放进采集缓冲，被取走后即丢弃；屏幕静止时 stream 不再回调，
        // 缓冲恒空 ⇒ 编码循环拿到空输入 ⇒ "no valid frame" ⇒ 视频流停摆、
        // 控制端「连上但黑屏」直到超时断连。保留副本后，缓冲空时仍可供给画面。
        let mut fallback_bgra: Option<(Arc<Vec<u8>>, usize)> = None;
        unsafe {
            if quartz::ffi::CGPreflightScreenCaptureAccess() {
                let image = quartz::ffi::CGDisplayCreateImage(display_id);
                if !image.is_null() {
                    let img_w = quartz::ffi::CGImageGetWidth(image);
                    let img_h = quartz::ffi::CGImageGetHeight(image);
                    let bpp = quartz::ffi::CGImageGetBitsPerPixel(image);
                    let stride = quartz::ffi::CGImageGetBytesPerRow(image);
                    let shape_ok = img_w == want_w
                        && img_h == want_h
                        && bpp == 32
                        && stride >= want_w * 4;
                    let provider = quartz::ffi::CGImageGetDataProvider(image);
                    if !shape_ok {
                        hbb_common::log::debug!(
                            "skip bootstrap frame: image {img_w}x{img_h}@{bpp}bpp, capturer {want_w}x{want_h}"
                        );
                    } else if !provider.is_null() {
                        let data = quartz::ffi::CGDataProviderCopyData(provider);
                        if !data.is_null() {
                            let ptr = quartz::ffi::CFDataGetBytePtr(data);
                            let raw_len = quartz::ffi::CFDataGetLength(data);
                            if !ptr.is_null()
                                && raw_len > 0
                                && (raw_len as usize) >= stride * want_h
                            {
                                let len = raw_len as usize;
                                let bytes = std::slice::from_raw_parts(ptr, len).to_vec();
                                let shared = Arc::new(bytes);
                                if let Ok(mut g) = frame.lock() {
                                    *g = Some(quartz::Frame::from_shared_bgra(shared.clone(), stride));
                                }
                                // 兜底副本：屏幕静止、stream 不再回调时持续供给
                                fallback_bgra = Some((shared, stride));
                            }
                            quartz::ffi::CFRelease(data);
                        }
                    }
                    quartz::ffi::CFRelease(image);
                }
            }
        }

        Ok(Capturer {
            inner,
            frame,
            saved_raw_data: Vec::new(),
            fallback_bgra,
        })
    }

    pub fn width(&self) -> usize {
        self.inner.width()
    }

    pub fn height(&self) -> usize {
        self.inner.height()
    }
}

impl crate::TraitCapturer for Capturer {
    fn frame<'a>(&'a mut self, _timeout_ms: std::time::Duration) -> io::Result<Frame<'a>> {
        match self.frame.try_lock() {
            Ok(mut handle) => {
                let mut frame = None;
                mem::swap(&mut frame, &mut handle);

                match frame {
                    Some(mut frame) => {
                        crate::would_block_if_equal(&mut self.saved_raw_data, frame.inner())?;
                        frame.surface_to_bgra(self.height());
                        Ok(Frame::PixelBuffer(PixelBuffer {
                            frame,
                            data: PhantomData,
                            width: self.width(),
                            height: self.height(),
                        }))
                    }

                    // 定制（3.0.14）：采集缓冲为空时回退到兜底帧（采集器建立时抓的
                    // 静态画面）。屏幕静止时 CGDisplayStream 不再回调，缓冲会一直空，
                    // 原实现直接返回 WouldBlock ⇒ 编码循环拿不到输入 ⇒
                    // "no valid frame" ⇒ 视频流停摆、控制端黑屏直到超时断连。
                    // 兜底帧不参与变化检测（would_block_if_equal），否则静态画面
                    // 会被判为「与上次相同」而再次吞掉。
                    None => match &self.fallback_bgra {
                        Some((bytes, stride)) => Ok(Frame::PixelBuffer(PixelBuffer {
                            frame: quartz::Frame::from_shared_bgra(bytes.clone(), *stride),
                            data: PhantomData,
                            width: self.width(),
                            height: self.height(),
                        })),
                        None => Err(io::ErrorKind::WouldBlock.into()),
                    },
                }
            }

            Err(TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),

            Err(TryLockError::Poisoned(..)) => Err(io::ErrorKind::Other.into()),
        }
    }
}

pub struct PixelBuffer<'a> {
    frame: quartz::Frame,
    data: PhantomData<&'a [u8]>,
    width: usize,
    height: usize,
}

impl<'a> crate::TraitPixelBuffer for PixelBuffer<'a> {
    fn data(&self) -> &[u8] {
        &*self.frame
    }

    fn width(&self) -> usize {
        self.width
    }

    fn height(&self) -> usize {
        self.height
    }

    fn stride(&self) -> Vec<usize> {
        let mut v = Vec::new();
        v.push(self.frame.stride());
        v
    }

    fn pixfmt(&self) -> Pixfmt {
        Pixfmt::BGRA
    }
}

pub struct Display(quartz::Display);

impl Display {
    pub fn primary() -> io::Result<Display> {
        Ok(Display(quartz::Display::primary()))
    }

    pub fn all() -> io::Result<Vec<Display>> {
        Ok(quartz::Display::online()
            .map_err(|_| io::Error::from(io::ErrorKind::Other))?
            .into_iter()
            .map(Display)
            .collect())
    }

    pub fn width(&self) -> usize {
        self.0.width()
    }

    pub fn height(&self) -> usize {
        self.0.height()
    }

    pub fn scale(&self) -> f64 {
        self.0.scale()
    }

    pub fn name(&self) -> String {
        self.0.id().to_string()
    }

    pub fn is_online(&self) -> bool {
        self.0.is_online()
    }

    pub fn origin(&self) -> (i32, i32) {
        let o = self.0.bounds().origin;
        (o.x as _, o.y as _)
    }

    pub fn is_primary(&self) -> bool {
        self.0.is_primary()
    }
}
