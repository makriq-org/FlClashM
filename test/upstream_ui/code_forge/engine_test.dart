import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:code_forge/code_forge/engine/folds.dart';
import 'package:code_forge/code_forge/engine/guides.dart';
import 'package:code_forge/code_forge/engine/rope_tree.dart';
import 'package:code_forge/code_forge/engine/words.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  group('RopeBuffer', () {
    test('opening turns CRLF into LF and keeps a lone CR', () async {
      final crlf = await RopeBuffer.fromUtf8(
        Uint8List.fromList(utf8.encode('a: 1\r\nb: 2\r\n')),
      );
      expect(crlf.getText(), 'a: 1\nb: 2\n');

      final loneCr = await RopeBuffer.fromUtf8(
        Uint8List.fromList(utf8.encode('a\rb')),
      );
      expect(loneCr.getText(), 'a\rb');
    });

    test('opening refuses invalid UTF-8', () async {
      await expectLater(
        () => RopeBuffer.fromUtf8(Uint8List.fromList([0x61, 0xff])),
        throwsA(
          isA<EditorOpenError>().having(
            (e) => e.kind,
            'kind',
            EditorOpenErrorKind.notUtf8,
          ),
        ),
      );
    });

    test('opening a missing file reports notFound', () async {
      final path =
          '${Directory.systemTemp.path}/code_forge_missing_editor_file.yaml';
      await expectLater(
        () => RopeBuffer.openFile(path),
        throwsA(
          isA<EditorOpenError>().having(
            (e) => e.kind,
            'kind',
            EditorOpenErrorKind.notFound,
          ),
        ),
      );
    });

    test('snapshot stays isolated when the buffer changes', () {
      final buffer = RopeBuffer('a: 1');
      final copy = buffer.snapshot();
      buffer.insert(4, '0');
      expect(copy.getText(), 'a: 1');
      expect(buffer.getText(), 'a: 10');
    });

    test('utf8Bytes holds the full text across chunks and multibyte runes', () async {
      final text = '名: 値 😀\n' * 5000;
      final buffer = RopeBuffer(text);
      expect(await buffer.utf8Bytes(), utf8.encode(text));
    });

    test('sameText compares with a splice applied', () {
      final original = RopeBuffer('a: 1\nb: 2\n');
      final buffer = original.snapshot();
      expect(buffer.sameText(original), isTrue);

      buffer.insert(3, 'x');
      expect(buffer.sameText(original), isFalse);
      expect(
        buffer.sameText(original, spliceStart: 3, spliceLength: 1),
        isTrue,
      );
      expect(
        buffer.sameText(
          original,
          spliceStart: 0,
          spliceLength: 5,
          spliceText: 'a: 1',
        ),
        isTrue,
      );
      expect(
        buffer.sameText(
          original,
          spliceStart: 0,
          spliceLength: 5,
          spliceText: 'a: 2',
        ),
        isFalse,
      );
      expect(
        buffer.sameText(
          original,
          spliceStart: 0,
          spliceLength: 5,
          spliceText: 'a: 10',
        ),
        isFalse,
      );
    });

    test('edits out of bounds are clamped', () {
      final buffer = RopeBuffer('abc');
      buffer.insert(10, 'd');
      buffer.remove(2, 10);
      buffer.remove(3, 1);
      expect(buffer.getText(), 'ab');
    });

    test('handles surrogate pairs across chunk boundaries and line lookups', () {
      final line = 'a😀b\n';
      final repeated = line * 1200; // crosses multiple leaves
      final buffer = RopeBuffer(repeated);
      expect(buffer.lineCount, 1201);
      expect(buffer.scalarLength, 4 * 1200);
      expect(buffer.line(600), 'a😀b');
      expect(buffer.lineToChar(600), 600 * 4);
      expect(buffer.charToLine(600 * 4 + 1), 600);
      expect(buffer.slice(600 * 4 + 1, 600 * 4 + 3), '😀b');

      // Insert and remove right across chunk boundaries
      buffer.insert(600 * 4 + 2, '🎉');
      expect(buffer.line(600), 'a😀🎉b');
      buffer.remove(600 * 4 + 1, 600 * 4 + 3);
      expect(buffer.line(600), 'ab');
    });
  });

  group('computeAllFolds & brackets', () {
    List<(int, int)> folds(String text) => [
      for (final f in computeAllFoldsSync(RopeTree.fromString(text), tabSize: 2))
        (f.startLine, f.endLine),
    ];

    test('a key folds over its deeper lines across blank ones', () {
      const text =
          'proxies:\n  - name: a\n    ws-opts:\n      path: /\n\n  - name: b\nrules:\n  - MATCH,DIRECT\n\n';
      expect(folds(text), [(0, 5), (2, 3), (6, 7)]);
    });

    test('a key without deeper lines does not fold', () {
      expect(folds('a:\nb: 1\nc:\n'), isEmpty);
    });

    test('a byte order mark counts as blank', () {
      expect(folds('a:\u{feff}\n  b\nc\n'), [(0, 1)]);
      expect(folds('a:\n  b\n\u{feff}\n  c\nd\n'), [(0, 3)]);
    });

    test('a line with both keeps the smaller fold', () {
      expect(folds('f(a,\n  b:\n    c\n  d)\n'), [(0, 3), (1, 2)]);
      expect(folds('x: {\n  a: 1\n}\n'), [(0, 2)]);
    });

    test('a stray bracket leaves the other kinds their folds', () {
      expect(folds('a {\n  b (\n}\n'), [(0, 2)]);
      expect(folds('a [\n  b )\n]\n'), [(0, 2)]);
      expect(folds('f(x, [\n  y)\n]\n'), [(0, 1)]);
    });

    test('findMatchingBracket works forward and backward across surrogates', () {
      final root = RopeTree.fromString('a😀{b[😀]c}d');
      // scalar offsets: a(0) 😀(1) {(2) b(3) [(4) 😀(5) ](6) c(7) }(8) d(9)
      expect(findMatchingBracket(root, 2), 8);
      expect(findMatchingBracket(root, 8), 2);
      expect(findMatchingBracket(root, 4), 6);
      expect(findMatchingBracket(root, 6), 4);
      expect(findMatchingBracket(root, 1), isNull);
    });
  });

  group('extractDocumentWords', () {
    test('words follow Dart word_chars rules', () {
      final words =
          extractDocumentWordsSync(
              RopeTree.fromString('a1 1abc _x café 名前 8080'),
            ).toList()
            ..sort();
      expect(words, ['_x', 'a1', 'caf', '名前']);
    });
  });

  group('large YAML performance sanity', () {
    test('50k-line YAML edits, viewport guides and folds stay fast', () async {
      final lines = List.generate(
        50000,
        (i) => i % 20 == 0
            ? '  - name: node-$i'
            : '    rule-$i: DOMAIN-SUFFIX,example-$i.com,PROXY',
      );
      final yaml = 'proxies:\n${lines.join('\n')}\n';
      final bytes = Uint8List.fromList(utf8.encode(yaml));

      final swOpen = Stopwatch()..start();
      final buffer = await RopeBuffer.fromUtf8(bytes);
      swOpen.stop();

      expect(buffer.lineCount, 50002);

      final swEdits = Stopwatch()..start();
      for (var i = 0; i < 500; i++) {
        final pos = buffer.lineToChar(25000 + (i % 100));
        buffer.insert(pos, '# ');
        buffer.remove(pos, pos + 2);
      }
      swEdits.stop();

      final swGuides = Stopwatch()..start();
      final guides = computeViewportGuides(
        buffer.root,
        firstVisible: 25000,
        lastVisible: 25060,
        tabSize: 2,
      );
      swGuides.stop();

      final swFolds = Stopwatch()..start();
      final allFolds = await computeAllFolds(buffer.root, tabSize: 2);
      swFolds.stop();

      expect(guides, isNotNull);
      expect(allFolds, isNotEmpty);

      // Generous upper bounds that still catch any O(N^2) regression.
      expect(swEdits.elapsedMilliseconds, lessThan(2000));
      expect(swGuides.elapsedMilliseconds, lessThan(200));
    });
  });
}
