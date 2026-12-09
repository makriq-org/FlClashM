import 'dart:io';
import 'dart:isolate';

import 'package:flclashx/enum/enum.dart';
import 'package:flutter/foundation.dart' show visibleForTesting;

import 'print.dart';

@visibleForTesting
Future<List<String>> Function() systemFontFamiliesReader = () =>
    Isolate.run(_readSystemFontFamilies);

/// The font families available on Android from `/system/etc/fonts.xml`.
Future<List<String>> loadSystemFontFamilies() async {
  try {
    return await systemFontFamiliesReader();
  } catch (e) {
    commonPrint.log('loadSystemFontFamilies: $e', logLevel: LogLevel.warning);
    return const [];
  }
}

List<String> _readSystemFontFamilies() {
  if (!Platform.isAndroid) {
    return const <String>[];
  }
  return sortFontFamilies(
    androidFontFamilies(File('/system/etc/fonts.xml').readAsStringSync()),
  );
}

@visibleForTesting
List<String> sortFontFamilies(Iterable<String> families) {
  final unique = <String, String>{};
  for (final family in families) {
    final name = family.trim();
    if (name.isEmpty || name.startsWith('.')) {
      continue;
    }
    unique.putIfAbsent(name.toLowerCase(), () => name);
  }
  return unique.values.toList()
    ..sort((a, b) => a.toLowerCase().compareTo(b.toLowerCase()));
}

@visibleForTesting
List<String> androidFontFamilies(String fontsXml) => [
  for (final match in RegExp(
    r'<family\b[^>]*\bname="([^"]+)"',
  ).allMatches(fontsXml))
    match.group(1)!,
];
