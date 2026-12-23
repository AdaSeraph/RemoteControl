import 'package:flutter/services.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/cursor_lock_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _ConfigureCall {
  final String sessionId;
  final bool lockActive;
  final bool relativeActive;
  final bool rawInputActive;
  final bool hideLocalCursor;
  final double sensitivity;
  final double videoLeft;
  final double videoTop;
  final double videoRight;
  final double videoBottom;
  final bool recenterOnEngage;

  _ConfigureCall({
    required this.sessionId,
    required this.lockActive,
    required this.relativeActive,
    required this.rawInputActive,
    required this.hideLocalCursor,
    required this.sensitivity,
    required this.videoLeft,
    required this.videoTop,
    required this.videoRight,
    required this.videoBottom,
    required this.recenterOnEngage,
  });
}

class _RustLockSyncCall {
  final UuidValue sessionId;
  final bool configured;
  final bool suspended;
  final bool relativeActive;

  _RustLockSyncCall({
    required this.sessionId,
    required this.configured,
    required this.suspended,
    required this.relativeActive,
  });
}

class _FakeCursorLockAdapter implements CursorLockPlatformAdapter {
  @override
  bool isWindowsNativeHost = true;

  final List<_ConfigureCall> configureCalls = [];
  final List<String> releaseReasons = [];
  final List<Rect> updateRectCalls = [];
  final List<_RustLockSyncCall> rustSyncCalls = [];
  final List<String> hints = [];
  int emergencyReleaseCount = 0;

  final Map<String, String?> peerOptions = {};
  final Map<String, String> userDefaults = {};

  CursorLockWindowFocusCallback? focusCallback;
  CursorLockWindowBoundsCallback? boundsCallback;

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
    configureCalls.add(_ConfigureCall(
      sessionId: sessionId,
      lockActive: lockActive,
      relativeActive: relativeActive,
      rawInputActive: rawInputActive,
      hideLocalCursor: hideLocalCursor,
      sensitivity: sensitivity,
      videoLeft: videoLeft,
      videoTop: videoTop,
      videoRight: videoRight,
      videoBottom: videoBottom,
      recenterOnEngage: recenterOnEngage,
    ));
    return {'ok': true};
  }

  @override
  Future<void> releaseLockImmediately({required String reason}) async {
    releaseReasons.add(reason);
  }

  @override
  Future<void> updateVideoRect({
    required double videoLeft,
    required double videoTop,
    required double videoRight,
    required double videoBottom,
  }) async {
    updateRectCalls.add(
      Rect.fromLTRB(videoLeft, videoTop, videoRight, videoBottom),
    );
  }

  @override
  Future<Map<String, dynamic>?> getClientMetrics() async => {
        'clientLeft': 0,
        'clientTop': 0,
        'clientRight': 1280,
        'clientBottom': 720,
        'dpiScale': 1.0,
        'isForeground': true,
        'isMinimized': false,
      };

  @override
  void syncCursorLockState({
    required UuidValue sessionId,
    required bool configured,
    required bool suspended,
    required bool relativeActive,
  }) {
    rustSyncCalls.add(_RustLockSyncCall(
      sessionId: sessionId,
      configured: configured,
      suspended: suspended,
      relativeActive: relativeActive,
    ));
  }

  @override
  void emergencyReleaseCursorLock() {
    emergencyReleaseCount++;
  }

  @override
  Future<String?> getPeerOption(UuidValue sessionId, String key) async {
    return peerOptions[key];
  }

  @override
  Future<void> setPeerOption(
      UuidValue sessionId, String key, String value) async {
    peerOptions[key] = value;
  }

  @override
  String getUserDefaultOption(String key) {
    return userDefaults[key] ?? '';
  }

  @override
  void notifyHint(String message) {
    hints.add(message);
  }

  @override
  VoidCallback registerWindowCallbacks({
    required CursorLockWindowFocusCallback onFocusChanged,
    required CursorLockWindowBoundsCallback onBoundsOrDpiChanged,
  }) {
    focusCallback = onFocusChanged;
    boundsCallback = onBoundsOrDpiChanged;
    return () {
      focusCallback = null;
      boundsCallback = null;
    };
  }
}

void main() {
  final sessionId = UuidValue('00000000-0000-4000-8000-000000000042');

  late _FakeCursorLockAdapter adapter;
  late bool keyboardPerm;
  late bool viewOnly;
  late bool viewCamera;
  late int releaseRemoteModifiersCalls;

  CursorLockModel createModel() {
    return CursorLockModel(
      sessionId: sessionId,
      keyboardPerm: () => keyboardPerm,
      isViewOnly: () => viewOnly,
      isViewCamera: () => viewCamera,
      isRelativeSupported: () => true,
      releaseRemoteModifiers: () => releaseRemoteModifiersCalls++,
      adapter: adapter,
    );
  }

  setUp(() {
    adapter = _FakeCursorLockAdapter();
    keyboardPerm = true;
    viewOnly = false;
    viewCamera = false;
    releaseRemoteModifiersCalls = 0;
  });

  test('new session starts unlocked and with relative mouse mode disabled', () {
    final model = createModel();
    addTearDown(model.dispose);

    expect(model.cursorLockEnabled.value, isFalse);
    expect(model.relativeMouseMode.value, isFalse);
    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isFalse);
    expect(model.rawInputActive, isFalse);
  });

  test(
      'enabling relative mode auto-enables cursor lock; disabling relative mode preserves cursor lock',
      () async {
    final model = createModel();
    addTearDown(model.dispose);

    expect(await model.setRelativeMouseMode(true), isTrue);
    expect(model.cursorLockEnabled.value, isTrue);
    expect(model.relativeMouseMode.value, isTrue);
    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isTrue);
    expect(model.rawInputActive, isTrue);
    expect(adapter.configureCalls.last.lockActive, isTrue);
    expect(adapter.configureCalls.last.relativeActive, isTrue);
    expect(adapter.configureCalls.last.rawInputActive, isTrue);
    expect(adapter.configureCalls.last.hideLocalCursor, isTrue);
    expect(adapter.rustSyncCalls.last.configured, isTrue);
    expect(adapter.rustSyncCalls.last.relativeActive, isTrue);
    expect(adapter.hints, isNotEmpty);

    // Disabling relative mode alone keeps cursorLockEnabled intact (absolute lock).
    expect(await model.setRelativeMouseMode(false), isTrue);
    expect(model.relativeMouseMode.value, isFalse);
    expect(model.cursorLockEnabled.value, isTrue);
    expect(model.isActivelyLocked, isTrue);
    expect(model.rawInputActive, isFalse);
    expect(adapter.configureCalls.last.lockActive, isTrue);
    expect(adapter.configureCalls.last.relativeActive, isFalse);
    expect(adapter.configureCalls.last.hideLocalCursor, isTrue);

    // Explicit disable clears both.
    await model.setCursorLockEnabled(false);
    expect(model.cursorLockEnabled.value, isFalse);
    expect(model.relativeMouseMode.value, isFalse);
    expect(model.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('toggle_off'));
  });

  test(
      'Alt+Tab, Alt+Shift+Tab, Win+Tab, Win+D pass through locally and suspend lock',
      () async {
    final hotkeys = [
      (
        'Alt+Tab',
        LogicalKeyboardKey.tab,
        PhysicalKeyboardKey.tab,
        false,
        true,
        false,
        false,
      ),
      (
        'Alt+Shift+Tab',
        LogicalKeyboardKey.tab,
        PhysicalKeyboardKey.tab,
        false,
        true,
        true,
        false,
      ),
      (
        'Win+Tab',
        LogicalKeyboardKey.tab,
        PhysicalKeyboardKey.tab,
        false,
        false,
        false,
        true,
      ),
      (
        'Win+D',
        LogicalKeyboardKey.keyD,
        PhysicalKeyboardKey.keyD,
        false,
        false,
        false,
        true,
      ),
    ];

    for (final (
          name,
          logical,
          physical,
          ctrl,
          alt,
          shift,
          meta,
        ) in hotkeys) {
      final model = createModel();
      await model.setRelativeMouseMode(true, showHint: false);
      final releasesBefore = adapter.releaseReasons.length;
      final emergencyBefore = adapter.emergencyReleaseCount;

      final outcome = model.handleKeyState(
        logicalKey: logical,
        physicalKey: physical,
        isKeyDown: true,
        isKeyUp: false,
        isRepeat: false,
        ctrlPressed: ctrl,
        altPressed: alt,
        shiftPressed: shift,
        metaPressed: meta,
        altGraphPressed: false,
      );
      await Future<void>.delayed(Duration.zero);

      expect(outcome, CursorLockKeyOutcome.passthrough, reason: name);
      expect(model.lockSuspended.value, isTrue, reason: name);
      expect(model.cursorLockEnabled.value, isTrue, reason: name);
      expect(model.relativeMouseMode.value, isTrue, reason: name);
      expect(model.isActivelyLocked, isFalse, reason: name);
      expect(adapter.releaseReasons.length, greaterThan(releasesBefore),
          reason: name);
      expect(adapter.emergencyReleaseCount, greaterThan(emergencyBefore),
          reason: name);
      expect(releaseRemoteModifiersCalls, greaterThan(0), reason: name);

      model.dispose();
    }

    // Ctrl+Alt+Tab must NOT be classified as a local system switch hotkey.
    expect(
      CursorLockModel.isSystemSwitchHotkey(
        logicalKey: LogicalKeyboardKey.tab,
        physicalKey: PhysicalKeyboardKey.tab,
        ctrlPressed: true,
        altPressed: true,
        metaPressed: false,
        altGraphPressed: false,
      ),
      isFalse,
    );
  });

  test('clean Ctrl+Alt release temporarily unlocks and shows hint', () async {
    final model = createModel();
    addTearDown(model.dispose);

    await model.setRelativeMouseMode(true, showHint: false);
    adapter.hints.clear();

    // Press Ctrl, then Alt -> armed, NOT unlocked on key-down yet.
    expect(
      model.handleKeyState(
        logicalKey: LogicalKeyboardKey.controlLeft,
        physicalKey: PhysicalKeyboardKey.controlLeft,
        isKeyDown: true,
        isKeyUp: false,
        isRepeat: false,
        ctrlPressed: true,
        altPressed: false,
        shiftPressed: false,
        metaPressed: false,
        altGraphPressed: false,
      ),
      CursorLockKeyOutcome.none,
    );
    expect(
      model.handleKeyState(
        logicalKey: LogicalKeyboardKey.altLeft,
        physicalKey: PhysicalKeyboardKey.altLeft,
        isKeyDown: true,
        isKeyUp: false,
        isRepeat: false,
        ctrlPressed: true,
        altPressed: true,
        shiftPressed: false,
        metaPressed: false,
        altGraphPressed: false,
      ),
      CursorLockKeyOutcome.none,
    );
    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isTrue);

    // Release Alt -> clean Ctrl+Alt chord release triggers temporary unlock.
    expect(
      model.handleKeyState(
        logicalKey: LogicalKeyboardKey.altLeft,
        physicalKey: PhysicalKeyboardKey.altLeft,
        isKeyDown: false,
        isKeyUp: true,
        isRepeat: false,
        ctrlPressed: true,
        altPressed: false,
        shiftPressed: false,
        metaPressed: false,
        altGraphPressed: false,
      ),
      CursorLockKeyOutcome.none,
    );
    await Future<void>.delayed(Duration.zero);

    expect(model.lockSuspended.value, isTrue);
    expect(model.cursorLockEnabled.value, isTrue);
    expect(model.relativeMouseMode.value, isTrue);
    expect(model.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('ctrl_alt'));
    expect(adapter.emergencyReleaseCount, greaterThan(0));
    expect(releaseRemoteModifiersCalls, greaterThan(0));
    expect(adapter.hints, isNotEmpty);
  });

  test('Ctrl+Alt+L permanently disables lock and relative mode even when suspended',
      () async {
    final model = createModel();
    addTearDown(model.dispose);

    await model.setRelativeMouseMode(true, showHint: false);
    await model.tempUnlock(reason: 'ctrl_alt', showHint: false);
    expect(model.lockSuspended.value, isTrue);
    expect(model.cursorLockEnabled.value, isTrue);
    adapter.hints.clear();

    // Arm Ctrl+Alt while suspended, then press L -> permanent disable + consume L.
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.controlLeft,
      physicalKey: PhysicalKeyboardKey.controlLeft,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: false,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.altLeft,
      physicalKey: PhysicalKeyboardKey.altLeft,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: true,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );

    final lDownOutcome = model.handleKeyState(
      logicalKey: LogicalKeyboardKey.keyL,
      physicalKey: PhysicalKeyboardKey.keyL,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: true,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    expect(lDownOutcome, CursorLockKeyOutcome.consume);

    final lUpOutcome = model.handleKeyState(
      logicalKey: LogicalKeyboardKey.keyL,
      physicalKey: PhysicalKeyboardKey.keyL,
      isKeyDown: false,
      isKeyUp: true,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: true,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    expect(lUpOutcome, CursorLockKeyOutcome.consume);

    // Releasing Ctrl+Alt after L must not re-suspend or alter permanent off state.
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.altLeft,
      physicalKey: PhysicalKeyboardKey.altLeft,
      isKeyDown: false,
      isKeyUp: true,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: false,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    await Future<void>.delayed(Duration.zero);

    expect(model.cursorLockEnabled.value, isFalse);
    expect(model.relativeMouseMode.value, isFalse);
    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('ctrl_alt_l'));
    expect(adapter.hints, isNotEmpty);
  });

  test('Ctrl+Alt+Shift+* and AltGr do NOT falsely trigger Ctrl+Alt temp unlock',
      () async {
    final model = createModel();
    addTearDown(model.dispose);

    await model.setCursorLockEnabled(true, showHint: false);
    adapter.hints.clear();

    // Case 1: Ctrl+Alt+Shift+P taints the chord.
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.controlLeft,
      physicalKey: PhysicalKeyboardKey.controlLeft,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: false,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.altLeft,
      physicalKey: PhysicalKeyboardKey.altLeft,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: true,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.shiftLeft,
      physicalKey: PhysicalKeyboardKey.shiftLeft,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: true,
      shiftPressed: true,
      metaPressed: false,
      altGraphPressed: false,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.altLeft,
      physicalKey: PhysicalKeyboardKey.altLeft,
      isKeyDown: false,
      isKeyUp: true,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: false,
      shiftPressed: true,
      metaPressed: false,
      altGraphPressed: false,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.controlLeft,
      physicalKey: PhysicalKeyboardKey.controlLeft,
      isKeyDown: false,
      isKeyUp: true,
      isRepeat: false,
      ctrlPressed: false,
      altPressed: false,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    await Future<void>.delayed(Duration.zero);

    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isTrue);

    // Case 2: AltGr (synthetic Ctrl + AltGraph) does not trigger temp unlock.
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.controlLeft,
      physicalKey: PhysicalKeyboardKey.controlLeft,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: false,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
      isSyntheticAltGrCtrl: true,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.altGraph,
      physicalKey: PhysicalKeyboardKey.altRight,
      isKeyDown: true,
      isKeyUp: false,
      isRepeat: false,
      ctrlPressed: true,
      altPressed: true,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: true,
    );
    model.handleKeyState(
      logicalKey: LogicalKeyboardKey.altGraph,
      physicalKey: PhysicalKeyboardKey.altRight,
      isKeyDown: false,
      isKeyUp: true,
      isRepeat: false,
      ctrlPressed: false,
      altPressed: false,
      shiftPressed: false,
      metaPressed: false,
      altGraphPressed: false,
    );
    await Future<void>.delayed(Duration.zero);

    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isTrue);
    expect(adapter.hints, isEmpty);
  });

  test(
      'blur, focus return, and canvas click re-engage follow exact suspend/restore rules',
      () async {
    final model = createModel();
    addTearDown(model.dispose);

    await model.setCursorLockEnabled(true, showHint: false);
    expect(model.isActivelyLocked, isTrue);

    // Window blur via host callback suspends lock immediately.
    adapter.focusCallback?.call(false);
    await Future<void>.delayed(Duration.zero);
    expect(model.windowFocused.value, isFalse);
    expect(model.lockSuspended.value, isTrue);
    expect(model.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('host_focus_lost'));

    // Window focus return MUST keep lockSuspended == true until canvas click.
    adapter.focusCallback?.call(true);
    await Future<void>.delayed(Duration.zero);
    expect(model.windowFocused.value, isTrue);
    expect(model.lockSuspended.value, isTrue);
    expect(model.isActivelyLocked, isFalse);

    // Clicking inside remote video area restores active lock.
    expect(await model.reengageOnCanvasClick(), isTrue);
    expect(model.lockSuspended.value, isFalse);
    expect(model.isActivelyLocked, isTrue);
    expect(adapter.configureCalls.last.lockActive, isTrue);
    expect(adapter.configureCalls.last.hideLocalCursor, isTrue);
  });

  test('tab switch, permission revocation, and dispose deterministically release lock',
      () async {
    // Tab switch suspends while keeping configuration.
    final tabModel = createModel();
    await tabModel.setRelativeMouseMode(true, showHint: false);
    await tabModel.suspendByBlurOrTabSwitch(reason: 'tab_switch');
    expect(tabModel.lockSuspended.value, isTrue);
    expect(tabModel.cursorLockEnabled.value, isTrue);
    expect(tabModel.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('tab_switch'));
    expect(tabModel.reengageOnCanvasClickSync(), isTrue);
    expect(tabModel.isActivelyLocked, isTrue);

    // Permission revocation permanently clears lock and relative mode.
    keyboardPerm = false;
    await tabModel.onPermissionRevoked();
    expect(tabModel.cursorLockEnabled.value, isFalse);
    expect(tabModel.relativeMouseMode.value, isFalse);
    expect(tabModel.lockSuspended.value, isFalse);
    expect(tabModel.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('permission_revoked'));
    tabModel.dispose();

    // Dispose while actively locked triggers immediate native & emergency release.
    keyboardPerm = true;
    final disposeModel = createModel();
    await disposeModel.setRelativeMouseMode(true, showHint: false);
    final emergencyBefore = adapter.emergencyReleaseCount;
    disposeModel.dispose();
    await Future<void>.delayed(Duration.zero);

    expect(disposeModel.isDisposed, isTrue);
    expect(disposeModel.isActivelyLocked, isFalse);
    expect(adapter.releaseReasons, contains('dispose'));
    expect(adapter.emergencyReleaseCount, greaterThan(emergencyBefore));
    expect(adapter.rustSyncCalls.last.configured, isFalse);
    expect(adapter.rustSyncCalls.last.relativeActive, isFalse);
  });

  test('sensitivity resolution order (peer -> global -> 1.0) and global reload',
      () async {
    // 1. Neither peer nor global -> 1.0.
    var model = createModel();
    await model.loadSensitivity();
    expect(model.mouseSensitivity.value, 1.0);
    expect(model.hasPeerSensitivityOverride, isFalse);
    model.dispose();

    // 2. Global default without peer override -> uses global, and reloads live.
    adapter.userDefaults[kKeyRelativeMouseSensitivity] = '1.80';
    model = createModel();
    await model.loadSensitivity();
    expect(model.mouseSensitivity.value, 1.8);
    expect(model.hasPeerSensitivityOverride, isFalse);

    adapter.userDefaults[kKeyRelativeMouseSensitivity] = '0.45';
    await model.reloadGlobalSensitivityIfNoPeerOverride();
    expect(model.mouseSensitivity.value, 0.45);
    model.dispose();

    // 3. Peer override takes precedence over global default and ignores global reloads.
    adapter.userDefaults[kKeyRelativeMouseSensitivity] = '0.45';
    adapter.peerOptions[kKeyRelativeMouseSensitivity] = '2.40';
    model = createModel();
    await model.loadSensitivity();
    expect(model.mouseSensitivity.value, 2.4);
    expect(model.hasPeerSensitivityOverride, isTrue);

    adapter.userDefaults[kKeyRelativeMouseSensitivity] = '0.25';
    await model.reloadGlobalSensitivityIfNoPeerOverride();
    expect(model.mouseSensitivity.value, 2.4);
    model.dispose();

    // 4. Out-of-range / invalid persisted strings fall back safely.
    adapter.peerOptions[kKeyRelativeMouseSensitivity] = '9.99';
    adapter.userDefaults[kKeyRelativeMouseSensitivity] = 'not-a-number';
    model = createModel();
    await model.loadSensitivity();
    expect(model.mouseSensitivity.value, 1.0);
    expect(model.hasPeerSensitivityOverride, isFalse);
    model.dispose();
  });
}
