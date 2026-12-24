import 'package:flutter/gestures.dart';
import 'package:flutter_hbb/common/widgets/gestures.dart';
import 'package:flutter_test/flutter_test.dart';

ScaleUpdateDetails _twoFingerUpdate({
  required double dy,
  double focalY = 100,
}) {
  return ScaleUpdateDetails(
    focalPoint: Offset(100, focalY),
    localFocalPoint: Offset(100, focalY),
    focalPointDelta: Offset(0, dy),
    scale: 1.0,
    horizontalScale: 1.0,
    verticalScale: 1.0,
    rotation: 0.0,
    pointerCount: 2,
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
    recognizer.onUpdate!(_twoFingerUpdate(dy: 4.0, focalY: 104));
    recognizer.onUpdate!(_twoFingerUpdate(dy: 8.0, focalY: 112));
    expect(started, 1);
    expect(emitted, isEmpty);

    // 后续 5 帧每帧手指移动 2.0px：前 4 帧各叠加 12/4 = 3.0px -> 5.0px，第 5 帧回归 2.0px
    for (var i = 0; i < 5; i++) {
      recognizer.onUpdate!(_twoFingerUpdate(dy: 2.0, focalY: 114 + i * 2.0));
    }
    recognizer.onEnd!(ScaleEndDetails(pointerCount: 0));

    expect(ended, 1);
    expect(emitted.length, 5);
    expect(emitted[0], closeTo(5.0, 1e-9));
    expect(emitted[1], closeTo(5.0, 1e-9));
    expect(emitted[2], closeTo(5.0, 1e-9));
    expect(emitted[3], closeTo(5.0, 1e-9));
    expect(emitted[4], closeTo(2.0, 1e-9));
    final total = emitted.reduce((a, b) => a + b);
    expect(total, closeTo(12.0 + 10.0, 1e-9));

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

    // 判定期累计 12px
    recognizer.onUpdate!(_twoFingerUpdate(dy: 12.0, focalY: 112));
    // 仅 1 帧更新（移动 1px，释放 3px -> 4px）后立即抬手
    recognizer.onUpdate!(_twoFingerUpdate(dy: 1.0, focalY: 113));
    recognizer.onEnd!(ScaleEndDetails(pointerCount: 0));

    expect(emitted.length, 2);
    expect(emitted[0], closeTo(4.0, 1e-9));
    expect(emitted[1], closeTo(9.0, 1e-9));
    expect(emitted.reduce((a, b) => a + b), closeTo(13.0, 1e-9));

    recognizer.dispose();
  });
}
