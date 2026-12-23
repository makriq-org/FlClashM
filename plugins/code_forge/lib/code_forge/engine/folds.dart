import 'dart:isolate';
import 'dart:math' as math;

import 'rope_tree.dart';

final class ComputedFoldRange {
  const ComputedFoldRange({required this.startLine, required this.endLine});

  final int startLine;
  final int endLine;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is ComputedFoldRange &&
          startLine == other.startLine &&
          endLine == other.endLine;

  @override
  int get hashCode => Object.hash(startLine, endLine);

  @override
  String toString() => 'ComputedFoldRange($startLine..$endLine)';
}

/// Computes all bracket and YAML/colon indent fold ranges for [root].
///
/// Large documents run in a background [Isolate] to keep UI frames smooth.
Future<List<ComputedFoldRange>> computeAllFolds(
  RopeNode root, {
  required int tabSize,
}) async {
  if (root.utf16Length < engineBackgroundTextLength) {
    return computeAllFoldsSync(root, tabSize: tabSize);
  }
  return Isolate.run(() => computeAllFoldsSync(root, tabSize: tabSize));
}

List<ComputedFoldRange> computeAllFoldsSync(
  RopeNode root, {
  required int tabSize,
}) {
  final ends = <int, int>{};
  for (final fold in _bracketFolds(root)) {
    ends.putIfAbsent(fold.startLine, () => fold.endLine);
  }
  for (final fold in _indentFolds(root, tabSize)) {
    final existing = ends[fold.startLine];
    if (existing == null || fold.endLine < existing) {
      ends[fold.startLine] = fold.endLine;
    }
  }
  final folds = [
    for (final entry in ends.entries)
      ComputedFoldRange(startLine: entry.key, endLine: entry.value),
  ]..sort((a, b) => a.startLine.compareTo(b.startLine));
  return folds;
}

List<ComputedFoldRange> _bracketFolds(RopeNode root) {
  final folds = <ComputedFoldRange>[];
  final openCurly = <int>[];
  final openSquare = <int>[];
  final openParen = <int>[];
  var lineIdx = 0;

  RopeTree.visitLeaves(root, (leaf) {
    final text = leaf.text;
    final len = text.length;
    for (var i = 0; i < len; i++) {
      switch (text.codeUnitAt(i)) {
        case 0x0A: // '\n'
          lineIdx++;
        case 0x7B: // '{'
          openCurly.add(lineIdx);
        case 0x7D: // '}'
          if (openCurly.isNotEmpty) {
            final start = openCurly.removeLast();
            if (start < lineIdx) {
              folds.add(ComputedFoldRange(startLine: start, endLine: lineIdx));
            }
          }
        case 0x5B: // '['
          openSquare.add(lineIdx);
        case 0x5D: // ']'
          if (openSquare.isNotEmpty) {
            final start = openSquare.removeLast();
            if (start < lineIdx) {
              folds.add(ComputedFoldRange(startLine: start, endLine: lineIdx));
            }
          }
        case 0x28: // '('
          openParen.add(lineIdx);
        case 0x29: // ')'
          if (openParen.isNotEmpty) {
            final start = openParen.removeLast();
            if (start < lineIdx) {
              folds.add(ComputedFoldRange(startLine: start, endLine: lineIdx));
            }
          }
      }
    }
  });
  return folds;
}

List<ComputedFoldRange> _indentFolds(RopeNode root, int tabSize) {
  final folds = <ComputedFoldRange>[];
  final open = <(int, int)>[]; // (startLine, indent)
  var lastContent = 0;
  var lineIdx = 0;

  var indent = 0;
  var inIndent = true;
  var hasNonWhitespace = false;
  var lastNonWhitespace = 0;

  void finishLine() {
    if (hasNonWhitespace) {
      while (open.isNotEmpty && indent <= open.last.$2) {
        final (start, _) = open.removeLast();
        if (lastContent > start) {
          folds.add(ComputedFoldRange(startLine: start, endLine: lastContent));
        }
      }
      if (lastNonWhitespace == 0x3A) {
        // ':'
        open.add((lineIdx, indent));
      }
      lastContent = lineIdx;
    }
    lineIdx++;
    indent = 0;
    inIndent = true;
    hasNonWhitespace = false;
    lastNonWhitespace = 0;
  }

  RopeTree.visitLeaves(root, (leaf) {
    final text = leaf.text;
    final len = text.length;
    for (var i = 0; i < len; i++) {
      final cu = text.codeUnitAt(i);
      if (cu == 0x0A) {
        finishLine();
        continue;
      }
      if (inIndent) {
        if (cu == 0x20) {
          indent += 1;
        } else if (cu == 0x09) {
          indent += tabSize > 0 ? tabSize - indent % tabSize : 1;
        } else {
          inIndent = false;
        }
      }
      // Handle surrogate pairs when checking whitespace.
      if ((cu & 0xFC00) == 0xD800 &&
          i + 1 < len &&
          (text.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
        hasNonWhitespace = true;
        lastNonWhitespace = 0x10000; // non-colon non-whitespace
        i++;
        continue;
      }
      if (!isWhitespaceCodeUnit(cu) && cu != 0xFEFF) {
        hasNonWhitespace = true;
        lastNonWhitespace = cu;
      }
    }
  });
  finishLine();

  for (final (start, _) in open) {
    if (lastContent > start) {
      folds.add(ComputedFoldRange(startLine: start, endLine: lastContent));
    }
  }
  return folds;
}

/// Finds the matching `{`/`}`, `[`/`]`, or `(`/`)` for the bracket at Unicode
/// scalar offset [targetOffset].
int? findMatchingBracket(RopeNode root, int targetOffset) {
  final len = root.scalarLength;
  if (targetOffset < 0 || targetOffset >= len) return null;

  final startCh = RopeTree.codePointAt(root, targetOffset);
  final int matcher;
  final bool forward;
  switch (startCh) {
    case 0x7B: // '{'
      matcher = 0x7D;
      forward = true;
    case 0x5B: // '['
      matcher = 0x5D;
      forward = true;
    case 0x28: // '('
      matcher = 0x29;
      forward = true;
    case 0x7D: // '}'
      matcher = 0x7B;
      forward = false;
    case 0x5D: // ']'
      matcher = 0x5B;
      forward = false;
    case 0x29: // ')'
      matcher = 0x28;
      forward = false;
    default:
      return null;
  }

  if (forward) {
    return findMatchingBracketForward(
      root,
      targetOffset,
      len,
      startCh: startCh,
      matcher: matcher,
    );
  }
  return _findMatchingBracketBackward(
    root,
    targetOffset,
    startCh: startCh,
    matcher: matcher,
  );
}

int? findMatchingBracketForward(
  RopeNode root,
  int openOffset,
  int limitScalar, {
  int? startCh,
  int? matcher,
}) {
  final len = math.min(limitScalar, root.scalarLength);
  if (openOffset < 0 || openOffset >= len) return null;
  final open = startCh ?? RopeTree.codePointAt(root, openOffset);
  final close = matcher ??
      switch (open) {
        0x7B => 0x7D,
        0x5B => 0x5D,
        0x28 => 0x29,
        _ => null,
      };
  if (close == null) return null;

  var depth = 1;
  var scalarPos = openOffset + 1;
  int? found;

  RopeTree.visitRange(root, openOffset + 1, len, (chunk) {
    final chunkLen = chunk.length;
    for (var i = 0; i < chunkLen; i++) {
      final cu = chunk.codeUnitAt(i);
      if (cu == open) {
        depth++;
      } else if (cu == close) {
        depth--;
        if (depth == 0) {
          found = scalarPos;
          return false;
        }
      } else if ((cu & 0xFC00) == 0xD800 &&
          i + 1 < chunkLen &&
          (chunk.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
        i++;
      }
      scalarPos++;
    }
    return true;
  });

  return found;
}

int? _findMatchingBracketBackward(
  RopeNode root,
  int closeOffset, {
  required int startCh,
  required int matcher,
}) {
  if (closeOffset <= 0) return null;
  var depth = 1;
  var scalarPos = closeOffset;
  int? found;

  bool visitReverse(RopeNode node, int start, int end) {
    if (start >= end) return true;
    if (node is RopeLeaf) {
      final uStart = start == 0 ? 0 : node.scalarToUtf16(start);
      final uEnd = end == node.scalarLength
          ? node.text.length
          : node.scalarToUtf16(end);
      final text = node.text;
      for (var i = uEnd - 1; i >= uStart; i--) {
        final cu = text.codeUnitAt(i);
        if ((cu & 0xFC00) == 0xDC00 &&
            i - 1 >= uStart &&
            (text.codeUnitAt(i - 1) & 0xFC00) == 0xD800) {
          i--;
          scalarPos--;
          continue;
        }
        scalarPos--;
        if (cu == startCh) {
          depth++;
        } else if (cu == matcher) {
          depth--;
          if (depth == 0) {
            found = scalarPos;
            return false;
          }
        }
      }
      return true;
    }
    final b = node as RopeBranch;
    final leftLen = b.left.scalarLength;
    if (end > leftLen) {
      if (!visitReverse(
        b.right,
        math.max(0, start - leftLen),
        end - leftLen,
      )) {
        return false;
      }
    }
    if (start < leftLen) {
      return visitReverse(b.left, start, math.min(end, leftLen));
    }
    return true;
  }

  visitReverse(root, 0, closeOffset);
  return found;
}

/// Unicode White_Space check for BMP code units (matches Rust's
/// `char::is_whitespace`).
bool isWhitespaceCodeUnit(int cu) {
  if (cu <= 0x20) {
    return cu == 0x20 || (cu >= 0x09 && cu <= 0x0D);
  }
  return cu == 0x85 ||
      cu == 0xA0 ||
      cu == 0x1680 ||
      (cu >= 0x2000 && cu <= 0x200A) ||
      cu == 0x2028 ||
      cu == 0x2029 ||
      cu == 0x202F ||
      cu == 0x205F ||
      cu == 0x3000;
}
