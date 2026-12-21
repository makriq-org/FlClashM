/// Says when frames keep missing the display's frame budget.
class FrameLoadWatch {
  FrameLoadWatch({
    this.window = 60,
    this.windowsInARow = 2,
    Duration? frameBudget,
  }) : frameBudget = frameBudget ?? budget;

  static const budget = Duration(microseconds: 16667);

  static const latePercent = 65;

  final int window;
  final int windowsInARow;
  Duration frameBudget;

  var _frames = 0;
  var _late = 0;
  var _overloaded = 0;

  bool overloadedAfter(Iterable<Duration> durations) {
    for (final duration in durations) {
      _frames++;
      if (duration > frameBudget) {
        _late++;
      }
      if (_frames < window) {
        continue;
      }
      _overloaded = _late * 100 > window * latePercent ? _overloaded + 1 : 0;
      _frames = 0;
      _late = 0;
      if (_overloaded == windowsInARow) {
        _overloaded = 0;
        return true;
      }
    }
    return false;
  }

  void reset() {
    _frames = 0;
    _late = 0;
    _overloaded = 0;
  }
}
