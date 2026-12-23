import 'dart:convert';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show SessionID;
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart' hide Display;
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/shortcut_model.dart';
import 'package:flutter_hbb/utils/relative_mouse_accumulator.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _TestRustdeskImpl extends Fake implements RustdeskImpl {
  final List<Map<String, dynamic>> sentMousePayloads = [];

  @override
  Future<void> sessionSendMouse({
    required UuidValue sessionId,
    required String msg,
    dynamic hint,
  }) async {
    sentMousePayloads.add(jsonDecode(msg) as Map<String, dynamic>);
  }

  @override
  Future<void> sessionSetCursorLockState({
    required UuidValue sessionId,
    required bool configured,
    required bool suspended,
    required bool relativeActive,
    dynamic hint,
  }) async {}

  @override
  Future<void> mainEmergencyReleaseCursorLock({dynamic hint}) async {}

  @override
  int versionToNumber({required String v, dynamic hint}) {
    final parts = v.split('.').map((p) => int.tryParse(p) ?? 0).toList();
    final major = parts.isNotEmpty ? parts[0] : 0;
    final minor = parts.length > 1 ? parts[1] : 0;
    final patch = parts.length > 2 ? parts[2] : 0;
    return major * 1000000 + minor * 1000 + patch;
  }

  @override
  Future<String?> sessionGetViewStyle({
    required UuidValue sessionId,
    dynamic hint,
  }) async =>
      kRemoteViewStyleOriginal;

  @override
  Future<String?> sessionGetScrollStyle({
    required UuidValue sessionId,
    dynamic hint,
  }) async =>
      kRemoteScrollStyleAuto;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  bool mainCurrentIsWayland({dynamic hint}) => false;

  @override
  bool mainSetCursorPosition({required int x, required int y, dynamic hint}) =>
      true;

  @override
  Future<void> sessionInputKey({
    required UuidValue sessionId,
    required String name,
    required bool down,
    required bool press,
    required bool alt,
    required bool ctrl,
    required bool shift,
    required bool command,
    dynamic hint,
  }) async {}
}

class _TestSession extends Fake implements FFI {
  @override
  bool closed = false;
  @override
  final String id = 'reengage-test-peer';
  @override
  final SessionID sessionId = const Uuid().v4obj();
  @override
  late final FfiModel ffiModel = FfiModel(WeakReference(this));
  @override
  late final CanvasModel canvasModel = CanvasModel(WeakReference(this));
  @override
  late ShortcutModel shortcutModel;
  @override
  ConnType connType = ConnType.defaultConn;
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('RelativeMouseAccumulator alternating +/-0.3px has zero net drift', () {
    final acc = RelativeMouseAccumulator(sensitivity: 1.0);
    for (var i = 0; i < 100; i++) {
      expect(acc.add(0.3, -0.3, maxDelta: 10000), isNull);
      expect(acc.add(-0.3, 0.3, maxDelta: 10000), isNull);
    }
    expect(acc.fracX, closeTo(0.0, 1e-9));
    expect(acc.fracY, closeTo(0.0, 1e-9));

    // Accumulating +0.3px at 1.0x preserves total displacement (emitted + fracX == 3.0)
    // without losing sub-pixel energy to IEEE-754 representation (10 * 0.3 == 2.9999999999999999).
    var emitted = 0;
    for (var i = 0; i < 10; i++) {
      final d = acc.add(0.3, 0.0, maxDelta: 10000);
      if (d != null) emitted += d.x;
    }
    expect(emitted + acc.fracX, closeTo(3.0, 1e-9));
    // Next +0.3px crosses integer threshold cleanly.
    final next = acc.add(0.3, 0.0, maxDelta: 10000);
    expect(next, const RelativeMouseDelta(1, 0));
    expect(emitted + next!.x + acc.fracX, closeTo(3.3, 1e-9));
  });

  test('CanvasModel tracks multi-window DPI transitions 100% -> 125% -> 150% -> 200%',
      () async {
    final binding = _TestRustdeskImpl();
    platformFFI.setBindingForTesting(binding);
    final session = _TestSession();
    session.shortcutModel = ShortcutModel(WeakReference(session));
    session.ffiModel.pi.isSet.value = true;
    session.ffiModel.pi.displays.add(Display()
      ..width = 1920
      ..height = 1080);

    addTearDown(() {
      session.closed = true;
      session.ffiModel.dispose();
    });

    for (final dpr in [1.0, 1.25, 1.5, 2.0]) {
      await session.canvasModel.updateViewStyle(
        windowClientSize: const ui.Size(1280, 720),
        devicePixelRatio: dpr,
        refreshMousePos: false,
        notify: false,
      );
      expect(session.canvasModel.devicePixelRatio, dpr);
      expect(session.canvasModel.cachedWindowClientSize, const ui.Size(1280, 720));
    }

    // Parameterless updateViewStyle preserves the per-window DPI (does not revert to ui.window).
    await session.canvasModel.updateViewStyle(
      refreshMousePos: false,
      notify: false,
    );
    expect(session.canvasModel.devicePixelRatio, 2.0);
  });

  test(
      'click-to-reengage in relative mouse mode must suppress matching PointerUp even if PointerMove fires before release',
      () async {
    final binding = _TestRustdeskImpl();
    platformFFI.setBindingForTesting(binding);
    final session = _TestSession();
    session.shortcutModel = ShortcutModel(WeakReference(session));
    session.ffiModel.setPermissions({'keyboard': true});
    session.ffiModel.pi.platform = kPeerPlatformWindows;
    session.ffiModel.pi.version = '1.4.5';

    final input = InputModel(WeakReference(session));
    addTearDown(() {
      session.closed = true;
      input.disposeRelativeMouseMode();
      session.ffiModel.dispose();
    });

    input.updateImageWidgetSize(const ui.Size(1280, 720));
    input.updateRemoteVideoRect(const ui.Rect.fromLTWH(0, 28, 1280, 692));
    await input.cursorLock.setRelativeMouseMode(true, showHint: false);
    await input.cursorLock.tempUnlock(reason: 'ctrl_alt', showHint: false);
    expect(input.lockSuspended.value, isTrue);

    binding.sentMousePayloads.clear();

    const pointerId = 7;
    // 1. Click down inside video rect re-engages lock and suppresses mousedown.
    input.onPointDownImage(const PointerDownEvent(
      pointer: pointerId,
      kind: ui.PointerDeviceKind.mouse,
      position: ui.Offset(300, 300),
      buttons: kPrimaryMouseButton,
    ));
    expect(input.lockSuspended.value, isFalse);

    // 2. Micro-movement while button is still held before release.
    input.onPointMoveImage(const PointerMoveEvent(
      pointer: pointerId,
      kind: ui.PointerDeviceKind.mouse,
      position: ui.Offset(301, 300),
      delta: ui.Offset(1, 0),
      buttons: kPrimaryMouseButton,
    ));

    // 3. Releasing the re-engage click must NOT emit an unmatched mouseup.
    input.onPointUpImage(const PointerUpEvent(
      pointer: pointerId,
      kind: ui.PointerDeviceKind.mouse,
      position: ui.Offset(301, 300),
      buttons: kPrimaryMouseButton,
    ));

    final buttonEvents = binding.sentMousePayloads
        .where((p) => p['type'] == kMouseEventTypeDown || p['type'] == kMouseEventTypeUp)
        .toList();
    expect(buttonEvents, isEmpty);
  });

  testWidgets(
      'full-screen toolbar Overlay must pass pointer events through to remote canvas (no opaque MouseRegion wrapper)',
      (tester) async {
    int canvasDowns = 0;
    int canvasHovers = 0;
    int toolbarTaps = 0;

    Widget buildScene({required bool wrapOverlayInOpaqueMouseRegion}) {
      Widget overlay = Overlay(
        initialEntries: [
          OverlayEntry(
            builder: (_) => Stack(
              fit: StackFit.expand,
              children: [
                const IgnorePointer(child: SizedBox.expand()),
                Align(
                  alignment: Alignment.topCenter,
                  child: MouseRegion(
                    cursor: MouseCursor.defer,
                    child: GestureDetector(
                      behavior: HitTestBehavior.opaque,
                      onTap: () => toolbarTaps++,
                      child: const SizedBox(width: 80, height: 14),
                    ),
                  ),
                ),
              ],
            ),
          ),
        ],
      );
      if (wrapOverlayInOpaqueMouseRegion) {
        overlay = MouseRegion(
          cursor: MouseCursor.defer,
          child: overlay,
        );
      }
      return MaterialApp(
        home: SizedBox(
          width: 800,
          height: 600,
          child: Stack(
            children: [
              Listener(
                behavior: HitTestBehavior.opaque,
                onPointerDown: (_) => canvasDowns++,
                onPointerHover: (_) => canvasHovers++,
                child: const SizedBox.expand(),
              ),
              overlay,
            ],
          ),
        ),
      );
    }

    // Broken v3.2.6 pattern: MouseRegion(opaque default) around full-screen Overlay swallows all input.
    await tester.pumpWidget(buildScene(wrapOverlayInOpaqueMouseRegion: true));
    await tester.tapAt(const ui.Offset(400, 300));
    expect(canvasDowns, 0);

    // Fixed pattern: Overlay passes empty-area events straight through to the canvas while toolbar stays clickable.
    await tester.pumpWidget(buildScene(wrapOverlayInOpaqueMouseRegion: false));
    final gesture = await tester.createGesture(kind: ui.PointerDeviceKind.mouse);
    await gesture.addPointer(location: const ui.Offset(400, 300));
    await gesture.moveTo(const ui.Offset(420, 310));
    await tester.tapAt(const ui.Offset(400, 300));
    await tester.tapAt(const ui.Offset(400, 7));
    expect(canvasHovers, greaterThan(0));
    expect(canvasDowns, 1);
    expect(toolbarTaps, 1);

    // Source guard: remote_page.dart must not wrap the toolbar Overlay in a MouseRegion.
    final src = File('lib/desktop/pages/remote_page.dart').readAsStringSync();
    expect(
      RegExp(r'MouseRegion\s*\([^)]*Overlay\s*\(').hasMatch(src),
      isFalse,
      reason: 'remote_page.dart must not wrap full-screen toolbar Overlay in MouseRegion',
    );
  });
}
