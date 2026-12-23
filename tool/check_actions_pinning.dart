import 'dart:io';

const workflowsPath = '.github/workflows';
const actionsPath = '.github/actions';

void main() {
  final failures = <String>[];
  final workflowFiles = _yamlFilesIn(workflowsPath, recursive: false);
  final actionFiles = _yamlFilesIn(actionsPath, recursive: true);

  for (final workflow in workflowFiles) {
    final content = workflow.readAsStringSync();
    failures
      ..addAll(findUnpinnedActions(content, sourcePath: workflow.path))
      ..addAll(findRunnerPolicyViolations(content, sourcePath: workflow.path))
      ..addAll(findShellPolicyViolations(content, sourcePath: workflow.path));
  }

  for (final action in actionFiles) {
    final content = action.readAsStringSync();
    failures
      ..addAll(findUnpinnedActions(content, sourcePath: action.path))
      ..addAll(findShellPolicyViolations(content, sourcePath: action.path));
  }

  if (failures.isNotEmpty) {
    stderr.writeln('GitHub Actions guard failed:');
    for (final failure in failures) {
      stderr.writeln('- $failure');
    }
    exitCode = 1;
    return;
  }

  stdout.writeln(
    'GitHub Actions guard passed for ${workflowFiles.length} workflows '
    'and ${actionFiles.length} composite actions.',
  );
}

List<File> _yamlFilesIn(String root, {required bool recursive}) {
  final dir = Directory(root);
  if (!dir.existsSync()) {
    return const [];
  }
  return dir
      .listSync(recursive: recursive)
      .whereType<File>()
      .where(
        (file) => file.path.endsWith('.yaml') || file.path.endsWith('.yml'),
      )
      .toList()
    ..sort((a, b) => a.path.compareTo(b.path));
}

List<String> findUnpinnedActions(
  String workflow, {
  required String sourcePath,
}) {
  final failures = <String>[];
  final usesPattern = RegExp(r'''^\s*(?:-\s*)?uses:\s*["']?([^\s"'#]+)''');
  final fullCommitSha = RegExp(r'^[0-9a-fA-F]{40}$');
  final versionComment = RegExp(
    r'#\s*v?\d+(?:\.\d+){0,2}(?:[-+][0-9A-Za-z.-]+)?\s*$',
  );
  final lines = workflow.split('\n');

  for (var index = 0; index < lines.length; index++) {
    final action = usesPattern.firstMatch(lines[index])?.group(1);
    if (action == null ||
        action.startsWith('./') ||
        action.startsWith('docker://')) {
      continue;
    }

    final separator = action.lastIndexOf('@');
    final reference = separator < 0 ? '' : action.substring(separator + 1);
    if (!fullCommitSha.hasMatch(reference)) {
      failures.add(
        '$sourcePath:${index + 1} uses `$action`; pin remote actions to a '
        'full 40-character commit SHA.',
      );
      continue;
    }

    if (!versionComment.hasMatch(lines[index])) {
      failures.add(
        '$sourcePath:${index + 1} uses `$action`; add its release tag as a '
        'version comment so Renovate can update the pinned SHA.',
      );
    }
  }

  return failures;
}

List<String> findRunnerPolicyViolations(
  String workflow, {
  required String sourcePath,
}) {
  final failures = <String>[];
  final runsOnPattern = RegExp(r'^    runs-on:[ \t]*([^\n#]+)', multiLine: true);
  final matches = runsOnPattern.allMatches(workflow).toList();
  if (matches.isEmpty) {
    failures.add('$sourcePath defines no `runs-on` runner.');
  }
  for (final match in matches) {
    final value = match.group(1)!.trim();
    if (value != 'ubuntu-latest') {
      failures.add(
        '$sourcePath uses runner `$value`; only `ubuntu-latest` is allowed.',
      );
    }
  }
  if (workflow.toLowerCase().contains('blacksmith')) {
    failures.add('$sourcePath must not reference removed Blacksmith runners.');
  }
  return failures;
}

List<String> findShellPolicyViolations(
  String content, {
  required String sourcePath,
}) {
  final failures = <String>[];
  if (content.contains('yes | sdkmanager')) {
    failures.add(
      '$sourcePath uses `yes | sdkmanager` which fails under pipefail SIGPIPE; '
      'use `sdkmanager ... < <(yes)`.',
    );
  }
  return failures;
}
