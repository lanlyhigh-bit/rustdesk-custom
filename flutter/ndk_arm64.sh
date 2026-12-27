#!/usr/bin/env bash
# 定制（3.0.12）：启用 mediacodec feature，让 Android 走 MediaCodec 硬解。
# 只开 hwcodec 时 H264/H265 解码走 ffmpeg 软解，4K H265 追不上导致
# 接收窗口归零 → 服务端发送阻塞 → 12s 超时断连。
cargo ndk --platform 21 --target aarch64-linux-android build --locked --release --features flutter,hwcodec,mediacodec
