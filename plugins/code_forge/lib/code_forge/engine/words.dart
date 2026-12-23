import 'dart:isolate';

import 'rope_tree.dart';

const int _maxWords = 5000;

/// Extracts distinct identifier-like words from [root] for local completion.
///
/// Mirrors `plugins/code_forge/lib/code_forge/word_chars.dart`.
Future<Set<String>> extractDocumentWords(RopeNode root) async {
  if (root.utf16Length < engineBackgroundTextLength) {
    return extractDocumentWordsSync(root);
  }
  return Isolate.run(() => extractDocumentWordsSync(root));
}

Set<String> extractDocumentWordsSync(RopeNode root) {
  final words = <String>{};
  final current = StringBuffer();
  var firstCodeUnit = -1;

  void flush() {
    if (firstCodeUnit != -1) {
      final startsWithDigit = firstCodeUnit >= 0x30 && firstCodeUnit <= 0x39;
      if (!startsWithDigit && words.length < _maxWords) {
        words.add(current.toString());
      }
      current.clear();
      firstCodeUnit = -1;
    }
  }

  RopeTree.visitLeaves(root, (leaf) {
    final text = leaf.text;
    final len = text.length;
    for (var i = 0; i < len; i++) {
      final cu = text.codeUnitAt(i);
      if ((cu & 0xFC00) == 0xD800 &&
          i + 1 < len &&
          (text.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
        flush();
        i++;
        continue;
      }
      if (_isWordCodeUnit(cu)) {
        if (firstCodeUnit == -1) firstCodeUnit = cu;
        current.writeCharCode(cu);
      } else {
        flush();
      }
    }
  });
  flush();

  return words;
}

bool _isWordCodeUnit(int cu) {
  if (cu <= 0x7A) {
    return (cu >= 0x61 && cu <= 0x7A) ||
        (cu >= 0x41 && cu <= 0x5A) ||
        (cu >= 0x30 && cu <= 0x39) ||
        cu == 0x5F;
  }
  if (cu < 0x0590) return false;
  return (cu >= 0x0590 && cu <= 0x05FF) ||
      (cu >= 0x0600 && cu <= 0x06FF) ||
      (cu >= 0x08A0 && cu <= 0x08FF) ||
      (cu >= 0x3040 && cu <= 0x309F) ||
      (cu >= 0x30A0 && cu <= 0x30FF) ||
      (cu >= 0x3400 && cu <= 0x4DBF) ||
      (cu >= 0x4E00 && cu <= 0x9FFF) ||
      (cu >= 0xAC00 && cu <= 0xD7AF) ||
      (cu >= 0xF900 && cu <= 0xFAFF);
}
