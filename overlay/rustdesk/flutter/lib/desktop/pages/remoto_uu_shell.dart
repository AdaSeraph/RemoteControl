import 'dart:async';
import 'dart:convert';
import 'dart:math' as math;
import 'dart:ui' show FontFeature;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' hide Dialog;
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/main.dart' show kBootArgs;
import 'package:flutter_hbb/mobile/widgets/dialog.dart' show showServerSettings;
import 'package:flutter_hbb/models/cm_file_model.dart';
import 'package:flutter_hbb/models/file_model.dart';
import 'package:flutter_hbb/models/peer_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/server_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_hbb/utils/remoto_i18n.dart';
import 'package:flutter_hbb/utils/remoto_updater.dart';
import 'package:get/get.dart';
import 'package:window_manager/window_manager.dart';

const String _kTrustedDevicesKey = 'remoto-trusted-devices';
const String _kCloseActionKey = 'remoto-close-action'; // '' = ask, 'tray' = hide, 'exit' = quit
const String _kAllowPrivacyKey = 'remoto-allow-privacy';
const String _kAutoPrivacyKey = 'remoto-auto-privacy';
const String _kAutoSuperScreenKey = 'remoto-auto-superscreen';
const String _kVpnBypassKey = 'remoto-vpn-bypass';

class _TrustedDevice {
  final String id;
  final String alias;
  final String legacyPassword;

  const _TrustedDevice({
    required this.id,
    this.alias = '',
    this.legacyPassword = '',
  });

  factory _TrustedDevice.fromJson(Map<String, dynamic> j) => _TrustedDevice(
        id: (j['id'] ?? '').toString().replaceAll(' ', '').trim(),
        alias: (j['alias'] ?? '').toString().trim(),
        legacyPassword: (j['password'] ?? '').toString(),
      );

  Map<String, dynamic> toJson() => {
        'id': id,
        'alias': alias,
      };
}

enum _NavSection {
  deviceDetail,
  allDevices,
  assist,
  settings,
}

/// Global controller so external callers (e.g. DesktopTabPage.onAddSetting)
/// can navigate the UU-style main shell cleanly.
class RemotoShellController extends GetxController {
  final Rx<_NavSection> section = _NavSection.assist.obs;
  final RxString selectedPeerId = ''.obs;
  final RxInt settingsTabIndex = 0.obs;

  void openSettings([int tabIndex = 0]) {
    settingsTabIndex.value = tabIndex;
    section.value = _NavSection.settings;
  }

  void openDevice(String peerId) {
    selectedPeerId.value = peerId;
    section.value = _NavSection.deviceDetail;
  }
}

class RemotoMainShell extends StatefulWidget {
  const RemotoMainShell({Key? key}) : super(key: key);

  @override
  State<RemotoMainShell> createState() => _RemotoMainShellState();
}

class _RemotoMainShellState extends State<RemotoMainShell> with WindowListener {
  late final RemotoShellController _shell;
  late final Peers _recentPeers;
  late final Peers _trustedStatusPeers;
  final TextEditingController _partnerIdCtrl = TextEditingController();
  final TextEditingController _allSearchCtrl = TextEditingController();
  final List<_TrustedDevice> _trustedDevices = <_TrustedDevice>[];
  final Map<String, bool> _onlineStates = <String, bool>{};
  final Map<String, bool> _peerHasSavedPassword = <String, bool>{};
  final Map<int, DateTime> _controlledSince = <int, DateTime>{};

  bool _myDevicesExpanded = true;
  bool _assistExpanded = true;
  bool _showPassword = false;
  bool _allowRemoteAssist = true;
  bool _isMaximized = false;
  bool _closeDialogOpen = false;
  bool _windowHidden = false;
  bool _deferredStartupUpdateCheck = false;
  bool _isBeingControlled = false;
  bool _privacyCurtainOn = false;
  bool _superScreenOn = false;
  SvcStatus _lastSvcStatus = SvcStatus.connecting;
  Timer? _refreshTimer;
  Timer? _statusTimer;
  Timer? _controlledClockTimer;

  @override
  void initState() {
    super.initState();
    _shell = Get.isRegistered<RemotoShellController>()
        ? Get.find<RemotoShellController>()
        : Get.put(RemotoShellController(), permanent: true);

    try {
      bind.mainEnsureServiceStarted();
    } catch (_) {}

    _recentPeers = Peers(
      name: 'remoto_uu_recent',
      getInitPeers: null,
      loadEvent: 'load_recent_peers',
    );
    _trustedStatusPeers = Peers(
      name: 'remoto_uu_trusted_status',
      getInitPeers: null,
      loadEvent: 'load_fav_peers',
    );
    _recentPeers.addListener(_onPeersChanged);
    _trustedStatusPeers.addListener(_onPeersChanged);
    gFFI.serverModel.addListener(_onServerModelChanged);
    _windowHidden = gFFI.serverModel.startedInBackgroundTray ||
        kBootArgs.contains('--cm-background');
    _isBeingControlled = _computeIsBeingControlled();
    _reconcileControlledTimers();

    platformFFI.registerEventHandler('callback_query_onlines', 'remoto_uu_shell',
        (evt) async {
      final onlines = (evt['onlines']?.toString() ?? '')
          .split(',')
          .map((e) => e.trim())
          .where((e) => e.isNotEmpty);
      final offlines = (evt['offlines']?.toString() ?? '')
          .split(',')
          .map((e) => e.trim())
          .where((e) => e.isNotEmpty);
      bool changed = false;
      for (final id in onlines) {
        if (_onlineStates[id] != true) {
          _onlineStates[id] = true;
          changed = true;
        }
      }
      for (final id in offlines) {
        if (_onlineStates[id] != false) {
          _onlineStates[id] = false;
          changed = true;
        }
      }
      if (changed && mounted) setState(() {});
    });

    windowManager.addListener(this);
    _syncMaximizedState();
    _loadTrustedDevices();
    _syncAllowAssistState();

    _statusTimer = Timer.periodic(const Duration(seconds: 3), (_) {
      if (!_windowHidden) {
        _pollServiceAndId();
      }
    });
    _pollServiceAndId();

    _refreshTimer = Timer.periodic(const Duration(seconds: 10), (_) {
      if (!_windowHidden) {
        bind.mainLoadRecentPeers();
        bind.mainLoadFavPeers();
        _probeAllPeersOnline();
      }
    });

    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      if (_windowHidden) {
        final autoCheck = bind.mainGetLocalOption(key: 'remoto-auto-update');
        if (autoCheck != 'N') {
          _deferredStartupUpdateCheck = true;
        }
        return;
      }
      _probeAllPeersOnline();
      final autoCheck = bind.mainGetLocalOption(key: 'remoto-auto-update');
      if (autoCheck != 'N') {
        RemotoUpdaterController.instance.checkAndPromptOnStartup(context);
      }
    });
  }

  void _probeAllPeersOnline() {
    final ids = <String>{};
    for (final d in _trustedDevices) {
      if (d.id.isNotEmpty) ids.add(d.id);
    }
    for (final p in _recentPeers.peers) {
      if (p.id.isNotEmpty) ids.add(p.id);
    }
    for (final p in _trustedStatusPeers.peers) {
      if (p.id.isNotEmpty) ids.add(p.id);
    }
    if (ids.isNotEmpty) {
      try {
        bind.queryOnlines(ids: ids.toList(growable: false));
      } catch (_) {}
    }
  }

  Future<void> _pollServiceAndId() async {
    try {
      await gFFI.serverModel.fetchID();
      final status =
          jsonDecode(await bind.mainGetConnectStatus()) as Map<String, dynamic>;
      final statusNum = status['status_num'] as int;
      final newSvc = statusNum == 0
          ? SvcStatus.connecting
          : (statusNum == 1 ? SvcStatus.ready : SvcStatus.notReady);
      stateGlobal.svcStatus.value = newSvc;
      if (newSvc == SvcStatus.ready && _lastSvcStatus != SvcStatus.ready) {
        _probeAllPeersOnline();
      }
      _lastSvcStatus = newSvc;

      if (status['video_conn_count'] is int) {
        stateGlobal.videoConnCount.value = status['video_conn_count'] as int;
      }
      final stopped = bind.mainGetOptionSync(key: kOptionStopService) == 'Y';
      final controlled = _computeIsBeingControlled();
      final privacyOn = bind.mainIsPrivacyCurtainActive();
      final superOn = bind.mainIsSuperScreenActive();
      if (mounted &&
          (_allowRemoteAssist == stopped ||
              _isBeingControlled != controlled ||
              _privacyCurtainOn != privacyOn ||
              _superScreenOn != superOn)) {
        setState(() {
          _allowRemoteAssist = !stopped;
          _isBeingControlled = controlled;
          _privacyCurtainOn = privacyOn;
          _superScreenOn = superOn;
        });
        _reconcileControlledTimers();
      }
    } catch (_) {}
  }

  bool _computeIsBeingControlled() {
    if (gFFI.serverModel.clients.any((c) => !c.disconnected)) {
      return true;
    }
    try {
      return bind.mainHasActiveIncomingSession();
    } catch (_) {
      return false;
    }
  }

  void _reconcileControlledTimers() {
    final now = DateTime.now();
    final activeClients =
        gFFI.serverModel.clients.where((c) => !c.disconnected).toList();
    for (final c in activeClients) {
      _controlledSince.putIfAbsent(c.id, () => now);
    }
    _controlledSince.removeWhere(
        (id, _) => !gFFI.serverModel.clients.any((c) => c.id == id));

    if (_isBeingControlled && !_windowHidden && mounted) {
      _controlledClockTimer ??=
          Timer.periodic(const Duration(seconds: 1), (_) {
        if (mounted && _isBeingControlled && !_windowHidden) {
          setState(() {});
        }
      });
    } else {
      _controlledClockTimer?.cancel();
      _controlledClockTimer = null;
    }
  }

  void _onServerModelChanged() {
    if (!mounted) return;
    final controlled = _computeIsBeingControlled();
    if (gFFI.serverModel.clients.any((c) => !c.authorized && !c.disconnected)) {
      _windowHidden = false;
    } else if (gFFI.serverModel.clients.isEmpty &&
        gFFI.serverModel.canAutoHideMainWindowToTray) {
      Future.delayed(
          const Duration(milliseconds: 120), _syncWindowVisibilityFromNative);
    }
    setState(() {
      _isBeingControlled = controlled;
    });
    _reconcileControlledTimers();
  }

  Future<void> _syncWindowVisibilityFromNative() async {
    try {
      final visible = await windowManager.isVisible();
      if (!mounted) return;
      final hidden = !visible;
      if (_windowHidden != hidden) {
        setState(() => _windowHidden = hidden);
        _reconcileControlledTimers();
      }
    } catch (_) {}
  }

  void _runDeferredStartupUpdateCheckIfReady() {
    if (!mounted || !_deferredStartupUpdateCheck || _windowHidden) return;
    if (gFFI.serverModel.clients.any((c) => !c.authorized && !c.disconnected)) {
      return;
    }
    _deferredStartupUpdateCheck = false;
    final autoCheck = bind.mainGetLocalOption(key: 'remoto-auto-update');
    if (autoCheck != 'N') {
      RemotoUpdaterController.instance.checkAndPromptOnStartup(context);
    }
  }

  String _formatControlledDuration(Duration d) {
    final total = d.inSeconds < 0 ? 0 : d.inSeconds;
    final h = (total ~/ 3600).toString().padLeft(2, '0');
    final m = ((total % 3600) ~/ 60).toString().padLeft(2, '0');
    final s = (total % 60).toString().padLeft(2, '0');
    return '$h:$m:$s';
  }

  Future<void> _syncMaximizedState() async {
    try {
      await windowManager.setMinimumSize(const Size(820, 560));
      final m = await windowManager.isMaximized();
      if (!m) {
        final sz = await windowManager.getSize();
        if (sz.width < 940 || sz.height < 640) {
          await windowManager.setSize(
            Size(sz.width < 960 ? 960 : sz.width, sz.height < 660 ? 660 : sz.height),
          );
        }
      }
      if (mounted) setState(() => _isMaximized = m);
    } catch (_) {}
  }

  @override
  void onWindowMaximize() {
    if (mounted) setState(() => _isMaximized = true);
  }

  @override
  void onWindowUnmaximize() {
    if (mounted) setState(() => _isMaximized = false);
  }

  @override
  void onWindowRestore() {
    _windowHidden = false;
    _reconcileControlledTimers();
    _pollServiceAndId();
    _probeAllPeersOnline();
    _runDeferredStartupUpdateCheckIfReady();
    final selected = _shell.selectedPeerId.value;
    if (selected.isNotEmpty) {
      _refreshPeerHasPassword(selected);
    }
  }

  @override
  void onWindowFocus() {
    if (_windowHidden) {
      _windowHidden = false;
      _reconcileControlledTimers();
      _pollServiceAndId();
      _probeAllPeersOnline();
    }
    _runDeferredStartupUpdateCheckIfReady();
    final selected = _shell.selectedPeerId.value;
    if (selected.isNotEmpty) {
      _refreshPeerHasPassword(selected);
    }
  }

  @override
  void onWindowMinimize() {
    _syncWindowVisibilityFromNative();
  }

  @override
  void onWindowClose() {
    _handleCloseRequest();
  }

  Future<void> _performMinimizeToTray() async {
    try {
      bind.mainEnsureServiceStarted();
    } catch (_) {}
    _windowHidden = true;
    try {
      await windowManager.hide();
    } catch (_) {}
  }

  Future<void> _performExitApp() async {
    bind.mainShutdownAndExitAll();
  }

  Future<void> _handleCloseRequest() async {
    final pref = bind.mainGetLocalOption(key: _kCloseActionKey);
    if (pref == 'tray') {
      await _performMinimizeToTray();
      return;
    }
    if (pref == 'exit') {
      await _performExitApp();
      return;
    }
    if (_closeDialogOpen || !mounted) return;
    _closeDialogOpen = true;

    String selected = 'tray';
    bool remember = false;
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final dividerColor = isDark ? const Color(0xFF262B36) : const Color(0xFFE8ECF2);
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);

    final result = await showDialog<String>(
      context: context,
      barrierDismissible: true,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setLocal) => Dialog(
          backgroundColor: Colors.transparent,
          child: Container(
            width: 400,
            padding: const EdgeInsets.fromLTRB(26, 24, 26, 22),
            decoration: BoxDecoration(
              color: isDark ? const Color(0xFF1B1E26) : Colors.white,
              borderRadius: BorderRadius.circular(14),
              border: Border.all(color: dividerColor),
              boxShadow: [
                BoxShadow(
                  color: Colors.black.withOpacity(0.16),
                  blurRadius: 26,
                  offset: const Offset(0, 10),
                ),
              ],
            ),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  rt('关闭主窗口', 'Close Window'),
                  style: TextStyle(
                    fontSize: 18,
                    fontWeight: FontWeight.w600,
                    color: titleColor,
                  ),
                ),
                const SizedBox(height: 6),
                Text(
                  rt('请选择关闭窗口时的操作：', 'Choose what happens when closing the window:'),
                  style: TextStyle(fontSize: 13, color: subColor),
                ),
                const SizedBox(height: 16),
                RadioListTile<String>(
                  value: 'tray',
                  groupValue: selected,
                  activeColor: const Color(0xFF2B73FF),
                  contentPadding: EdgeInsets.zero,
                  dense: true,
                  title: Text(rt('最小化到系统托盘（推荐）', 'Minimize to System Tray (Recommended)'),
                      style: TextStyle(
                          fontSize: 14, fontWeight: FontWeight.w500, color: titleColor)),
                  subtitle: Text(rt('保持后台运行，可随时被远程连接', 'Stay online in background for incoming connections'),
                      style: TextStyle(fontSize: 12, color: subColor)),
                  onChanged: (v) => setLocal(() => selected = v ?? 'tray'),
                ),
                const SizedBox(height: 6),
                RadioListTile<String>(
                  value: 'exit',
                  groupValue: selected,
                  activeColor: const Color(0xFF2B73FF),
                  contentPadding: EdgeInsets.zero,
                  dense: true,
                  title: Text(rt('直接退出程序', 'Quit Completely'),
                      style: TextStyle(
                          fontSize: 14, fontWeight: FontWeight.w500, color: titleColor)),
                  subtitle: Text(rt('同步停止后台服务并清理全部进程（零残留，下次打开自动恢复）', 'Stop background service & clean all processes (auto-restores next launch)'),
                      style: TextStyle(fontSize: 12, color: subColor)),
                  onChanged: (v) => setLocal(() => selected = v ?? 'exit'),
                ),
                const SizedBox(height: 10),
                InkWell(
                  onTap: () => setLocal(() => remember = !remember),
                  borderRadius: BorderRadius.circular(6),
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      SizedBox(
                        width: 24,
                        height: 24,
                        child: Checkbox(
                          value: remember,
                          activeColor: const Color(0xFF2B73FF),
                          onChanged: (v) => setLocal(() => remember = v ?? false),
                        ),
                      ),
                      const SizedBox(width: 6),
                      Text(rt('记住我的选择，下次不再提示', 'Remember my choice'),
                          style: TextStyle(fontSize: 12.5, color: subColor)),
                    ],
                  ),
                ),
                const SizedBox(height: 20),
                Row(
                  mainAxisAlignment: MainAxisAlignment.end,
                  children: [
                    OutlinedButton(
                      onPressed: () => Navigator.of(ctx).pop(null),
                      style: OutlinedButton.styleFrom(
                        side: BorderSide(color: dividerColor),
                        shape: RoundedRectangleBorder(
                            borderRadius: BorderRadius.circular(8)),
                      ),
                      child: Text(rt('取消', 'Cancel'), style: TextStyle(color: titleColor)),
                    ),
                    const SizedBox(width: 10),
                    ElevatedButton(
                      onPressed: () => Navigator.of(ctx).pop(selected),
                      style: ElevatedButton.styleFrom(
                        backgroundColor: const Color(0xFF2B73FF),
                        foregroundColor: Colors.white,
                        elevation: 0,
                        shape: RoundedRectangleBorder(
                            borderRadius: BorderRadius.circular(8)),
                      ),
                      child: Text(rt('确定', 'Confirm')),
                    ),
                  ],
                ),
              ],
            ),
          ),
        ),
      ),
    );

    _closeDialogOpen = false;
    if (result == null) return;
    if (remember) {
      await bind.mainSetLocalOption(key: _kCloseActionKey, value: result);
    }
    if (result == 'tray') {
      await _performMinimizeToTray();
    } else if (result == 'exit') {
      await _performExitApp();
    }
  }

  void _syncAllowAssistState() {
    final stopped = bind.mainGetOptionSync(key: kOptionStopService) == 'Y';
    setState(() => _allowRemoteAssist = !stopped);
  }

  Future<void> _loadTrustedDevices() async {
    try {
      final raw = bind.mainGetLocalOption(key: _kTrustedDevicesKey);
      final parsed = <_TrustedDevice>[];
      bool migratedPlaintext = false;
      if (raw.trim().isNotEmpty) {
        final list = jsonDecode(raw) as List<dynamic>;
        for (final item in list) {
          if (item is Map<String, dynamic>) {
            final d = _TrustedDevice.fromJson(item);
            if (d.id.isNotEmpty) {
              if (d.legacyPassword.isNotEmpty) {
                await bind.mainSetPeerOption(
                    id: d.id, key: 'password', value: d.legacyPassword);
                migratedPlaintext = true;
              }
              parsed.add(_TrustedDevice(id: d.id, alias: d.alias));
            }
          }
        }
      }
      if (mounted) {
        setState(() {
          _trustedDevices
            ..clear()
            ..addAll(parsed);
        });
      }
      if (migratedPlaintext) {
        final sanitized = jsonEncode(_trustedDevices.map((e) => e.toJson()).toList());
        await bind.mainSetLocalOption(key: _kTrustedDevicesKey, value: sanitized);
      }
      await bind.mainStoreFav(favs: parsed.map((e) => e.id).toList());
      for (final d in parsed) {
        _refreshPeerHasPassword(d.id);
      }
    } catch (_) {}
    bind.mainLoadRecentPeers();
    bind.mainLoadFavPeers();
    _probeAllPeersOnline();
  }

  Future<void> _saveTrustedDevices() async {
    final encoded = jsonEncode(_trustedDevices.map((e) => e.toJson()).toList());
    await bind.mainSetLocalOption(key: _kTrustedDevicesKey, value: encoded);
    await bind.mainStoreFav(favs: _trustedDevices.map((e) => e.id).toList());
    bind.mainLoadFavPeers();
    _probeAllPeersOnline();
    if (mounted) setState(() {});
  }

  void _onPeersChanged() {
    if (mounted) setState(() {});
  }

  @override
  void dispose() {
    _statusTimer?.cancel();
    _refreshTimer?.cancel();
    _controlledClockTimer?.cancel();
    platformFFI.unregisterEventHandler('callback_query_onlines', 'remoto_uu_shell');
    windowManager.removeListener(this);
    gFFI.serverModel.removeListener(_onServerModelChanged);
    _recentPeers.removeListener(_onPeersChanged);
    _trustedStatusPeers.removeListener(_onPeersChanged);
    _recentPeers.dispose();
    _trustedStatusPeers.dispose();
    _partnerIdCtrl.dispose();
    _allSearchCtrl.dispose();
    super.dispose();
  }

  Future<void> _refreshPeerHasPassword(String id) async {
    final clean = id.replaceAll(' ', '').trim();
    if (clean.isEmpty) return;
    try {
      final hasPwd = await bind.mainPeerHasPassword(id: clean);
      if (mounted && _peerHasSavedPassword[clean] != hasPwd) {
        setState(() => _peerHasSavedPassword[clean] = hasPwd);
      } else {
        _peerHasSavedPassword[clean] = hasPwd;
      }
    } catch (_) {}
  }

  bool _hasSavedPassword(String id) {
    final clean = id.replaceAll(' ', '').trim();
    if (clean.isEmpty) return false;
    if (_peerHasSavedPassword[clean] == true) return true;
    try {
      if (bind.mainGetPeerOptionSync(id: clean, key: 'password').trim().isNotEmpty) {
        return true;
      }
    } catch (_) {}
    for (final p in _trustedStatusPeers.peers) {
      if (p.id == clean && (p.hash.isNotEmpty || p.password.isNotEmpty)) {
        return true;
      }
    }
    for (final p in _recentPeers.peers) {
      if (p.id == clean && (p.hash.isNotEmpty || p.password.isNotEmpty)) {
        return true;
      }
    }
    return false;
  }

  bool _isTrusted(String id) {
    final clean = id.replaceAll(' ', '').trim();
    return _trustedDevices.any((d) => d.id == clean);
  }

  _TrustedDevice? _findTrusted(String id) {
    final clean = id.replaceAll(' ', '').trim();
    for (final d in _trustedDevices) {
      if (d.id == clean) return d;
    }
    return null;
  }

  bool _isPeerOnline(String id) {
    if (_onlineStates.containsKey(id)) {
      return _onlineStates[id] == true;
    }
    for (final p in _trustedStatusPeers.peers) {
      if (p.id == id) return p.online;
    }
    for (final p in _recentPeers.peers) {
      if (p.id == id) return p.online;
    }
    return false;
  }

  String _trustedDisplayName(_TrustedDevice device) {
    if (device.alias.isNotEmpty) return device.alias;
    for (final p in _trustedStatusPeers.peers) {
      if (p.id == device.id && p.hostname.trim().isNotEmpty) {
        return p.hostname.trim();
      }
    }
    for (final p in _recentPeers.peers) {
      if (p.id == device.id && p.hostname.trim().isNotEmpty) {
        return p.hostname.trim();
      }
    }
    return _formatId(device.id);
  }

  String _formatId(String raw) {
    final digits = raw.replaceAll(' ', '');
    if (digits.length == 9) {
      return '${digits.substring(0, 3)} ${digits.substring(3, 6)} ${digits.substring(6)}';
    }
    return raw.isEmpty ? '--- --- ---' : raw;
  }

  void _toast(String msg) {
    if (!mounted) return;
    ScaffoldMessenger.of(context).clearSnackBars();
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(msg, style: const TextStyle(fontSize: 13)),
        behavior: SnackBarBehavior.floating,
        width: 340,
        duration: const Duration(seconds: 2),
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
      ),
    );
  }

  void _connectTrusted(
    _TrustedDevice device, {
    bool isFileTransfer = false,
    bool isTerminal = false,
  }) {
    if (_isBeingControlled || _computeIsBeingControlled()) {
      _toast(rt(
        '本机正在被远程控制，已禁止发起套娃外连',
        'Outgoing connections are blocked while this device is being controlled.',
      ));
      return;
    }
    String? optPwd;
    try {
      final raw = bind.mainGetPeerOptionSync(id: device.id, key: 'password').trim();
      if (raw.isNotEmpty) {
        optPwd = raw;
      }
    } catch (_) {}
    connect(
      context,
      device.id,
      isFileTransfer: isFileTransfer,
      isTerminal: isTerminal,
      password: optPwd,
    );
  }

  Future<void> _showTrustDeviceDialog({
    String initialId = '',
    String initialAlias = '',
    String initialPassword = '',
    bool isEdit = false,
  }) async {
    final idCtrl = TextEditingController(text: initialId);
    final aliasCtrl = TextEditingController(text: initialAlias);
    final pwdCtrl = TextEditingController(text: initialPassword);

    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(isEdit
            ? rt('编辑信任设备', 'Edit Trusted Device')
            : rt('添加信任设备', 'Add Trusted Device')),
        content: SizedBox(
          width: 360,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              TextField(
                controller: idCtrl,
                enabled: !isEdit,
                autofocus: initialId.isEmpty,
                decoration: InputDecoration(
                  labelText: rt('设备 ID', 'Device ID'),
                  hintText: rt('例如 388038289', 'e.g. 388038289'),
                ),
              ),
              const SizedBox(height: 12),
              TextField(
                controller: aliasCtrl,
                autofocus: initialId.isNotEmpty,
                decoration: InputDecoration(
                  labelText: rt('设备备注名称', 'Device Alias'),
                  hintText: rt('例如 家里台式机 / 办公室电脑', 'e.g. Home PC / Office Desktop'),
                ),
              ),
              const SizedBox(height: 12),
              TextField(
                controller: pwdCtrl,
                obscureText: true,
                decoration: InputDecoration(
                  labelText: rt('访问密码（填写对方固定密码即可随时免密直连）',
                      'Access Password (permanent password for 1-click connect)'),
                  hintText: rt('留空则连接时手动输入密码', 'Leave empty to enter password on connect'),
                ),
              ),
            ],
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: Text(rt('取消', 'Cancel'))),
          ElevatedButton(
            onPressed: () => Navigator.pop(ctx, true),
            style: ElevatedButton.styleFrom(backgroundColor: const Color(0xFF2B73FF)),
            child: Text(
                isEdit ? rt('保存', 'Save') : rt('信任并添加', 'Trust & Add'),
                style: const TextStyle(color: Colors.white)),
          ),
        ],
      ),
    );

    if (ok == true) {
      final cleanId = idCtrl.text.replaceAll(' ', '').trim();
      if (cleanId.isEmpty) {
        _toast(rt('请输入有效的设备 ID', 'Please enter a valid Device ID'));
        return;
      }
      final newEntry = _TrustedDevice(
        id: cleanId,
        alias: aliasCtrl.text.trim(),
      );
      final idx = _trustedDevices.indexWhere((d) => d.id == cleanId);
      if (idx >= 0) {
        _trustedDevices[idx] = newEntry;
      } else {
        _trustedDevices.insert(0, newEntry);
      }
      if (newEntry.alias.isNotEmpty) {
        await bind.mainSetPeerAlias(id: cleanId, alias: newEntry.alias);
      }
      if (pwdCtrl.text.isNotEmpty) {
        await bind.mainSetPeerOption(
            id: cleanId, key: 'password', value: pwdCtrl.text);
      }
      await _saveTrustedDevices();
      await _refreshPeerHasPassword(cleanId);
      _toast(isEdit
          ? rt('已更新信任设备（密码已加密保存）', 'Trusted device updated (password encrypted)')
          : rt('已信任并永久添加到「我的设备」（免确认直连）',
              'Added to My Devices (encrypted unattended access)'));
    }
  }

  Future<void> _removeTrustedDevice(String id) async {
    _trustedDevices.removeWhere((d) => d.id == id);
    await _saveTrustedDevices();
    if (_shell.selectedPeerId.value == id) {
      _shell.section.value = _NavSection.allDevices;
    }
    _toast(rt('已取消信任并从「我的设备」移除', 'Device untrusted and removed'));
  }

  Future<void> _removeRecentPeer(String id) async {
    await bind.mainRemovePeer(id: id);
    bind.mainLoadRecentPeers();
  }

  Future<void> _clearAllRecent() async {
    final ids = _recentPeers.peers.map((e) => e.id).toList();
    for (final id in ids) {
      await bind.mainRemovePeer(id: id);
    }
    bind.mainLoadRecentPeers();
    _toast(rt('已清除最近连接记录', 'Recent connection history cleared'));
  }

  Future<void> _showMoreToolsModal(_TrustedDevice device) async {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    await showDialog(
      context: context,
      builder: (ctx) {
        Widget toolRow(IconData icon, String title, VoidCallback onTap,
            {bool destructive = false}) {
          final fg = destructive
              ? const Color(0xFFEF4444)
              : (isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129));
          return Padding(
            padding: const EdgeInsets.only(bottom: 10),
            child: InkWell(
              onTap: () {
                Navigator.of(ctx).pop();
                onTap();
              },
              borderRadius: BorderRadius.circular(10),
              child: Container(
                height: 52,
                padding: const EdgeInsets.symmetric(horizontal: 18),
                decoration: BoxDecoration(
                  color: isDark ? const Color(0xFF232732) : const Color(0xFFF8F9FB),
                  borderRadius: BorderRadius.circular(10),
                  border: Border.all(
                    color: isDark ? const Color(0xFF2E3442) : const Color(0xFFECEFF4),
                  ),
                ),
                child: Row(
                  children: [
                    Icon(icon, size: 20, color: fg),
                    const SizedBox(width: 14),
                    Expanded(
                      child: Text(
                        title,
                        style: TextStyle(
                          fontSize: 14,
                          fontWeight: FontWeight.w500,
                          color: fg,
                        ),
                      ),
                    ),
                    Icon(Icons.chevron_right_rounded,
                        size: 20,
                        color: isDark ? const Color(0xFF6B7280) : const Color(0xFF9AA3B2)),
                  ],
                ),
              ),
            ),
          );
        }

        return Dialog(
          backgroundColor: Colors.transparent,
          child: Container(
            width: 440,
            padding: const EdgeInsets.fromLTRB(26, 24, 26, 22),
            decoration: BoxDecoration(
              color: isDark ? const Color(0xFF1B1E26) : Colors.white,
              borderRadius: BorderRadius.circular(16),
              boxShadow: [
                BoxShadow(
                  color: Colors.black.withOpacity(0.14),
                  blurRadius: 28,
                  offset: const Offset(0, 12),
                ),
              ],
            ),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  rt('更多工具', 'More Tools'),
                  style: TextStyle(
                    fontSize: 18,
                    fontWeight: FontWeight.w600,
                    color: isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129),
                  ),
                ),
                const SizedBox(height: 18),
                toolRow(Icons.drive_file_move_outlined, rt('文件传输', 'File Transfer'),
                    () => _connectTrusted(device, isFileTransfer: true)),
                toolRow(Icons.terminal_rounded, rt('终端', 'Terminal'),
                    () => _connectTrusted(device, isTerminal: true)),
                toolRow(
                  Icons.edit_outlined,
                  rt('编辑备注与免密凭证', 'Edit Alias & Credentials'),
                  () => _showTrustDeviceDialog(
                    initialId: device.id,
                    initialAlias: device.alias,
                    initialPassword: '',
                    isEdit: true,
                  ),
                ),
                toolRow(
                  Icons.link_off_rounded,
                  rt('取消信任并移除', 'Untrust & Remove'),
                  () => _removeTrustedDevice(device.id),
                  destructive: true,
                ),
                const SizedBox(height: 8),
                Center(
                  child: SizedBox(
                    width: 210,
                    height: 38,
                    child: OutlinedButton(
                      onPressed: () => Navigator.of(ctx).pop(),
                      style: OutlinedButton.styleFrom(
                        side: BorderSide(
                          color: isDark ? const Color(0xFF3A4150) : const Color(0xFFD8DEE8),
                        ),
                        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                      ),
                      child: Text(
                        rt('关闭', 'Close'),
                        style: TextStyle(
                          color: isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129),
                        ),
                      ),
                    ),
                  ),
                ),
              ],
            ),
          ),
        );
      },
    );
  }

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final topBarBg = isDark ? const Color(0xFF181B22) : const Color(0xFFF7F8FA);
    final sidebarBg = isDark ? const Color(0xFF161920) : const Color(0xFFF3F5F8);
    final contentBg = isDark ? const Color(0xFF14161B) : Colors.white;
    final dividerColor = isDark ? const Color(0xFF262B36) : const Color(0xFFE8ECF2);

    return Scaffold(
      backgroundColor: contentBg,
      body: Column(
        children: [
          _buildTopBar(context, isDark, topBarBg, dividerColor),
          Expanded(
            child: _isBeingControlled
                ? _buildControlledLockedView(context, isDark, dividerColor)
                : Row(
                    children: [
                      // Left Sidebar
                      Container(
                        width: 204,
                        decoration: BoxDecoration(
                          color: sidebarBg,
                          border: Border(right: BorderSide(color: dividerColor, width: 1)),
                        ),
                        child: _buildSidebar(context, isDark, dividerColor),
                      ),
                      // Main Content Area
                      Expanded(
                        child: Container(
                          color: contentBg,
                          child: Obx(() {
                            switch (_shell.section.value) {
                              case _NavSection.deviceDetail:
                                final device = _findTrusted(_shell.selectedPeerId.value);
                                if (device == null) {
                                  return _buildAllDevicesPage(context, isDark, dividerColor);
                                }
                                return _buildDeviceDetailPage(context, device, isDark, dividerColor);
                              case _NavSection.allDevices:
                                return _buildAllDevicesPage(context, isDark, dividerColor);
                              case _NavSection.assist:
                                return _buildAssistPage(context, isDark, dividerColor);
                              case _NavSection.settings:
                                return _buildSettingsPage(context, isDark, dividerColor);
                            }
                          }),
                        ),
                      ),
                    ],
                  ),
          ),
        ],
      ),
    );
  }

  Widget _buildTopBar(
      BuildContext context, bool isDark, Color bg, Color dividerColor) {
    final updater = RemotoUpdaterController.instance;
    final iconColor = isDark ? const Color(0xFFCBD5E1) : const Color(0xFF333B48);

    return Container(
      height: 46,
      decoration: BoxDecoration(
        color: bg,
        border: Border(bottom: BorderSide(color: dividerColor, width: 1)),
      ),
      child: Row(
        children: [
          Expanded(
            child: DragToMoveArea(
              child: Padding(
                padding: const EdgeInsets.only(left: 16),
                child: Row(
                  children: [
                    const _RemotoBrandLogo(size: 22),
                    const SizedBox(width: 9),
                    Text(
                      'RemotoControl',
                      style: TextStyle(
                        fontSize: 14.5,
                        fontWeight: FontWeight.w600,
                        letterSpacing: 0.2,
                        color: isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129),
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
          Obx(() {
            if (!updater.hasUpdate.value || updater.latestRelease.value == null) {
              return const SizedBox.shrink();
            }
            return Tooltip(
              message: rt(
                '发现新版本 ${updater.latestRelease.value!.version}，点击更新',
                'New version ${updater.latestRelease.value!.version} available, click to update',
              ),
              child: InkWell(
                onTap: () => showRemotoUpdateDialog(context, updater.latestRelease.value!),
                borderRadius: BorderRadius.circular(16),
                child: Padding(
                  padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 6),
                  child: Container(
                    width: 22,
                    height: 22,
                    decoration: const BoxDecoration(
                      color: Color(0xFF22C55E),
                      shape: BoxShape.circle,
                    ),
                    child: const Icon(Icons.arrow_upward_rounded,
                        color: Colors.white, size: 14),
                  ),
                ),
              ),
            );
          }),
          Tooltip(
            message: isDark
                ? rt('切换浅色模式', 'Switch to Light Mode')
                : rt('切换深色模式', 'Switch to Dark Mode'),
            child: IconButton(
              icon: Icon(
                isDark ? Icons.light_mode_outlined : Icons.dark_mode_outlined,
                size: 18,
                color: iconColor,
              ),
              splashRadius: 16,
              onPressed: () {
                MyTheme.changeDarkMode(isDark ? ThemeMode.light : ThemeMode.dark);
              },
            ),
          ),
          PopupMenuButton<String>(
            tooltip: rt('菜单', 'Menu'),
            offset: const Offset(0, 38),
            shape: RoundedRectangleBorder(
              borderRadius: BorderRadius.circular(10),
              side: BorderSide(color: dividerColor),
            ),
            color: isDark ? const Color(0xFF1E222B) : Colors.white,
            icon: Icon(Icons.menu_rounded, size: 19, color: iconColor),
            onSelected: (value) async {
              if (value == 'check_update') {
                final info = await updater.checkForUpdate(silent: false);
                if (!mounted) return;
                if (info != null) {
                  showRemotoUpdateDialog(context, info);
                } else {
                  _toast(updater.statusText.value.isNotEmpty
                      ? updater.statusText.value
                      : rt('当前已是最新版本 ($kRemotoAppVersion)',
                          'Already up to date ($kRemotoAppVersion)'));
                }
              } else if (value == 'network') {
                _shell.openSettings(3);
              } else if (value == 'about') {
                _shell.openSettings(4);
              } else if (value == 'minimize_tray') {
                await _performMinimizeToTray();
              } else if (value == 'quit_app') {
                await _performExitApp();
              }
            },
            itemBuilder: (_) => [
              PopupMenuItem(
                value: 'network',
                child: Row(
                  children: [
                    Icon(Icons.dns_outlined, size: 17, color: iconColor),
                    const SizedBox(width: 10),
                    Text(rt('服务器配置', 'Server Config'),
                        style: const TextStyle(fontSize: 13.5)),
                  ],
                ),
              ),
              PopupMenuItem(
                value: 'about',
                child: Row(
                  children: [
                    Icon(Icons.info_outline_rounded, size: 17, color: iconColor),
                    const SizedBox(width: 10),
                    Text(rt('关于', 'About'),
                        style: const TextStyle(fontSize: 13.5)),
                  ],
                ),
              ),
              PopupMenuItem(
                value: 'check_update',
                child: Row(
                  children: [
                    Icon(Icons.arrow_circle_up_outlined, size: 17, color: iconColor),
                    const SizedBox(width: 10),
                    Text(rt('检查更新', 'Check for Updates'),
                        style: const TextStyle(fontSize: 13.5)),
                  ],
                ),
              ),
              const PopupMenuDivider(height: 8),
              PopupMenuItem(
                value: 'minimize_tray',
                child: Row(
                  children: [
                    Icon(Icons.vertical_align_bottom_rounded,
                        size: 17, color: iconColor),
                    const SizedBox(width: 10),
                    Text(rt('最小化到托盘', 'Minimize to Tray'),
                        style: const TextStyle(fontSize: 13.5)),
                  ],
                ),
              ),
              PopupMenuItem(
                value: 'quit_app',
                child: Row(
                  children: [
                    const Icon(Icons.power_settings_new_rounded,
                        size: 17, color: Color(0xFFEF4444)),
                    const SizedBox(width: 10),
                    Text(
                      rt('彻底退出程序', 'Quit Completely'),
                      style: const TextStyle(
                        fontSize: 13.5,
                        color: Color(0xFFEF4444),
                        fontWeight: FontWeight.w500,
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
          Container(
            width: 1,
            height: 16,
            margin: const EdgeInsets.symmetric(horizontal: 4),
            color: dividerColor,
          ),
          _WindowControlBtn(
            icon: Icons.remove_rounded,
            color: iconColor,
            onTap: () => windowManager.minimize(),
          ),
          _WindowControlBtn(
            icon: _isMaximized ? Icons.filter_none_rounded : Icons.crop_square_rounded,
            size: _isMaximized ? 14 : 16,
            color: iconColor,
            onTap: () async {
              if (_isMaximized) {
                await windowManager.unmaximize();
              } else {
                await windowManager.maximize();
              }
            },
          ),
          _WindowControlBtn(
            icon: Icons.close_rounded,
            color: iconColor,
            isClose: true,
            onTap: _handleCloseRequest,
          ),
          const SizedBox(width: 4),
        ],
      ),
    );
  }

  Widget _buildSidebar(BuildContext context, bool isDark, Color dividerColor) {
    final headerTextColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF4E5969);

    return Column(
      children: [
        // Offline / server disconnected banner (ONLY shown when not ready)
        Obx(() {
          final status = stateGlobal.svcStatus.value;
          if (status == SvcStatus.ready) return const SizedBox.shrink();
          return Container(
            margin: const EdgeInsets.fromLTRB(12, 12, 12, 6),
            padding: const EdgeInsets.all(14),
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(10),
              gradient: const LinearGradient(
                begin: Alignment.topLeft,
                end: Alignment.bottomRight,
                colors: [Color(0xFFF95A6B), Color(0xFFFF7A88)],
              ),
            ),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  rt('无法连接至服务器', 'Cannot Connect to Server'),
                  style: const TextStyle(
                    color: Colors.white,
                    fontSize: 14,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                const SizedBox(height: 4),
                Text(
                  status == SvcStatus.connecting
                      ? rt('正在重新建立纯 UDP 连接...', 'Reconnecting Pure-UDP tunnel...')
                      : rt('请检查网络配置或服务器设置', 'Check network or server settings'),
                  style: TextStyle(
                    color: Colors.white.withOpacity(0.92),
                    fontSize: 11.5,
                  ),
                ),
                const SizedBox(height: 10),
                SizedBox(
                  height: 28,
                  child: OutlinedButton(
                    onPressed: () {
                      gFFI.serverModel.startService();
                      _toast(rt('正在重新连接服务器...', 'Reconnecting to server...'));
                    },
                    style: OutlinedButton.styleFrom(
                      foregroundColor: Colors.white,
                      side: BorderSide(color: Colors.white.withOpacity(0.75)),
                      padding: const EdgeInsets.symmetric(horizontal: 14),
                      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(6)),
                    ),
                    child: Text(rt('重新连接', 'Reconnect'),
                        style: const TextStyle(fontSize: 12)),
                  ),
                ),
              ],
            ),
          );
        }),
        Expanded(
          child: ListView(
            padding: const EdgeInsets.symmetric(vertical: 10),
            children: [
              // Group 1: 我的设备 (Trusted Devices)
              _SidebarGroupHeader(
                icon: Icons.devices_rounded,
                title: rt('我的设备', 'My Devices'),
                expanded: _myDevicesExpanded,
                color: headerTextColor,
                onTap: () => setState(() => _myDevicesExpanded = !_myDevicesExpanded),
              ),
              if (_myDevicesExpanded) ...[
                for (final device in _trustedDevices)
                  Obx(() {
                    final selected = _shell.section.value == _NavSection.deviceDetail &&
                        _shell.selectedPeerId.value == device.id;
                    final online = _isPeerOnline(device.id);
                    return _SidebarNavItem(
                      selected: selected,
                      isDark: isDark,
                      leading: Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          Container(
                            width: 6,
                            height: 6,
                            decoration: BoxDecoration(
                              shape: BoxShape.circle,
                              color: online
                                  ? const Color(0xFF22C55E)
                                  : const Color(0xFFB0B7C3),
                            ),
                          ),
                          const SizedBox(width: 8),
                          Container(
                            width: 22,
                            height: 22,
                            decoration: BoxDecoration(
                              color: online
                                  ? const Color(0xFF2B73FF)
                                  : (isDark
                                      ? const Color(0xFF3A4150)
                                      : const Color(0xFFA9B1BC)),
                              borderRadius: BorderRadius.circular(5),
                            ),
                            child: const Icon(Icons.desktop_windows_rounded,
                                color: Colors.white, size: 13),
                          ),
                        ],
                      ),
                      label: _trustedDisplayName(device),
                      onTap: () {
                        _shell.openDevice(device.id);
                        _refreshPeerHasPassword(device.id);
                      },
                    );
                  }),
                Obx(() => _SidebarNavItem(
                      selected: _shell.section.value == _NavSection.allDevices,
                      isDark: isDark,
                      leading: const Padding(
                        padding: EdgeInsets.only(left: 14),
                        child: Icon(Icons.grid_view_rounded,
                            size: 20, color: Color(0xFF2B73FF)),
                      ),
                      label: rt('全部设备', 'All Devices'),
                      onTap: () => _shell.section.value = _NavSection.allDevices,
                    )),
              ],
              const SizedBox(height: 10),
              // Group 2: 远程协助 (收藏设备已取消)
              _SidebarGroupHeader(
                icon: Icons.hub_outlined,
                title: rt('远程协助', 'Remote Assist'),
                expanded: _assistExpanded,
                color: headerTextColor,
                onTap: () => setState(() => _assistExpanded = !_assistExpanded),
              ),
              if (_assistExpanded) ...[
                Obx(() => _SidebarNavItem(
                      selected: _shell.section.value == _NavSection.assist,
                      isDark: isDark,
                      leading: const Padding(
                        padding: EdgeInsets.only(left: 14),
                        child: Icon(Icons.connect_without_contact_rounded,
                            size: 20, color: Color(0xFF2B73FF)),
                      ),
                      label: rt('开始协助', 'Start Assist'),
                      onTap: () => _shell.section.value = _NavSection.assist,
                    )),
              ],
            ],
          ),
        ),
        // Bottom pinned Settings item
        Container(
          decoration: BoxDecoration(
            border: Border(top: BorderSide(color: dividerColor, width: 1)),
          ),
          padding: const EdgeInsets.symmetric(vertical: 8),
          child: Obx(() => _SidebarNavItem(
                selected: _shell.section.value == _NavSection.settings,
                isDark: isDark,
                leading: Padding(
                  padding: const EdgeInsets.only(left: 6),
                  child: Icon(
                    Icons.settings_outlined,
                    size: 19,
                    color: _shell.section.value == _NavSection.settings
                        ? const Color(0xFF2B73FF)
                        : (isDark ? const Color(0xFFCBD5E1) : const Color(0xFF333B48)),
                  ),
                ),
                label: rt('设置', 'Settings'),
                onTap: () => _shell.openSettings(0),
              )),
        ),
      ],
    );
  }

  /// Page A: Trusted Device Detail (Hero Preview Card + Action Bar)
  Widget _buildDeviceDetailPage(
      BuildContext context, _TrustedDevice device, bool isDark, Color dividerColor) {
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final online = _isPeerOnline(device.id);

    return SingleChildScrollView(
      padding: const EdgeInsets.fromLTRB(36, 26, 36, 28),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
                decoration: BoxDecoration(
                  color: online
                      ? (isDark ? const Color(0xFF232834) : const Color(0xFF1D2129))
                      : (isDark ? const Color(0xFF262A34) : const Color(0xFFE5E7EB)),
                  borderRadius: BorderRadius.circular(14),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Container(
                      width: 7,
                      height: 7,
                      decoration: BoxDecoration(
                        shape: BoxShape.circle,
                        color: online
                            ? const Color(0xFF22C55E)
                            : const Color(0xFF9CA3AF),
                      ),
                    ),
                    const SizedBox(width: 6),
                    Text(
                      online ? rt('在线', 'Online') : rt('离线', 'Offline'),
                      style: TextStyle(
                        fontSize: 12,
                        fontWeight: FontWeight.w500,
                        color: online
                            ? Colors.white
                            : (isDark ? const Color(0xFF9CA3AF) : const Color(0xFF4B5563)),
                      ),
                    ),
                  ],
                ),
              ),
              const SizedBox(width: 12),
              Text(
                _trustedDisplayName(device),
                style: TextStyle(
                  fontSize: 22,
                  fontWeight: FontWeight.w700,
                  color: titleColor,
                ),
              ),
              const SizedBox(width: 6),
              PopupMenuButton<String>(
                icon: Icon(Icons.more_vert_rounded,
                    size: 20, color: isDark ? const Color(0xFF9CA3AF) : const Color(0xFF4E5969)),
                onSelected: (v) {
                  if (v == 'edit') {
                    _showTrustDeviceDialog(
                      initialId: device.id,
                      initialAlias: device.alias,
                      initialPassword: '',
                      isEdit: true,
                    );
                  }
                  if (v == 'remove') _removeTrustedDevice(device.id);
                },
                itemBuilder: (_) => [
                  PopupMenuItem(
                      value: 'edit', child: Text(rt('编辑备注与免密凭证', 'Edit Alias & Credentials'))),
                  PopupMenuItem(
                      value: 'remove', child: Text(rt('取消信任并移除', 'Untrust & Remove'))),
                ],
              ),
            ],
          ),
          const SizedBox(height: 6),
          Row(
            children: [
              Text(
                rt('设备 ID: ${_formatId(device.id)}', 'Device ID: ${_formatId(device.id)}'),
                style: TextStyle(
                  fontSize: 12.5,
                  color: isDark ? const Color(0xFF86909C) : const Color(0xFF6B7280),
                ),
              ),
              const SizedBox(width: 12),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
                decoration: BoxDecoration(
                  color: const Color(0xFF2B73FF).withOpacity(0.12),
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Text(
                  _hasSavedPassword(device.id)
                      ? rt('已信任 · 免密直连', 'Trusted · Direct')
                      : rt('已信任设备', 'Trusted Device'),
                  style: const TextStyle(
                    fontSize: 11,
                    fontWeight: FontWeight.w500,
                    color: Color(0xFF2B73FF),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 20),
          // Hero Preview Card + Attached Tool Bar
          Container(
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(14),
              border: Border.all(color: dividerColor),
              color: isDark ? const Color(0xFF1B1E26) : Colors.white,
              boxShadow: [
                BoxShadow(
                  color: Colors.black.withOpacity(isDark ? 0.22 : 0.04),
                  blurRadius: 16,
                  offset: const Offset(0, 6),
                ),
              ],
            ),
            clipBehavior: Clip.antiAlias,
            child: Column(
              children: [
                InkWell(
                  onTap: () => _connectTrusted(device),
                  child: SizedBox(
                    width: double.infinity,
                    height: 270,
                    child: Stack(
                      fit: StackFit.expand,
                      children: [
                        CustomPaint(painter: _RemotoHeroWavePainter(isDark: isDark)),
                        Center(
                          child: Container(
                            padding: const EdgeInsets.symmetric(
                                horizontal: 28, vertical: 13),
                            decoration: BoxDecoration(
                              color: Colors.black.withOpacity(0.28),
                              borderRadius: BorderRadius.circular(28),
                              border: Border.all(
                                color: Colors.white.withOpacity(0.35),
                                width: 1,
                              ),
                            ),
                            child: Row(
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                Text(
                                  rt('进入桌面', 'Enter Desktop'),
                                  style: const TextStyle(
                                    color: Colors.white,
                                    fontSize: 16,
                                    fontWeight: FontWeight.w500,
                                    letterSpacing: 0.5,
                                  ),
                                ),
                                const SizedBox(width: 8),
                                const Icon(Icons.arrow_forward_rounded,
                                    color: Colors.white, size: 18),
                              ],
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
                Container(
                  height: 54,
                  color: isDark ? const Color(0xFF1B1E26) : Colors.white,
                  child: Row(
                    children: [
                      Expanded(
                        child: _HeroActionItem(
                          icon: Icons.drive_file_move_outlined,
                          label: rt('文件传输', 'File Transfer'),
                          isDark: isDark,
                          onTap: () => _connectTrusted(device, isFileTransfer: true),
                        ),
                      ),
                      _verticalThinDivider(dividerColor),
                      Expanded(
                        child: _HeroActionItem(
                          icon: Icons.terminal_rounded,
                          label: rt('终端', 'Terminal'),
                          isDark: isDark,
                          onTap: () => _connectTrusted(device, isTerminal: true),
                        ),
                      ),
                      _verticalThinDivider(dividerColor),
                      Expanded(
                        child: _HeroActionItem(
                          icon: Icons.vpn_key_outlined,
                          label: rt('凭证设置', 'Credentials'),
                          isDark: isDark,
                          onTap: () => _showTrustDeviceDialog(
                            initialId: device.id,
                            initialAlias: device.alias,
                            initialPassword: '',
                            isEdit: true,
                          ),
                        ),
                      ),
                      _verticalThinDivider(dividerColor),
                      SizedBox(
                        width: 64,
                        child: Tooltip(
                          message: rt('更多工具', 'More Tools'),
                          child: InkWell(
                            onTap: () => _showMoreToolsModal(device),
                            child: Center(
                              child: Icon(
                                Icons.grid_view_outlined,
                                size: 20,
                                color: isDark
                                    ? const Color(0xFFCBD5E1)
                                    : const Color(0xFF333B48),
                              ),
                            ),
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Widget _verticalThinDivider(Color color) =>
      Container(width: 1, height: 22, color: color);

  /// Page B: All Trusted Devices Grid
  Widget _buildAllDevicesPage(
      BuildContext context, bool isDark, Color dividerColor) {
    final q = _allSearchCtrl.text.trim().toLowerCase();
    final filtered = _trustedDevices.where((d) {
      if (q.isEmpty) return true;
      return d.id.toLowerCase().contains(q) ||
          d.alias.toLowerCase().contains(q) ||
          _trustedDisplayName(d).toLowerCase().contains(q);
    }).toList();

    return Padding(
      padding: const EdgeInsets.fromLTRB(28, 24, 28, 24),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          LayoutBuilder(
            builder: (ctx, box) {
              final isNarrow = box.maxWidth < 580;
              final titleBlock = Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    rt('全部设备', 'All Devices'),
                    style: TextStyle(
                      fontSize: 22,
                      fontWeight: FontWeight.w700,
                      color: isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129),
                    ),
                  ),
                  const SizedBox(height: 2),
                  Text(
                    rt('已信任的设备将永久记录在这里，随时一键进入桌面',
                        'Trusted devices are saved here for 1-click remote access'),
                    style: TextStyle(
                      fontSize: 12.5,
                      color: isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280),
                    ),
                  ),
                ],
              );
              final searchBox = SizedBox(
                width: isNarrow ? double.infinity : 185,
                height: 36,
                child: TextField(
                  controller: _allSearchCtrl,
                  onChanged: (_) => setState(() {}),
                  style: const TextStyle(fontSize: 13),
                  decoration: InputDecoration(
                    hintText: rt('搜索设备名称或 ID', 'Search alias or ID'),
                    prefixIcon: const Icon(Icons.search_rounded, size: 18),
                    contentPadding: const EdgeInsets.symmetric(vertical: 0, horizontal: 10),
                  ),
                ),
              );
              final addBtn = SizedBox(
                height: 36,
                child: ElevatedButton.icon(
                  onPressed: () => _showTrustDeviceDialog(),
                  icon: const Icon(Icons.verified_user_outlined, size: 16),
                  label: Text(rt('添加信任设备', 'Add Trusted Device'),
                      style: const TextStyle(fontSize: 13)),
                  style: ElevatedButton.styleFrom(
                    backgroundColor: const Color(0xFF2B73FF),
                    foregroundColor: Colors.white,
                    elevation: 0,
                    padding: const EdgeInsets.symmetric(horizontal: 14),
                    shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                  ),
                ),
              );
              if (isNarrow) {
                return Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Row(
                      children: [
                        Expanded(child: titleBlock),
                        const SizedBox(width: 10),
                        addBtn,
                      ],
                    ),
                    const SizedBox(height: 12),
                    searchBox,
                  ],
                );
              }
              return Row(
                children: [
                  Expanded(child: titleBlock),
                  const SizedBox(width: 12),
                  searchBox,
                  const SizedBox(width: 10),
                  addBtn,
                ],
              );
            },
          ),
          const SizedBox(height: 20),
          Expanded(
            child: filtered.isEmpty
                ? _buildEmptyState(
                    rt('暂无已信任设备', 'No Trusted Devices'),
                    rt('点击右上角「添加信任设备」，或在「开始协助」最近连接中点击盾牌图标即可永久信任',
                        'Click "Add Trusted Device" above, or tap the shield icon on a recent connection'),
                    isDark,
                  )
                : GridView.builder(
                    gridDelegate: const SliverGridDelegateWithMaxCrossAxisExtent(
                      maxCrossAxisExtent: 270,
                      mainAxisExtent: 136,
                      crossAxisSpacing: 16,
                      mainAxisSpacing: 16,
                    ),
                    itemCount: filtered.length,
                    itemBuilder: (_, idx) =>
                        _buildTrustedGridCard(filtered[idx], isDark, dividerColor),
                  ),
          ),
        ],
      ),
    );
  }

  Widget _buildTrustedGridCard(
      _TrustedDevice device, bool isDark, Color dividerColor) {
    final online = _isPeerOnline(device.id);
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);

    return InkWell(
      onTap: () => _shell.openDevice(device.id),
      borderRadius: BorderRadius.circular(12),
      child: Container(
        padding: const EdgeInsets.all(14),
        decoration: BoxDecoration(
          color: isDark ? const Color(0xFF1B1E26) : Colors.white,
          borderRadius: BorderRadius.circular(12),
          border: Border.all(color: dividerColor),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Container(
                  width: 32,
                  height: 32,
                  decoration: BoxDecoration(
                    color: online
                        ? const Color(0xFF2B73FF)
                        : (isDark ? const Color(0xFF3A4150) : const Color(0xFFA9B1BC)),
                    borderRadius: BorderRadius.circular(8),
                  ),
                  child: const Icon(Icons.desktop_windows_rounded,
                      color: Colors.white, size: 17),
                ),
                const SizedBox(width: 10),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        _trustedDisplayName(device),
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                          fontSize: 14,
                          fontWeight: FontWeight.w600,
                          color: titleColor,
                        ),
                      ),
                      Text(
                        '${_formatId(device.id)} · ${online ? rt("在线", "Online") : rt("离线", "Offline")}',
                        style: TextStyle(
                          fontSize: 11.5,
                          color: online ? const Color(0xFF22C55E) : subColor,
                        ),
                      ),
                    ],
                  ),
                ),
                PopupMenuButton<String>(
                  padding: EdgeInsets.zero,
                  icon: Icon(Icons.more_horiz_rounded, size: 18, color: subColor),
                  onSelected: (v) {
                    if (v == 'edit') {
                      _showTrustDeviceDialog(
                        initialId: device.id,
                        initialAlias: device.alias,
                        initialPassword: '',
                        isEdit: true,
                      );
                    } else if (v == 'remove') {
                      _removeTrustedDevice(device.id);
                    }
                  },
                  itemBuilder: (_) => [
                    PopupMenuItem(
                        value: 'edit', child: Text(rt('编辑备注与密码', 'Edit Alias & Password'))),
                    PopupMenuItem(value: 'remove', child: Text(rt('取消信任', 'Untrust'))),
                  ],
                ),
              ],
            ),
            const Spacer(),
            Row(
              children: [
                Expanded(
                  child: SizedBox(
                    height: 32,
                    child: ElevatedButton(
                      onPressed: () => _connectTrusted(device),
                      style: ElevatedButton.styleFrom(
                        backgroundColor: const Color(0xFF2B73FF),
                        foregroundColor: Colors.white,
                        elevation: 0,
                        padding: EdgeInsets.zero,
                        shape: RoundedRectangleBorder(
                            borderRadius: BorderRadius.circular(6)),
                      ),
                      child: Text(rt('进入桌面', 'Enter Desktop'),
                          style: const TextStyle(fontSize: 12.5)),
                    ),
                  ),
                ),
                const SizedBox(width: 8),
                SizedBox(
                  height: 32,
                  width: 34,
                  child: OutlinedButton(
                    onPressed: () => _connectTrusted(device, isFileTransfer: true),
                    style: OutlinedButton.styleFrom(
                      padding: EdgeInsets.zero,
                      side: BorderSide(color: dividerColor),
                      shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(6)),
                    ),
                    child: Icon(Icons.drive_file_move_outlined, size: 16, color: subColor),
                  ),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  /// Page C: Remote Assist (Screenshots 4 & 5 exact structure, uses AnimatedBuilder)
  Widget _buildAssistPage(
      BuildContext context, bool isDark, Color dividerColor) {
    final cardBg = isDark ? const Color(0xFF1B1E26) : Colors.white;
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);
    final canConnect = _partnerIdCtrl.text.trim().isNotEmpty;

    return AnimatedBuilder(
      animation: gFFI.serverModel,
      builder: (ctx, _) {
        final serverModel = gFFI.serverModel;
        final rawId = serverModel.serverId.text;
        final rawPwd = serverModel.serverPasswd.text;
        final method = serverModel.verificationMethod;
        final isPermanentOnly = method == kUsePermanentPassword;

        return SingleChildScrollView(
          padding: const EdgeInsets.fromLTRB(28, 24, 28, 28),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                rt('远程协助', 'Remote Assist'),
                style: TextStyle(
                  fontSize: 22,
                  fontWeight: FontWeight.w700,
                  color: titleColor,
                ),
              ),
              const SizedBox(height: 18),
              // Card 1: 本设备
              Container(
                width: double.infinity,
                decoration: BoxDecoration(
                  color: cardBg,
                  borderRadius: BorderRadius.circular(12),
                  border: Border.all(color: dividerColor),
                ),
                child: Column(
                  children: [
                    Padding(
                      padding: const EdgeInsets.fromLTRB(22, 14, 20, 14),
                      child: Row(
                        children: [
                          Text(
                            rt('本设备', 'This Device'),
                            style: TextStyle(
                              fontSize: 16,
                              fontWeight: FontWeight.w600,
                              color: titleColor,
                            ),
                          ),
                          const Spacer(),
                          Text(
                            rt('允许他人远程协助', 'Allow Remote Assist'),
                            style: TextStyle(fontSize: 13, color: subColor),
                          ),
                          const SizedBox(width: 10),
                          Switch(
                            value: _allowRemoteAssist,
                            activeColor: Colors.white,
                            activeTrackColor: const Color(0xFF2B73FF),
                            onChanged: (v) async {
                              setState(() => _allowRemoteAssist = v);
                              await bind.mainSetOption(
                                  key: kOptionStopService, value: v ? '' : 'Y');
                              if (v) {
                                gFFI.serverModel.startService();
                              } else {
                                gFFI.serverModel.stopService();
                              }
                            },
                          ),
                        ],
                      ),
                    ),
                    Divider(height: 1, color: dividerColor),
                    Padding(
                      padding: const EdgeInsets.fromLTRB(22, 20, 20, 22),
                      child: LayoutBuilder(
                        builder: (ctx, box) {
                          final isCompact = box.maxWidth < 580;

                          final idSection = Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: [
                              Text(rt('本设备ID', 'Device ID'),
                                  style: TextStyle(fontSize: 12.5, color: subColor)),
                              const SizedBox(height: 10),
                              InkWell(
                                onTap: () {
                                  final clean = rawId.replaceAll(' ', '');
                                  if (clean.isNotEmpty) {
                                    Clipboard.setData(ClipboardData(text: clean));
                                    _toast(rt('已复制设备 ID', 'Device ID copied'));
                                  }
                                },
                                borderRadius: BorderRadius.circular(6),
                                child: FittedBox(
                                  fit: BoxFit.scaleDown,
                                  alignment: Alignment.centerLeft,
                                  child: Text(
                                    _allowRemoteAssist ? _formatId(rawId) : '--- --- ---',
                                    maxLines: 1,
                                    softWrap: false,
                                    style: TextStyle(
                                      fontSize: 23,
                                      fontWeight: FontWeight.w700,
                                      letterSpacing: 0.8,
                                      color: titleColor,
                                    ),
                                  ),
                                ),
                              ),
                            ],
                          );

                          final pwdSection = Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: [
                              Wrap(
                                crossAxisAlignment: WrapCrossAlignment.center,
                                spacing: 4,
                                runSpacing: 6,
                                children: [
                                  Text(rt('验证方式：', 'Auth Mode: '),
                                      style: TextStyle(fontSize: 12.5, color: subColor)),
                                  _buildVerificationDropdown(
                                    method: method,
                                    isDark: isDark,
                                    dividerColor: dividerColor,
                                    onSelected: (v) async {
                                      await serverModel.setVerificationMethod(v);
                                      if (v != kUseTemporaryPassword && mounted) {
                                        _toast(rt('已切换为${_verificationLabel(v)}',
                                            'Switched to ${_verificationLabel(v)}'));
                                      }
                                    },
                                  ),
                                ],
                              ),
                              const SizedBox(height: 8),
                              Wrap(
                                crossAxisAlignment: WrapCrossAlignment.center,
                                spacing: 4,
                                runSpacing: 8,
                                children: [
                                  ConstrainedBox(
                                    constraints: const BoxConstraints(minWidth: 112),
                                    child: Text(
                                      !_allowRemoteAssist
                                          ? '--------'
                                          : (isPermanentOnly
                                              ? rt('已启用永久密码', 'Permanent Password Active')
                                              : (_showPassword
                                                  ? (rawPwd.isEmpty ? '--------' : rawPwd)
                                                  : '••••••••')),
                                      maxLines: 1,
                                      softWrap: false,
                                      style: TextStyle(
                                        fontSize: isPermanentOnly ? 15.5 : 21,
                                        fontWeight: FontWeight.w700,
                                        letterSpacing:
                                            (!isPermanentOnly && !_showPassword) ? 2.0 : 0.6,
                                        color: titleColor,
                                      ),
                                    ),
                                  ),
                                  if (!isPermanentOnly)
                                    IconButton(
                                      tooltip: _showPassword
                                          ? rt('隐藏验证码', 'Hide Password')
                                          : rt('显示验证码', 'Show Password'),
                                      constraints: const BoxConstraints(
                                          minWidth: 32, minHeight: 32),
                                      padding: EdgeInsets.zero,
                                      icon: Icon(
                                        _showPassword
                                            ? Icons.visibility_off_outlined
                                            : Icons.visibility_outlined,
                                        size: 19,
                                        color: subColor,
                                      ),
                                      splashRadius: 16,
                                      onPressed: () => setState(
                                          () => _showPassword = !_showPassword),
                                    ),
                                  if (!isPermanentOnly)
                                    IconButton(
                                      tooltip: rt('刷新临时验证码', 'Refresh One-Time Password'),
                                      constraints: const BoxConstraints(
                                          minWidth: 32, minHeight: 32),
                                      padding: EdgeInsets.zero,
                                      icon: Icon(Icons.refresh_rounded,
                                          size: 19, color: subColor),
                                      splashRadius: 16,
                                      onPressed: () {
                                        bind.mainUpdateTemporaryPassword();
                                        _toast(rt('已刷新临时验证码', 'One-time password refreshed'));
                                      },
                                    ),
                                  IconButton(
                                    tooltip: rt('设置永久/自定义密码', 'Set Permanent Password'),
                                    constraints: const BoxConstraints(
                                        minWidth: 32, minHeight: 32),
                                    padding: EdgeInsets.zero,
                                    icon: Icon(Icons.vpn_key_outlined,
                                        size: 19, color: subColor),
                                    splashRadius: 16,
                                    onPressed: _showSetPermanentPasswordDialog,
                                  ),
                                  const SizedBox(width: 4),
                                  SizedBox(
                                    height: 34,
                                    child: OutlinedButton(
                                      onPressed: () {
                                        final cleanId = rawId.replaceAll(' ', '');
                                        if (cleanId.isEmpty) return;
                                        final text = isPermanentOnly
                                            ? rt(
                                                'RemotoControl 设备ID: $cleanId（请使用自定义永久密码连接）',
                                                'RemotoControl Device ID: $cleanId (use permanent password)',
                                              )
                                            : rt(
                                                'RemotoControl 设备ID: $cleanId\n临时验证码: $rawPwd',
                                                'RemotoControl Device ID: $cleanId\nOne-Time Password: $rawPwd',
                                              );
                                        Clipboard.setData(ClipboardData(text: text));
                                        _toast(rt('已复制设备 ID 和验证码', 'ID & password copied'));
                                      },
                                      style: OutlinedButton.styleFrom(
                                        foregroundColor: titleColor,
                                        side: BorderSide(color: dividerColor),
                                        shape: RoundedRectangleBorder(
                                            borderRadius: BorderRadius.circular(8)),
                                        padding:
                                            const EdgeInsets.symmetric(horizontal: 14),
                                      ),
                                      child: Text(rt('复制并分享', 'Copy & Share'),
                                          style: const TextStyle(fontSize: 13)),
                                    ),
                                  ),
                                ],
                              ),
                              const SizedBox(height: 6),
                              Wrap(
                                spacing: 14,
                                runSpacing: 4,
                                children: [
                                  Text(
                                    isPermanentOnly
                                        ? rt('使用固定密码随时连接', 'Connect anytime with permanent password')
                                        : rt('每次远控结束刷新', 'Refreshes after each session'),
                                    style: TextStyle(fontSize: 11.5, color: subColor),
                                  ),
                                  InkWell(
                                    onTap: _showSetPermanentPasswordDialog,
                                    child: Text(
                                      rt('设置永久密码', 'Set Permanent Password'),
                                      style: TextStyle(
                                        fontSize: 11.5,
                                        color: Color(0xFF2B73FF),
                                        fontWeight: FontWeight.w500,
                                      ),
                                    ),
                                  ),
                                ],
                              ),
                            ],
                          );

                          if (isCompact) {
                            return Column(
                              crossAxisAlignment: CrossAxisAlignment.start,
                              children: [
                                idSection,
                                const SizedBox(height: 16),
                                Divider(height: 1, color: dividerColor),
                                const SizedBox(height: 14),
                                pwdSection,
                              ],
                            );
                          }

                          return Row(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: [
                              Expanded(flex: 4, child: idSection),
                              const SizedBox(width: 18),
                              Expanded(flex: 7, child: pwdSection),
                            ],
                          );
                        },
                      ),
                    ),
                  ],
                ),
              ),
              const SizedBox(height: 18),
              // Card 2: 远控伙伴设备
              Container(
                width: double.infinity,
                padding: const EdgeInsets.fromLTRB(22, 18, 22, 22),
                decoration: BoxDecoration(
                  color: cardBg,
                  borderRadius: BorderRadius.circular(12),
                  border: Border.all(color: dividerColor),
                ),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      rt('远控伙伴设备', 'Control Remote Device'),
                      style: TextStyle(
                        fontSize: 16,
                        fontWeight: FontWeight.w600,
                        color: titleColor,
                      ),
                    ),
                    const SizedBox(height: 6),
                    Text(
                      rt('通过其他设备的【设备ID】及【设备验证码】启动远程控制',
                          'Enter partner Device ID and password to start a remote session'),
                      style: TextStyle(fontSize: 12.5, color: subColor),
                    ),
                    const SizedBox(height: 18),
                    Divider(height: 1, color: dividerColor),
                    const SizedBox(height: 18),
                    Text(rt('伙伴的设备ID', 'Partner Device ID'),
                        style: TextStyle(fontSize: 13, color: subColor)),
                    const SizedBox(height: 10),
                    Row(
                      children: [
                        SizedBox(
                          width: 240,
                          height: 38,
                          child: TextField(
                            controller: _partnerIdCtrl,
                            onChanged: (_) => setState(() {}),
                            onSubmitted: (v) {
                              final id = v.replaceAll(' ', '').trim();
                              if (id.isEmpty) return;
                              if (_computeIsBeingControlled()) {
                                _toast(rt(
                                  '本机正在被远程控制，已禁止发起套娃外连',
                                  'Outgoing connections are blocked while this device is being controlled.',
                                ));
                                return;
                              }
                              connect(context, id);
                            },
                            style: const TextStyle(fontSize: 14),
                            decoration: InputDecoration(
                              hintText: rt('请输入设备ID', 'Enter Device ID'),
                              contentPadding: const EdgeInsets.symmetric(
                                  horizontal: 12, vertical: 0),
                              border: OutlineInputBorder(
                                borderRadius: BorderRadius.circular(8),
                              ),
                            ),
                          ),
                        ),
                        const SizedBox(width: 12),
                        SizedBox(
                          width: 116,
                          height: 38,
                          child: ElevatedButton(
                            onPressed: canConnect
                                ? () {
                                    final id =
                                        _partnerIdCtrl.text.replaceAll(' ', '').trim();
                                    if (id.isEmpty) return;
                                    if (_computeIsBeingControlled()) {
                                      _toast(rt(
                                        '本机正在被远程控制，已禁止发起套娃外连',
                                        'Outgoing connections are blocked while this device is being controlled.',
                                      ));
                                      return;
                                    }
                                    connect(context, id);
                                  }
                                : null,
                            style: ElevatedButton.styleFrom(
                              backgroundColor: const Color(0xFF2B73FF),
                              disabledBackgroundColor: isDark
                                  ? const Color(0xFF2C313C)
                                  : const Color(0xFFC9CDD4),
                              foregroundColor: Colors.white,
                              disabledForegroundColor: Colors.white,
                              elevation: 0,
                              shape: RoundedRectangleBorder(
                                  borderRadius: BorderRadius.circular(8)),
                            ),
                            child: Text(rt('连接', 'Connect'),
                                style: const TextStyle(
                                    fontSize: 14, fontWeight: FontWeight.w500)),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 22),
                    Divider(height: 1, color: dividerColor),
                    const SizedBox(height: 16),
                    Row(
                      children: [
                        Text(
                          rt('最近连接', 'Recent Connections'),
                          style: TextStyle(
                            fontSize: 13.5,
                            fontWeight: FontWeight.w500,
                            color: titleColor,
                          ),
                        ),
                        const Spacer(),
                        if (_recentPeers.peers.isNotEmpty)
                          InkWell(
                            onTap: _clearAllRecent,
                            borderRadius: BorderRadius.circular(6),
                            child: Padding(
                              padding: const EdgeInsets.symmetric(
                                  horizontal: 6, vertical: 4),
                              child: Row(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  Icon(Icons.delete_outline_rounded,
                                      size: 15, color: subColor),
                                  const SizedBox(width: 4),
                                  Text(rt('清除记录', 'Clear History'),
                                      style: TextStyle(fontSize: 12.5, color: subColor)),
                                ],
                              ),
                            ),
                          ),
                      ],
                    ),
                    const SizedBox(height: 12),
                    if (_recentPeers.peers.isEmpty)
                      Padding(
                        padding: const EdgeInsets.symmetric(vertical: 14),
                        child: Text(rt('暂无最近连接记录', 'No recent connections'),
                            style: TextStyle(fontSize: 12.5, color: subColor)),
                      )
                    else
                      Wrap(
                        spacing: 12,
                        runSpacing: 10,
                        children: _recentPeers.peers.take(12).map((peer) {
                          final trusted = _isTrusted(peer.id);
                          return Container(
                            width: 162,
                            height: 36,
                            padding: const EdgeInsets.symmetric(horizontal: 10),
                            decoration: BoxDecoration(
                              color: isDark ? const Color(0xFF161920) : Colors.white,
                              borderRadius: BorderRadius.circular(8),
                              border: Border.all(color: dividerColor),
                            ),
                            child: Row(
                              children: [
                                Tooltip(
                                  message: trusted
                                      ? rt('已信任设备', 'Trusted Device')
                                      : rt('信任并永久添加到「我的设备」',
                                          'Trust & save to My Devices'),
                                  child: InkWell(
                                    onTap: () {
                                      if (trusted) {
                                        _shell.openDevice(peer.id);
                                      } else {
                                        _showTrustDeviceDialog(
                                          initialId: peer.id,
                                          initialAlias: peer.alias.isNotEmpty
                                              ? peer.alias
                                              : peer.hostname,
                                        );
                                      }
                                    },
                                    child: Icon(
                                      trusted
                                          ? Icons.verified_user_rounded
                                          : Icons.verified_user_outlined,
                                      size: 16,
                                      color: trusted
                                          ? const Color(0xFF2B73FF)
                                          : subColor,
                                    ),
                                  ),
                                ),
                                const SizedBox(width: 6),
                                Expanded(
                                  child: InkWell(
                                    onTap: () {
                                      final t = _findTrusted(peer.id);
                                      if (t != null) {
                                        _connectTrusted(t);
                                      } else {
                                        connect(context, peer.id);
                                      }
                                    },
                                    child: Text(
                                      peer.alias.isNotEmpty ? peer.alias : peer.id,
                                      overflow: TextOverflow.ellipsis,
                                      style: TextStyle(fontSize: 13, color: titleColor),
                                    ),
                                  ),
                                ),
                                InkWell(
                                  onTap: () => _removeRecentPeer(peer.id),
                                  child: Icon(Icons.close_rounded,
                                      size: 15, color: subColor),
                                ),
                              ],
                            ),
                          );
                        }).toList(),
                      ),
                  ],
                ),
              ),
            ],
          ),
        );
      },
    );
  }

  Widget _buildVerificationDropdown({
    required String method,
    required bool isDark,
    required Color dividerColor,
    required Future<void> Function(String) onSelected,
  }) {
    final bg = isDark ? const Color(0xFF232834) : const Color(0xFFF3F5F8);
    final fg = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    return PopupMenuButton<String>(
      tooltip: rt('切换验证方式', 'Switch Auth Mode'),
      offset: const Offset(0, 32),
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(10),
        side: BorderSide(color: dividerColor),
      ),
      color: isDark ? const Color(0xFF1E222B) : Colors.white,
      onSelected: onSelected,
      itemBuilder: (_) => [
        _verificationMenuItem(
            kUseTemporaryPassword, rt('仅使用临时验证码', 'One-Time Password Only'), method),
        _verificationMenuItem(
            kUsePermanentPassword, rt('仅使用自定义验证码', 'Permanent Password Only'), method),
        _verificationMenuItem(
            kUseBothPasswords, rt('同时使用两种验证码', 'Use Both Passwords'), method),
      ],
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
        decoration: BoxDecoration(
          color: bg,
          borderRadius: BorderRadius.circular(6),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Text(
              _verificationLabel(method),
              style: TextStyle(fontSize: 12.5, color: fg),
            ),
            const SizedBox(width: 4),
            Icon(Icons.keyboard_arrow_down_rounded, size: 16, color: fg),
          ],
        ),
      ),
    );
  }

  PopupMenuItem<String> _verificationMenuItem(
      String value, String label, String current) {
    final active = value == current;
    return PopupMenuItem<String>(
      value: value,
      child: Row(
        children: [
          Container(
            width: 6,
            height: 6,
            decoration: BoxDecoration(
              shape: BoxShape.circle,
              color: active ? const Color(0xFF2B73FF) : Colors.transparent,
            ),
          ),
          const SizedBox(width: 8),
          Text(
            label,
            style: TextStyle(
              fontSize: 13.5,
              fontWeight: active ? FontWeight.w600 : FontWeight.w400,
              color: active ? const Color(0xFF2B73FF) : null,
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildEmptyState(String title, String subtitle, bool isDark) {
    return Center(
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Container(
            width: 84,
            height: 84,
            decoration: BoxDecoration(
              color: isDark ? const Color(0xFF1E293B) : const Color(0xFFEAF3FF),
              borderRadius: BorderRadius.circular(22),
            ),
            child: const Icon(
              Icons.verified_user_outlined,
              size: 40,
              color: Color(0xFF60A5FA),
            ),
          ),
          const SizedBox(height: 16),
          Text(
            title,
            style: TextStyle(
              fontSize: 15,
              fontWeight: FontWeight.w500,
              color: isDark ? const Color(0xFF9CA3AF) : const Color(0xFF4E5969),
            ),
          ),
          if (subtitle.isNotEmpty) ...[
            const SizedBox(height: 6),
            Text(
              subtitle,
              style: TextStyle(
                fontSize: 12.5,
                color: isDark ? const Color(0xFF6B7280) : const Color(0xFF86909C),
              ),
            ),
          ],
        ],
      ),
    );
  }

  /// Page D: Settings (Screenshot 7 aligned)
  Widget _buildSettingsPage(
      BuildContext context, bool isDark, Color dividerColor) {
    final tabs = [
      rt('常规', 'General'),
      rt('安全', 'Security'),
      rt('显示与画质', 'Display'),
      rt('网络', 'Network'),
      rt('关于', 'About'),
    ];
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);

    return Obx(() {
      final activeTab = _shell.settingsTabIndex.value.clamp(0, tabs.length - 1);
      return Padding(
        padding: const EdgeInsets.fromLTRB(36, 26, 36, 24),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(
              rt('设置', 'Settings'),
              style: TextStyle(
                fontSize: 22,
                fontWeight: FontWeight.w700,
                color: titleColor,
              ),
            ),
            const SizedBox(height: 18),
            Row(
              children: List.generate(tabs.length, (i) {
                final selected = i == activeTab;
                return Padding(
                  padding: const EdgeInsets.only(right: 28),
                  child: InkWell(
                    onTap: () => _shell.settingsTabIndex.value = i,
                    borderRadius: BorderRadius.circular(4),
                    child: Column(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        Padding(
                          padding: const EdgeInsets.symmetric(vertical: 6),
                          child: Text(
                            tabs[i],
                            style: TextStyle(
                              fontSize: 14.5,
                              fontWeight:
                                  selected ? FontWeight.w600 : FontWeight.w400,
                              color: selected ? const Color(0xFF2B73FF) : subColor,
                            ),
                          ),
                        ),
                        Container(
                          width: 24,
                          height: 2.5,
                          decoration: BoxDecoration(
                            color: selected
                                ? const Color(0xFF2B73FF)
                                : Colors.transparent,
                            borderRadius: BorderRadius.circular(2),
                          ),
                        ),
                      ],
                    ),
                  ),
                );
              }),
            ),
            const SizedBox(height: 16),
            Expanded(
              child: activeTab == 1
                  ? _buildSecuritySettingsView(isDark, dividerColor)
                  : ListView(
                      children: [
                        if (activeTab == 0)
                          ..._buildGeneralSettings(isDark, dividerColor),
                        if (activeTab == 2)
                          ..._buildDisplaySettings(isDark, dividerColor),
                        if (activeTab == 3)
                          ..._buildNetworkSettings(isDark, dividerColor),
                        if (activeTab == 4)
                          ..._buildAboutSettings(isDark, dividerColor),
                      ],
                    ),
            ),
          ],
        ),
      );
    });
  }

  List<Widget> _buildGeneralSettings(bool isDark, Color dividerColor) {
    final themePref = MyTheme.getThemeModePreference();
    final currentLang = bind.mainGetLocalOption(key: kCommConfKeyLang);
    final langKey = (currentLang == 'en') ? 'en' : 'zh-cn';
    final autoUpdate = bind.mainGetLocalOption(key: 'remoto-auto-update') != 'N';
    final hwcodec = bind.mainGetOptionSync(key: kOptionEnableHwcodec) != 'N';
    final closeActionRaw = bind.mainGetLocalOption(key: _kCloseActionKey);
    final closeAction = (closeActionRaw == 'tray' || closeActionRaw == 'exit')
        ? closeActionRaw
        : '';

    return [
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.close_fullscreen_rounded,
        title: rt('关闭主窗口时', 'When Closing Window'),
        subtitle: rt('选择点击右上角关闭按钮时的默认行为', 'Default action when clicking the close button'),
        trailing: _SegmentedPills<String>(
          isDark: isDark,
          value: closeAction,
          items: {
            '': rt('每次询问', 'Ask'),
            'tray': rt('最小化托盘', 'Minimize'),
            'exit': rt('直接退出', 'Quit'),
          },
          onChanged: (v) async {
            await bind.mainSetLocalOption(key: _kCloseActionKey, value: v);
            if (mounted) setState(() {});
          },
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.palette_outlined,
        title: rt('外观主题', 'Appearance'),
        subtitle: rt('默认浅色风格，也可切换深色或跟随系统', 'Light by default, or switch to Dark / System'),
        trailing: _SegmentedPills<ThemeMode>(
          isDark: isDark,
          value: themePref,
          items: {
            ThemeMode.light: rt('浅色', 'Light'),
            ThemeMode.dark: rt('深色', 'Dark'),
            ThemeMode.system: rt('跟随系统', 'System'),
          },
          onChanged: (m) async {
            await MyTheme.changeDarkMode(m);
            if (mounted) setState(() {});
          },
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.translate_rounded,
        title: rt('界面语言', 'Language'),
        subtitle: rt('仅保留简体中文与 English', 'Simplified Chinese & English'),
        trailing: _SegmentedPills<String>(
          isDark: isDark,
          value: langKey,
          items: const {'zh-cn': '简体中文', 'en': 'English'},
          onChanged: (key) async {
            await bind.mainSetLocalOption(key: kCommConfKeyLang, value: key);
            reloadAllWindows();
            bind.mainChangeLanguage(lang: key);
            if (mounted) setState(() {});
          },
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.system_update_alt_rounded,
        title: rt('启动时自动检查更新', 'Auto-Check Updates'),
        subtitle: rt('检测到新版本时弹窗提示，支持一键静默覆盖重启',
            'Notify on startup and support 1-click silent hot-update'),
        trailing: Switch(
          value: autoUpdate,
          activeColor: Colors.white,
          activeTrackColor: const Color(0xFF2B73FF),
          onChanged: (v) async {
            await bind.mainSetLocalOption(
                key: 'remoto-auto-update', value: v ? 'Y' : 'N');
            if (mounted) setState(() {});
          },
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.memory_rounded,
        title: rt('硬件编解码加速', 'Hardware Codec'),
        subtitle: rt('开启 GPU 硬件编解码以降低延迟并稳定 60/120 FPS',
            'Use GPU hardware encoding/decoding for low latency 60/120 FPS'),
        trailing: Switch(
          value: hwcodec,
          activeColor: Colors.white,
          activeTrackColor: const Color(0xFF2B73FF),
          onChanged: (v) async {
            await bind.mainSetOption(
                key: kOptionEnableHwcodec, value: v ? 'Y' : 'N');
            if (mounted) setState(() {});
          },
        ),
      ),
    ];
  }

  /// Security Settings Tab (Screenshot 7 exact alignment, uses AnimatedBuilder)
  Widget _buildSecuritySettingsView(bool isDark, Color dividerColor) {
    final allowFileTransfer =
        bind.mainGetOptionSync(key: kOptionEnableFileTransfer) != 'N';
    final allowClipboard =
        bind.mainGetOptionSync(key: kOptionEnableClipboard) != 'N';

    return AnimatedBuilder(
      animation: gFFI.serverModel,
      builder: (ctx, _) {
        final serverModel = gFFI.serverModel;
        final method = serverModel.verificationMethod;

        return ListView(
          children: [
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.hub_outlined,
              title: rt('允许他人远程协助', 'Allow Remote Assist'),
              subtitle: rt('关闭后将暂停接收所有外部远程控制请求',
                  'Disable to block all incoming remote control requests'),
              trailing: Switch(
                value: _allowRemoteAssist,
                activeColor: Colors.white,
                activeTrackColor: const Color(0xFF2B73FF),
                onChanged: (v) async {
                  setState(() => _allowRemoteAssist = v);
                  await bind.mainSetOption(
                      key: kOptionStopService, value: v ? '' : 'Y');
                  if (v) {
                    gFFI.serverModel.startService();
                  } else {
                    gFFI.serverModel.stopService();
                  }
                },
              ),
            ),
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.verified_user_outlined,
              title: rt('远程协助验证方式', 'Authentication Mode'),
              subtitle: rt('通过本机【设备 ID】和【验证码】连接时的密码策略',
                  'Password policy for incoming remote connections'),
              trailing: _buildVerificationDropdown(
                method: method,
                isDark: isDark,
                dividerColor: dividerColor,
                onSelected: (v) async {
                  await serverModel.setVerificationMethod(v);
                  if (mounted) setState(() {});
                },
              ),
            ),
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.lock_outline_rounded,
              title: rt('自定义永久验证码（固定密码）', 'Permanent Password'),
              subtitle: rt('设置后配合「信任设备」可随时一键免密无人值守连接本机',
                  'Enable unattended 1-click access for trusted devices'),
              trailing: OutlinedButton(
                onPressed: _showSetPermanentPasswordDialog,
                style: OutlinedButton.styleFrom(
                  side: BorderSide(color: dividerColor),
                  shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                ),
                child: Text(rt('设置永久密码', 'Set Password'),
                    style: const TextStyle(fontSize: 13)),
              ),
            ),
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.drive_file_move_outlined,
              title: rt('被远程协助时允许文件互传', 'Allow File Transfer'),
              subtitle: rt('开启后，可通过文件传输与主控端双向传输文件',
                  'Allow bidirectional file transfer during remote sessions'),
              trailing: Switch(
                value: allowFileTransfer,
                activeColor: Colors.white,
                activeTrackColor: const Color(0xFF2B73FF),
                onChanged: (v) async {
                  await bind.mainSetOption(
                      key: kOptionEnableFileTransfer, value: v ? 'Y' : 'N');
                  if (mounted) setState(() {});
                },
              ),
            ),
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.visibility_off_outlined,
              title: rt('允许主控开启防窥模式（物理黑屏 + 锁键鼠）', 'Allow Privacy Mode (Black Screen + Input Lock)'),
              subtitle: rt('开启防窥后本机物理屏幕黑屏并防本地误触，随时按 Ctrl+Alt+P 紧急退出',
                  'Blanks physical monitor and blocks local input; press Ctrl+Alt+P anytime to exit'),
              trailing: Switch(
                value: bind.mainGetOptionSync(key: _kAllowPrivacyKey) != 'N',
                activeColor: Colors.white,
                activeTrackColor: const Color(0xFF2B73FF),
                onChanged: (v) async {
                  await bind.mainSetOption(key: _kAllowPrivacyKey, value: v ? 'Y' : 'N');
                  if (mounted) setState(() {});
                },
              ),
            ),
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.shield_outlined,
              title: rt('被远程控制时自动开启防窥模式', 'Auto-Enable Privacy Mode When Controlled'),
              subtitle: rt('有主控端连入本机时立即自动黑屏防窥，断开自动亮屏恢复',
                  'Automatically activates privacy screen on incoming session and restores on disconnect'),
              trailing: Switch(
                value: bind.mainGetOptionSync(key: _kAutoPrivacyKey) == 'Y',
                activeColor: Colors.white,
                activeTrackColor: const Color(0xFF2B73FF),
                onChanged: (v) async {
                  await bind.mainSetOption(key: _kAutoPrivacyKey, value: v ? 'Y' : 'N');
                  if (mounted) setState(() {});
                },
              ),
            ),
            _SettingsCard(
              isDark: isDark,
              dividerColor: dividerColor,
              icon: Icons.content_paste_outlined,
              title: rt('被远程协助时允许同步剪贴板', 'Allow Clipboard Sync'),
              subtitle: rt('开启后，主控端与被控端可共享文字剪贴板内容',
                  'Allow sharing clipboard content between controller and host'),
              trailing: Switch(
                value: allowClipboard,
                activeColor: Colors.white,
                activeTrackColor: const Color(0xFF2B73FF),
                onChanged: (v) async {
                  await bind.mainSetOption(
                      key: kOptionEnableClipboard, value: v ? 'Y' : 'N');
                  if (mounted) setState(() {});
                },
              ),
            ),
          ],
        );
      },
    );
  }

  Future<void> _showSetPermanentPasswordDialog() async {
    final pwdCtrl = TextEditingController();
    final confirmCtrl = TextEditingController();
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(rt('设置永久密码（自定义验证码）', 'Set Permanent Password')),
        content: SizedBox(
          width: 340,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              TextField(
                controller: pwdCtrl,
                obscureText: true,
                autofocus: true,
                decoration: InputDecoration(
                    labelText: rt('新密码（至少 6 位）', 'New Password (min 6 chars)')),
              ),
              const SizedBox(height: 12),
              TextField(
                controller: confirmCtrl,
                obscureText: true,
                decoration: InputDecoration(
                    labelText: rt('确认新密码', 'Confirm New Password')),
              ),
            ],
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: Text(rt('取消', 'Cancel'))),
          ElevatedButton(
            onPressed: () => Navigator.pop(ctx, true),
            style: ElevatedButton.styleFrom(backgroundColor: const Color(0xFF2B73FF)),
            child: Text(rt('保存', 'Save'), style: const TextStyle(color: Colors.white)),
          ),
        ],
      ),
    );
    if (ok == true) {
      final p1 = pwdCtrl.text;
      if (p1.length < 6) {
        _toast(rt('密码长度不能少于 6 位', 'Password must be at least 6 characters'));
        return;
      }
      if (p1 != confirmCtrl.text) {
        _toast(rt('两次输入的密码不一致', 'Passwords do not match'));
        return;
      }
      final res = await bind.mainSetPermanentPasswordWithResult(password: p1);
      if (res) {
        if (gFFI.serverModel.verificationMethod == kUseTemporaryPassword) {
          await gFFI.serverModel.setVerificationMethod(kUseBothPasswords);
        }
        await bind.mainSetOption(key: 'approve-mode', value: 'password');
        _toast(rt('永久密码已保存（已启用免确认直连）',
            'Permanent password saved (unattended direct connect enabled)'));
      } else {
        _toast(rt('保存永久密码失败', 'Failed to save permanent password'));
      }
    }
  }

  List<Widget> _buildDisplaySettings(bool isDark, Color dividerColor) {
    final fpsRaw = bind.mainGetOptionSync(key: 'custom-fps');
    final parsedFps = int.tryParse(fpsRaw) ?? 60;
    final fpsTier = parsedFps <= 30 ? 30 : (parsedFps >= 100 ? 120 : 60);

    final qualityRaw = bind.mainGetUserDefaultOption(key: kOptionImageQuality);
    final quality = qualityRaw.isEmpty ? kRemoteImageQualityBalanced : qualityRaw;

    return [
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.desktop_windows_outlined,
        title: rt('主控单屏连多屏时自动开启 UU 超级屏', 'Auto-Enable UU Super-Screen (Single -> Multi Monitor)'),
        subtitle: rt('连接多显示器被控机时自动折叠为单主屏归拢窗口，断开/崩溃自动还原多屏',
            'Collapses multi-monitor host to primary screen during session and auto-restores'),
        trailing: Switch(
          value: bind.mainGetLocalOption(key: _kAutoSuperScreenKey) == 'Y',
          activeColor: Colors.white,
          activeTrackColor: const Color(0xFF2B73FF),
          onChanged: (v) async {
            await bind.mainSetLocalOption(key: _kAutoSuperScreenKey, value: v ? 'Y' : 'N');
            if (mounted) setState(() {});
          },
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.speed_rounded,
        title: rt('目标帧率 (FPS)', 'Target Frame Rate (FPS)'),
        subtitle: rt('默认 60 FPS 起步，弱网优先降码率保帧率，高刷屏可选 120 FPS',
            '60 FPS default, lowers bitrate before FPS on weak networks, 120 FPS supported'),
        trailing: _SegmentedPills<int>(
          isDark: isDark,
          value: fpsTier,
          items: const {30: '30 FPS', 60: '60 FPS', 120: '120 FPS'},
          onChanged: (v) async {
            await bind.mainSetOption(key: 'custom-fps', value: '$v');
            if (mounted) setState(() {});
            _toast(rt('目标帧率已设为 $v FPS', 'Target FPS set to $v FPS'));
          },
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.hd_outlined,
        title: rt('默认画面质量', 'Default Image Quality'),
        subtitle: rt('控制远程桌面初始码率档位', 'Initial bitrate preset for remote sessions'),
        trailing: _SegmentedPills<String>(
          isDark: isDark,
          value: (quality == kRemoteImageQualityBest ||
                  quality == kRemoteImageQualityLow)
              ? quality
              : kRemoteImageQualityBalanced,
          items: {
            kRemoteImageQualityLow: rt('流畅优先', 'Fast'),
            kRemoteImageQualityBalanced: rt('均衡', 'Balanced'),
            kRemoteImageQualityBest: rt('画质优先', 'Best'),
          },
          onChanged: (v) async {
            await bind.mainSetUserDefaultOption(
                key: kOptionImageQuality, value: v);
            if (mounted) setState(() {});
          },
        ),
      ),
    ];
  }

  List<Widget> _buildNetworkSettings(bool isDark, Color dividerColor) {
    final bypassEnabled = bind.mainGetOptionSync(key: _kVpnBypassKey) != 'N';
    return [
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.dns_outlined,
        title: rt('ID / 中继服务器', 'ID / Relay Server'),
        subtitle: rt('配置自建信令服务器与纯 UDP 中继节点', 'Configure custom signaling and Pure-UDP relay server'),
        trailing: ElevatedButton(
          onPressed: () => showServerSettings(gFFI.dialogManager, setState),
          style: ElevatedButton.styleFrom(
            backgroundColor: const Color(0xFF2B73FF),
            foregroundColor: Colors.white,
            elevation: 0,
            shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
          ),
          child: Text(rt('配置服务器', 'Configure'), style: const TextStyle(fontSize: 13)),
        ),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.alt_route_rounded,
        title: rt('自动绕过 VPN / TUN 直连（支持 IPv4/IPv6 双栈）', 'Auto-Bypass VPN/TUN (IPv4/IPv6 Dual-Stack)'),
        subtitle: rt('自动绑定物理网卡直连并豁免私有内网网段，关闭后全部流量遵循系统默认路由',
            'Binds physical NIC for P2P/relay while exempting private/VPN subnets'),
        trailing: Switch(
          value: bypassEnabled,
          activeColor: Colors.white,
          activeTrackColor: const Color(0xFF2B73FF),
          onChanged: (v) async {
            await bind.mainSetOption(key: _kVpnBypassKey, value: v ? 'Y' : 'N');
            if (mounted) setState(() {});
          },
        ),
      ),
    ];
  }

  Widget _buildControlledLockedView(
      BuildContext context, bool isDark, Color dividerColor) {
    final now = DateTime.now();
    final clients = gFFI.serverModel.clients;
    final activeClients = clients.where((c) => !c.disconnected).toList();
    for (final c in activeClients) {
      _controlledSince.putIfAbsent(c.id, () => now);
    }
    DateTime? earliest;
    for (final c in activeClients) {
      final t = _controlledSince[c.id];
      if (t != null && (earliest == null || t.isBefore(earliest))) {
        earliest = t;
      }
    }
    final totalElapsed =
        earliest != null ? now.difference(earliest) : Duration.zero;

    final bg = isDark ? const Color(0xFF14161B) : const Color(0xFFF3F5F8);
    final cardBg = isDark ? const Color(0xFF1B1E26) : Colors.white;
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);
    final canModifyPerm = bind.mainGetBuildinOption(
            key: kOptionEnablePermChangeInAcceptWindow) !=
        'N';
    final showAccept = gFFI.serverModel.approveMode != 'password';

    return Container(
      color: bg,
      child: Column(
        children: [
          // UU-style Blue Controlled Hero Banner
          Container(
            width: double.infinity,
            padding: const EdgeInsets.fromLTRB(28, 22, 28, 20),
            decoration: const BoxDecoration(
              gradient: LinearGradient(
                begin: Alignment.topLeft,
                end: Alignment.bottomRight,
                colors: [Color(0xFF2B7BFF), Color(0xFF1D63EB)],
              ),
            ),
            child: Stack(
              children: [
                Positioned(
                  right: 110,
                  top: -14,
                  child: Icon(
                    Icons.cast_connected_rounded,
                    size: 96,
                    color: Colors.white.withOpacity(0.10),
                  ),
                ),
                Row(
                  crossAxisAlignment: CrossAxisAlignment.center,
                  children: [
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Row(
                            crossAxisAlignment: CrossAxisAlignment.baseline,
                            textBaseline: TextBaseline.alphabetic,
                            children: [
                              Text(
                                rt('本机被控中', 'Being Controlled'),
                                style: const TextStyle(
                                  color: Colors.white,
                                  fontSize: 21,
                                  fontWeight: FontWeight.w700,
                                ),
                              ),
                              const SizedBox(width: 14),
                              Text(
                                _formatControlledDuration(totalElapsed),
                                style: const TextStyle(
                                  color: Colors.white,
                                  fontSize: 21,
                                  fontWeight: FontWeight.w600,
                                  fontFeatures: [FontFeature.tabularFigures()],
                                ),
                              ),
                            ],
                          ),
                          const SizedBox(height: 6),
                          Text(
                            activeClients.isEmpty
                                ? rt(
                                    '正在同步远控会话状态，已锁定对外发起连接以防止套娃',
                                    'Syncing remote session; outgoing connections are locked to prevent nesting',
                                  )
                                : rt(
                                    '当前有 ${activeClients.length} 台设备正在控制此电脑 · 已锁定对外发起连接',
                                    '${activeClients.length} device(s) controlling this PC · Outgoing connections locked',
                                  ),
                            style: TextStyle(
                              color: Colors.white.withOpacity(0.92),
                              fontSize: 13,
                            ),
                          ),
                        ],
                      ),
                    ),
                    if (activeClients.isNotEmpty) ...[
                      const SizedBox(width: 16),
                      SizedBox(
                        height: 36,
                        child: ElevatedButton.icon(
                          onPressed: () async {
                            await gFFI.serverModel.closeAll(byOperator: true);
                          },
                          icon: const Icon(Icons.link_off_rounded, size: 16),
                          label: Text(
                            rt('断开所有远控', 'Disconnect All'),
                            style: const TextStyle(
                                fontSize: 13, fontWeight: FontWeight.w500),
                          ),
                          style: ElevatedButton.styleFrom(
                            backgroundColor: Colors.white,
                            foregroundColor: const Color(0xFF1D2129),
                            elevation: 0,
                            padding: const EdgeInsets.symmetric(horizontal: 16),
                            shape: RoundedRectangleBorder(
                                borderRadius: BorderRadius.circular(8)),
                          ),
                        ),
                      ),
                    ],
                  ],
                ),
              ],
            ),
          ),
          // Body: Quick Controls + Connected Controllers + Live File Transfers
          Expanded(
            child: ListView(
              padding: const EdgeInsets.fromLTRB(26, 18, 26, 22),
              children: [
                // Quick Local Controls Card (Privacy Mode + Super-Screen restore)
                Container(
                  padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 12),
                  decoration: BoxDecoration(
                    color: cardBg,
                    borderRadius: BorderRadius.circular(12),
                    border: Border.all(color: dividerColor),
                  ),
                  child: Row(
                    children: [
                      const Icon(Icons.visibility_off_outlined,
                          color: Color(0xFF2B73FF), size: 20),
                      const SizedBox(width: 12),
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Text(
                              rt('防窥模式', 'Privacy Mode'),
                              style: TextStyle(
                                fontSize: 14,
                                fontWeight: FontWeight.w600,
                                color: titleColor,
                              ),
                            ),
                            Text(
                              rt('本地按 Ctrl + Alt + P 随时紧急退出',
                                  'Press Ctrl + Alt + P locally to exit anytime'),
                              style: TextStyle(fontSize: 11.5, color: subColor),
                            ),
                          ],
                        ),
                      ),
                      if (_superScreenOn) ...[
                        OutlinedButton.icon(
                          onPressed: () {
                            bind.mainSetSuperScreen(on: false);
                            setState(() => _superScreenOn = false);
                          },
                          icon: const Icon(Icons.desktop_windows_outlined, size: 15),
                          label: Text(
                            rt('恢复多屏拓扑', 'Restore Monitors'),
                            style: const TextStyle(fontSize: 12),
                          ),
                          style: OutlinedButton.styleFrom(
                            foregroundColor: titleColor,
                            side: BorderSide(color: dividerColor),
                            padding: const EdgeInsets.symmetric(horizontal: 12),
                            shape: RoundedRectangleBorder(
                                borderRadius: BorderRadius.circular(8)),
                          ),
                        ),
                        const SizedBox(width: 12),
                      ],
                      Switch(
                        value: _privacyCurtainOn,
                        activeColor: Colors.white,
                        activeTrackColor: const Color(0xFF2B73FF),
                        onChanged: (v) {
                          final ok = bind.mainSetPrivacyCurtain(on: v);
                          if (v && !ok) {
                            setState(() => _privacyCurtainOn = false);
                            _toast(rt(
                              '防窥模式开启失败：系统不支持或屏幕保护未生效',
                              'Failed to enable Privacy Mode: display protection unavailable',
                            ));
                            return;
                          }
                          setState(() => _privacyCurtainOn = v);
                        },
                      ),
                    ],
                  ),
                ),
                const SizedBox(height: 16),
                Row(
                  children: [
                    Text(
                      rt('控制端设备', 'Connected Controllers'),
                      style: TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w600,
                        color: subColor,
                      ),
                    ),
                    const SizedBox(width: 8),
                    Container(
                      padding: const EdgeInsets.symmetric(
                          horizontal: 7, vertical: 1),
                      decoration: BoxDecoration(
                        color: const Color(0xFF2B73FF).withOpacity(0.12),
                        borderRadius: BorderRadius.circular(10),
                      ),
                      child: Text(
                        '${clients.length}',
                        style: const TextStyle(
                          fontSize: 11,
                          fontWeight: FontWeight.w600,
                          color: Color(0xFF2B73FF),
                        ),
                      ),
                    ),
                    const Spacer(),
                    TextButton.icon(
                      onPressed: () => gFFI.serverModel.updateClientState(),
                      icon: Icon(Icons.refresh_rounded, size: 15, color: subColor),
                      label: Text(
                        rt('刷新状态', 'Refresh'),
                        style: TextStyle(fontSize: 12, color: subColor),
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 8),
                if (clients.isEmpty)
                  Container(
                    padding: const EdgeInsets.all(22),
                    decoration: BoxDecoration(
                      color: cardBg,
                      borderRadius: BorderRadius.circular(12),
                      border: Border.all(color: dividerColor),
                    ),
                    child: Row(
                      children: [
                        Container(
                          width: 38,
                          height: 38,
                          decoration: BoxDecoration(
                            color: const Color(0xFF22C55E).withOpacity(0.14),
                            borderRadius: BorderRadius.circular(10),
                          ),
                          child: const Icon(Icons.sync_rounded,
                              color: Color(0xFF22C55E), size: 20),
                        ),
                        const SizedBox(width: 14),
                        Expanded(
                          child: Text(
                            rt(
                              '检测到活跃的远控传入会话，正在同步控制端详情...',
                              'Active incoming remote session detected, syncing peer details...',
                            ),
                            style: TextStyle(fontSize: 13, color: subColor),
                          ),
                        ),
                      ],
                    ),
                  )
                else
                  for (final client in clients)
                    _buildControlledClientCard(
                      client: client,
                      now: now,
                      isDark: isDark,
                      cardBg: cardBg,
                      dividerColor: dividerColor,
                      titleColor: titleColor,
                      subColor: subColor,
                      showAccept: showAccept,
                      canModifyPerm: canModifyPerm,
                    ),
                const SizedBox(height: 12),
                _buildControlledFileTransferSection(
                  isDark: isDark,
                  cardBg: cardBg,
                  dividerColor: dividerColor,
                  titleColor: titleColor,
                  subColor: subColor,
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildControlledClientCard({
    required Client client,
    required DateTime now,
    required bool isDark,
    required Color cardBg,
    required Color dividerColor,
    required Color titleColor,
    required Color subColor,
    required bool showAccept,
    required bool canModifyPerm,
  }) {
    final start = _controlledSince[client.id] ?? now;
    final elapsed = now.difference(start);
    final modeLabel = client.isFileTransfer
        ? rt('文件传输', 'File Transfer')
        : (client.isTerminal
            ? rt('终端', 'Terminal')
            : (client.isViewCamera
                ? rt('查看摄像头', 'View Camera')
                : (client.portForward.isNotEmpty
                    ? rt('端口转发', 'Port Forward')
                    : rt('远程控制', 'Remote Control'))));
    final displayName = client.name.trim().isNotEmpty
        ? client.name.trim()
        : (client.peerId.isNotEmpty
            ? _formatId(client.peerId)
            : rt('远控设备 #${client.id}', 'Controller #${client.id}'));
    final showPeerIdSub = client.name.trim().isNotEmpty &&
        client.peerId.isNotEmpty &&
        client.name.trim() != client.peerId;

    final Color statusColor;
    final String statusText;
    if (client.disconnected) {
      statusColor = const Color(0xFF9CA3AF);
      statusText = rt('已断开', 'Disconnected');
    } else if (!client.authorized) {
      statusColor = const Color(0xFFF59E0B);
      statusText = rt('等待确认', 'Pending Approval');
    } else {
      statusColor = const Color(0xFF22C55E);
      statusText = rt('已连接', 'Connected');
    }

    return Container(
      margin: const EdgeInsets.only(bottom: 10),
      padding: const EdgeInsets.all(16),
      decoration: BoxDecoration(
        color: cardBg,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(
          color: !client.authorized && !client.disconnected
              ? const Color(0xFFF59E0B).withOpacity(0.55)
              : dividerColor,
        ),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Container(
                width: 36,
                height: 36,
                decoration: BoxDecoration(
                  color: client.disconnected
                      ? const Color(0xFFA9B1BC)
                      : (!client.authorized
                          ? const Color(0xFFF59E0B)
                          : const Color(0xFF2B73FF)),
                  borderRadius: BorderRadius.circular(9),
                ),
                child: Icon(
                  client.isFileTransfer
                      ? Icons.drive_file_move_outlined
                      : (client.isTerminal
                          ? Icons.terminal_rounded
                          : Icons.desktop_windows_rounded),
                  color: Colors.white,
                  size: 19,
                ),
              ),
              const SizedBox(width: 12),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Row(
                      children: [
                        Flexible(
                          child: Text(
                            displayName,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              fontSize: 14.5,
                              fontWeight: FontWeight.w600,
                              color: titleColor,
                            ),
                          ),
                        ),
                        if (showPeerIdSub) ...[
                          const SizedBox(width: 6),
                          Text(
                            '(${_formatId(client.peerId)})',
                            style: TextStyle(fontSize: 12, color: subColor),
                          ),
                        ],
                      ],
                    ),
                    const SizedBox(height: 4),
                    Wrap(
                      spacing: 8,
                      runSpacing: 4,
                      crossAxisAlignment: WrapCrossAlignment.center,
                      children: [
                        Container(
                          padding: const EdgeInsets.symmetric(
                              horizontal: 7, vertical: 1.5),
                          decoration: BoxDecoration(
                            color: statusColor.withOpacity(0.12),
                            borderRadius: BorderRadius.circular(4),
                          ),
                          child: Text(
                            statusText,
                            style: TextStyle(
                              fontSize: 11,
                              fontWeight: FontWeight.w600,
                              color: statusColor,
                            ),
                          ),
                        ),
                        Container(
                          padding: const EdgeInsets.symmetric(
                              horizontal: 7, vertical: 1.5),
                          decoration: BoxDecoration(
                            borderRadius: BorderRadius.circular(4),
                            border: Border.all(color: dividerColor),
                          ),
                          child: Text(
                            modeLabel,
                            style: TextStyle(fontSize: 11, color: subColor),
                          ),
                        ),
                        if (!client.disconnected)
                          Text(
                            rt(
                              '连接时长 ${_formatControlledDuration(elapsed)}',
                              'Duration ${_formatControlledDuration(elapsed)}',
                            ),
                            style: TextStyle(
                              fontSize: 11.5,
                              color: subColor,
                              fontFeatures: const [FontFeature.tabularFigures()],
                            ),
                          ),
                      ],
                    ),
                  ],
                ),
              ),
              const SizedBox(width: 12),
              if (!client.authorized && !client.disconnected) ...[
                if (showAccept) ...[
                  SizedBox(
                    height: 32,
                    child: ElevatedButton(
                      onPressed: () {
                        gFFI.cmFileModel.updateCurrentClientId(client.id);
                        gFFI.serverModel.sendLoginResponse(client, true);
                      },
                      style: ElevatedButton.styleFrom(
                        backgroundColor: const Color(0xFF2B73FF),
                        foregroundColor: Colors.white,
                        elevation: 0,
                        padding: const EdgeInsets.symmetric(horizontal: 14),
                        shape: RoundedRectangleBorder(
                            borderRadius: BorderRadius.circular(7)),
                      ),
                      child: Text(rt('接受', 'Accept'),
                          style: const TextStyle(fontSize: 12.5)),
                    ),
                  ),
                  const SizedBox(width: 8),
                ],
                SizedBox(
                  height: 32,
                  child: OutlinedButton(
                    onPressed: () =>
                        gFFI.serverModel.sendLoginResponse(client, false),
                    style: OutlinedButton.styleFrom(
                      foregroundColor: const Color(0xFFEF4444),
                      side: BorderSide(
                          color: const Color(0xFFEF4444).withOpacity(0.45)),
                      padding: const EdgeInsets.symmetric(horizontal: 14),
                      shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(7)),
                    ),
                    child: Text(rt('拒绝', 'Reject'),
                        style: const TextStyle(fontSize: 12.5)),
                  ),
                ),
              ] else if (!client.disconnected)
                SizedBox(
                  height: 32,
                  child: OutlinedButton(
                    onPressed: () =>
                        bind.cmCloseConnection(connId: client.id),
                    style: OutlinedButton.styleFrom(
                      foregroundColor: const Color(0xFFEF4444),
                      side: BorderSide(
                          color: const Color(0xFFEF4444).withOpacity(0.45)),
                      padding: const EdgeInsets.symmetric(horizontal: 14),
                      shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(7)),
                    ),
                    child: Text(rt('断开远控', 'Disconnect'),
                        style: const TextStyle(fontSize: 12.5)),
                  ),
                )
              else
                SizedBox(
                  height: 32,
                  child: OutlinedButton(
                    onPressed: () =>
                        bind.cmRemoveDisconnectedConnection(connId: client.id),
                    style: OutlinedButton.styleFrom(
                      foregroundColor: titleColor,
                      side: BorderSide(color: dividerColor),
                      padding: const EdgeInsets.symmetric(horizontal: 14),
                      shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(7)),
                    ),
                    child: Text(rt('关闭', 'Close'),
                        style: const TextStyle(fontSize: 12.5)),
                  ),
                ),
            ],
          ),
          if (client.authorized &&
              !client.disconnected &&
              client.type_() == ClientType.remote) ...[
            const SizedBox(height: 10),
            Wrap(
              spacing: 8,
              runSpacing: 6,
              children: [
                _buildPermToggleChip(
                  icon: Icons.keyboard_outlined,
                  label: rt('键鼠控制', 'Input'),
                  enabled: client.keyboard,
                  canModify: canModifyPerm,
                  isDark: isDark,
                  dividerColor: dividerColor,
                  onTap: () {
                    final next = !client.keyboard;
                    bind.cmSwitchPermission(
                        connId: client.id, name: 'keyboard', enabled: next);
                    setState(() => client.keyboard = next);
                  },
                ),
                _buildPermToggleChip(
                  icon: Icons.content_paste_outlined,
                  label: rt('剪贴板', 'Clipboard'),
                  enabled: client.clipboard,
                  canModify: canModifyPerm,
                  isDark: isDark,
                  dividerColor: dividerColor,
                  onTap: () {
                    final next = !client.clipboard;
                    bind.cmSwitchPermission(
                        connId: client.id, name: 'clipboard', enabled: next);
                    setState(() => client.clipboard = next);
                  },
                ),
                _buildPermToggleChip(
                  icon: Icons.volume_up_outlined,
                  label: rt('音频', 'Audio'),
                  enabled: client.audio,
                  canModify: canModifyPerm,
                  isDark: isDark,
                  dividerColor: dividerColor,
                  onTap: () {
                    final next = !client.audio;
                    bind.cmSwitchPermission(
                        connId: client.id, name: 'audio', enabled: next);
                    setState(() => client.audio = next);
                  },
                ),
                _buildPermToggleChip(
                  icon: Icons.drive_file_move_outlined,
                  label: rt('文件传输', 'File'),
                  enabled: client.file,
                  canModify: canModifyPerm,
                  isDark: isDark,
                  dividerColor: dividerColor,
                  onTap: () {
                    final next = !client.file;
                    bind.cmSwitchPermission(
                        connId: client.id, name: 'file', enabled: next);
                    setState(() => client.file = next);
                  },
                ),
              ],
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildPermToggleChip({
    required IconData icon,
    required String label,
    required bool enabled,
    required bool canModify,
    required bool isDark,
    required Color dividerColor,
    required VoidCallback onTap,
  }) {
    final activeBg = const Color(0xFF2B73FF).withOpacity(0.12);
    final fg = enabled
        ? const Color(0xFF2B73FF)
        : (isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280));
    return InkWell(
      onTap: canModify ? onTap : null,
      borderRadius: BorderRadius.circular(6),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 5),
        decoration: BoxDecoration(
          color: enabled ? activeBg : Colors.transparent,
          borderRadius: BorderRadius.circular(6),
          border: Border.all(
            color: enabled
                ? const Color(0xFF2B73FF).withOpacity(0.45)
                : dividerColor,
          ),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(icon, size: 13.5, color: fg),
            const SizedBox(width: 5),
            Text(
              label,
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: enabled ? FontWeight.w600 : FontWeight.w400,
                color: fg,
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildControlledFileTransferSection({
    required bool isDark,
    required Color cardBg,
    required Color dividerColor,
    required Color titleColor,
    required Color subColor,
  }) {
    return Obx(() {
      final jobs = <CmFileLog>[];
      final seenKeys = <String>{};
      // Always touch currentJobTable so GetX tracks at least one Rx observable.
      for (final item in gFFI.cmFileModel.currentJobTable) {
        final key = '${item.id}_${item.action}_${item.fileName}';
        if (seenKeys.add(key)) jobs.add(item);
      }
      for (final client in gFFI.serverModel.clients) {
        final table = gFFI.cmFileModel.jobTableForClient(client.id);
        if (table == null) continue;
        for (final item in table) {
          final key = '${item.id}_${item.action}_${item.fileName}';
          if (seenKeys.add(key)) jobs.add(item);
        }
      }

      if (jobs.isEmpty) {
        return const SizedBox.shrink();
      }

      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Text(
                rt('文件传输动态', 'File Transfer Activity'),
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: subColor,
                ),
              ),
              const SizedBox(width: 8),
              Container(
                padding:
                    const EdgeInsets.symmetric(horizontal: 7, vertical: 1),
                decoration: BoxDecoration(
                  color: const Color(0xFF2B73FF).withOpacity(0.12),
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Text(
                  '${jobs.length}',
                  style: const TextStyle(
                    fontSize: 11,
                    fontWeight: FontWeight.w600,
                    color: Color(0xFF2B73FF),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 8),
          for (final item in jobs.reversed.take(20))
            _buildFileTransferLogRow(
              item: item,
              isDark: isDark,
              cardBg: cardBg,
              dividerColor: dividerColor,
              titleColor: titleColor,
              subColor: subColor,
            ),
        ],
      );
    });
  }

  Widget _buildFileTransferLogRow({
    required CmFileLog item,
    required bool isDark,
    required Color cardBg,
    required Color dividerColor,
    required Color titleColor,
    required Color subColor,
  }) {
    final IconData icon;
    final String actionLabel;
    switch (item.action) {
      case CmFileAction.remoteToLocal:
        icon = Icons.arrow_downward_rounded;
        actionLabel = rt('接收', 'Receive');
        break;
      case CmFileAction.localToRemote:
        icon = Icons.arrow_upward_rounded;
        actionLabel = rt('发送', 'Send');
        break;
      case CmFileAction.remove:
        icon = Icons.delete_outline_rounded;
        actionLabel = rt('删除', 'Delete');
        break;
      case CmFileAction.createDir:
        icon = Icons.create_new_folder_outlined;
        actionLabel = rt('新建文件夹', 'New Folder');
        break;
      case CmFileAction.rename:
        icon = Icons.drive_file_rename_outline_rounded;
        actionLabel = rt('重命名', 'Rename');
        break;
      case CmFileAction.none:
        icon = Icons.insert_drive_file_outlined;
        actionLabel = rt('文件', 'File');
        break;
    }

    final double? progress = (item.isTransfer() && item.totalSize > 0)
        ? (item.finishedSize / item.totalSize).clamp(0.0, 1.0)
        : null;
    final isInProgress = item.state == JobState.inProgress;
    final isError = item.state == JobState.error;
    final String statusText;
    if (isInProgress && progress != null) {
      final pct = (progress * 100).toStringAsFixed(0);
      final speed = item.speed > 0
          ? ' · ${readableFileSize(item.speed)}/s'
          : '';
      statusText =
          '$pct% (${readableFileSize(item.finishedSize.toDouble())} / ${readableFileSize(item.totalSize.toDouble())})$speed';
    } else if (item.state == JobState.done && item.err == 'skipped') {
      statusText = rt('已跳过', 'Skipped');
    } else if (item.state == JobState.done) {
      statusText = item.totalSize > 0
          ? rt('已完成 · ${readableFileSize(item.totalSize.toDouble())}',
              'Done · ${readableFileSize(item.totalSize.toDouble())}')
          : rt('已完成', 'Done');
    } else if (isError) {
      statusText = item.err.isNotEmpty
          ? rt('失败: ${item.err}', 'Error: ${item.err}')
          : rt('传输失败', 'Failed');
    } else {
      statusText = rt('等待中', 'Pending');
    }

    return Container(
      margin: const EdgeInsets.only(bottom: 8),
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 11),
      decoration: BoxDecoration(
        color: cardBg,
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: dividerColor),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Container(
                width: 28,
                height: 28,
                decoration: BoxDecoration(
                  color: (isError
                          ? const Color(0xFFEF4444)
                          : const Color(0xFF2B73FF))
                      .withOpacity(0.12),
                  borderRadius: BorderRadius.circular(7),
                ),
                child: Icon(
                  icon,
                  size: 16,
                  color: isError
                      ? const Color(0xFFEF4444)
                      : const Color(0xFF2B73FF),
                ),
              ),
              const SizedBox(width: 10),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      item.fileName,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w500,
                        color: titleColor,
                      ),
                    ),
                    const SizedBox(height: 2),
                    Text(
                      '$actionLabel · $statusText',
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 11.5,
                        color: isError ? const Color(0xFFEF4444) : subColor,
                        fontFeatures: const [FontFeature.tabularFigures()],
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
          if (isInProgress && progress != null) ...[
            const SizedBox(height: 8),
            ClipRRect(
              borderRadius: BorderRadius.circular(4),
              child: LinearProgressIndicator(
                value: progress,
                minHeight: 5,
                backgroundColor:
                    isDark ? const Color(0xFF262B36) : const Color(0xFFE8ECF2),
                valueColor:
                    const AlwaysStoppedAnimation<Color>(Color(0xFF2B73FF)),
              ),
            ),
          ],
        ],
      ),
    );
  }

  List<Widget> _buildAboutSettings(bool isDark, Color dividerColor) {
    final updater = RemotoUpdaterController.instance;
    return [
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.rocket_launch_outlined,
        title: 'RemotoControl v$kRemotoAppVersion',
        subtitle: rt(
          '纯 UDP 低延迟远程桌面客户端 · 支持应用内免 UAC 静默热更新',
          'Pure-UDP low-latency remote desktop · 0-UAC signed hot-updates',
        ),
        trailing: Obx(() => ElevatedButton(
              onPressed: updater.checking.value
                  ? null
                  : () async {
                      final info = await updater.checkForUpdate(silent: false);
                      if (!mounted) return;
                      if (info != null) {
                        showRemotoUpdateDialog(context, info);
                      } else {
                        _toast(updater.statusText.value.isNotEmpty
                            ? updater.statusText.value
                            : rt('当前已是最新版本 ($kRemotoAppVersion)',
                                'Already up to date ($kRemotoAppVersion)'));
                      }
                    },
              style: ElevatedButton.styleFrom(
                backgroundColor: const Color(0xFF2B73FF),
                foregroundColor: Colors.white,
                elevation: 0,
                shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
              ),
              child: Text(
                updater.checking.value
                    ? rt('检查中...', 'Checking...')
                    : rt('检查更新', 'Check Update'),
                style: const TextStyle(fontSize: 13),
              ),
            )),
      ),
      _SettingsCard(
        isDark: isDark,
        dividerColor: dividerColor,
        icon: Icons.verified_outlined,
        title: rt('云端热更新全链路自检', 'Cloud Hot-Update Full Self-Test'),
        subtitle: rt(
          '即使当前已是最新版本，也可拉取云端已签名安装包，完整验证 Ed25519 + SHA256 验签与免 UAC 系统服务静默覆盖升级',
          'Pull the latest signed GitHub release and run the full Ed25519 + SHA256 + 0-UAC SYSTEM service silent upgrade pipeline on demand',
        ),
        trailing: Obx(() => OutlinedButton(
              onPressed: updater.checking.value
                  ? null
                  : () async {
                      final info = await updater.checkForUpdate(
                        silent: false,
                        allowReinstallCurrent: true,
                      );
                      if (!mounted) return;
                      if (info != null) {
                        final isReinstall =
                            compareRemotoVersions(info.version, kRemotoAppVersion) <= 0;
                        showRemotoUpdateDialog(
                          context,
                          info,
                          isReinstallTest: isReinstall,
                        );
                      } else {
                        _toast(updater.statusText.value.isNotEmpty
                            ? updater.statusText.value
                            : rt('拉取云端更新清单失败', 'Failed to fetch release manifest'));
                      }
                    },
              style: OutlinedButton.styleFrom(
                side: BorderSide(color: dividerColor),
                shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
              ),
              child: Text(
                updater.checking.value
                    ? rt('拉取中...', 'Fetching...')
                    : rt('测试云端热更', 'Test Hot-Update'),
                style: const TextStyle(fontSize: 13),
              ),
            )),
      ),
    ];
  }

  String _verificationLabel(String method) {
    switch (method) {
      case kUsePermanentPassword:
        return rt('仅使用自定义验证码', 'Permanent Password Only');
      case kUseBothPasswords:
        return rt('同时使用两种验证码', 'Use Both Passwords');
      default:
        return rt('仅使用临时验证码', 'One-Time Password Only');
    }
  }
}

class _SidebarGroupHeader extends StatelessWidget {
  final IconData icon;
  final String title;
  final bool expanded;
  final Color color;
  final VoidCallback onTap;

  const _SidebarGroupHeader({
    required this.icon,
    required this.title,
    required this.expanded,
    required this.color,
    required this.onTap,
  });

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      child: Padding(
        padding: const EdgeInsets.fromLTRB(16, 8, 14, 6),
        child: Row(
          children: [
            Icon(icon, size: 16, color: color),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                title,
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w500,
                  color: color,
                ),
              ),
            ),
            Icon(
              expanded
                  ? Icons.keyboard_arrow_up_rounded
                  : Icons.keyboard_arrow_down_rounded,
              size: 18,
              color: color,
            ),
          ],
        ),
      ),
    );
  }
}

class _SidebarNavItem extends StatelessWidget {
  final bool selected;
  final bool isDark;
  final Widget leading;
  final String label;
  final VoidCallback onTap;

  const _SidebarNavItem({
    required this.selected,
    required this.isDark,
    required this.leading,
    required this.label,
    required this.onTap,
  });

  @override
  Widget build(BuildContext context) {
    final bg = selected
        ? (isDark ? const Color(0xFF232834) : const Color(0xFFE7ECF4))
        : Colors.transparent;
    final textColor = selected
        ? (isDark ? Colors.white : const Color(0xFF1D2129))
        : (isDark ? const Color(0xFFCBD5E1) : const Color(0xFF333B48));

    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(8),
        child: Container(
          height: 38,
          decoration: BoxDecoration(
            color: bg,
            borderRadius: BorderRadius.circular(8),
          ),
          child: Row(
            children: [
              Container(
                width: 3.5,
                height: 18,
                decoration: BoxDecoration(
                  color: selected ? const Color(0xFF2B73FF) : Colors.transparent,
                  borderRadius: BorderRadius.circular(2),
                ),
              ),
              const SizedBox(width: 6),
              leading,
              const SizedBox(width: 10),
              Expanded(
                child: Text(
                  label,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
                    color: textColor,
                  ),
                ),
              ),
              const SizedBox(width: 8),
            ],
          ),
        ),
      ),
    );
  }
}

class _HeroActionItem extends StatelessWidget {
  final IconData icon;
  final String label;
  final bool isDark;
  final VoidCallback onTap;

  const _HeroActionItem({
    required this.icon,
    required this.label,
    required this.isDark,
    required this.onTap,
  });

  @override
  Widget build(BuildContext context) {
    final color = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    return InkWell(
      onTap: onTap,
      child: Center(
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(icon, size: 18, color: color),
            const SizedBox(width: 8),
            Text(
              label,
              style: TextStyle(fontSize: 13.5, fontWeight: FontWeight.w500, color: color),
            ),
          ],
        ),
      ),
    );
  }
}

class _SettingsCard extends StatelessWidget {
  final bool isDark;
  final Color dividerColor;
  final IconData icon;
  final String title;
  final String subtitle;
  final Widget trailing;

  const _SettingsCard({
    required this.isDark,
    required this.dividerColor,
    required this.icon,
    required this.title,
    required this.subtitle,
    required this.trailing,
  });

  @override
  Widget build(BuildContext context) {
    final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
    final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);
    return Container(
      margin: const EdgeInsets.only(bottom: 12),
      padding: const EdgeInsets.symmetric(horizontal: 20, vertical: 16),
      decoration: BoxDecoration(
        color: isDark ? const Color(0xFF1B1E26) : Colors.white,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: dividerColor),
      ),
      child: LayoutBuilder(
        builder: (ctx, box) {
          final info = Row(
            children: [
              Icon(icon,
                  size: 22,
                  color: isDark ? const Color(0xFF93C5FD) : const Color(0xFF333B48)),
              const SizedBox(width: 14),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      title,
                      style: TextStyle(
                        fontSize: 14.5,
                        fontWeight: FontWeight.w500,
                        color: titleColor,
                      ),
                    ),
                    const SizedBox(height: 3),
                    Text(
                      subtitle,
                      style: TextStyle(fontSize: 12, color: subColor),
                    ),
                  ],
                ),
              ),
            ],
          );
          if (box.maxWidth < 500) {
            return Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                info,
                const SizedBox(height: 12),
                Align(alignment: Alignment.centerRight, child: trailing),
              ],
            );
          }
          return Row(
            children: [
              Expanded(child: info),
              const SizedBox(width: 14),
              trailing,
            ],
          );
        },
      ),
    );
  }
}

class _SegmentedPills<T> extends StatelessWidget {
  final bool isDark;
  final T value;
  final Map<T, String> items;
  final ValueChanged<T> onChanged;

  const _SegmentedPills({
    required this.isDark,
    required this.value,
    required this.items,
    required this.onChanged,
  });

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.all(3),
      decoration: BoxDecoration(
        color: isDark ? const Color(0xFF14161B) : const Color(0xFFF2F4F7),
        borderRadius: BorderRadius.circular(8),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: items.entries.map((e) {
          final selected = e.key == value;
          return InkWell(
            onTap: () => onChanged(e.key),
            borderRadius: BorderRadius.circular(6),
            child: Container(
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
              decoration: BoxDecoration(
                color: selected ? const Color(0xFF2B73FF) : Colors.transparent,
                borderRadius: BorderRadius.circular(6),
              ),
              child: Text(
                e.value,
                style: TextStyle(
                  fontSize: 12.5,
                  fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
                  color: selected
                      ? Colors.white
                      : (isDark ? const Color(0xFFCBD5E1) : const Color(0xFF4E5969)),
                ),
              ),
            ),
          );
        }).toList(),
      ),
    );
  }
}

class _WindowControlBtn extends StatefulWidget {
  final IconData icon;
  final double size;
  final Color color;
  final bool isClose;
  final VoidCallback onTap;

  const _WindowControlBtn({
    required this.icon,
    this.size = 18,
    required this.color,
    this.isClose = false,
    required this.onTap,
  });

  @override
  State<_WindowControlBtn> createState() => _WindowControlBtnState();
}

class _WindowControlBtnState extends State<_WindowControlBtn> {
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final bg = _hover
        ? (widget.isClose ? const Color(0xFFE81123) : Colors.black.withOpacity(0.06))
        : Colors.transparent;
    final fg = (_hover && widget.isClose) ? Colors.white : widget.color;
    return MouseRegion(
      onEnter: (_) => setState(() => _hover = true),
      onExit: (_) => setState(() => _hover = false),
      child: GestureDetector(
        onTap: widget.onTap,
        child: Container(
          width: 38,
          height: 32,
          decoration: BoxDecoration(
            color: bg,
            borderRadius: BorderRadius.circular(6),
          ),
          child: Center(
            child: Icon(widget.icon, size: widget.size, color: fg),
          ),
        ),
      ),
    );
  }
}

class _RemotoBrandLogo extends StatelessWidget {
  final double size;
  const _RemotoBrandLogo({required this.size});

  @override
  Widget build(BuildContext context) {
    return Container(
      width: size,
      height: size,
      decoration: BoxDecoration(
        borderRadius: BorderRadius.circular(size * 0.28),
        gradient: const LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: [Color(0xFF38BDF8), Color(0xFF2B73FF)],
        ),
      ),
      child: Center(
        child: Icon(
          Icons.bolt_rounded,
          color: Colors.white,
          size: size * 0.68,
        ),
      ),
    );
  }
}

class _RemotoHeroWavePainter extends CustomPainter {
  final bool isDark;
  _RemotoHeroWavePainter({required this.isDark});

  @override
  void paint(Canvas canvas, Size size) {
    final rect = Offset.zero & size;
    final bgPaint = Paint()
      ..shader = LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: isDark
            ? const [Color(0xFF0F172A), Color(0xFF1E3A8A), Color(0xFF1D4ED8)]
            : const [Color(0xFFBFD7FF), Color(0xFF5B9BFF), Color(0xFF1D5BFF)],
      ).createShader(rect);
    canvas.drawRect(rect, bgPaint);

    for (var i = 0; i < 3; i++) {
      final path = Path();
      final baseY = size.height * (0.28 + i * 0.22);
      path.moveTo(0, baseY);
      for (double x = 0; x <= size.width; x += 24) {
        final t = x / size.width;
        final y = baseY +
            math.sin(t * math.pi * 2 + i * 1.1) * (24 + i * 8) +
            math.cos(t * math.pi + i) * 14;
        path.lineTo(x, y);
      }
      path.lineTo(size.width, size.height);
      path.lineTo(0, size.height);
      path.close();

      final wavePaint = Paint()
        ..shader = LinearGradient(
          begin: Alignment.topCenter,
          end: Alignment.bottomCenter,
          colors: [
            Colors.white.withOpacity(0.16 - i * 0.03),
            const Color(0xFF0B3BCE).withOpacity(0.28 + i * 0.08),
          ],
        ).createShader(rect);
      canvas.drawPath(path, wavePaint);
    }
  }

  @override
  bool shouldRepaint(covariant _RemotoHeroWavePainter oldDelegate) =>
      oldDelegate.isDark != isDark;
}
