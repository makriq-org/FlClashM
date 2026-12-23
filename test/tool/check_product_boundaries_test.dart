import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

import '../../tool/check_product_boundaries.dart';

void main() {
  group('collectImports', () {
    test('extracts import and export URIs', () {
      final imports = collectImports('''
import 'package:shared_preferences/shared_preferences.dart';
export 'package:flclashx/product/backend/backend.dart';
import '../common/common.dart';
''');

      expect(imports, {
        'package:shared_preferences/shared_preferences.dart',
        'package:flclashx/product/backend/backend.dart',
        '../common/common.dart',
      });
    });
  });

  group('findForbiddenPubspecDependencies', () {
    test('detects forbidden packages in dependencies section', () {
      final found = findForbiddenPubspecDependencies('''
name: flclashx
dependencies:
  flutter:
    sdk: flutter
  firebase_core: ^3.0.0
''');

      expect(found, {'firebase_core'});
    });

    test('passes clean pubspec without forbidden packages', () {
      final found = findForbiddenPubspecDependencies('''
name: flclashx
dependencies:
  flutter:
    sdk: flutter
  http: ^1.6.0
''');

      expect(found, isEmpty);
    });
  });

  group('scanArchitecturalBoundaries', () {
    test('rejects unauthorized SharedPreferences import in lib/', () {
      final dir = Directory.systemTemp.createTempSync('arch-boundary-');
      addTearDown(() => dir.deleteSync(recursive: true));

      File('${dir.path}/pubspec.yaml').writeAsStringSync('name: flclashx\n');
      File('${dir.path}/lib/views/sample.dart')
        ..createSync(recursive: true)
        ..writeAsStringSync(
          "import 'package:shared_preferences/shared_preferences.dart';\n",
        );

      final failures = <String>[];
      scanArchitecturalBoundaries(rootDir: dir, failures: failures);

      expect(failures, hasLength(1));
      expect(failures.single, contains('lib/views/sample.dart'));
    });

    test('allows explicitly approved updater SharedPreferences files', () {
      final dir = Directory.systemTemp.createTempSync('arch-boundary-ok-');
      addTearDown(() => dir.deleteSync(recursive: true));

      File('${dir.path}/pubspec.yaml').writeAsStringSync('name: flclashx\n');
      File('${dir.path}/lib/product/services/app_update_install_journal.dart')
        ..createSync(recursive: true)
        ..writeAsStringSync(
          "import 'package:shared_preferences/shared_preferences.dart';\n",
        );

      final failures = <String>[];
      final result = scanArchitecturalBoundaries(
        rootDir: dir,
        failures: failures,
      );

      expect(failures, isEmpty);
      expect(result.scannedFileCount, 1);
      expect(result.sharedPreferencesFiles, {
        'lib/product/services/app_update_install_journal.dart',
      });
    });

    test('rejects desktop dependencies and Process.run in lib/', () {
      final dir = Directory.systemTemp.createTempSync('arch-boundary-desktop-');
      addTearDown(() => dir.deleteSync(recursive: true));

      File('${dir.path}/pubspec.yaml').writeAsStringSync(
        'name: flclashx\ndependencies:\n  window_manager: ^0.5.0\n',
      );
      File('${dir.path}/lib/common/runner.dart')
        ..createSync(recursive: true)
        ..writeAsStringSync(
          "import 'dart:io';\nFuture<void> f() async { await Process.run('id', []); }\n",
        );

      final failures = <String>[];
      scanArchitecturalBoundaries(rootDir: dir, failures: failures);

      expect(failures, hasLength(2));
      expect(failures.join('\n'), contains('window_manager'));
      expect(failures.join('\n'), contains('Process.run'));
    });

    test('rejects Firebase markers in Android Gradle files', () {
      final dir = Directory.systemTemp.createTempSync('arch-boundary-firebase-');
      addTearDown(() => dir.deleteSync(recursive: true));

      File('${dir.path}/pubspec.yaml').writeAsStringSync('name: flclashx\n');
      Directory('${dir.path}/lib').createSync();
      File('${dir.path}/android/app/build.gradle.kts')
        ..createSync(recursive: true)
        ..writeAsStringSync('plugins { id("com.google.firebase.crashlytics") }\n');

      final failures = <String>[];
      scanArchitecturalBoundaries(rootDir: dir, failures: failures);

      expect(failures, hasLength(1));
      expect(failures.single, contains('com.google.firebase'));
    });
  });
}
