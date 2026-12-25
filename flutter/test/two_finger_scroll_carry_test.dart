import 'package:flutter/gestures.dart';
import 'package:flutter_hbb/common/widgets/gestures.dart';
import 'package:flutter_test/flutter_test.dart';

ScaleUpdateDetails _scaleUpdate({
  required double dy,
  double dx = 0.0,
  double focalY = 100.0,
  double scale = 1.0,
  int pointerCount = 2,
}) {
  return ScaleUpdateDetails(
    focalPoint: Offset(100, focalY),
    localFocalPoint: Offset(100, focalY),
    focalPointDelta: Offset(dx, dy),
    scale: scale,
    horizontalScale: scale,
    verticalScale: scale,
    rotation: 0.0,
    pointerCount: pointerCount,
  );
}

void main() {
  test('双指滚动判定期位移按固定步长 4 帧匀速释放且总量守恒', () {
    final recognizer = CustomTouchGestureRecognizer();
    final emitted = <double>[];
    var started = 0;
    var ended = 0;

    recognizer
      ..onTwoFingerScrollStart = (_) {
        started++;
      }
      ..onTwoFingerScrollUpdate = (d) {
        emitted.add(d.delta.dy);
      }
      ..onTwoFingerScrollEnd = (_) {
        ended++;
      };

    // 判定期：首帧进入 pending，累计 12px > kTwoFingerVerticalScrollThreshold(8.0) 进入 scroll
    recognizer.onUpdate!(_scaleUpdate(dy: 4.0, focalY: 104));
    recognizer.onUpdate!(_scaleUpdate(dy: 8.0, focalY: 112));
    expect(started, 1);
    expect(emitted, isEmpty);

    // 后续 5 帧每帧手指移动 2.0px：前 4 帧各叠加 12/4 = 3.0px -> 5.0px，第 5 帧回归 2.0px
    for (var i = 0; i < 5; i++) {
      recognizer.onUpdate!(_scaleUpdate(dy: 2.0, focalY: 114 + i * 2.0));
    }
    recognizer.onEnd!(ScaleEndDetails(pointerCount: 0));

    expect(ended, 1);
    expect(emitted.length, 5);
    expect(emitted[0], closeTo(5.0, 1e-9));
    expect(emitted[1], closeTo(5.0, 1e-9));
    expect(emitted[2], closeTo(5.0, 1e-9));
    expect(emitted[3], closeTo(5.0, 1e-9));
    expect(emitted[4], closeTo(2.0, 1e-9));
    expect(emitted.reduce((a, b) => a + b), closeTo(22.0, 1e-9));

    recognizer.dispose();
  });

  test('双指短划提前结束时在 onEnd 冲刷剩余 carry，总量守恒', () {
    final recognizer = CustomTouchGestureRecognizer();
    final emitted = <double>[];

    recognizer
      ..onTwoFingerScrollStart = (_) {}
      ..onTwoFingerScrollUpdate = (d) {
        emitted.add(d.delta.dy);
      }
      ..onTwoFingerScrollEnd = (_) {};

    recognizer.onUpdate!(_scaleUpdate(dy: 12.0, focalY: 112));
    recognizer.onUpdate!(_scaleUpdate(dy: 1.0, focalY: 113));
    recognizer.onEnd!(ScaleEndDetails(pointerCount: 0));

    expect(emitted.length, 2);
    expect(emitted[0], closeTo(4.0, 1e-9));
    expect(emitted[1], closeTo(9.0, 1e-9));
    expect(emitted.reduce((a, b) => a + b), closeTo(13.0, 1e-9));

    recognizer.dispose();
  });

  test('一指先落屏再补第二指切双指滚动时，主动触发 onOneFingerPanCancel 释放左键', () {
    final recognizer = CustomTouchGestureRecognizer();
    var oneFingerStarted = 0;
    var oneFingerCanceled = 0;
    var twoFingerScrollStarted = 0;

    recognizer
      ..onOneFingerPanStart = (_) {
        oneFingerStarted++;
      }
      ..onOneFingerPanCancel = () {
        oneFingerCanceled++;
      }
      ..onTwoFingerScrollStart = (_) {
        twoFingerScrollStarted++;
      }
      ..onTwoFingerScrollUpdate = (_) {};

    // 首帧仅一指触屏
    recognizer.onUpdate!(_scaleUpdate(dy: 1.0, pointerCount: 1));
    expect(oneFingerStarted, 1);
    expect(oneFingerCanceled, 0);

    // 次帧第二指落屏并向下滑超过阈值
    recognizer.onUpdate!(_scaleUpdate(dy: 12.0, pointerCount: 2));
    expect(oneFingerCanceled, 1);
    expect(twoFingerScrollStarted, 1);

    recognizer.dispose();
  });

  test('双指滚动松手时一指先离屏的伪焦点跳变被忽略，不猛跳', () {
    final recognizer = CustomTouchGestureRecognizer();
    final emitted = <double>[];

    recognizer
      ..onTwoFingerScrollStart = (_) {}
      ..onTwoFingerScrollUpdate = (d) {
        emitted.add(d.delta.dy);
      }
      ..onTwoFingerScrollEnd = (_) {};

    recognizer.onUpdate!(_scaleUpdate(dy: 12.0, pointerCount: 2));
    recognizer.onUpdate!(_scaleUpdate(dy: 4.0, pointerCount: 2));
    // 模拟松手时一指先离屏：pointerCount 变为 1，焦点跳变 +80px
    recognizer.onUpdate!(_scaleUpdate(dy: 80.0, pointerCount: 1));
    recognizer.onEnd!(ScaleEndDetails(pointerCount: 0));

    // 总量只能是 12 + 4 = 16，绝不能包含单指跳变的 80
    expect(emitted.reduce((a, b) => a + b), closeTo(16.0, 1e-9));

    recognizer.dispose();
  });

  test('onEnd 后立即复位状态，连续手势可直接切换为缩放且首帧 scale 归一化无突跳', () {
    final recognizer = CustomTouchGestureRecognizer();
    var scaleStarted = 0;
    final scales = <double>[];

    recognizer
      ..onTwoFingerScrollStart = (_) {}
      ..onTwoFingerScrollUpdate = (_) {}
      ..onTwoFingerScrollEnd = (_) {}
      ..onTwoFingerScaleStart = (_) {
        scaleStarted++;
      }
      ..onTwoFingerScaleUpdate = (d) {
        scales.add(d.scale);
      };

    // 第一次手势：双指滚动后立刻结束
    recognizer.onUpdate!(_scaleUpdate(dy: 12.0, pointerCount: 2));
    recognizer.onEnd!(ScaleEndDetails(pointerCount: 0));

    // 不等 200ms 立即发起双指缩放（间距变化 +12% > 10% 阈值）
    recognizer.onUpdate!(_scaleUpdate(dy: 0.0, scale: 1.0, pointerCount: 2));
    recognizer.onUpdate!(_scaleUpdate(dy: 0.0, scale: 1.12, pointerCount: 2));
    expect(scaleStarted, 1);
    // 再扩大到 1.232（相对 1.12 为 1.10），不应突跳成 1.232
    recognizer.onUpdate!(_scaleUpdate(dy: 0.0, scale: 1.232, pointerCount: 2));
    expect(scales.length, 1);
    expect(scales.first, closeTo(1.10, 1e-6));

    recognizer.dispose();
  });

  test('canvasLocked 为 true 时双指落屏 0 死区直接滚动，且 7% 指距微变不误缩放', () {
    final recognizer = CustomTouchGestureRecognizer()..canvasLocked = true;
    final emitted = <double>[];
    var scaleStarted = 0;

    recognizer
      ..onTwoFingerScrollStart = (_) {}
      ..onTwoFingerScrollUpdate = (d) {
        emitted.add(d.delta.dy);
      }
      ..onTwoFingerScaleStart = (_) {
        scaleStarted++;
      };

    // 首帧仅移动 3px（远小于 8px）且带 7% 缩放抖动，也应立即发出 3px 滚动而非缩放
    recognizer.onUpdate!(_scaleUpdate(dy: 3.0, scale: 1.07, pointerCount: 2));
    expect(scaleStarted, 0);
    expect(emitted, [3.0]);

    recognizer.dispose();
  });
}
