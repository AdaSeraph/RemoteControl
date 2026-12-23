import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';
import 'package:get/get.dart';

import '../common.dart';
import '../consts.dart';
import '../utils/relative_mouse_accumulator.dart';
import '../utils/remoto_i18n.dart';
import 'model.dart';
import 'platform_model.dart';

/// Clamps a mouse sensitivity value to `[0.2, 3.0]`, returning `1.0` for
/// non-finite values.
double clampMouseSensitivity(double value) =>
    RelativeMouseAccumulator.clampSensitivity(value);

/// Parses a persisted sensitivity string if and only if it is finite and within
/// `[0.2, 3.0]`. Returns `null` when unset or invalid so caller can fall back.
double? parseMouseSensitivity(String? raw) {
  if (raw == null) return null;
  final trimmed = raw.trim();
  if (trimmed.isEmpty) return null;
  final parsed = double.tryParse(trimmed);
  if (parsed == null || !parsed.isFinite) return null;
  if (parsed < kMinRelativeMouseSensitivity ||
      parsed > kMaxRelativeMouseSensitivity) {
    return null;
  }
  return parsed;
}

/// Computes the remote video lock rect in Flutter logical client coordinates.
///
/// The returned rect is always bounded by [viewportRect] so OS cursor clipping
/// never leaks onto the tab bar, window borders, title bar, or letterbox bars.
Rect computeRemoteVideoLockRect({
  required Rect viewportRect,
  required double canvasX,
  required double canvasY,
  required double canvasScale,
  required int displayWidth,
  required int displayHeight,
  required ScrollStyle scrollStyle,
}) {
  if (viewportRect.isEmpty ||
      viewportRect.width < 2.0 ||
      viewportRect.height < 2.0 ||
      displayWidth <= 0 ||
      displayHeight <= 0 ||
      !canvasScale.isFinite ||
      canvasScale <= 0) {
    return viewportRect;
  }

  final videoWidth = displayWidth * canvasScale;
  final videoHeight = displayHeight * canvasScale;
  final fitsViewport = videoWidth <= viewportRect.width + 0.5 &&
      videoHeight <= viewportRect.height + 0.5;

  if (scrollStyle != ScrollStyle.scrollauto && !fitsViewport) {
    return viewportRect;
  }

  final left = math.max(viewportRect.left, viewportRect.left + canvasX);
  final top = math.max(viewportRect.top, viewportRect.top + canvasY);
  final right = math.min(
    viewportRect.right,
    viewportRect.left + canvasX + videoWidth,
  );
  final bottom = math.min(
    viewportRect.bottom,
    viewportRect.top + canvasY + videoHeight,
  );

  if (right - left < 2.0 || bottom - top < 2.0) {
    return viewportRect;
  }
  return Rect.fromLTRB(left, top, right, bottom);
}

enum CursorLockKeyOutcome {
  none,
  consume,
  passthrough,
}

typedef CursorLockWindowFocusCallback = void Function(bool focused);
typedef CursorLockWindowBoundsCallback = void Function(
    double dpiScale, int clientWidth, int clientHeight);

/// Platform adapter abstracting Win32 `org.remoto.control/input_host`,
/// Rust FRB lock state sync, config persistence, and UI hint emission so
/// [CursorLockModel] is deterministic and unit-testable without a live HWND.
abstract class CursorLockPlatformAdapter {
  bool get isWindowsNativeHost;

  Future<Map<String, dynamic>?> configureLockAndRelative({
    required String sessionId,
    required bool lockActive,
    required bool relativeActive,
    required bool rawInputActive,
    required bool hideLocalCursor,
    required double sensitivity,
    required double videoLeft,
    required double videoTop,
    required double videoRight,
    required double videoBottom,
    required bool recenterOnEngage,
  });

  Future<void> releaseLockImmediately({required String reason});

  Future<void> updateVideoRect({
    required double videoLeft,
    required double videoTop,
    required double videoRight,
    required double videoBottom,
  });

  Future<Map<String, dynamic>?> getClientMetrics();

  void syncCursorLockState({
    required SessionID sessionId,
    required bool configured,
    required bool suspended,
    required bool relativeActive,
  });

  void emergencyReleaseCursorLock();

  Future<String?> getPeerOption(SessionID sessionId, String key);

  Future<void> setPeerOption(SessionID sessionId, String key, String value);

  String getUserDefaultOption(String key);

  void notifyHint(String message);

  VoidCallback registerWindowCallbacks({
    required CursorLockWindowFocusCallback onFocusChanged,
    required CursorLockWindowBoundsCallback onBoundsOrDpiChanged,
  });
}

class _WindowHostListenerEntry {
  final CursorLockWindowFocusCallback onFocusChanged;
  final CursorLockWindowBoundsCallback onBoundsOrDpiChanged;

  _WindowHostListenerEntry(this.onFocusChanged, this.onBoundsOrDpiChanged);
}

class DefaultCursorLockPlatformAdapter implements CursorLockPlatformAdapter {
  static const MethodChannel _channel =
      MethodChannel('org.remoto.control/input_host');
  static bool _handlerRegistered = false;
  static final List<_WindowHostListenerEntry> _listeners = [];

  static void _ensureHandlerRegistered() {
    if (_handlerRegistered || isWeb) return;
    _handlerRegistered = true;
    _channel.setMethodCallHandler((call) async {
      final args = call.arguments as Map<dynamic, dynamic>?;
      if (call.method == 'onWindowFocusChanged') {
        final focused = args?['focused'] == true;
        for (final entry in List<_WindowHostListenerEntry>.from(_listeners)) {
          entry.onFocusChanged(focused);
        }
      } else if (call.method == 'onWindowBoundsOrDpiChanged') {
        final dpiScale = (args?['dpiScale'] as num?)?.toDouble() ?? 1.0;
        final width = (args?['clientWidth'] as num?)?.toInt() ?? 0;
        final height = (args?['clientHeight'] as num?)?.toInt() ?? 0;
        for (final entry in List<_WindowHostListenerEntry>.from(_listeners)) {
          entry.onBoundsOrDpiChanged(dpiScale, width, height);
        }
      }
      return null;
    });
  }

  @override
  bool get isWindowsNativeHost => isWindows && !isWeb;

  @override
  Future<Map<String, dynamic>?> configureLockAndRelative({
    required String sessionId,
    required bool lockActive,
    required bool relativeActive,
    required bool rawInputActive,
    required bool hideLocalCursor,
    required double sensitivity,
    required double videoLeft,
    required double videoTop,
    required double videoRight,
    required double videoBottom,
    required bool recenterOnEngage,
  }) async {
    if (!isWindowsNativeHost) return null;
    try {
      return await _channel.invokeMapMethod<String, dynamic>(
        'configureLockAndRelative',
        {
          'sessionId': sessionId,
          'lockActive': lockActive,
          'relativeActive': relativeActive,
          'rawInputActive': rawInputActive,
          'hideLocalCursor': hideLocalCursor,
          'sensitivity': sensitivity,
          'videoLeft': videoLeft,
          'videoTop': videoTop,
          'videoRight': videoRight,
          'videoBottom': videoBottom,
          'recenterOnEngage': recenterOnEngage,
        },
      );
    } on MissingPluginException {
      return null;
    } catch (e) {
      debugPrint('[CursorLock] configureLockAndRelative failed: $e');
      return null;
    }
  }

  @override
  Future<void> releaseLockImmediately({required String reason}) async {
    if (!isWindowsNativeHost) return;
    try {
      await _channel.invokeMethod<void>(
        'releaseLockImmediately',
        {'reason': reason},
      );
    } on MissingPluginException {
      // Ignore in tests or non-host environments.
    } catch (e) {
      debugPrint('[CursorLock] releaseLockImmediately failed: $e');
    }
  }

  @override
  Future<void> updateVideoRect({
    required double videoLeft,
    required double videoTop,
    required double videoRight,
    required double videoBottom,
  }) async {
    if (!isWindowsNativeHost) return;
    try {
      await _channel.invokeMethod<void>(
        'updateVideoRect',
        {
          'videoLeft': videoLeft,
          'videoTop': videoTop,
          'videoRight': videoRight,
          'videoBottom': videoBottom,
        },
      );
    } on MissingPluginException {
      // Ignore in tests or non-host environments.
    } catch (e) {
      debugPrint('[CursorLock] updateVideoRect failed: $e');
    }
  }

  @override
  Future<Map<String, dynamic>?> getClientMetrics() async {
    if (!isWindowsNativeHost) return null;
    try {
      return await _channel.invokeMapMethod<String, dynamic>(
        'getClientMetrics',
      );
    } on MissingPluginException {
      return null;
    } catch (e) {
      debugPrint('[CursorLock] getClientMetrics failed: $e');
      return null;
    }
  }

  @override
  void syncCursorLockState({
    required SessionID sessionId,
    required bool configured,
    required bool suspended,
    required bool relativeActive,
  }) {
    if (isWeb) return;
    try {
      bind.sessionSetCursorLockState(
        sessionId: sessionId,
        configured: configured,
        suspended: suspended,
        relativeActive: relativeActive,
      );
    } catch (e) {
      debugPrint('[CursorLock] syncCursorLockState failed: $e');
    }
  }

  @override
  void emergencyReleaseCursorLock() {
    if (isWeb) return;
    try {
      bind.mainEmergencyReleaseCursorLock();
    } catch (e) {
      debugPrint('[CursorLock] emergencyReleaseCursorLock failed: $e');
    }
  }

  @override
  Future<String?> getPeerOption(SessionID sessionId, String key) async {
    try {
      return await bind.sessionGetPeerOption(sessionId: sessionId, name: key);
    } catch (e) {
      debugPrint('[CursorLock] getPeerOption($key) failed: $e');
      return null;
    }
  }

  @override
  Future<void> setPeerOption(
      SessionID sessionId, String key, String value) async {
    try {
      await bind.sessionPeerOption(
        sessionId: sessionId,
        name: key,
        value: value,
      );
    } catch (e) {
      debugPrint('[CursorLock] setPeerOption($key) failed: $e');
    }
  }

  @override
  String getUserDefaultOption(String key) {
    try {
      return bind.mainGetUserDefaultOption(key: key);
    } catch (e) {
      debugPrint('[CursorLock] getUserDefaultOption($key) failed: $e');
      return '';
    }
  }

  @override
  void notifyHint(String message) {
    if (message.isEmpty) return;
    try {
      showToast(message, alignment: Alignment.center);
    } catch (e) {
      debugPrint('[CursorLock] notifyHint failed: $e');
    }
  }

  @override
  VoidCallback registerWindowCallbacks({
    required CursorLockWindowFocusCallback onFocusChanged,
    required CursorLockWindowBoundsCallback onBoundsOrDpiChanged,
  }) {
    if (!isWindowsNativeHost) {
      return () {};
    }
    _ensureHandlerRegistered();
    final entry =
        _WindowHostListenerEntry(onFocusChanged, onBoundsOrDpiChanged);
    _listeners.add(entry);
    return () {
      _listeners.remove(entry);
    };
  }
}

/// Session-scoped cursor lock & relative mouse state machine.
///
/// New sessions always start with `cursorLockEnabled = false`,
/// `relativeMouseMode = false`, and `lockSuspended = false`.
class CursorLockModel {
  final SessionID sessionId;
  final CursorLockPlatformAdapter _adapter;
  final bool Function() _keyboardPerm;
  final bool Function() _isViewOnly;
  final bool Function() _isViewCamera;
  final bool Function()? _isRelativeSupported;
  final VoidCallback? _releaseRemoteModifiers;
  final ValueChanged<double>? _onSensitivityChanged;
  final VoidCallback? _onStateChanged;
  final void Function(bool wasRelative)? _onPermanentDisable;
  CursorLockWindowBoundsCallback? onHostBoundsOrDpiChanged;

  /// User-configured lock toggle. Remains `true` during temporary unlock
  /// (`Ctrl+Alt`), system hotkey pass-through, or window blur.
  final RxBool cursorLockEnabled = false.obs;

  /// Relative mouse mode toggle (auto-enables [cursorLockEnabled] when ON).
  final RxBool relativeMouseMode = false.obs;

  /// `true` while lock is temporarily suspended and waiting for a canvas click.
  final RxBool lockSuspended = false.obs;

  /// Current host window focus state.
  final RxBool windowFocused = true.obs;

  /// Whether pointer is inside the remote video region.
  final RxBool pointerInsideRemoteArea = false.obs;

  /// Effective mouse sensitivity in `[0.2, 3.0]`.
  final RxDouble mouseSensitivity = kDefaultRelativeMouseSensitivity.obs;

  bool _hasPeerSensitivityOverride = false;
  Rect _videoRect = Rect.zero;
  bool _disposed = false;
  VoidCallback? _unregisterWindowCallbacks;

  // Ctrl+Alt vs Ctrl+Alt+L vs Ctrl+Alt+Shift+* vs AltGr chord tracking.
  bool _ctrlAltChordArmed = false;
  bool _ctrlAltChordTainted = false;
  bool _blockedLKeyDown = false;

  CursorLockModel({
    required this.sessionId,
    required bool Function() keyboardPerm,
    required bool Function() isViewOnly,
    required bool Function() isViewCamera,
    bool Function()? isRelativeSupported,
    VoidCallback? releaseRemoteModifiers,
    ValueChanged<double>? onSensitivityChanged,
    VoidCallback? onStateChanged,
    void Function(bool wasRelative)? onPermanentDisable,
    this.onHostBoundsOrDpiChanged,
    CursorLockPlatformAdapter? adapter,
  })  : _keyboardPerm = keyboardPerm,
        _isViewOnly = isViewOnly,
        _isViewCamera = isViewCamera,
        _isRelativeSupported = isRelativeSupported,
        _releaseRemoteModifiers = releaseRemoteModifiers,
        _onSensitivityChanged = onSensitivityChanged,
        _onStateChanged = onStateChanged,
        _onPermanentDisable = onPermanentDisable,
        _adapter = adapter ?? DefaultCursorLockPlatformAdapter() {
    _unregisterWindowCallbacks = _adapter.registerWindowCallbacks(
      onFocusChanged: (focused) {
        if (_disposed) return;
        if (!focused) {
          suspendByBlurOrTabSwitch(reason: 'host_focus_lost');
        } else {
          onWindowFocus();
        }
      },
      onBoundsOrDpiChanged: (dpiScale, clientWidth, clientHeight) {
        if (_disposed) return;
        onHostBoundsOrDpiChanged?.call(dpiScale, clientWidth, clientHeight);
      },
    );
  }

  bool get isDisposed => _disposed;
  bool get hasPeerSensitivityOverride => _hasPeerSensitivityOverride;
  Rect get videoRect => _videoRect;
  bool get isWindowsNativeHost => _adapter.isWindowsNativeHost;
  bool get rawInputActive =>
      _adapter.isWindowsNativeHost &&
      isActivelyLocked &&
      relativeMouseMode.value;

  bool get isActivelyLocked =>
      !_disposed &&
      cursorLockEnabled.value &&
      !lockSuspended.value &&
      windowFocused.value &&
      pointerInsideRemoteArea.value &&
      _keyboardPerm() &&
      !_isViewOnly() &&
      !_isViewCamera();

  Future<void> loadSensitivity() async {
    if (_disposed) return;
    final peerRaw =
        await _adapter.getPeerOption(sessionId, kKeyRelativeMouseSensitivity);
    if (_disposed) return;
    final peerValue = parseMouseSensitivity(peerRaw);
    _hasPeerSensitivityOverride = peerValue != null;
    final globalValue = parseMouseSensitivity(
      _adapter.getUserDefaultOption(kKeyRelativeMouseSensitivity),
    );
    final resolved =
        peerValue ?? globalValue ?? kDefaultRelativeMouseSensitivity;
    _applySensitivity(resolved);
  }

  Future<void> reloadGlobalSensitivityIfNoPeerOverride() async {
    if (_disposed) return;
    final peerRaw =
        await _adapter.getPeerOption(sessionId, kKeyRelativeMouseSensitivity);
    if (_disposed) return;
    final peerValue = parseMouseSensitivity(peerRaw);
    if (peerValue != null) {
      _hasPeerSensitivityOverride = true;
      return;
    }
    _hasPeerSensitivityOverride = false;
    final globalValue = parseMouseSensitivity(
      _adapter.getUserDefaultOption(kKeyRelativeMouseSensitivity),
    );
    final resolved = globalValue ?? kDefaultRelativeMouseSensitivity;
    if ((mouseSensitivity.value - resolved).abs() > 1e-6) {
      _applySensitivity(resolved);
      if (isActivelyLocked && relativeMouseMode.value) {
        await _syncNativeState(recenterOnEngage: false);
      }
    }
  }

  Future<void> setMouseSensitivity(double value, {bool persist = true}) async {
    if (_disposed) return;
    final clamped = clampMouseSensitivity(value);
    _applySensitivity(clamped);
    if (persist) {
      _hasPeerSensitivityOverride = true;
      await _adapter.setPeerOption(
        sessionId,
        kKeyRelativeMouseSensitivity,
        clamped.toStringAsFixed(2),
      );
    }
    if (isActivelyLocked && relativeMouseMode.value) {
      await _syncNativeState(recenterOnEngage: false);
    }
  }

  void _applySensitivity(double value) {
    final clamped = clampMouseSensitivity(value);
    mouseSensitivity.value = clamped;
    _onSensitivityChanged?.call(clamped);
  }

  Future<bool> setCursorLockEnabled(bool value, {bool showHint = true}) async {
    if (_disposed) return false;
    if (value) {
      if (!_keyboardPerm() || _isViewOnly() || _isViewCamera()) {
        return false;
      }
      cursorLockEnabled.value = true;
      lockSuspended.value = false;
      pointerInsideRemoteArea.value = true;
      await _syncNativeState(recenterOnEngage: true);
      if (showHint) {
        _adapter.notifyHint(rt(
          '鼠标已锁定在远端画面内（Ctrl+Alt 临时解锁，Ctrl+Alt+L 关闭）',
          'Mouse locked to remote view (Ctrl+Alt temp unlock, Ctrl+Alt+L disable)',
        ));
      }
      return true;
    }
    await disableLockPermanently(reason: 'toggle_off', showHint: showHint);
    return true;
  }

  Future<void> toggleCursorLock({bool showHint = true}) async {
    await setCursorLockEnabled(!cursorLockEnabled.value, showHint: showHint);
  }

  Future<bool> setRelativeMouseMode(bool value, {bool showHint = true}) async {
    if (_disposed) return false;
    if (value) {
      if (!_keyboardPerm() || _isViewOnly() || _isViewCamera()) {
        return false;
      }
      if (_isRelativeSupported != null && !_isRelativeSupported!()) {
        return false;
      }
      if (!cursorLockEnabled.value) {
        cursorLockEnabled.value = true;
      }
      relativeMouseMode.value = true;
      lockSuspended.value = false;
      pointerInsideRemoteArea.value = true;
      await _syncNativeState(recenterOnEngage: true);
      if (showHint) {
        _adapter.notifyHint(rt(
          '已开启相对鼠标模式（Ctrl+Alt 临时解锁，Ctrl+Alt+L 关闭锁定）',
          'Relative mouse mode enabled (Ctrl+Alt temp unlock, Ctrl+Alt+L disable lock)',
        ));
      }
      return true;
    }

    // Disabling relative mode keeps cursorLockEnabled as-is so the user can
    // stay in absolute cursor lock or disable lock explicitly.
    relativeMouseMode.value = false;
    await _syncNativeState(recenterOnEngage: false);
    return true;
  }

  Future<void> tempUnlock({
    String reason = 'ctrl_alt',
    bool showHint = true,
  }) async {
    if (_disposed) return;
    if (!cursorLockEnabled.value && !relativeMouseMode.value) return;

    lockSuspended.value = true;
    _resetChordState();
    _releaseRemoteModifiers?.call();
    await _releaseNativeAndSync(reason: reason);
    if (showHint) {
      _adapter.notifyHint(rt(
        '鼠标已临时解锁，点击远端画面恢复锁定（Ctrl+Alt+L 彻底关闭）',
        'Cursor temporarily unlocked. Click remote view to re-lock (Ctrl+Alt+L to disable)',
      ));
    }
  }

  Future<void> suspendBySystemHotkey({String reason = 'system_hotkey'}) async {
    if (_disposed) return;
    _resetChordState();
    _releaseRemoteModifiers?.call();
    if (!cursorLockEnabled.value && !relativeMouseMode.value) {
      return;
    }
    lockSuspended.value = true;
    await _releaseNativeAndSync(reason: reason);
  }

  Future<void> suspendByBlurOrTabSwitch({
    String reason = 'blur_or_tab_switch',
  }) async {
    if (_disposed) return;
    if (reason.contains('blur') ||
        reason.contains('focus') ||
        reason.contains('minimize')) {
      windowFocused.value = false;
    }
    _resetChordState();
    if (cursorLockEnabled.value || relativeMouseMode.value) {
      _releaseRemoteModifiers?.call();
      if (cursorLockEnabled.value) {
        lockSuspended.value = true;
      }
      await _releaseNativeAndSync(reason: reason);
    }
  }

  void onWindowFocus() {
    if (_disposed) return;
    windowFocused.value = true;
    // Stay suspended on focus gain until the user clicks inside the remote video area.
    _syncRustLockState();
    _onStateChanged?.call();
    unawaited(reloadGlobalSensitivityIfNoPeerOverride());
  }

  /// Synchronously re-engages a suspended lock on canvas click and fires the
  /// native platform update. Returns `true` if a suspended lock was resumed.
  bool reengageOnCanvasClickSync() {
    if (_disposed) return false;
    if (!cursorLockEnabled.value || !lockSuspended.value) return false;
    if (!_keyboardPerm() || _isViewOnly() || _isViewCamera()) return false;

    windowFocused.value = true;
    pointerInsideRemoteArea.value = true;
    lockSuspended.value = false;
    unawaited(_syncNativeState(recenterOnEngage: relativeMouseMode.value));
    return true;
  }

  Future<bool> reengageOnCanvasClick() async {
    if (_disposed) return false;
    if (!cursorLockEnabled.value || !lockSuspended.value) return false;
    if (!_keyboardPerm() || _isViewOnly() || _isViewCamera()) return false;

    windowFocused.value = true;
    pointerInsideRemoteArea.value = true;
    lockSuspended.value = false;
    await _syncNativeState(recenterOnEngage: relativeMouseMode.value);
    return true;
  }

  Future<void> disableLockPermanently({
    String reason = 'disable_lock',
    bool showHint = true,
    bool releaseModifiers = false,
    bool preserveBlockedLKeyDown = false,
  }) async {
    if (_disposed) return;
    final wasConfigured = cursorLockEnabled.value ||
        relativeMouseMode.value ||
        lockSuspended.value;
    final wasRelative = relativeMouseMode.value;
    cursorLockEnabled.value = false;
    relativeMouseMode.value = false;
    lockSuspended.value = false;
    _resetChordState(preserveBlockedLKeyDown: preserveBlockedLKeyDown);
    if (releaseModifiers) {
      _releaseRemoteModifiers?.call();
    }
    _onPermanentDisable?.call(wasRelative);
    await _releaseNativeAndSync(reason: reason);
    if (wasConfigured && showHint) {
      _adapter.notifyHint(rt('鼠标锁定已关闭', 'Mouse lock disabled'));
    }
  }

  Future<void> onPermissionRevoked({bool showHint = true}) async {
    if (_disposed) return;
    final wasActive = cursorLockEnabled.value ||
        relativeMouseMode.value ||
        lockSuspended.value;
    final wasRelative = relativeMouseMode.value;
    cursorLockEnabled.value = false;
    relativeMouseMode.value = false;
    lockSuspended.value = false;
    _resetChordState();
    _onPermanentDisable?.call(wasRelative);
    await _releaseNativeAndSync(reason: 'permission_revoked');
    if (wasActive && showHint) {
      _adapter.notifyHint(rt(
        '权限已收回或会话不可控，已自动解除鼠标锁定',
        'Control permission lost; mouse lock released',
      ));
    }
  }

  void setPointerInsideRemoteArea(bool inside) {
    if (_disposed) return;
    if (pointerInsideRemoteArea.value == inside) return;
    pointerInsideRemoteArea.value = inside;
    unawaited(_syncNativeState(recenterOnEngage: false));
  }

  void updateVideoRect(Rect logicalRect) {
    if (_disposed) return;
    final changed = (_videoRect.left - logicalRect.left).abs() > 0.25 ||
        (_videoRect.top - logicalRect.top).abs() > 0.25 ||
        (_videoRect.right - logicalRect.right).abs() > 0.25 ||
        (_videoRect.bottom - logicalRect.bottom).abs() > 0.25;
    _videoRect = logicalRect;
    if (changed && isActivelyLocked) {
      unawaited(_adapter.updateVideoRect(
        videoLeft: _videoRect.left,
        videoTop: _videoRect.top,
        videoRight: _videoRect.right,
        videoBottom: _videoRect.bottom,
      ));
    }
  }

  static bool isSystemSwitchHotkey({
    required LogicalKeyboardKey logicalKey,
    required PhysicalKeyboardKey physicalKey,
    required bool ctrlPressed,
    required bool altPressed,
    required bool metaPressed,
    required bool altGraphPressed,
  }) {
    final isTab = logicalKey == LogicalKeyboardKey.tab ||
        physicalKey == PhysicalKeyboardKey.tab;
    final isD = logicalKey == LogicalKeyboardKey.keyD ||
        physicalKey == PhysicalKeyboardKey.keyD;
    return (isTab &&
            altPressed &&
            !ctrlPressed &&
            !metaPressed &&
            !altGraphPressed) ||
        (isTab && metaPressed && !ctrlPressed && !altPressed) ||
        (isD && metaPressed && !ctrlPressed && !altPressed);
  }

  /// Processes keyboard state for Input Source 2 system-hotkey pass-through and
  /// `Ctrl+Alt` / `Ctrl+Alt+L` / `Ctrl+Alt+Shift+*` / `AltGr` disambiguation.
  CursorLockKeyOutcome handleKeyState({
    required LogicalKeyboardKey logicalKey,
    required PhysicalKeyboardKey physicalKey,
    required bool isKeyDown,
    required bool isKeyUp,
    required bool isRepeat,
    required bool ctrlPressed,
    required bool altPressed,
    required bool shiftPressed,
    required bool metaPressed,
    required bool altGraphPressed,
    bool isSyntheticAltGrCtrl = false,
  }) {
    if (_disposed) return CursorLockKeyOutcome.none;

    final isL = logicalKey == LogicalKeyboardKey.keyL ||
        physicalKey == PhysicalKeyboardKey.keyL;

    final isSystemSwitchChord = isSystemSwitchHotkey(
      logicalKey: logicalKey,
      physicalKey: physicalKey,
      ctrlPressed: ctrlPressed,
      altPressed: altPressed,
      metaPressed: metaPressed,
      altGraphPressed: altGraphPressed,
    );

    if (isSystemSwitchChord) {
      if (isKeyDown && !isRepeat) {
        unawaited(suspendBySystemHotkey(reason: 'system_hotkey'));
      }
      return CursorLockKeyOutcome.passthrough;
    }

    if (logicalKey == LogicalKeyboardKey.altGraph ||
        altGraphPressed ||
        isSyntheticAltGrCtrl) {
      if (_ctrlAltChordArmed) {
        _ctrlAltChordTainted = true;
      }
      return CursorLockKeyOutcome.none;
    }

    final isCtrlKey = logicalKey == LogicalKeyboardKey.controlLeft ||
        logicalKey == LogicalKeyboardKey.controlRight;
    final isAltKey = logicalKey == LogicalKeyboardKey.altLeft ||
        logicalKey == LogicalKeyboardKey.altRight;
    final hasLockConfig = cursorLockEnabled.value || relativeMouseMode.value;

    if (isKeyDown) {
      if (_ctrlAltChordArmed) {
        if (shiftPressed ||
            metaPressed ||
            logicalKey == LogicalKeyboardKey.shiftLeft ||
            logicalKey == LogicalKeyboardKey.shiftRight ||
            logicalKey == LogicalKeyboardKey.metaLeft ||
            logicalKey == LogicalKeyboardKey.metaRight) {
          _ctrlAltChordTainted = true;
          return CursorLockKeyOutcome.none;
        }
        if (isL && hasLockConfig && !isRepeat) {
          _ctrlAltChordTainted = true;
          _blockedLKeyDown = true;
          unawaited(disableLockPermanently(
            reason: 'ctrl_alt_l',
            releaseModifiers: true,
            preserveBlockedLKeyDown: true,
          ));
          return CursorLockKeyOutcome.consume;
        }
        if (!isCtrlKey && !isAltKey) {
          _ctrlAltChordTainted = true;
        }
        return CursorLockKeyOutcome.none;
      }

      final bothCtrlAndAlt =
          (isCtrlKey && altPressed) || (isAltKey && ctrlPressed);
      if (bothCtrlAndAlt &&
          hasLockConfig &&
          !shiftPressed &&
          !metaPressed) {
        _ctrlAltChordArmed = true;
        _ctrlAltChordTainted = false;
      }
      return CursorLockKeyOutcome.none;
    }

    if (isKeyUp) {
      if (_blockedLKeyDown && isL) {
        _blockedLKeyDown = false;
        return CursorLockKeyOutcome.consume;
      }

      if ((isCtrlKey || isAltKey) && _ctrlAltChordArmed) {
        final shouldTempUnlock = !_ctrlAltChordTainted &&
            (cursorLockEnabled.value || relativeMouseMode.value) &&
            !lockSuspended.value;
        _ctrlAltChordArmed = false;
        if (shouldTempUnlock) {
          unawaited(tempUnlock(reason: 'ctrl_alt'));
        }
      }

      if (!ctrlPressed && !altPressed) {
        _ctrlAltChordArmed = false;
        _ctrlAltChordTainted = false;
      }
    }

    return CursorLockKeyOutcome.none;
  }

  void _resetChordState({bool preserveBlockedLKeyDown = false}) {
    _ctrlAltChordArmed = false;
    _ctrlAltChordTainted = false;
    if (!preserveBlockedLKeyDown) {
      _blockedLKeyDown = false;
    }
  }

  void _syncRustLockState() {
    _adapter.syncCursorLockState(
      sessionId: sessionId,
      configured: !_disposed && cursorLockEnabled.value,
      suspended: !_disposed && lockSuspended.value,
      relativeActive: isActivelyLocked && relativeMouseMode.value,
    );
  }

  Future<void> _releaseNativeAndSync({required String reason}) async {
    _syncRustLockState();
    _onStateChanged?.call();
    await _adapter.configureLockAndRelative(
      sessionId: sessionId.toString(),
      lockActive: false,
      relativeActive: false,
      rawInputActive: false,
      hideLocalCursor: false,
      sensitivity: mouseSensitivity.value,
      videoLeft: _videoRect.left,
      videoTop: _videoRect.top,
      videoRight: _videoRect.right,
      videoBottom: _videoRect.bottom,
      recenterOnEngage: false,
    );
    await _adapter.releaseLockImmediately(reason: reason);
    _adapter.emergencyReleaseCursorLock();
  }

  Future<void> _syncNativeState({required bool recenterOnEngage}) async {
    final active = isActivelyLocked;
    final relActive = active && relativeMouseMode.value;
    final rawActive = relActive && _adapter.isWindowsNativeHost;
    _syncRustLockState();
    _onStateChanged?.call();
    await _adapter.configureLockAndRelative(
      sessionId: sessionId.toString(),
      lockActive: active,
      relativeActive: relActive,
      rawInputActive: rawActive,
      hideLocalCursor: active,
      sensitivity: mouseSensitivity.value,
      videoLeft: _videoRect.left,
      videoTop: _videoRect.top,
      videoRight: _videoRect.right,
      videoBottom: _videoRect.bottom,
      recenterOnEngage: recenterOnEngage && active,
    );
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _unregisterWindowCallbacks?.call();
    _unregisterWindowCallbacks = null;
    final hadLock = cursorLockEnabled.value ||
        relativeMouseMode.value ||
        lockSuspended.value;
    cursorLockEnabled.value = false;
    relativeMouseMode.value = false;
    lockSuspended.value = false;
    _resetChordState();
    _adapter.syncCursorLockState(
      sessionId: sessionId,
      configured: false,
      suspended: false,
      relativeActive: false,
    );
    _onStateChanged?.call();
    if (hadLock) {
      unawaited(_adapter.releaseLockImmediately(reason: 'dispose'));
      _adapter.emergencyReleaseCursorLock();
    }
  }
}
