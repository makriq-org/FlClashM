import 'dart:io';

const pubspecPath = 'pubspec.yaml';
const libRootPath = 'lib';

/// Only updater-local Android UI journals may access SharedPreferences directly.
/// Runtime, profile, and application settings live in the Rust backend.
const allowedSharedPreferencesFiles = <String>{
  'lib/product/services/app_update_install_journal.dart',
  'lib/product/services/app_update_manifest_rollback.dart',
};

/// Forbidden telemetry/Firebase packages and desktop-only dependencies
/// (FlClashM is strictly Android-only).
const forbiddenPubspecPackages = <String>{
  'firebase_core',
  'firebase_analytics',
  'firebase_crashlytics',
  'firebase_messaging',
  'window_manager',
  'desktop_multi_window',
  'win32',
  'win32_registry',
  'hotkey_manager',
  'screen_retriever',
  'launch_at_startup',
  'tray',
  'window',
  'window_ext',
  'proxy',
  'flutter_js',
};

final RegExp _processSpawnPattern = RegExp(r'\bProcess\.(?:run|start)\b');

/// Android build files that must never re-introduce Firebase / Crashlytics.
const forbiddenFirebaseMarkers = <String, List<String>>{
  'android/settings.gradle.kts': [
    'com.google.gms.google-services',
    'com.google.firebase.crashlytics',
  ],
  'android/app/build.gradle.kts': [
    'com.google.firebase',
    'google-services.json',
  ],
  'android/common/build.gradle.kts': ['com.google.firebase'],
  '.github/workflows/build.yaml': [
    'GOOGLE_SERVICES_JSON',
    'google-services.json',
  ],
};

void main() {
  final failures = <String>[];

  final result = scanArchitecturalBoundaries(
    rootDir: Directory.current,
    failures: failures,
  );

  if (failures.isNotEmpty) {
    stderr.writeln('Architectural boundary guard failed:');
    for (final failure in failures) {
      stderr.writeln('- $failure');
    }
    exitCode = 1;
    return;
  }

  stdout
    ..writeln('Architectural boundary guard passed.')
    ..writeln(
      'Scanned Dart files: ${result.scannedFileCount}, '
      'shared_preferences files: ${result.sharedPreferencesFiles.length}.',
    );
}

BoundaryScanResult scanArchitecturalBoundaries({
  required Directory rootDir,
  required List<String> failures,
  Set<String> allowedSharedPreferences = allowedSharedPreferencesFiles,
  Set<String> forbiddenPackages = forbiddenPubspecPackages,
}) {
  final pubspecFile = File('${rootDir.path}/$pubspecPath');
  if (!pubspecFile.existsSync()) {
    failures.add('Missing `$pubspecPath`.');
  } else {
    final pubspecContent = pubspecFile.readAsStringSync();
    for (final pkg in findForbiddenPubspecDependencies(
      pubspecContent,
      forbiddenPackages: forbiddenPackages,
    )) {
      failures.add('Forbidden dependency `$pkg` in `$pubspecPath`.');
    }
  }

  for (final entry in forbiddenFirebaseMarkers.entries) {
    final file = File('${rootDir.path}/${entry.key}');
    if (!file.existsSync()) {
      continue;
    }
    final content = file.readAsStringSync();
    for (final marker in entry.value) {
      if (content.contains(marker)) {
        failures.add('Forbidden Firebase/telemetry marker `$marker` in `${entry.key}`.');
      }
    }
  }

  final libDir = Directory('${rootDir.path}/$libRootPath');
  if (!libDir.existsSync()) {
    failures.add('Missing `$libRootPath/` directory.');
    return const BoundaryScanResult(
      scannedFileCount: 0,
      sharedPreferencesFiles: <String>{},
    );
  }

  var scannedFileCount = 0;
  final sharedPreferencesFiles = <String>{};
  final rootPrefix = '${normalizePath(rootDir.path)}/';

  for (final entity in libDir.listSync(recursive: true)) {
    if (entity is! File || !entity.path.endsWith('.dart')) {
      continue;
    }
    scannedFileCount++;
    final fullPath = normalizePath(entity.path);
    final relativePath = fullPath.startsWith(rootPrefix)
        ? fullPath.substring(rootPrefix.length)
        : fullPath;

    final content = entity.readAsStringSync();
    final imports = collectImports(content);

    for (final uri in imports) {
      if (isSharedPreferencesImport(uri)) {
        sharedPreferencesFiles.add(relativePath);
        if (!allowedSharedPreferences.contains(relativePath)) {
          failures.add(
            'Direct `shared_preferences` import in `$relativePath` is '
            'forbidden; persist application/runtime state through backend API v1.',
          );
        }
      }
      final pkgName = extractPackageName(uri);
      if (pkgName != null && forbiddenPackages.contains(pkgName)) {
        failures.add(
          'Forbidden package import `$uri` in `$relativePath`.',
        );
      }
    }

    if (_processSpawnPattern.hasMatch(content)) {
      failures.add(
        'Direct `Process.run`/`Process.start` in `$relativePath` is '
        'forbidden; external processes belong to the Rust backend.',
      );
    }
  }

  return BoundaryScanResult(
    scannedFileCount: scannedFileCount,
    sharedPreferencesFiles: sharedPreferencesFiles,
  );
}

Set<String> collectImports(String content) {
  final matches = RegExp(
    r'''^\s*(?:import|export)\s+['"]([^'"]+)['"]''',
    multiLine: true,
  ).allMatches(content);

  final uris = <String>{};
  for (final match in matches) {
    final uri = match.group(1);
    if (uri != null && uri.isNotEmpty) {
      uris.add(uri);
    }
  }
  return uris;
}

bool isSharedPreferencesImport(String uri) {
  final pkg = extractPackageName(uri);
  return pkg == 'shared_preferences' ||
      pkg == 'shared_preferences_platform_interface';
}

String? extractPackageName(String uri) {
  final match = RegExp(r'^package:([^/]+)/').firstMatch(uri);
  return match?.group(1);
}

Set<String> findForbiddenPubspecDependencies(
  String pubspecContent, {
  Set<String> forbiddenPackages = forbiddenPubspecPackages,
}) {
  final found = <String>{};
  for (final pkg in forbiddenPackages) {
    final pattern = RegExp('^\\s{2}${RegExp.escape(pkg)}\\s*:', multiLine: true);
    if (pattern.hasMatch(pubspecContent)) {
      found.add(pkg);
    }
  }
  return found;
}

String normalizePath(String path) => path.replaceAll(r'\', '/');

class BoundaryScanResult {
  const BoundaryScanResult({
    required this.scannedFileCount,
    required this.sharedPreferencesFiles,
  });

  final int scannedFileCount;
  final Set<String> sharedPreferencesFiles;
}
