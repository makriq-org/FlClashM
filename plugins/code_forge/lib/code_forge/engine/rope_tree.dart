import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:math' as math;
import 'dart:typed_data';

/// From this many UTF-16 code units on, bulk text operations run off the UI
/// isolate.
const int engineBackgroundTextLength = 1 << 17;

const int _maxLeafUnits = 2048;
const int _targetLeafUnits = 1024;
const int _minLeafUnits = 256;

enum EditorOpenErrorKind { notFound, notUtf8, unreadable }

final class EditorOpenError implements Exception {
  const EditorOpenError({required this.kind, required this.message});

  final EditorOpenErrorKind kind;
  final String message;

  @override
  String toString() => 'EditorOpenError($kind, $message)';
}

/// Persistent AVL-balanced rope of UTF-16 [String] chunks indexed by Unicode
/// scalar values (matching `ropey::Rope` semantics).
///
/// Nodes are immutable so [snapshot] is O(1) and safe to pass to [Isolate.run].
sealed class RopeNode {
  const RopeNode();

  int get height;
  int get scalarLength;
  int get utf16Length;
  int get newlineCount;

  bool get isEmpty => utf16Length == 0;
}

final class RopeLeaf extends RopeNode {
  const RopeLeaf._(
    this.text,
    this.scalarLength,
    this.newlineCount,
  );

  factory RopeLeaf.fromString(String text) {
    final utf16Len = text.length;
    var scalars = 0;
    var newlines = 0;
    for (var i = 0; i < utf16Len; i++) {
      final cu = text.codeUnitAt(i);
      if (cu == 0x0A) {
        newlines++;
      } else if ((cu & 0xFC00) == 0xD800 &&
          i + 1 < utf16Len &&
          (text.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
        i++;
      }
      scalars++;
    }
    return RopeLeaf._(text, scalars, newlines);
  }

  static const empty = RopeLeaf._('', 0, 0);

  final String text;

  @override
  final int scalarLength;

  @override
  final int newlineCount;

  @override
  int get height => 1;

  @override
  int get utf16Length => text.length;

  /// True when every scalar value fits in a single UTF-16 code unit (fast O(1)
  /// indexing without surrogate scanning).
  bool get isBmpOnly => scalarLength == text.length;

  int scalarToUtf16(int scalarOffset) {
    if (scalarOffset <= 0) return 0;
    if (scalarOffset >= scalarLength) return text.length;
    if (isBmpOnly) return scalarOffset;
    var utf16 = 0;
    var scalar = 0;
    final len = text.length;
    while (scalar < scalarOffset && utf16 < len) {
      final cu = text.codeUnitAt(utf16);
      if ((cu & 0xFC00) == 0xD800 &&
          utf16 + 1 < len &&
          (text.codeUnitAt(utf16 + 1) & 0xFC00) == 0xDC00) {
        utf16 += 2;
      } else {
        utf16 += 1;
      }
      scalar++;
    }
    return utf16;
  }

  int codePointAtScalar(int scalarOffset) {
    final utf16 = scalarToUtf16(scalarOffset);
    final cu = text.codeUnitAt(utf16);
    if ((cu & 0xFC00) == 0xD800 && utf16 + 1 < text.length) {
      final low = text.codeUnitAt(utf16 + 1);
      if ((low & 0xFC00) == 0xDC00) {
        return 0x10000 + ((cu - 0xD800) << 10) + (low - 0xDC00);
      }
    }
    return cu;
  }

  int countNewlinesBeforeScalar(int scalarOffset) {
    if (newlineCount == 0 || scalarOffset <= 0) return 0;
    if (scalarOffset >= scalarLength) return newlineCount;
    final limit = scalarToUtf16(scalarOffset);
    var count = 0;
    for (var i = 0; i < limit; i++) {
      if (text.codeUnitAt(i) == 0x0A) count++;
    }
    return count;
  }

  /// Scalar offset immediately after the [newlineIndex]-th `\n` (0-based).
  int scalarAfterNewline(int newlineIndex) {
    var remaining = newlineIndex;
    final len = text.length;
    if (isBmpOnly) {
      for (var i = 0; i < len; i++) {
        if (text.codeUnitAt(i) == 0x0A) {
          if (remaining == 0) return i + 1;
          remaining--;
        }
      }
      return scalarLength;
    }
    var scalar = 0;
    for (var i = 0; i < len; i++) {
      final cu = text.codeUnitAt(i);
      if (cu == 0x0A) {
        if (remaining == 0) return scalar + 1;
        remaining--;
      } else if ((cu & 0xFC00) == 0xD800 &&
          i + 1 < len &&
          (text.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
        i++;
      }
      scalar++;
    }
    return scalarLength;
  }
}

final class RopeBranch extends RopeNode {
  RopeBranch._(
    this.left,
    this.right,
    this.height,
    this.scalarLength,
    this.utf16Length,
    this.newlineCount,
  );

  factory RopeBranch.create(RopeNode left, RopeNode right) {
    return RopeBranch._(
      left,
      right,
      math.max(left.height, right.height) + 1,
      left.scalarLength + right.scalarLength,
      left.utf16Length + right.utf16Length,
      left.newlineCount + right.newlineCount,
    );
  }

  final RopeNode left;
  final RopeNode right;

  @override
  final int height;

  @override
  final int scalarLength;

  @override
  final int utf16Length;

  @override
  final int newlineCount;
}

/// Core immutable tree operations backing [RopeBuffer].
abstract final class RopeTree {
  static RopeNode fromString(String text) {
    if (text.isEmpty) return RopeLeaf.empty;
    if (text.length <= _maxLeafUnits) return RopeLeaf.fromString(text);
    final leaves = <RopeNode>[];
    var offset = 0;
    final len = text.length;
    while (offset < len) {
      var end = math.min(offset + _targetLeafUnits, len);
      // Never split a UTF-16 surrogate pair across leaves.
      if (end < len && _isHighSurrogate(text.codeUnitAt(end - 1)) &&
          _isLowSurrogate(text.codeUnitAt(end))) {
        end--;
      }
      if (end == offset) {
        end = math.min(offset + 2, len);
      }
      leaves.add(RopeLeaf.fromString(text.substring(offset, end)));
      offset = end;
    }
    return _buildBalanced(leaves, 0, leaves.length);
  }

  static RopeNode _buildBalanced(List<RopeNode> nodes, int start, int end) {
    final count = end - start;
    if (count == 0) return RopeLeaf.empty;
    if (count == 1) return nodes[start];
    final mid = start + (count >> 1);
    return RopeBranch.create(
      _buildBalanced(nodes, start, mid),
      _buildBalanced(nodes, mid, end),
    );
  }

  static RopeNode concat(RopeNode left, RopeNode right) {
    if (left.isEmpty) return right;
    if (right.isEmpty) return left;

    if (left is RopeLeaf && right is RopeLeaf &&
        left.utf16Length + right.utf16Length <= _maxLeafUnits) {
      return RopeLeaf._(
        left.text + right.text,
        left.scalarLength + right.scalarLength,
        left.newlineCount + right.newlineCount,
      );
    }

    final diff = left.height - right.height;
    if (diff > 1) {
      final b = left as RopeBranch;
      return _balance(b.left, concat(b.right, right));
    }
    if (diff < -1) {
      final b = right as RopeBranch;
      return _balance(concat(left, b.left), b.right);
    }
    return RopeBranch.create(left, right);
  }

  static RopeNode _balance(RopeNode left, RopeNode right) {
    final diff = left.height - right.height;
    if (diff > 1) {
      final b = left as RopeBranch;
      if (b.left.height >= b.right.height) {
        return RopeBranch.create(b.left, RopeBranch.create(b.right, right));
      }
      final lr = b.right as RopeBranch;
      return RopeBranch.create(
        RopeBranch.create(b.left, lr.left),
        RopeBranch.create(lr.right, right),
      );
    }
    if (diff < -1) {
      final b = right as RopeBranch;
      if (b.right.height >= b.left.height) {
        return RopeBranch.create(RopeBranch.create(left, b.left), b.right);
      }
      final rl = b.left as RopeBranch;
      return RopeBranch.create(
        RopeBranch.create(left, rl.left),
        RopeBranch.create(rl.right, b.right),
      );
    }
    return RopeBranch.create(left, right);
  }

  /// Splits [node] into `(prefix, suffix)` at Unicode scalar index [index].
  static (RopeNode, RopeNode) splitAtScalar(RopeNode node, int index) {
    if (index <= 0) return (RopeLeaf.empty, node);
    if (index >= node.scalarLength) return (node, RopeLeaf.empty);
    if (node is RopeLeaf) {
      final cut = node.scalarToUtf16(index);
      return (
        RopeLeaf.fromString(node.text.substring(0, cut)),
        RopeLeaf.fromString(node.text.substring(cut)),
      );
    }
    final b = node as RopeBranch;
    if (index == b.left.scalarLength) {
      return (b.left, b.right);
    }
    if (index < b.left.scalarLength) {
      final (ll, lr) = splitAtScalar(b.left, index);
      return (ll, concat(lr, b.right));
    }
    final (rl, rr) = splitAtScalar(b.right, index - b.left.scalarLength);
    return (concat(b.left, rl), rr);
  }

  static RopeNode insert(RopeNode root, int scalarIdx, String text) {
    if (text.isEmpty) return root;
    final idx = scalarIdx.clamp(0, root.scalarLength);
    // Fast path for small single-leaf edits.
    if (root is RopeLeaf && root.utf16Length + text.length <= _maxLeafUnits) {
      final cut = root.scalarToUtf16(idx);
      final combined =
          root.text.substring(0, cut) + text + root.text.substring(cut);
      return RopeLeaf.fromString(combined);
    }
    final (left, right) = splitAtScalar(root, idx);
    final inserted = fromString(text);
    return concat(concat(left, inserted), right);
  }

  static RopeNode remove(RopeNode root, int start, int end) {
    final len = root.scalarLength;
    final clampedStart = start.clamp(0, len);
    final clampedEnd = end.clamp(clampedStart, len);
    if (clampedStart == clampedEnd) return root;
    if (clampedStart == 0 && clampedEnd == len) return RopeLeaf.empty;
    if (root is RopeLeaf) {
      final uStart = root.scalarToUtf16(clampedStart);
      final uEnd = root.scalarToUtf16(clampedEnd);
      return RopeLeaf.fromString(
        root.text.substring(0, uStart) + root.text.substring(uEnd),
      );
    }
    final (left, rest) = splitAtScalar(root, clampedStart);
    final (_, right) = splitAtScalar(rest, clampedEnd - clampedStart);
    final merged = concat(left, right);
    // Compact very tiny adjacent leaves if needed (already handled by concat).
    return _maybeCompact(merged);
  }

  static RopeNode _maybeCompact(RopeNode node) {
    if (node is RopeBranch &&
        node.left is RopeLeaf &&
        node.right is RopeLeaf &&
        node.utf16Length <= _minLeafUnits * 2) {
      final l = node.left as RopeLeaf;
      final r = node.right as RopeLeaf;
      return RopeLeaf._(
        l.text + r.text,
        l.scalarLength + r.scalarLength,
        l.newlineCount + r.newlineCount,
      );
    }
    return node;
  }

  static int charToLine(RopeNode root, int scalarIdx) {
    var idx = scalarIdx.clamp(0, root.scalarLength);
    var node = root;
    var line = 0;
    while (node is RopeBranch) {
      if (idx <= node.left.scalarLength) {
        node = node.left;
      } else {
        line += node.left.newlineCount;
        idx -= node.left.scalarLength;
        node = node.right;
      }
    }
    return line + (node as RopeLeaf).countNewlinesBeforeScalar(idx);
  }

  /// Scalar offset of the start of [lineIdx]; returns `root.scalarLength` when
  /// [lineIdx] >= `lineCount`.
  static int lineToCharUnclamped(RopeNode root, int lineIdx) {
    if (lineIdx <= 0) return 0;
    if (lineIdx > root.newlineCount) return root.scalarLength;
    var remaining = lineIdx - 1; // 0-based index of the '\n' preceding lineIdx
    var node = root;
    var offset = 0;
    while (node is RopeBranch) {
      if (remaining < node.left.newlineCount) {
        node = node.left;
      } else {
        remaining -= node.left.newlineCount;
        offset += node.left.scalarLength;
        node = node.right;
      }
    }
    return offset + (node as RopeLeaf).scalarAfterNewline(remaining);
  }

  static int lineToChar(RopeNode root, int lineIdx) {
    final maxLine = root.newlineCount;
    final clamped = lineIdx < 0
        ? 0
        : (lineIdx > maxLine ? maxLine : lineIdx);
    return lineToCharUnclamped(root, clamped);
  }

  static int codePointAt(RopeNode root, int scalarIdx) {
    var idx = scalarIdx;
    var node = root;
    while (node is RopeBranch) {
      if (idx < node.left.scalarLength) {
        node = node.left;
      } else {
        idx -= node.left.scalarLength;
        node = node.right;
      }
    }
    return (node as RopeLeaf).codePointAtScalar(idx);
  }

  static String slice(RopeNode root, int start, int end) {
    final len = root.scalarLength;
    final s = start.clamp(0, len);
    final e = end.clamp(s, len);
    if (s == e) return '';
    if (root is RopeLeaf) {
      return root.text.substring(root.scalarToUtf16(s), root.scalarToUtf16(e));
    }
    final buf = StringBuffer();
    _writeSlice(root, s, e, buf);
    return buf.toString();
  }

  static void _writeSlice(RopeNode node, int start, int end, StringBuffer out) {
    if (start >= end) return;
    if (node is RopeLeaf) {
      if (start == 0 && end == node.scalarLength) {
        out.write(node.text);
      } else {
        out.write(
          node.text.substring(
            node.scalarToUtf16(start),
            node.scalarToUtf16(end),
          ),
        );
      }
      return;
    }
    final b = node as RopeBranch;
    final leftLen = b.left.scalarLength;
    if (start < leftLen) {
      _writeSlice(b.left, start, math.min(end, leftLen), out);
    }
    if (end > leftLen) {
      _writeSlice(b.right, math.max(0, start - leftLen), end - leftLen, out);
    }
  }

  static String toFullString(RopeNode root) {
    if (root is RopeLeaf) return root.text;
    final buf = StringBuffer();
    visitLeaves(root, (leaf) => buf.write(leaf.text));
    return buf.toString();
  }

  static String lineWithoutBreak(RopeNode root, int lineIdx) {
    final total = root.newlineCount + 1;
    final validIdx = lineIdx < 0
        ? 0
        : (lineIdx >= total ? total - 1 : lineIdx);
    final start = lineToCharUnclamped(root, validIdx);
    final end = lineToCharUnclamped(root, validIdx + 1);
    return _stripLineBreak(slice(root, start, end));
  }

  static List<String> linesWithoutBreak(
    RopeNode root,
    int startLine,
    int endLine,
  ) {
    final total = root.newlineCount + 1;
    final start = startLine.clamp(0, total);
    final end = endLine.clamp(start, total);
    if (start == end) return const [];

    final rangeStart = lineToCharUnclamped(root, start);
    final rangeEnd = lineToCharUnclamped(root, end);
    final chunk = slice(root, rangeStart, rangeEnd);

    final result = <String>[];
    var pos = 0;
    final len = chunk.length;
    for (var line = start; line < end; line++) {
      final nl = chunk.indexOf('\n', pos);
      if (nl == -1) {
        result.add(chunk.substring(pos));
        pos = len;
      } else {
        final cut = (nl > pos && chunk.codeUnitAt(nl - 1) == 0x0D) ? nl - 1 : nl;
        result.add(chunk.substring(pos, cut));
        pos = nl + 1;
      }
    }
    return result;
  }

  static void visitLeaves(RopeNode node, void Function(RopeLeaf leaf) visit) {
    if (node is RopeLeaf) {
      if (node.text.isNotEmpty) visit(node);
      return;
    }
    final b = node as RopeBranch;
    visitLeaves(b.left, visit);
    visitLeaves(b.right, visit);
  }

  /// Calls [visit] with each chunk `[text]` covering `[startScalar, endScalar)`
  /// in order. Stops early if [visit] returns `false`.
  static bool visitRange(
    RopeNode node,
    int startScalar,
    int endScalar,
    bool Function(String chunk) visit,
  ) {
    if (startScalar >= endScalar) return true;
    if (node is RopeLeaf) {
      final chunk = (startScalar == 0 && endScalar == node.scalarLength)
          ? node.text
          : node.text.substring(
              node.scalarToUtf16(startScalar),
              node.scalarToUtf16(endScalar),
            );
      if (chunk.isEmpty) return true;
      return visit(chunk);
    }
    final b = node as RopeBranch;
    final leftLen = b.left.scalarLength;
    if (startScalar < leftLen) {
      if (!visitRange(
        b.left,
        startScalar,
        math.min(endScalar, leftLen),
        visit,
      )) {
        return false;
      }
    }
    if (endScalar > leftLen) {
      return visitRange(
        b.right,
        math.max(0, startScalar - leftLen),
        endScalar - leftLen,
        visit,
      );
    }
    return true;
  }

  static bool sameText(
    RopeNode current,
    RopeNode original,
    int spliceStart,
    int spliceLen,
    String spliceText,
  ) {
    final len = current.scalarLength;
    final start = spliceStart.clamp(0, len);
    final removedEnd = (start + spliceLen).clamp(start, len);
    final spliceScalarLen = _countScalars(spliceText);
    final insertedEnd = start + spliceScalarLen;
    if (len - (removedEnd - start) + spliceScalarLen != original.scalarLength) {
      return false;
    }
    if (spliceLen == 0 && spliceText.isEmpty && identical(current, original)) {
      return true;
    }
    return _rangesEqual(current, 0, start, original, 0, start) &&
        _rangeEqualsString(original, start, insertedEnd, spliceText) &&
        _rangesEqual(
          current,
          removedEnd,
          len,
          original,
          insertedEnd,
          original.scalarLength,
        );
  }

  static bool _rangeEqualsString(
    RopeNode node,
    int start,
    int end,
    String expected,
  ) {
    if (expected.isEmpty) return start == end;
    var offset = 0;
    var equal = true;
    visitRange(node, start, end, (chunk) {
      if (offset + chunk.length > expected.length) {
        equal = false;
        return false;
      }
      for (var i = 0; i < chunk.length; i++) {
        if (chunk.codeUnitAt(i) != expected.codeUnitAt(offset + i)) {
          equal = false;
          return false;
        }
      }
      offset += chunk.length;
      return true;
    });
    return equal && offset == expected.length;
  }

  static bool _rangesEqual(
    RopeNode a,
    int aStart,
    int aEnd,
    RopeNode b,
    int bStart,
    int bEnd,
  ) {
    final aLen = aEnd - aStart;
    if (aLen != bEnd - bStart) return false;
    if (aLen == 0) return true;
    if (aStart == 0 &&
        aEnd == a.scalarLength &&
        bStart == 0 &&
        bEnd == b.scalarLength &&
        identical(a, b)) {
      return true;
    }
    final cursorA = _ChunkStream(a, aStart, aEnd);
    final cursorB = _ChunkStream(b, bStart, bEnd);
    while (true) {
      final hasA = cursorA.ensureChunk();
      final hasB = cursorB.ensureChunk();
      if (!hasA && !hasB) return true;
      if (hasA != hasB) return false;
      final availA = cursorA.remaining;
      final availB = cursorB.remaining;
      final step = math.min(availA, availB);
      final strA = cursorA.chunk;
      final strB = cursorB.chunk;
      final offA = cursorA.offset;
      final offB = cursorB.offset;
      for (var i = 0; i < step; i++) {
        if (strA.codeUnitAt(offA + i) != strB.codeUnitAt(offB + i)) {
          return false;
        }
      }
      cursorA.advance(step);
      cursorB.advance(step);
    }
  }

  static Uint8List encodeUtf8(RopeNode root) {
    if (root is RopeLeaf) {
      return Uint8List.fromList(utf8.encode(root.text));
    }
    final builder = BytesBuilder(copy: false);
    visitLeaves(root, (leaf) {
      builder.add(utf8.encode(leaf.text));
    });
    return builder.takeBytes();
  }

  static Future<Uint8List> encodeUtf8Async(RopeNode root) async {
    if (root.utf16Length < engineBackgroundTextLength) {
      return encodeUtf8(root);
    }
    return Isolate.run(() => encodeUtf8(root));
  }

  static RopeNode decodeUtf8Sync(Uint8List bytes) {
    final String decoded;
    try {
      decoded = utf8.decode(bytes, allowMalformed: false);
    } on FormatException catch (error) {
      throw EditorOpenError(
        kind: EditorOpenErrorKind.notUtf8,
        message: error.message,
      );
    }
    final normalized = decoded.contains('\r\n')
        ? decoded.replaceAll('\r\n', '\n')
        : decoded;
    return fromString(normalized);
  }

  static Future<RopeNode> decodeUtf8Async(Uint8List bytes) async {
    if (bytes.length < engineBackgroundTextLength) {
      return decodeUtf8Sync(bytes);
    }
    return Isolate.run(() => decodeUtf8Sync(bytes));
  }

  static RopeNode openFileSync(String path) {
    final Uint8List bytes;
    try {
      bytes = File(path).readAsBytesSync();
    } on PathNotFoundException catch (error) {
      throw EditorOpenError(
        kind: EditorOpenErrorKind.notFound,
        message: error.osError?.message ?? error.message,
      );
    } on FileSystemException catch (error) {
      final isNotFound = error.osError?.errorCode == 2;
      throw EditorOpenError(
        kind: isNotFound
            ? EditorOpenErrorKind.notFound
            : EditorOpenErrorKind.unreadable,
        message: error.osError?.message ?? error.message,
      );
    }
    return decodeUtf8Sync(bytes);
  }

  static Future<RopeNode> openFileAsync(String path) {
    return Isolate.run(() => openFileSync(path));
  }

  static String _stripLineBreak(String line) {
    final len = line.length;
    if (len >= 2 &&
        line.codeUnitAt(len - 1) == 0x0A &&
        line.codeUnitAt(len - 2) == 0x0D) {
      return line.substring(0, len - 2);
    }
    if (len >= 1 && line.codeUnitAt(len - 1) == 0x0A) {
      return line.substring(0, len - 1);
    }
    return line;
  }

  static int _countScalars(String text) {
    final len = text.length;
    var count = 0;
    for (var i = 0; i < len; i++) {
      final cu = text.codeUnitAt(i);
      if ((cu & 0xFC00) == 0xD800 &&
          i + 1 < len &&
          (text.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
        i++;
      }
      count++;
    }
    return count;
  }

  static bool _isHighSurrogate(int cu) => (cu & 0xFC00) == 0xD800;
  static bool _isLowSurrogate(int cu) => (cu & 0xFC00) == 0xDC00;
}

/// Streams leaf slices in `[startScalar, endScalar)` lazily using an explicit
/// stack (O(log N) memory).
final class _ChunkStream {
  _ChunkStream(RopeNode root, int startScalar, int endScalar) {
    if (startScalar < endScalar) {
      _stack.add((root, startScalar, endScalar));
    }
  }

  final List<(RopeNode, int, int)> _stack = [];
  String chunk = '';
  int offset = 0;

  int get remaining => chunk.length - offset;

  bool ensureChunk() {
    while (offset >= chunk.length) {
      if (_stack.isEmpty) return false;
      final (node, start, end) = _stack.removeLast();
      if (node is RopeLeaf) {
        chunk = (start == 0 && end == node.scalarLength)
            ? node.text
            : node.text.substring(
                node.scalarToUtf16(start),
                node.scalarToUtf16(end),
              );
        offset = 0;
      } else {
        final b = node as RopeBranch;
        final leftLen = b.left.scalarLength;
        // Push right first so left is popped first.
        if (end > leftLen) {
          _stack.add((
            b.right,
            math.max(0, start - leftLen),
            end - leftLen,
          ));
        }
        if (start < leftLen) {
          _stack.add((b.left, start, math.min(end, leftLen)));
        }
      }
    }
    return true;
  }

  void advance(int units) {
    offset += units;
  }
}

/// Stateful mutable wrapper over an immutable [RopeNode] root.
final class RopeBuffer {
  RopeBuffer([String initialText = ''])
      : _root = RopeTree.fromString(initialText);

  RopeBuffer._(this._root);

  RopeNode _root;
  bool _disposed = false;

  RopeNode get root => _root;
  bool get isDisposed => _disposed;

  void dispose() {
    _disposed = true;
    _root = RopeLeaf.empty;
  }

  static Future<RopeBuffer> openFile(String path) async =>
      RopeBuffer._(await RopeTree.openFileAsync(path));

  static Future<RopeBuffer> fromUtf8(Uint8List bytes) async =>
      RopeBuffer._(await RopeTree.decodeUtf8Async(bytes));

  RopeBuffer snapshot() => RopeBuffer._(_root);

  Future<Uint8List> utf8Bytes() => RopeTree.encodeUtf8Async(_root);

  bool sameText(
    RopeBuffer original, {
    int spliceStart = 0,
    int spliceLength = 0,
    String spliceText = '',
  }) =>
      RopeTree.sameText(
        _root,
        original._root,
        spliceStart,
        spliceLength,
        spliceText,
      );

  int get scalarLength => _root.scalarLength;
  int get lineCount => _root.newlineCount + 1;

  String getText() => RopeTree.toFullString(_root);

  String slice(int start, int end) => RopeTree.slice(_root, start, end);

  void insert(int scalarIdx, String text) {
    _root = RopeTree.insert(_root, scalarIdx, text);
  }

  void remove(int start, int end) {
    _root = RopeTree.remove(_root, start, end);
  }

  int charToLine(int scalarIdx) => RopeTree.charToLine(_root, scalarIdx);

  int lineToChar(int lineIdx) => RopeTree.lineToChar(_root, lineIdx);

  String line(int lineIdx) => RopeTree.lineWithoutBreak(_root, lineIdx);

  List<String> lines(int startLine, int endLine) =>
      RopeTree.linesWithoutBreak(_root, startLine, endLine);
}
