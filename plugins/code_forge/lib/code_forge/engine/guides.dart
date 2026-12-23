import 'dart:math' as math;

import 'folds.dart';
import 'rope_tree.dart';

const int _scanBackLimit = 500;

final class GuideBlock {
  const GuideBlock({
    required this.startLine,
    required this.endLine,
    required this.indentLevel,
    required this.leadingSpaces,
  });

  final int startLine;
  final int endLine;
  final int indentLevel;
  final int leadingSpaces;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is GuideBlock &&
          startLine == other.startLine &&
          endLine == other.endLine &&
          indentLevel == other.indentLevel &&
          leadingSpaces == other.leadingSpaces;

  @override
  int get hashCode =>
      Object.hash(startLine, endLine, indentLevel, leadingSpaces);
}

List<GuideBlock> computeViewportGuides(
  RopeNode root, {
  required int firstVisible,
  required int lastVisible,
  required int tabSize,
}) {
  final totalLines = root.newlineCount + 1;
  if (totalLines == 0) return const [];

  final first = firstVisible.clamp(0, totalLines - 1);
  final last = lastVisible.clamp(0, totalLines - 1);
  final scanStart = math.max(0, first - _scanBackLimit);
  // Nothing below the viewport is drawn, so a block still open at the horizon
  // is reported as ending there instead of scanning the document.
  final horizon = math.min(last + 2, totalLines);

  // Materialise only the small scan window once instead of querying the tree
  // per line inside nested loops.
  final windowLines = RopeTree.linesWithoutBreak(root, scanStart, horizon);
  final blocks = <GuideBlock>[];

  for (var lineIdx = scanStart; lineIdx <= last; lineIdx++) {
    final line = windowLines[lineIdx - scanStart];
    var lineLen = line.length;
    while (lineLen > 0 && isWhitespaceCodeUnit(line.codeUnitAt(lineLen - 1))) {
      lineLen--;
    }
    if (lineLen == 0) continue;

    final lastCu = line.codeUnitAt(lineLen - 1);
    if (lastCu != 0x7B &&
        lastCu != 0x28 &&
        lastCu != 0x5B &&
        lastCu != 0x3A) {
      continue;
    }

    final leadingCols = _leadingColumns(line, lineLen, tabSize);
    final indentLevel = tabSize > 0 ? leadingCols ~/ tabSize : 0;

    var endLine = lineIdx + 1;

    if (lastCu == 0x7B || lastCu == 0x28 || lastCu == 0x5B) {
      final scalarOffsetInLine = _countScalarsUpTo(line, lineLen - 1);
      final bracketPos =
          RopeTree.lineToCharUnclamped(root, lineIdx) + scalarOffsetInLine;
      final limit = RopeTree.lineToCharUnclamped(root, horizon);
      final matchPos = findMatchingBracketForward(root, bracketPos, limit);
      if (matchPos != null) {
        endLine = RopeTree.charToLine(root, matchPos) + 1;
      }
    }

    if (endLine <= lineIdx + 1) {
      var scan = lineIdx + 1;
      var lastValid = lineIdx;
      while (scan < horizon) {
        final scanLine = windowLines[scan - scanStart];
        if (_isBlank(scanLine)) {
          scan++;
          continue;
        }
        if (_leadingColumns(scanLine, scanLine.length, tabSize) <=
            leadingCols) {
          break;
        }
        lastValid = scan;
        scan++;
      }
      endLine = (scan == horizon && horizon < totalLines)
          ? horizon
          : lastValid + 1;
    }

    if (endLine <= lineIdx + 1) continue;

    final checkEnd = math.min(math.max(0, endLine - 1), horizon);
    var wouldPass = false;
    for (var check = lineIdx + 1; check < checkEnd; check++) {
      final checkLine = windowLines[check - scanStart];
      if (!_isBlank(checkLine) &&
          _leadingColumns(checkLine, checkLine.length, tabSize) <=
              leadingCols) {
        wouldPass = true;
        break;
      }
    }
    if (wouldPass) continue;

    blocks.add(
      GuideBlock(
        startLine: lineIdx,
        endLine: endLine,
        indentLevel: indentLevel,
        leadingSpaces: leadingCols,
      ),
    );
  }

  return blocks;
}

bool _isBlank(String line) {
  final len = line.length;
  for (var i = 0; i < len; i++) {
    if (!isWhitespaceCodeUnit(line.codeUnitAt(i))) return false;
  }
  return true;
}

int _leadingColumns(String line, int len, int tabSize) {
  var cols = 0;
  for (var i = 0; i < len; i++) {
    final cu = line.codeUnitAt(i);
    if (cu == 0x20) {
      cols += 1;
    } else if (cu == 0x09) {
      cols += tabSize > 0 ? tabSize - cols % tabSize : 1;
    } else {
      break;
    }
  }
  return cols;
}

int _countScalarsUpTo(String text, int utf16Limit) {
  var scalars = 0;
  for (var i = 0; i < utf16Limit; i++) {
    final cu = text.codeUnitAt(i);
    if ((cu & 0xFC00) == 0xD800 &&
        i + 1 < utf16Limit &&
        (text.codeUnitAt(i + 1) & 0xFC00) == 0xDC00) {
      i++;
    }
    scalars++;
  }
  return scalars;
}
