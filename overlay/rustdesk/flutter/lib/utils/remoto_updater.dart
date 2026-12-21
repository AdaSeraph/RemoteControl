import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:get/get.dart';

import '../models/platform_model.dart';
import '../models/state_model.dart';
import 'remoto_i18n.dart';

/// Current RemotoControl release version injected at CI build time via
/// `--dart-define=APP_VERSION=x.y.z`.
const String kRemotoAppVersion =
    String.fromEnvironment('APP_VERSION', defaultValue: '3.2.1');

const String kRemotoLatestJsonUrl =
    'https://github.com/AdaSeraph/RemoteControl/releases/latest/download/latest.json';

/// Candidate URL prefixes: direct GitHub first, followed by China-friendly mirrors.
const List<String> _kMirrorPrefixes = [
  '',
  'https://gh-proxy.com/',
  'https://ghfast.top/',
  'https://mirror.ghproxy.com/',
];

/// Minimum valid installer size (5 MB) to reject HTML error pages returned as HTTP 200.
const int _kMinInstallerBytes = 5 * 1024 * 1024;

class RemotoReleaseInfo {
  final String version;
  final String tag;
  final String notes;
  final String exeName;
  final String downloadUrl;
  final String sha256;
  final String signature;

  const RemotoReleaseInfo({
    required this.version,
    required this.tag,
    required this.notes,
    required this.exeName,
    required this.downloadUrl,
    required this.sha256,
    required this.signature,
  });

  factory RemotoReleaseInfo.fromJson(Map<String, dynamic> json) {
    return RemotoReleaseInfo(
      version: (json['version'] ?? '').toString().trim(),
      tag: (json['tag'] ?? '').toString().trim(),
      notes: (json['notes'] ?? '').toString().trim(),
      exeName: (json['exe_name'] ?? '').toString().trim(),
      downloadUrl: (json['download_url'] ?? '').toString().trim(),
      sha256: (json['sha256'] ?? '').toString().trim().toLowerCase(),
      signature: (json['signature'] ?? '').toString().trim(),
    );
  }
}

/// Compare two semver-like strings (e.g. "3.2.15" vs "3.2.14").
/// Returns > 0 if [remote] is newer than [local].
int compareRemotoVersions(String remote, String local) {
  List<int> parse(String v) {
    final cleaned = v.trim().replaceFirst(RegExp(r'^[vV]'), '');
    final core = cleaned.split('-').first.split('+').first;
    return core
        .split('.')
        .map((p) => int.tryParse(p) ?? 0)
        .toList(growable: false);
  }

  final r = parse(remote);
  final l = parse(local);
  final len = r.length > l.length ? r.length : l.length;
  for (var i = 0; i < len; i++) {
    final rv = i < r.length ? r[i] : 0;
    final lv = i < l.length ? l[i] : 0;
    if (rv != lv) return rv - lv;
  }
  return 0;
}

class RemotoUpdaterController extends GetxController {
  static RemotoUpdaterController get instance {
    if (!Get.isRegistered<RemotoUpdaterController>()) {
      Get.put(RemotoUpdaterController(), permanent: true);
    }
    return Get.find<RemotoUpdaterController>();
  }

  final RxBool hasUpdate = false.obs;
  final RxBool checking = false.obs;
  final RxBool downloading = false.obs;
  final RxBool waitingIdle = false.obs;
  final RxDouble downloadProgress = 0.0.obs;
  final RxString statusText = ''.obs;
  final Rxn<RemotoReleaseInfo> latestRelease = Rxn<RemotoReleaseInfo>();

  bool _promptShownForVersion = false;
  Timer? _idleWatchTimer;
  String? _lastCheckError;

  String _mirrorLabel(String prefix) {
    if (prefix.isEmpty) return 'GitHub';
    final uri = Uri.tryParse(prefix);
    return (uri != null && uri.host.isNotEmpty) ? uri.host : prefix;
  }

  bool _hasActiveRemoteSession() {
    if (stateGlobal.videoConnCount.value > 0) return true;
    try {
      if (bind.mainHasActiveIncomingSession()) return true;
    } catch (_) {}
    return false;
  }

  /// Check GitHub Releases `latest.json` (with China mirror fallback + Ed25519 signature check).
  Future<RemotoReleaseInfo?> checkForUpdate({
    bool silent = true,
    bool allowReinstallCurrent = false,
  }) async {
    if (checking.value) return latestRelease.value;
    checking.value = true;
    if (!silent) {
      statusText.value = '';
    }
    try {
      _lastCheckError = null;
      final body = await _fetchJsonWithFallback(kRemotoLatestJsonUrl);
      if (body == null) {
        if (!silent) {
          final detail = _lastCheckError;
          statusText.value = detail == null || detail.isEmpty
              ? rt('检查更新失败，请检查网络连接', 'Update check failed. Check your network.')
              : rt('检查更新失败: $detail', 'Update check failed: $detail');
        }
        return null;
      }
      final map = jsonDecode(body) as Map<String, dynamic>;
      final info = RemotoReleaseInfo.fromJson(map);
      if (info.version.isEmpty || info.downloadUrl.isEmpty || info.sha256.isEmpty) {
        return null;
      }

      // Mandatory Ed25519 signature verification (prevents compromised mirror RCE).
      final sigValid = bind.mainVerifyUpdateSignature(
        version: info.version,
        tag: info.tag,
        exeName: info.exeName,
        sha256: info.sha256,
        signature: info.signature,
      );
      if (!sigValid) {
        debugPrint('RemotoUpdater: REJECTED unsigned or tampered manifest!');
        if (!silent) {
          statusText.value = rt(
            '更新清单 Ed25519 数字签名校验失败，已拦截潜在篡改',
            'Update manifest Ed25519 signature invalid; blocked.',
          );
        }
        return null;
      }

      latestRelease.value = info;
      if (compareRemotoVersions(info.version, kRemotoAppVersion) > 0) {
        hasUpdate.value = true;
        return info;
      } else if (allowReinstallCurrent) {
        return info;
      } else {
        hasUpdate.value = false;
        if (!silent) {
          statusText.value = rt(
            '当前已是最新版本 ($kRemotoAppVersion)',
            'Already up to date ($kRemotoAppVersion)',
          );
        }
        return null;
      }
    } catch (e) {
      debugPrint('RemotoUpdater checkForUpdate error: $e');
      if (!silent) {
        statusText.value = rt('检查更新失败: $e', 'Update check failed: $e');
      }
      return null;
    } finally {
      checking.value = false;
    }
  }

  /// Auto-check once on startup and show the UU-style modal if an update exists.
  Future<void> checkAndPromptOnStartup(BuildContext context) async {
    if (_promptShownForVersion) return;
    final info = await checkForUpdate(silent: true);
    if (info != null && context.mounted && !_promptShownForVersion) {
      _promptShownForVersion = true;
      showRemotoUpdateDialog(context, info);
    }
  }

  /// Download installer with mirror fallback (MZ magic + 15s chunk timeout + >=5MB check),
  /// defer if a remote session is active, then hand off to SYSTEM service (0 UAC) via FFI.
  Future<void> downloadAndInstall(RemotoReleaseInfo info) async {
    if (downloading.value) return;
    downloading.value = true;
    waitingIdle.value = false;
    downloadProgress.value = 0.0;
    statusText.value = rt('正在连接下载节点...', 'Connecting to download mirror...');

    final tempDir = Directory.systemTemp;
    final fileName = info.exeName.isNotEmpty
        ? info.exeName
        : 'RemotoControl-${info.tag}-win64.exe';
    final outFile = File('${tempDir.path}${Platform.pathSeparator}$fileName');

    try {
      bool downloaded = false;
      final mirrorErrors = <String>[];

      for (final prefix in _kMirrorPrefixes) {
        final label = _mirrorLabel(prefix);
        final url = prefix.isEmpty ? info.downloadUrl : '$prefix${info.downloadUrl}';
        final client = HttpClient()..connectionTimeout = const Duration(seconds: 12);
        String? mirrorErr;
        try {
          statusText.value = prefix.isEmpty
              ? rt('正在下载更新包...', 'Downloading update package...')
              : rt('正在通过加速节点 ($label) 下载...', 'Downloading via mirror ($label)...');
          final req = await client.getUrl(Uri.parse(url));
          req.headers.set(HttpHeaders.userAgentHeader, 'RemotoControl/$kRemotoAppVersion');
          final resp = await req.close().timeout(
                const Duration(seconds: 15),
                onTimeout: () => throw TimeoutException('Response header timeout (15s)'),
              );
          if (resp.statusCode != 200) {
            mirrorErr = '[$label] HTTP ${resp.statusCode}';
            mirrorErrors.add(mirrorErr);
            client.close(force: true);
            continue;
          }
          final total = resp.contentLength;
          int received = 0;
          bool checkedHeader = false;
          bool validPeHeader = true;
          final headerBytes = <int>[];
          final sink = outFile.openWrite();
          try {
            final streamWithTimeout = resp.timeout(
              const Duration(seconds: 15),
              onTimeout: (s) => s.addError(TimeoutException('Chunk read timeout (15s)')),
            );
            await for (final chunk in streamWithTimeout) {
              if (!checkedHeader) {
                headerBytes.addAll(chunk.take(2 - headerBytes.length));
                if (headerBytes.length >= 2) {
                  checkedHeader = true;
                  // PE executable magic: 'M' (0x4D) 'Z' (0x5A). Reject HTML 200 error pages!
                  if (headerBytes[0] != 0x4D || headerBytes[1] != 0x5A) {
                    validPeHeader = false;
                    mirrorErr = '[$label] Non-PE payload (HTML/error page)';
                    break;
                  }
                }
              }
              sink.add(chunk);
              received += chunk.length;
              if (total > 0) {
                downloadProgress.value = (received / total).clamp(0.0, 1.0);
                final mb = (received / (1024 * 1024)).toStringAsFixed(1);
                final totalMb = (total / (1024 * 1024)).toStringAsFixed(1);
                statusText.value = rt(
                  '正在下载 $mb MB / $totalMb MB ($label)',
                  'Downloading $mb MB / $totalMb MB ($label)',
                );
              } else {
                final mb = (received / (1024 * 1024)).toStringAsFixed(1);
                statusText.value = rt(
                  '已下载 $mb MB ($label)',
                  'Downloaded $mb MB ($label)',
                );
              }
            }
          } finally {
            await sink.flush();
            await sink.close();
            client.close(force: !validPeHeader);
          }

          if (!validPeHeader) {
            mirrorErrors.add(mirrorErr ?? '[$label] Invalid PE header');
            await outFile.delete().catchError((_) => outFile);
            continue;
          }
          if (total > 0 && received < total) {
            final mb = (received / (1024 * 1024)).toStringAsFixed(1);
            final totalMb = (total / (1024 * 1024)).toStringAsFixed(1);
            mirrorErrors.add('[$label] Truncated stream ($mb / $totalMb MB)');
            await outFile.delete().catchError((_) => outFile);
            continue;
          }
          if (received < _kMinInstallerBytes) {
            mirrorErrors.add('[$label] Incomplete download ($received bytes)');
            await outFile.delete().catchError((_) => outFile);
            continue;
          }

          downloaded = true;
          break;
        } on TimeoutException catch (e) {
          mirrorErrors.add('[$label] ${e.message ?? "Download timeout"}');
          client.close(force: true);
          await outFile.delete().catchError((_) => outFile);
        } on HttpException catch (e) {
          mirrorErrors.add('[$label] HTTP stream error: ${e.message}');
          client.close(force: true);
          await outFile.delete().catchError((_) => outFile);
        } catch (e) {
          mirrorErrors.add('[$label] $e');
          client.close(force: true);
          await outFile.delete().catchError((_) => outFile);
        }
      }

      if (!downloaded || !await outFile.exists()) {
        final summary = mirrorErrors.isEmpty
            ? rt('所有镜像均不可用', 'All mirrors unavailable')
            : mirrorErrors.take(3).join(' | ');
        debugPrint('RemotoUpdater download failed: ${mirrorErrors.join(' ; ')}');
        statusText.value = rt('下载失败: $summary', 'Download failed: $summary');
        downloading.value = false;
        return;
      }

      if (_hasActiveRemoteSession()) {
        waitingIdle.value = true;
        statusText.value = rt(
          '安装包已就绪，检测到正在远程控制中，会话结束后将自动静默升级...',
          'Update ready. Active remote session detected; will install automatically when idle...',
        );
        _idleWatchTimer?.cancel();
        _idleWatchTimer = Timer.periodic(const Duration(seconds: 2), (t) {
          if (!_hasActiveRemoteSession()) {
            t.cancel();
            waitingIdle.value = false;
            _dispatchSignedUpdate(outFile.path, info);
          }
        });
        return;
      }

      _dispatchSignedUpdate(outFile.path, info);
    } catch (e) {
      statusText.value = rt('更新失败: $e', 'Update failed: $e');
      downloading.value = false;
    }
  }

  void _dispatchSignedUpdate(String installerPath, RemotoReleaseInfo info) {
    statusText.value = rt(
      '正在校验 Ed25519 签名与 SHA256，并交由系统服务静默升级...',
      'Verifying Ed25519 + SHA256 and handing off to SYSTEM service...',
    );
    final err = bind.mainTriggerSignedUpdate(
      installerPath: installerPath,
      version: info.version,
      tag: info.tag,
      exeName: info.exeName,
      sha256: info.sha256,
      signature: info.signature,
    );
    if (err.isNotEmpty) {
      statusText.value = rt('启动更新失败: $err', 'Failed to apply update: $err');
      downloading.value = false;
    } else {
      statusText.value = rt(
        '已交由系统服务静默升级，正在重启应用...',
        'Update handed off to SYSTEM service; restarting...',
      );
    }
  }

  Future<String?> _fetchJsonWithFallback(String rawUrl) async {
    final errors = <String>[];
    for (final prefix in _kMirrorPrefixes) {
      final label = _mirrorLabel(prefix);
      final url = prefix.isEmpty ? rawUrl : '$prefix$rawUrl';
      final client = HttpClient()..connectionTimeout = const Duration(seconds: 6);
      try {
        final req = await client.getUrl(Uri.parse(url));
        req.headers.set(HttpHeaders.userAgentHeader, 'RemotoControl/$kRemotoAppVersion');
        final resp = await req.close().timeout(
              const Duration(seconds: 8),
              onTimeout: () => throw TimeoutException('Timeout (8s)'),
            );
        if (resp.statusCode == 200) {
          final text = await resp
              .transform(utf8.decoder)
              .join()
              .timeout(const Duration(seconds: 8));
          client.close();
          if (text.trim().startsWith('{')) {
            return text;
          }
          errors.add('[$label] Non-JSON manifest response');
        } else {
          errors.add('[$label] HTTP ${resp.statusCode}');
          client.close(force: true);
        }
      } catch (e) {
        errors.add('[$label] $e');
        client.close(force: true);
      }
    }
    _lastCheckError = errors.take(2).join(' | ');
    return null;
  }

  @override
  void onClose() {
    _idleWatchTimer?.cancel();
    super.onClose();
  }
}

void showRemotoUpdateDialog(
  BuildContext context,
  RemotoReleaseInfo info, {
  bool isReinstallTest = false,
}) {
  final ctrl = RemotoUpdaterController.instance;
  final isDark = Theme.of(context).brightness == Brightness.dark;
  final bg = isDark ? const Color(0xFF1B1E26) : Colors.white;
  final titleColor = isDark ? const Color(0xFFEEF1F6) : const Color(0xFF1D2129);
  final subColor = isDark ? const Color(0xFF9CA3AF) : const Color(0xFF6B7280);
  final borderColor = isDark ? const Color(0xFF262B36) : const Color(0xFFE8ECF2);

  showDialog(
    context: context,
    barrierDismissible: false,
    builder: (ctx) => Obx(() {
      final busy = ctrl.downloading.value;
      final prog = ctrl.downloadProgress.value;
      final st = ctrl.statusText.value;
      return Dialog(
        backgroundColor: Colors.transparent,
        child: Container(
          width: 440,
          padding: const EdgeInsets.fromLTRB(26, 24, 26, 22),
          decoration: BoxDecoration(
            color: bg,
            borderRadius: BorderRadius.circular(14),
            border: Border.all(color: borderColor),
            boxShadow: [
              BoxShadow(
                color: Colors.black.withOpacity(0.18),
                blurRadius: 28,
                offset: const Offset(0, 12),
              ),
            ],
          ),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Container(
                    width: 36,
                    height: 36,
                    decoration: BoxDecoration(
                      color: const Color(0xFF2B73FF).withOpacity(0.12),
                      borderRadius: BorderRadius.circular(10),
                    ),
                    child: const Icon(Icons.system_update_alt_rounded,
                        color: Color(0xFF2B73FF), size: 20),
                  ),
                  const SizedBox(width: 12),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          isReinstallTest
                              ? rt('云端热更新自检 v${info.version}',
                                  'Cloud Hot-Update Self-Test v${info.version}')
                              : rt('发现新版本 v${info.version}',
                                  'New Version v${info.version} Available'),
                          style: TextStyle(
                            fontSize: 17,
                            fontWeight: FontWeight.w600,
                            color: titleColor,
                          ),
                        ),
                        Text(
                          rt('当前版本 v$kRemotoAppVersion · Ed25519 已验签',
                              'Current v$kRemotoAppVersion · Ed25519 Verified'),
                          style: TextStyle(fontSize: 12, color: subColor),
                        ),
                      ],
                    ),
                  ),
                ],
              ),
              if (info.notes.isNotEmpty) ...[
                const SizedBox(height: 14),
                Container(
                  width: double.infinity,
                  padding: const EdgeInsets.all(12),
                  decoration: BoxDecoration(
                    color: isDark ? const Color(0xFF14171F) : const Color(0xFFF6F8FC),
                    borderRadius: BorderRadius.circular(8),
                  ),
                  child: Text(
                    info.notes,
                    style: TextStyle(fontSize: 12.5, color: subColor, height: 1.45),
                  ),
                ),
              ],
              if (busy || st.isNotEmpty) ...[
                const SizedBox(height: 16),
                if (busy && !ctrl.waitingIdle.value)
                  ClipRRect(
                    borderRadius: BorderRadius.circular(6),
                    child: LinearProgressIndicator(
                      value: prog > 0 ? prog : null,
                      minHeight: 6,
                      backgroundColor: borderColor,
                      valueColor: const AlwaysStoppedAnimation(Color(0xFF2B73FF)),
                    ),
                  ),
                if (st.isNotEmpty) ...[
                  const SizedBox(height: 8),
                  Text(st, style: TextStyle(fontSize: 12.5, color: subColor)),
                ],
              ],
              const SizedBox(height: 20),
              Row(
                mainAxisAlignment: MainAxisAlignment.end,
                children: [
                  if (!busy)
                    OutlinedButton(
                      onPressed: () => Navigator.of(ctx).pop(),
                      style: OutlinedButton.styleFrom(
                        side: BorderSide(color: borderColor),
                        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                      ),
                      child: Text(rt('稍后提醒', 'Later'), style: TextStyle(color: titleColor)),
                    ),
                  if (!busy) const SizedBox(width: 10),
                  ElevatedButton(
                    onPressed: busy ? null : () => ctrl.downloadAndInstall(info),
                    style: ElevatedButton.styleFrom(
                      backgroundColor: const Color(0xFF2B73FF),
                      foregroundColor: Colors.white,
                      elevation: 0,
                      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                    ),
                    child: Text(
                      busy
                          ? rt('升级中...', 'Updating...')
                          : (isReinstallTest
                              ? rt('开始静默热更自检（免 UAC）', 'Run 0-UAC Hot-Update Test')
                              : rt('立即静默升级（免 UAC）', 'Update Now (0 UAC)')),
                    ),
                  ),
                ],
              ),
            ],
          ),
        ),
      );
    }),
  );
}
