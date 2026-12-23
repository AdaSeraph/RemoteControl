import 'dart:convert';

import 'package:flutter/services.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/main.dart' as app_main;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/relative_mouse_model.dart';
import 'package:flutter_hbb/utils/relative_mouse_accumulator.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';
import 'package:uuid/uuid.dart';

class _FakeRustdeskImpl extends Fake implements RustdeskImpl {
  final List<Map<String, dynamic>> sentMousePayloads = [];
  final List<Offset> cursorSetPositions = [];
  bool setCursorPositionResult = true;

  @override
  Future<void> sessionSendMouse({
    required UuidValue sessionId,
    required String msg,
    dynamic hint,
  }) async {
    sentMousePayloads.add(jsonDecode(msg) as Map<String, dynamic>);
  }

  @override
  bool mainSetCursorPosition({
    required int x,
    required int y,
    dynamic hint,
  }) {
    cursorSetPositions.add(Offset(x.toDouble(), y.toDouble()));
    return setCursorPositionResult;
  }

  @override
  int versionToNumber({required String v, dynamic hint}) {
    final parts = v.split('.').map((p) => int.tryParse(p) ?? 0).toList();
    final major = parts.isNotEmpty ? parts[0] : 0;
    final minor = parts.length > 1 ? parts[1] : 0;
    final patch = parts.length > 2 ? parts[2] : 0;
    return major * 1000000 + minor * 1000 + patch;
  }
}

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  const multiWindowChannel = MethodChannel('mixin.one/flutter_multi_window');

  group('RelativeMouseAccumulator', () {
    test('scales deltas across 0.2x, 1.0x, 3.0x and clamps out-of-range values',
        () {
      expect(RelativeMouseAccumulator.clampSensitivity(-1.0), 0.2);
      expect(RelativeMouseAccumulator.clampSensitivity(0.0), 0.2);
      expect(RelativeMouseAccumulator.clampSensitivity(0.19), 0.2);
      expect(RelativeMouseAccumulator.clampSensitivity(0.2), 0.2);
      expect(RelativeMouseAccumulator.clampSensitivity(1.0), 1.0);
      expect(RelativeMouseAccumulator.clampSensitivity(3.0), 3.0);
      expect(RelativeMouseAccumulator.clampSensitivity(3.1), 3.0);
      expect(RelativeMouseAccumulator.clampSensitivity(100.0), 3.0);
      expect(RelativeMouseAccumulator.clampSensitivity(double.nan), 1.0);
      expect(RelativeMouseAccumulator.clampSensitivity(double.infinity), 1.0);
      expect(
          RelativeMouseAccumulator.clampSensitivity(double.negativeInfinity),
          1.0);

      for (final (configured, expectedScale) in [
        (0.05, 0.2),
        (0.2, 0.2),
        (1.0, 1.0),
        (3.0, 3.0),
        (5.5, 3.0),
      ]) {
        final acc = RelativeMouseAccumulator(sensitivity: configured);
        expect(acc.sensitivity, expectedScale);
        final delta = acc.add(10.0, -5.0, maxDelta: 10000);
        expect(
          delta,
          RelativeMouseDelta(
            (10.0 * expectedScale).round(),
            (-5.0 * expectedScale).round(),
          ),
        );
      }

      // Per-call sensitivity override also clamps to [0.2, 3.0].
      final acc = RelativeMouseAccumulator(sensitivity: 1.0);
      expect(
        acc.add(10.0, 10.0, maxDelta: 10000, sensitivity: 0.01),
        const RelativeMouseDelta(2, 2),
      );
      expect(
        acc.add(10.0, -10.0, maxDelta: 10000, sensitivity: 9.0),
        const RelativeMouseDelta(30, -30),
      );
    });

    test('accumulates sub-pixel fractional remainder cleanly at 0.2x', () {
      final acc = RelativeMouseAccumulator(sensitivity: 0.2);

      // 5 consecutive 1.0px steps at 0.2x -> 4 nulls, then 1px on the 5th.
      for (var i = 0; i < 4; i++) {
        expect(acc.add(1.0, 0.0, maxDelta: 10000), isNull);
        expect(acc.fracX, closeTo((i + 1) * 0.2, 1e-9));
      }
      expect(acc.add(1.0, 0.0, maxDelta: 10000), const RelativeMouseDelta(1, 0));
      expect(acc.fracX, closeTo(0.0, 1e-9));

      // Negative small steps accumulate symmetrically without losing precision.
      for (var i = 0; i < 4; i++) {
        expect(acc.add(0.0, -1.0, maxDelta: 10000), isNull);
      }
      expect(
          acc.add(0.0, -1.0, maxDelta: 10000), const RelativeMouseDelta(0, -1));
      expect(acc.fracY, closeTo(0.0, 1e-9));
    });

    test('preserves unsent remainder on maxDelta clamp and clears on reset()',
        () {
      final acc = RelativeMouseAccumulator(sensitivity: 1.0);

      // Spike exceeding maxDelta preserves remainder instead of dropping it.
      expect(
        acc.add(25.0, -15.0, maxDelta: 10),
        const RelativeMouseDelta(10, -10),
      );
      expect(acc.fracX, closeTo(15.0, 1e-9));
      expect(acc.fracY, closeTo(-5.0, 1e-9));

      expect(acc.add(0.0, 0.0, maxDelta: 10), const RelativeMouseDelta(10, -5));
      expect(acc.fracX, closeTo(5.0, 1e-9));
      expect(acc.fracY, closeTo(0.0, 1e-9));
      expect(acc.add(0.0, 0.0, maxDelta: 10), const RelativeMouseDelta(5, 0));
      expect(acc.fracX, closeTo(0.0, 1e-9));
      expect(acc.fracY, closeTo(0.0, 1e-9));

      // reset() clears fractional remainder while keeping configured sensitivity.
      acc.sensitivity = 0.2;
      expect(acc.add(4.0, 4.0, maxDelta: 10000), isNull); // 0.8 remainder
      expect(acc.fracX, closeTo(0.8, 1e-9));
      acc.reset();
      expect(acc.fracX, 0.0);
      expect(acc.fracY, 0.0);
      expect(acc.sensitivity, 0.2);

      // After reset, 1.0px at 0.2x does NOT jump (must accumulate fresh from 0).
      expect(acc.add(1.0, 1.0, maxDelta: 10000), isNull);
      expect(acc.fracX, closeTo(0.2, 1e-9));
      expect(acc.fracY, closeTo(0.2, 1e-9));
    });
  });

  group('RelativeMouseModel non-Windows / fallback delta path', () {
    late _FakeRustdeskImpl fakeBind;
    int? savedWindowId;

    setUp(() {
      savedWindowId = app_main.kWindowId;
      app_main.kWindowId = 1;
      fakeBind = _FakeRustdeskImpl();
      platformFFI.setBindingForTesting(fakeBind);
      binding.defaultBinaryMessenger.setMockMethodCallHandler(
        multiWindowChannel,
        (call) async {
          if (call.method == 'getFrame') {
            return <String, dynamic>{
              'x': 100.0,
              'y': 100.0,
              'width': 1920.0,
              'height': 1080.0,
            };
          }
          return null;
        },
      );
    });

    tearDown(() {
      app_main.kWindowId = savedWindowId;
      binding.defaultBinaryMessenger
          .setMockMethodCallHandler(multiWindowChannel, null);
    });

    RelativeMouseModel createModel({
      required RxBool enabled,
      double sensitivity = 1.0,
    }) {
      bool pointerInside = false;
      return RelativeMouseModel(
        sessionId: UuidValue('00000000-0000-4000-8000-000000000001'),
        enabled: enabled,
        keyboardPerm: () => true,
        isViewCamera: () => false,
        peerVersion: () => '1.4.5',
        peerPlatform: () => kPeerPlatformWindows,
        modify: (msg) => msg,
        getPointerInsideImage: () => pointerInside,
        setPointerInsideImage: (inside) => pointerInside = inside,
        isRawInputActive: () => false,
        showEnableTip: false,
        sensitivity: sensitivity,
      );
    }

    Future<List<(int, int)>> collectEmittedRelativeMoves(
        Future<void> Function() action) async {
      final before = fakeBind.sentMousePayloads.length;
      await action();
      // Wait past the 16ms throttle interval and drain microtasks.
      await Future<void>.delayed(const Duration(milliseconds: 35));
      return fakeBind.sentMousePayloads
          .skip(before)
          .where((p) => p['type'] == 'move_relative')
          .map((p) => (int.parse(p['x'] as String), int.parse(p['y'] as String)))
          .where((d) => d.$1 != 0 || d.$2 != 0)
          .toList();
    }

    test(
        'window size / canvas scale changes do not accelerate or decelerate deltas',
        () async {
      final enabled = false.obs;
      final model = createModel(enabled: enabled, sensitivity: 1.0);
      addTearDown(model.dispose);

      model.updateImageWidgetSize(const Size(800, 600));
      expect(model.setRelativeMouseMode(true), isTrue);
      await Future<void>.delayed(const Duration(milliseconds: 10));
      expect(model.enabled.value, isTrue);

      final deltasByWindowSize = <Size, List<(int, int)>>{};
      var anchor = const Offset(150, 150);

      for (final windowSize in const [
        Size(800, 600),
        Size(1920, 1080),
        Size(320, 240),
      ]) {
        model.updateImageWidgetSize(windowSize);
        // Set initial pointer baseline inside the widget without recenter edge trigger.
        anchor = Offset(windowSize.width / 2, windowSize.height / 2);
        model.markRecenterPending(centerLocal: anchor);
        expect(model.handleRelativeMouseMove(anchor), isTrue);

        deltasByWindowSize[windowSize] =
            await collectEmittedRelativeMoves(() async {
          model.handleRelativeMouseMove(anchor + const Offset(12.0, -7.0));
        });
      }

      expect(deltasByWindowSize[const Size(800, 600)], [(12, -7)]);
      expect(deltasByWindowSize[const Size(1920, 1080)], [(12, -7)]);
      expect(deltasByWindowSize[const Size(320, 240)], [(12, -7)]);

      // Sensitivity scales deltas independently of window size.
      model.sensitivity = 0.2;
      model.markRecenterPending(centerLocal: const Offset(160, 120));
      model.handleRelativeMouseMove(const Offset(160, 120));
      final scaledMoves = await collectEmittedRelativeMoves(() async {
        model.handleRelativeMouseMove(const Offset(170, 125));
      });
      expect(scaledMoves, [(2, 1)]);
    });

    test(
        'recenter warp arrival within recenterDistanceThreshold does not emit jump delta',
        () async {
      final enabled = false.obs;
      final model = createModel(enabled: enabled, sensitivity: 1.0);
      addTearDown(model.dispose);

      const center = Offset(400, 300);
      model.updateImageWidgetSize(const Size(800, 600));
      expect(model.setRelativeMouseMode(true), isTrue);
      await Future<void>.delayed(const Duration(milliseconds: 10));
      expect(model.enabled.value, isTrue);

      // Move near left edge.
      model.markRecenterPending(centerLocal: const Offset(100, 100));
      model.handleRelativeMouseMove(const Offset(100, 100));
      final initialMoves = await collectEmittedRelativeMoves(() async {
        model.handleRelativeMouseMove(const Offset(40, 60));
      });
      expect(initialMoves, [(-60, -40)]);

      // Simulate recenter warp pending toward center and warp arrival within
      // RelativeMouseModel.recenterDistanceThreshold (2.0 logical px).
      model.markRecenterPending(centerLocal: center);
      expect(model.isAwaitingRecenterArrival, isTrue);

      final warpOffset = center +
          const Offset(
            RelativeMouseModel.recenterDistanceThreshold * 0.6,
            -RelativeMouseModel.recenterDistanceThreshold * 0.6,
          );
      final afterWarpMoves = await collectEmittedRelativeMoves(() async {
        model.handleRelativeMouseMove(warpOffset);
      });
      expect(model.isAwaitingRecenterArrival, isFalse);
      // Must NOT emit a (+361, +239) jump from (40, 60) -> ~center.
      expect(afterWarpMoves, isEmpty);

      // Next real user move is measured from the absorbed warp arrival position.
      final postWarpMoves = await collectEmittedRelativeMoves(() async {
        model.handleRelativeMouseMove(warpOffset + const Offset(15.0, -9.0));
      });
      expect(postWarpMoves, [(15, -9)]);
    });
  });
}
