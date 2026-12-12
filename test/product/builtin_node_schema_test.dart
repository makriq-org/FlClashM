import 'dart:convert';
import 'dart:io';

import 'package:flclashx/product/backend/builtin_node_schema.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('Dart builtinNodeSchema matches Go node_schema.json 1:1', () {
    final file = File('core/backend/compile/node_schema.json');
    expect(file.existsSync(), isTrue);
    final raw = jsonDecode(file.readAsStringSync()) as Map<String, dynamic>;

    expect(
      builtinNodeTypes.toSet(),
      equals(raw.keys.toSet()),
      reason: 'Every built-in node type in node_schema.json must be supported',
    );

    for (final entry in raw.entries) {
      final type = entry.key;
      final rules = (entry.value as List).cast<Map<String, dynamic>>();
      final dartFields = {
        for (final field in builtinNodeFieldsOf(type)) field.key: field,
      };
      final expectedKeys = <String>{};

      for (final rule in rules) {
        final fullPath = rule['path'] as String;
        expect(fullPath.startsWith('$type.'), isTrue);
        final relPath = fullPath.substring(type.length + 1);
        if (relPath == 'name' || relPath == 'type') continue;
        if (relPath.endsWith('[]')) continue;
        // Container objects whose children are edited individually.
        if (rule['type'] == 'object' && relPath == 'transport-options') {
          continue;
        }
        if (rule['forbidden'] != null) {
          expect(
            dartFields.containsKey(relPath),
            isFalse,
            reason: 'Forbidden field $fullPath must not appear in UI schema',
          );
          continue;
        }
        expectedKeys.add(relPath);
        final field = dartFields[relPath];
        expect(
          field,
          isNotNull,
          reason: 'Missing UI schema entry for $fullPath',
        );
        expect(
          field!.required,
          equals(rule['required'] == true),
          reason: 'Required mismatch on $fullPath',
        );
        final allowed = (rule['allowedValues'] as List?)?.cast<String>();
        if (allowed != null) {
          expect(
            field.allowedValues,
            equals(allowed),
            reason: 'allowedValues mismatch on $fullPath',
          );
        }
      }

      expect(
        dartFields.keys.toSet(),
        equals(expectedKeys),
        reason: 'Unexpected extra UI fields for $type',
      );
    }
  });
}
