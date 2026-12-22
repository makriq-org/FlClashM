import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

import '../../tool/check_actions_pinning.dart';

void main() {
  test('accepts remote actions pinned to full commit SHAs', () {
    final failures = findUnpinnedActions('''
steps:
  - uses: actions/checkout@93cb6efe18208431cddfb8368fd83d5badbf9bfd # v5.0.1
''', sourcePath: '.github/workflows/ci.yaml');

    expect(failures, isEmpty);
  });

  test('rejects tags, branches, and shortened commit SHAs', () {
    final failures = findUnpinnedActions('''
steps:
  - uses: actions/checkout@v5
  - uses: owner/action@main
  - uses: owner/action@93cb6efe
''', sourcePath: '.github/workflows/ci.yaml');

    expect(failures, hasLength(3));
    expect(failures.first, contains('.github/workflows/ci.yaml:2'));
  });

  test('rejects a full commit SHA without a release tag comment', () {
    final failures = findUnpinnedActions('''
steps:
  - uses: actions/checkout@93cb6efe18208431cddfb8368fd83d5badbf9bfd
''', sourcePath: '.github/workflows/ci.yaml');

    expect(failures, hasLength(1));
    expect(failures.single, contains('so Renovate can update'));
  });

  test('ignores local and Docker actions', () {
    final failures = findUnpinnedActions('''
steps:
  - uses: ./github/actions/local
  - uses: docker://alpine:3.22
''', sourcePath: '.github/workflows/ci.yaml');

    expect(failures, isEmpty);
  });

  test('enforces ubuntu-latest runners and safe sdkmanager piping', () {
    expect(
      findRunnerPolicyViolations(
        'jobs:\n  a:\n    runs-on: blacksmith-4vcpu\n',
        sourcePath: 'w.yaml',
      ),
      hasLength(2),
    );
    expect(
      findShellPolicyViolations(
        'run: yes | sdkmanager "ndk;28.0"\n',
        sourcePath: 'w.yaml',
      ),
      hasLength(1),
    );
  });

  test('repository workflows and composite actions satisfy all CI guards', () {
    final failures = <String>[];
    final workflows = Directory(workflowsPath)
        .listSync()
        .whereType<File>()
        .where((f) => f.path.endsWith('.yaml') || f.path.endsWith('.yml'));
    for (final file in workflows) {
      final content = file.readAsStringSync();
      failures
        ..addAll(findUnpinnedActions(content, sourcePath: file.path))
        ..addAll(findRunnerPolicyViolations(content, sourcePath: file.path))
        ..addAll(findShellPolicyViolations(content, sourcePath: file.path));
    }

    final actions = Directory(actionsPath)
        .listSync(recursive: true)
        .whereType<File>()
        .where((f) => f.path.endsWith('.yaml') || f.path.endsWith('.yml'));
    for (final file in actions) {
      final content = file.readAsStringSync();
      failures
        ..addAll(findUnpinnedActions(content, sourcePath: file.path))
        ..addAll(findShellPolicyViolations(content, sourcePath: file.path));
    }

    expect(failures, isEmpty);
  });
}
