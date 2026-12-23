import 'dart:math' as math;
import 'dart:ui';

import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/cursor_lock_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';

/// Models the Win32 `RemotoInputHost::configureLockAndRelative` physical
/// `ClipCursor` conversion (`ClientToScreen` + `dpiScale` + `GetClientRect`
/// intersection with >= 2px fallback).
Rect computePhysicalClipRect({
  required Rect logicalVideoRect,
  required Offset clientOriginScreenPx,
  required Size clientPhysicalSize,
  required double dpiScale,
}) {
  final clientLeft = clientOriginScreenPx.dx.roundToDouble();
  final clientTop = clientOriginScreenPx.dy.roundToDouble();
  final clientRight = clientLeft + clientPhysicalSize.width.roundToDouble();
  final clientBottom = clientTop + clientPhysicalSize.height.roundToDouble();

  final vLeft = clientLeft + (logicalVideoRect.left * dpiScale).roundToDouble();
  final vTop = clientTop + (logicalVideoRect.top * dpiScale).roundToDouble();
  final vRight =
      clientLeft + (logicalVideoRect.right * dpiScale).roundToDouble();
  final vBottom =
      clientTop + (logicalVideoRect.bottom * dpiScale).roundToDouble();

  final clipLeft = math.max(clientLeft, vLeft);
  final clipTop = math.max(clientTop, vTop);
  final clipRight = math.min(clientRight, vRight);
  final clipBottom = math.min(clientBottom, vBottom);

  if (clipRight - clipLeft < 2.0 || clipBottom - clipTop < 2.0) {
    return Rect.fromLTRB(clientLeft, clientTop, clientRight, clientBottom);
  }
  return Rect.fromLTRB(clipLeft, clipTop, clipRight, clipBottom);
}

void main() {
  group('computeRemoteVideoLockRect', () {
    test('normal window excludes letterbox and pillarbox margins', () {
      // Tabbed desktop window: 28px tab bar at top.
      const viewport = Rect.fromLTWH(0, kDesktopRemoteTabBarHeight, 1280, 692);

      // Pillarbox: 4:3 remote (1024x768) scaled to fit height 692 -> scale = 692/768.
      const pillarScale = 692.0 / 768.0;
      const pillarW = 1024 * pillarScale;
      final pillarOffsetX = (1280 - pillarW) / 2;
      final pillarRect = computeRemoteVideoLockRect(
        viewportRect: viewport,
        canvasX: pillarOffsetX,
        canvasY: 0,
        canvasScale: pillarScale,
        displayWidth: 1024,
        displayHeight: 768,
        scrollStyle: ScrollStyle.scrollauto,
      );
      expect(pillarRect.left, closeTo(pillarOffsetX, 1e-6));
      expect(pillarRect.top, kDesktopRemoteTabBarHeight);
      expect(pillarRect.right, closeTo(pillarOffsetX + pillarW, 1e-6));
      expect(pillarRect.bottom, viewport.bottom);
      expect(pillarRect.left, greaterThan(viewport.left));
      expect(pillarRect.right, lessThan(viewport.right));

      // Letterbox: ultrawide remote (2560x1080) scaled to width 1280 -> scale = 0.5, height = 540.
      const letterH = 1080 * 0.5;
      final letterOffsetY = (692 - letterH) / 2;
      final letterRect = computeRemoteVideoLockRect(
        viewportRect: viewport,
        canvasX: 0,
        canvasY: letterOffsetY,
        canvasScale: 0.5,
        displayWidth: 2560,
        displayHeight: 1080,
        scrollStyle: ScrollStyle.scrollauto,
      );
      expect(letterRect.left, 0);
      expect(letterRect.top, closeTo(viewport.top + letterOffsetY, 1e-6));
      expect(letterRect.right, 1280);
      expect(letterRect.bottom,
          closeTo(viewport.top + letterOffsetY + letterH, 1e-6));
      expect(letterRect.top, greaterThan(viewport.top));
      expect(letterRect.bottom, lessThan(viewport.bottom));
    });

    test('maximized window and fullscreen window compute exact client rects',
        () {
      // Maximized tabbed window on 1920x1080 monitor (tab bar visible, no borders).
      const maximizedViewport =
          Rect.fromLTWH(0, kDesktopRemoteTabBarHeight, 1920, 1052);
      const maxScale = 1052.0 / 1080.0;
      final maxVideoW = 1920 * maxScale;
      final maxOffsetX = (1920 - maxVideoW) / 2;
      final maxRect = computeRemoteVideoLockRect(
        viewportRect: maximizedViewport,
        canvasX: maxOffsetX,
        canvasY: 0,
        canvasScale: maxScale,
        displayWidth: 1920,
        displayHeight: 1080,
        scrollStyle: ScrollStyle.scrollauto,
      );
      expect(maxRect.top, kDesktopRemoteTabBarHeight);
      expect(maxRect.bottom, 1080);
      expect(maxRect.left, closeTo(maxOffsetX, 1e-6));
      expect(maxRect.right, closeTo(maxOffsetX + maxVideoW, 1e-6));

      // Fullscreen window fills entire 1920x1080 client area from (0, 0).
      const fullscreenViewport = Rect.fromLTWH(0, 0, 1920, 1080);
      final fsRect = computeRemoteVideoLockRect(
        viewportRect: fullscreenViewport,
        canvasX: 0,
        canvasY: 0,
        canvasScale: 1.0,
        displayWidth: 1920,
        displayHeight: 1080,
        scrollStyle: ScrollStyle.scrollauto,
      );
      expect(fsRect, fullscreenViewport);
    });

    test('shrunk window scales and bounds lock rect strictly inside viewport',
        () {
      const shrunkViewport =
          Rect.fromLTWH(0, kDesktopRemoteTabBarHeight, 320, 212);
      // 1920x1080 scaled into 320x212 -> width-limited scale = 320 / 1920 = 1/6.
      const scale = 320.0 / 1920.0;
      const videoH = 1080.0 * scale; // 180.0
      const offsetY = (212.0 - videoH) / 2.0; // 16.0

      final rect = computeRemoteVideoLockRect(
        viewportRect: shrunkViewport,
        canvasX: 0,
        canvasY: offsetY,
        canvasScale: scale,
        displayWidth: 1920,
        displayHeight: 1080,
        scrollStyle: ScrollStyle.scrollauto,
      );

      expect(rect.left, 0);
      expect(rect.right, 320);
      expect(rect.top, closeTo(kDesktopRemoteTabBarHeight + offsetY, 1e-6));
      expect(
          rect.bottom, closeTo(kDesktopRemoteTabBarHeight + offsetY + videoH, 1e-6));
      expect(rect.height, closeTo(180.0, 1e-6));
    });

    test(
        'scrollbar / overflowing viewport clamps strictly to viewportRect for non-scrollauto',
        () {
      const viewport = Rect.fromLTWH(0, kDesktopRemoteTabBarHeight, 800, 600);

      for (final style in [ScrollStyle.scrollbar, ScrollStyle.scrolledge]) {
        final rect = computeRemoteVideoLockRect(
          viewportRect: viewport,
          canvasX: -120,
          canvasY: -80,
          canvasScale: 1.5,
          displayWidth: 1920,
          displayHeight: 1080,
          scrollStyle: style,
        );
        expect(rect, viewport, reason: 'overflowing $style clamps to viewport');
      }

      // Even in scrollauto, negative/overflowing canvas offsets are clipped to viewportRect.
      final autoOverflow = computeRemoteVideoLockRect(
        viewportRect: viewport,
        canvasX: -50,
        canvasY: -30,
        canvasScale: 1.0,
        displayWidth: 1200,
        displayHeight: 900,
        scrollStyle: ScrollStyle.scrollauto,
      );
      expect(autoOverflow, viewport);
    });

    test('degenerate inputs fall back safely to viewportRect', () {
      const viewport = Rect.fromLTWH(0, 28, 800, 572);

      // Off-screen / <2px overlap falls back to viewportRect.
      expect(
        computeRemoteVideoLockRect(
          viewportRect: viewport,
          canvasX: 799.0,
          canvasY: 0,
          canvasScale: 1.0,
          displayWidth: 100,
          displayHeight: 100,
          scrollStyle: ScrollStyle.scrollauto,
        ),
        viewport,
      );

      // Invalid display size or scale falls back to viewportRect.
      expect(
        computeRemoteVideoLockRect(
          viewportRect: viewport,
          canvasX: 10,
          canvasY: 10,
          canvasScale: 0,
          displayWidth: 1920,
          displayHeight: 1080,
          scrollStyle: ScrollStyle.scrollauto,
        ),
        viewport,
      );
    });
  });

  group('Multi-monitor high-DPI physical lock rect invariants', () {
    for (final (dpiPercent, dpiScale, monitorOriginPx) in [
      (100, 1.0, const Offset(0, 0)),
      (125, 1.25, const Offset(1920, 0)),
      (150, 1.5, const Offset(3840, 120)),
      (200, 2.0, const Offset(-3840, 0)),
    ]) {
      test(
          'DPI $dpiPercent% ($dpiScale) keeps physical clip rect inside client bounds',
          () {
        // Logical client area: 1200x800 with 28px tab bar at top.
        const logicalClientSize = Size(1200, 800);
        final clientPhysicalSize = Size(
          (logicalClientSize.width * dpiScale).roundToDouble(),
          (logicalClientSize.height * dpiScale).roundToDouble(),
        );
        final viewport = Rect.fromLTWH(
          0,
          kDesktopRemoteTabBarHeight,
          logicalClientSize.width,
          logicalClientSize.height - kDesktopRemoteTabBarHeight,
        );

        // Remote 1920x1080 in adaptive fit inside viewport.
        final scaleX = viewport.width / 1920.0;
        final scaleY = viewport.height / 1080.0;
        final fitScale = math.min(scaleX, scaleY);
        final videoW = 1920.0 * fitScale;
        final videoH = 1080.0 * fitScale;
        final offsetX = (viewport.width - videoW) / 2.0;
        final offsetY = (viewport.height - videoH) / 2.0;

        final logicalLockRect = computeRemoteVideoLockRect(
          viewportRect: viewport,
          canvasX: offsetX,
          canvasY: offsetY,
          canvasScale: fitScale,
          displayWidth: 1920,
          displayHeight: 1080,
          scrollStyle: ScrollStyle.scrollauto,
        );

        final physicalClientRect = Rect.fromLTWH(
          monitorOriginPx.dx,
          monitorOriginPx.dy,
          clientPhysicalSize.width,
          clientPhysicalSize.height,
        );
        final physicalClip = computePhysicalClipRect(
          logicalVideoRect: logicalLockRect,
          clientOriginScreenPx: monitorOriginPx,
          clientPhysicalSize: clientPhysicalSize,
          dpiScale: dpiScale,
        );

        // Never exceeds physical client area (ClientToScreen + GetClientRect).
        expect(physicalClip.left, greaterThanOrEqualTo(physicalClientRect.left));
        expect(physicalClip.top, greaterThanOrEqualTo(physicalClientRect.top));
        expect(
            physicalClip.right, lessThanOrEqualTo(physicalClientRect.right));
        expect(
            physicalClip.bottom, lessThanOrEqualTo(physicalClientRect.bottom));

        // Tab bar is excluded in physical pixels too.
        final physicalTabBarBottom =
            monitorOriginPx.dy + (kDesktopRemoteTabBarHeight * dpiScale).round();
        expect(physicalClip.top, greaterThanOrEqualTo(physicalTabBarBottom));

        // Never shrinks below fallback minimum.
        expect(physicalClip.width, greaterThanOrEqualTo(2.0));
        expect(physicalClip.height, greaterThanOrEqualTo(2.0));
        expect(
          physicalClip.width,
          closeTo((videoW * dpiScale).roundToDouble(), 2.0),
        );
        expect(
          physicalClip.height,
          closeTo((videoH * dpiScale).roundToDouble(), 2.0),
        );
      });
    }
  });
}
