import 'dart:typed_data';

import 'engine/rope_tree.dart';

/// From this many UTF-16 code units on, text is handled off the UI isolate.
const backgroundTextLength = engineBackgroundTextLength;

class Rope {
  final RopeBuffer _rope;
  RopeBuffer get core => _rope;
  int? _length, _lineCount;

  Rope([String initialText = '']) : _rope = RopeBuffer(initialText);

  Rope._(this._rope);

  static Future<Rope> openFile(String path) async =>
      Rope._(await RopeBuffer.openFile(path));

  static Future<Rope> fromUtf8(Uint8List bytes) async =>
      Rope._(await RopeBuffer.fromUtf8(bytes));

  Rope snapshot() => Rope._(_rope.snapshot());

  Future<Uint8List> utf8Bytes() => _rope.utf8Bytes();

  bool sameText(
    Rope original, {
    int spliceStart = 0,
    int spliceLength = 0,
    String spliceText = '',
  }) => _rope.sameText(
    original._rope,
    spliceStart: spliceStart,
    spliceLength: spliceLength,
    spliceText: spliceText,
  );

  int get length => _length ??= _rope.scalarLength;

  void dispose() {
    _rope.dispose();
    _length = _lineCount = null;
  }

  String getText() => _rope.getText();

  String substring(int start, [int? end]) => _rope.slice(start, end ?? length);

  void insert(int position, String text) {
    _rope.insert(position, text);
    _length = _lineCount = null;
  }

  void delete(int start, int end) {
    _rope.remove(start, end);
    _length = _lineCount = null;
  }

  List<String> cachedLinesRange(int startLine, int endLine) =>
      _rope.lines(startLine, endLine);

  int get lineCount => _lineCount ??= _rope.lineCount;

  String getLineText(int lineIndex) => _rope.line(lineIndex);

  int getLineAtOffset(int charOffset) => _rope.charToLine(charOffset);

  int getLineStartOffset(int lineIndex) => _rope.lineToChar(lineIndex);
}
