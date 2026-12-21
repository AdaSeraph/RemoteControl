import 'dart:ui';

import '../models/platform_model.dart';

/// Returns true when the current RemotoControl UI language is English.
bool isRemotoEnglish() {
  try {
    final lang = bind.mainGetLocalOption(key: 'lang').trim().toLowerCase();
    if (lang.isNotEmpty) {
      return !lang.startsWith('zh');
    }
  } catch (_) {}
  final sys = PlatformDispatcher.instance.locale.languageCode.toLowerCase();
  return !sys.startsWith('zh');
}

/// Bilingual helper for RemotoControl CN / EN UI strings.
String rt(String zh, String en) => isRemotoEnglish() ? en : zh;
