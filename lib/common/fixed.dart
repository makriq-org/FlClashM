import 'dart:collection';

class _FixedBuffer<T> {
  final int maxLength;
  final List<T?> _ring;
  int _head = 0;
  int _length = 0;
  List<T>? _snapshot;

  _FixedBuffer(this.maxLength, List<T>? initial)
    : _ring = List<T?>.filled(maxLength, null) {
    if (initial == null || initial.isEmpty) {
      return;
    }
    final start = initial.length > maxLength ? initial.length - maxLength : 0;
    final count = initial.length - start;
    for (var i = 0; i < count; i++) {
      _ring[i] = initial[start + i];
    }
    _length = count;
  }

  void add(T item) {
    if (_length < maxLength) {
      _ring[(_head + _length) % maxLength] = item;
      _length++;
    } else {
      _ring[_head] = item;
      _head = (_head + 1) % maxLength;
    }
    _snapshot = null;
  }

  void clear() {
    for (var i = 0; i < _length; i++) {
      _ring[(_head + i) % maxLength] = null;
    }
    _head = 0;
    _length = 0;
    _snapshot = null;
  }

  void replace(Map<int, T> items) {
    items.forEach((index, item) {
      RangeError.checkValidIndex(index, this, 'index', _length);
      _ring[(_head + index) % maxLength] = item;
    });
    _snapshot = null;
  }

  T operator [](int index) {
    RangeError.checkValidIndex(index, this, 'index', _length);
    return _ring[(_head + index) % maxLength] as T;
  }

  List<T> get list => _snapshot ??= UnmodifiableListView<T>(
    List<T>.generate(
      _length,
      (index) => _ring[(_head + index) % maxLength] as T,
      growable: false,
    ),
  );
}

class FixedList<T> {
  final int maxLength;
  final _FixedBuffer<T> _buffer;
  final int _revision;

  FixedList(this.maxLength, {List<T>? list})
    : assert(maxLength > 0, 'FixedList without a cap grows without bound'),
      _buffer = _FixedBuffer<T>(maxLength, list),
      _revision = 0;

  FixedList._(this.maxLength, this._buffer, this._revision);

  int get revision => _revision;

  void add(T item) => _buffer.add(item);

  void clear() => _buffer.clear();

  FixedList<T> append(T item) {
    _buffer.add(item);
    return FixedList._(maxLength, _buffer, _revision + 1);
  }

  FixedList<T> replace(Map<int, T> items) {
    _buffer.replace(items);
    return FixedList._(maxLength, _buffer, _revision + 1);
  }

  List<T> get list => _buffer.list;

  int get length => _buffer._length;

  T operator [](int index) => _buffer[index];

  FixedList<T> copyWith() {
    return FixedList(maxLength, list: list);
  }

  @override
  bool operator ==(Object other) =>
      other is FixedList<T> &&
      identical(other._buffer, _buffer) &&
      other._revision == _revision;

  @override
  int get hashCode => Object.hash(identityHashCode(_buffer), _revision);
}

/// Restores the head that [latest] trimmed off [current] so a paused view
/// stays anchored; the result is capped at [limit] from the tail.
List<T> retainTrimmedHead<T>(
  List<T> current,
  List<T> latest,
  int limit, {
  Object Function(T item)? keyOf,
}) {
  if (current.isEmpty || latest.isEmpty) {
    return latest;
  }
  final first = latest.first;
  final index = keyOf == null
      ? current.indexWhere((item) => identical(item, first))
      : current.indexWhere((item) => keyOf(item) == keyOf(first));
  if (index == 0) {
    return latest;
  }
  final head = index > 0 ? current.sublist(0, index) : current;
  return List.unmodifiable([...head, ...latest].take(limit));
}
