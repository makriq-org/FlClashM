import 'dart:io';

import 'package:flclashx/product/runtime/soar_release.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('soarPinnedCommit matches tool/soar_client/go.mod pseudo-version', () {
    final goMod = File('tool/soar_client/go.mod').readAsStringSync();
    final match = RegExp(
      r'^\s*(?:require\s+)?github\.com/getlantern/soar\s+\S+-([0-9a-f]{12})\b',
      multiLine: true,
    ).firstMatch(goMod);

    expect(match, isNotNull, reason: 'missing pinned soar module in go.mod');
    expect(match!.group(1), soarPinnedCommit.substring(0, 12));
  });
}
