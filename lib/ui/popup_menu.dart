part of 'popup.dart';

class CommonPopupMenuItem {
  const CommonPopupMenuItem({
    required this.label,
    this.subtitle,
    this.glyph,
    this.onPressed,
    this.danger = false,
    this.checked,
    this.section,
    this.subItems = const [],
  });

  final String label;
  final String? subtitle;
  final Glyph? glyph;
  final VoidCallback? onPressed;
  final bool danger;
  final bool? checked;

  /// Sets this item and those after it apart from the items above, as an
  /// inline section of an iOS menu does.
  final CommonPopupMenuSection? section;
  final List<CommonPopupMenuItem> subItems;
}

class CommonPopupMenuSection {
  const CommonPopupMenuSection({this.title});

  final String? title;
}

const _menuMinWidth = 160.0;
const _menuMaxWidth = 280.0;
const _defaultMaxVisibleItems = 7;

class CommonPopupMenu extends StatefulWidget {
  const CommonPopupMenu({super.key, required this.items, this.maxVisibleItems});

  final List<CommonPopupMenuItem> items;

  /// Half of the next row shows past these, so the cut tells the menu scrolls.
  /// Setting them builds only the rows in view, which needs rows of one height.
  final int? maxVisibleItems;

  @override
  State<CommonPopupMenu> createState() => _CommonPopupMenuState();
}

class _MenuStep {
  const _MenuStep({
    required this.index,
    required this.itemTop,
    required this.itemHeight,
    required this.cardWidth,
  });

  final int index;
  final double itemTop;
  final double itemHeight;
  final double cardWidth;
}

class _MenuLevel {
  const _MenuLevel({
    required this.items,
    required this.top,
    required this.fromWidth,
    required this.minWidth,
    required this.maxWidth,
    this.owner,
    this.step,
  });

  final List<CommonPopupMenuItem> items;
  final CommonPopupMenuItem? owner;

  /// The step that opened this level from an item of the one below.
  final _MenuStep? step;
  final double top;
  final double fromWidth;
  final double minWidth;
  final double maxWidth;
}

/// [begin] to [end] of a value that may overshoot either, as 0 to 1.
class _Span extends Animatable<double> {
  const _Span(this.begin, this.end);

  final double begin;
  final double end;

  @override
  double transform(double t) => ((t - begin) / (end - begin)).clamp(0.0, 1.0);
}

class _CommonPopupMenuState extends State<CommonPopupMenu>
    with SingleTickerProviderStateMixin {
  static const _headerIndex = -1;
  static const _levelWidthScale = 1.12;
  static const _levelScaleStep = 0.05;
  static const _levelFadeStep = 0.2;
  static const _levelShadowStep = 1 / 3;
  static const _minShadow = 1 / 6;
  static const _widthSpan = 0.3;
  static const _glassSpan = _Span(0, 0.35);
  static final _arrowTurns = const _Span(
    0,
    1,
  ).chain(Tween(begin: 0.0, end: 0.25));

  /// Where the top sub menu stands, from its item at 0 to its card at 1; one
  /// spring drives every part of the move, so a fold caught mid-unfold turns
  /// around with the speed it had.
  late final _unfold = AnimationController.unbounded(vsync: this, value: 1);
  late final Animation<double> _items = _unfold.drive(const _Span(0.05, 0.4));
  late final Animation<double> _arrow = _unfold.drive(_arrowTurns);

  ValueListenable<bool>? _platter;
  late Listenable _motion = _unfold;
  _CarriedPress? _carried;
  _PopupSurface? _surface;
  ValueSetter<VoidCallback>? _runPicked;

  final List<_MenuStep> _path = [];
  bool _folding = false;
  final _menuKey = GlobalKey();
  final _cardKeys = <GlobalKey>[];
  final _checkedKey = GlobalKey();
  ScrollController? _lazyController;

  /// The row of the top level under a finger that pressed one, or
  /// [_headerIndex] for its header.
  int? _pressed;
  Timer? _dwell;

  /// Whether the press rests where a sub menu it opened or folded left it,
  /// the header standing on its item, so letting go there changes nothing.
  bool _landed = false;
  bool _carrying = false;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) => _revealChecked());
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    final scope = _PopupScope.maybeOf(context);
    final platter = scope?.platter;
    if (platter != _platter) {
      _platter = platter;
      _motion = Listenable.merge([_unfold, ?platter]);
    }
    _runPicked = scope?.runPicked;
    _carried = scope?.press
      ?..onMove = _slideCarried
      ..onRelease = _releaseCarried
      ..onCancel = _cancelCarried;
    _surface = scope?.surface?..rectIn = _topCardIn;
  }

  @override
  void dispose() {
    _carried
      ?..onMove = null
      ..onRelease = null
      ..onCancel = null;
    _surface?.rectIn = null;
    _dwell?.cancel();
    _unfold.dispose();
    _lazyController?.dispose();
    super.dispose();
  }

  /// A menu given its own cap builds only the rows in view, since building
  /// them all costs its first frame a row each; its rows share one height.
  bool _buildsLazily(_MenuLevel level) =>
      widget.maxVisibleItems != null &&
      level.owner == null &&
      level.items.every(
        (item) =>
            item.subItems.isEmpty &&
            item.subtitle == null &&
            item.section == null,
      );

  void _revealChecked() {
    final row = _checkedKey.currentContext;
    if (!mounted || row == null) {
      return;
    }
    // Whole rows above, not centring, keep the half row a label cut at the foot.
    final visible = _maxVisibleItems;
    final alignment = (visible ~/ 2) / (visible - 0.5);
    Scrollable.maybeOf(row)?.position
        .ensureVisible(row.findRenderObject()!, alignment: alignment);
  }

  double _rowExtentOf(BuildContext context) =>
      _itemPadding.vertical +
      MediaQuery.textScalerOf(context).scale(AppTextStyle.subheadline.leading);

  int get _maxVisibleItems => widget.maxVisibleItems ?? _defaultMaxVisibleItems;

  double _maxHeightOf(BuildContext context, _MenuLevel level) {
    if (level.owner != null) {
      return double.infinity;
    }
    return 2 * _cardInset + (_maxVisibleItems + 0.5) * _rowExtentOf(context);
  }

  static final _labelWidths = <(String, TextStyle, TextScaler, bool), double>{};

  /// What the rows would take at their intrinsic width, measured from the
  /// labels as the rows lay them out.
  double _lazyWidthOf(BuildContext context, List<CommonPopupMenuItem> items) {
    final style = AppTextStyle.subheadline.of(context);
    final root = DefaultTextStyle.of(context).style.merge(style);
    final textScaler = MediaQuery.textScalerOf(context);
    final boldText = MediaQuery.boldTextOf(context);
    const limit = _menuMaxWidth - 2 * _cardInset;
    var width = 0.0;
    for (final item in items) {
      if (_labelWidths.length >= 1024) {
        _labelWidths.clear();
      }
      final label = _labelWidths[(item.label, root, textScaler, boldText)] ??=
          EmojiText.widthOf(context, item.label, root);
      final checked = item.checked == true;
      final row =
          (checked ? _itemArrowPadding : _itemPadding).horizontal +
          (item.glyph != null ? _itemIconSize + 12 : 0) +
          label +
          (checked ? 8 + _submenuArrowSize : 0);
      width = math.max(width, row);
      if (width >= limit) {
        break;
      }
    }
    return width;
  }

  Widget _buildLazyContent(BuildContext context, _MenuLevel level) {
    final items = level.items;
    final extent = _rowExtentOf(context);
    final visible = _maxVisibleItems;
    final height = math.min(items.length, visible + 0.5) * extent;
    final controller = _lazyController ??= () {
      final checked = items.indexWhere((item) => item.checked == true);
      // Whole rows above, as _revealChecked leaves them.
      return ScrollController(
        initialScrollOffset: ((checked - visible ~/ 2) * extent).clamp(
          0.0,
          math.max(0.0, items.length * extent - height),
        ),
      );
    }();
    return SizedBox(
      width: _lazyWidthOf(context, items),
      height: height,
      child: ListView.builder(
        controller: controller,
        padding: EdgeInsets.zero,
        physics: const ClampingScrollPhysics(),
        itemExtent: extent,
        itemCount: items.length,
        itemBuilder: (context, index) =>
            _buildItem(context, items[index], index, active: true),
      ),
    );
  }

  List<_MenuLevel> _resolveLevels() {
    final levels = [
      _MenuLevel(
        items: widget.items,
        top: 0,
        fromWidth: _menuMinWidth,
        minWidth: _menuMinWidth,
        maxWidth: _menuMaxWidth,
      ),
    ];
    for (final step in _path) {
      final parent = levels.last;
      if (step.index >= parent.items.length) {
        break;
      }
      final item = parent.items[step.index];
      if (item.subItems.isEmpty) {
        break;
      }
      final fromWidth = math.max(step.cardWidth, parent.minWidth);
      final minWidth = fromWidth * _levelWidthScale;
      levels.add(
        _MenuLevel(
          items: item.subItems,
          owner: item,
          step: step,
          top: math.max(0, step.itemTop - _cardInset),
          fromWidth: fromWidth,
          minWidth: minWidth,
          maxWidth: math.max(minWidth, _menuMaxWidth),
        ),
      );
    }
    return levels;
  }

  GlobalKey _cardKeyAt(int index) {
    while (_cardKeys.length <= index) {
      _cardKeys.add(GlobalKey());
    }
    return _cardKeys[index];
  }

  Rect? _topCardIn(RenderBox popup) {
    final top = _resolveLevels().length - 1;
    if (top == 0 || top >= _cardKeys.length) {
      return null;
    }
    final card = _cardKeys[top].currentContext?.findRenderObject();
    if (card is! _RenderPopupMenuCard || !card.hasSize || !card.attached) {
      return null;
    }
    return MatrixUtils.transformRect(card.getTransformTo(popup), card._rect);
  }

  void _push(BuildContext itemContext, int index) {
    final itemBox = itemContext.findRenderObject() as RenderBox?;
    final stackBox = context.findRenderObject() as RenderBox?;
    final placed =
        itemBox != null &&
        stackBox != null &&
        itemBox.hasSize &&
        stackBox.hasSize;
    const _PopupUnfoldNotification().dispatch(context);
    setState(() {
      _folding = false;
      _path.add(
        _MenuStep(
          index: index,
          itemTop: placed
              ? itemBox.localToGlobal(Offset.zero, ancestor: stackBox).dy
              : 0,
          itemHeight: placed ? itemBox.size.height : 0,
          cardWidth: placed
              ? itemBox.size.width + 2 * _cardInset
              : _menuMinWidth,
        ),
      );
    });
    _unfold.value = 0;
    _unfoldTop();
  }

  TickerFuture _springTo(double target, SpringDescription spring) {
    return _unfold.animateWith(
      SpringSimulation(spring, _unfold.value, target, _unfold.velocity),
    );
  }

  void _unfoldTop() {
    // A spring stops within its tolerance; the card lands on its bounds.
    _springTo(1, _unfoldSpring).then((_) {
      if (mounted && !_folding) {
        _unfold.value = 1;
      }
    });
  }

  void _pop() {
    if (_path.isEmpty || _folding) {
      return;
    }
    setState(() => _folding = true);
    _springTo(0, _foldSpring).then((_) {
      if (!mounted || !_folding) {
        return;
      }
      setState(() {
        _folding = false;
        final step = _path.removeLast();
        // The header stood on the item that opened its sub menu.
        if (_pressed == _headerIndex) {
          _pressed = step.index;
        }
        _unfold.value = 1;
      });
    });
  }

  /// The header stands on the item that opened its sub menu, so tapping it
  /// mid-fold reads as tapping that item again.
  void _toggleTop() {
    if (!_folding) {
      _pop();
      return;
    }
    setState(() => _folding = false);
    _unfoldTop();
  }

  void _select(VoidCallback onPressed) {
    Navigator.of(context).pop();
    final runPicked = _runPicked;
    if (runPicked == null) {
      onPressed();
    } else {
      runPicked(onPressed);
    }
  }

  /// Hit tests where the menu paints, which a press swells or stretches.
  _MenuRow? _rowAt(Offset position) {
    final box = _menuKey.currentContext?.findRenderObject();
    if (box is! RenderBox || !box.hasSize || box.size.isEmpty) {
      return null;
    }
    final painted = ElasticPress.paintBoundsOf(box);
    final local = box.globalToLocal(position);
    final result = BoxHitTestResult();
    box.hitTest(
      result,
      position: Offset(
        (local.dx - painted.left) * box.size.width / painted.width,
        (local.dy - painted.top) * box.size.height / painted.height,
      ),
    );
    for (final entry in result.path) {
      if (entry.target case RenderMetaData(metaData: final _MenuRow row)) {
        return row;
      }
    }
    return null;
  }

  bool _startPress(Offset position) {
    final row = _rowAt(position);
    if (row == null) {
      return false;
    }
    _hold(row);
    return true;
  }

  void _slidePress(Offset position) {
    final row = _rowAt(position);
    final index = row?.onTap == null ? null : row!.index;
    if (index == _pressed) {
      return;
    }
    if (index != null) {
      HapticFeedback.selectionClick();
    }
    _hold(row);
  }

  void _hold(_MenuRow? row) {
    _dwell?.cancel();
    _landed = false;
    final onTap = row?.onTap;
    final index = onTap == null ? null : row!.index;
    setState(() => _pressed = index);
    if (onTap == null || !row!.togglesSubMenu) {
      return;
    }
    _dwell = Timer(_dwellDuration, () {
      if (!mounted || _pressed != index) {
        return;
      }
      onTap();
      HapticFeedback.selectionClick();
      setState(() {
        _pressed = _headerIndex;
        _landed = true;
      });
    });
  }

  void _endPress(Offset position) {
    final onTap = _landed ? null : _rowAt(position)?.onTap;
    _cancelPress();
    onTap?.call();
  }

  void _cancelPress() {
    _dwell?.cancel();
    _landed = false;
    if (mounted && _pressed != null) {
      setState(() => _pressed = null);
    }
  }

  ElasticPressHandle? get _elastic {
    final menu = _menuKey.currentContext;
    return menu == null ? null : ElasticPress.maybeOf(menu);
  }

  bool get _platterShows => _platter?.value ?? false;

  void _slideCarried(Offset position) {
    if (!_carrying && !_platterShows) {
      _carrying = true;
      _elastic?.press(position);
    }
    if (_carrying) {
      _elastic?.drag(position);
    }
    _slidePress(position);
  }

  void _releaseCarried(Offset position) {
    _carrying = false;
    _elastic?.release();
    _endPress(position);
  }

  void _cancelCarried() {
    _carrying = false;
    _elastic?.release();
    _cancelPress();
  }

  Widget _buildRow(
    BuildContext context, {
    required CommonPopupMenuItem item,
    required int index,
    required VoidCallback? onTap,
    bool pressed = false,
    Animation<double>? arrowTurns,
  }) {
    final colorScheme = context.colorScheme;
    final enabled = onTap != null;
    final color = item.danger ? colorScheme.error : colorScheme.onSurface;
    final foregroundColor = enabled ? color : color.opacity30;
    Widget? arrow;
    if (item.subItems.isNotEmpty) {
      arrow = GlyphIcon(
        AppGlyphs.chevronForward,
        size: _submenuArrowSize,
        color: foregroundColor,
      );
      if (arrowTurns != null) {
        arrow = RotationTransition(turns: arrowTurns, child: arrow);
      }
    } else if (item.checked == true) {
      arrow = GlyphIcon(
        AppGlyphs.check,
        size: _submenuArrowSize,
        color: foregroundColor,
      );
    }
    // A press is the menu's to follow across the rows, so the row's own ink
    // only shows hover and focus.
    final child = InkWell(
      mouseCursor: clickableCursor,
      customBorder: AppShape.all(_itemRadius),
      onTap: onTap,
      splashFactory: NoSplash.splashFactory,
      highlightColor: Colors.transparent,
      hoverColor: item.danger ? colorScheme.error.opacity10 : null,
      child: DecoratedBox(
        decoration: ShapeDecoration(
          color: pressed ? Theme.of(context).highlightColor : null,
          shape: AppShape.all(_itemRadius),
        ),
        child: Padding(
          padding: arrow != null ? _itemArrowPadding : _itemPadding,
          child: Row(
            children: [
              if (item.glyph case final glyph?) ...[
                GlyphIcon(glyph, size: _itemIconSize, color: foregroundColor),
                const SizedBox(width: 12),
              ],
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    EmojiText(
                      item.label,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: AppTextStyle.subheadline
                          .of(context)
                          .copyWith(color: foregroundColor),
                    ),
                    if (item.subtitle case final subtitle?)
                      EmojiText(
                        subtitle,
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: AppTextStyle.footnote
                            .of(context)
                            .copyWith(
                              color: enabled
                                  ? colorScheme.onSurfaceVariant
                                  : colorScheme.onSurfaceVariant.opacity30,
                            ),
                      ),
                  ],
                ),
              ),
              if (arrow != null) ...[const SizedBox(width: 8), arrow],
            ],
          ),
        ),
      ),
    );
    return MetaData(
      metaData: _MenuRow(
        index,
        onTap,
        togglesSubMenu:
            item.subItems.isNotEmpty && !(index == _headerIndex && _folding),
      ),
      behavior: HitTestBehavior.opaque,
      child: Semantics(
        button: true,
        enabled: enabled,
        checked: item.checked,
        child: child,
      ),
    );
  }

  Widget _buildItem(
    BuildContext context,
    CommonPopupMenuItem item,
    int index, {
    required bool active,
  }) {
    final pressed = active && _pressed == index;
    if (item.subItems.isNotEmpty) {
      return Builder(
        builder: (itemContext) => _buildRow(
          itemContext,
          item: item,
          index: index,
          pressed: pressed,
          onTap: () => _push(itemContext, index),
        ),
      );
    }
    final onPressed = item.onPressed;
    return _buildRow(
      context,
      item: item,
      index: index,
      pressed: pressed,
      onTap: onPressed == null ? null : () => _select(onPressed),
    );
  }

  Widget _buildSectionTitle(BuildContext context, String title) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(12, 8, 12, 2),
      child: Semantics(
        header: true,
        child: EmojiText(
          title,
          maxLines: 1,
          overflow: TextOverflow.ellipsis,
          style: AppTextStyle.footnote
              .of(context)
              .copyWith(color: context.colorScheme.onSurfaceVariant),
        ),
      ),
    );
  }

  Widget _buildContent(
    BuildContext context,
    _MenuLevel level, {
    required bool active,
    required int? covered,
  }) {
    final owner = level.owner;
    final checked = owner == null
        ? level.items.indexWhere((item) => item.checked == true)
        : -1;
    final items = [
      for (var index = 0; index < level.items.length; index++) ...[
        if (level.items[index].section case final section?) ...[
          if (index > 0) const Divider(height: _dividerHeight, thickness: 1),
          if (section.title case final title?)
            _buildSectionTitle(context, title),
        ],
        // The item a sub menu stands on hides under its header, which draws
        // it again; on glass the two would show through each other.
        Opacity(
          key: index == checked ? _checkedKey : null,
          opacity: index == covered ? 0 : 1,
          child: _buildItem(context, level.items[index], index, active: active),
        ),
      ],
    ];
    if (owner == null) {
      return Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: items,
      );
    }
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        _buildRow(
          context,
          item: owner,
          index: _headerIndex,
          pressed: active && _pressed == _headerIndex,
          onTap: _toggleTop,
          arrowTurns: active ? _arrow : const AlwaysStoppedAnimation(0.25),
        ),
        IgnorePointer(
          ignoring: active && _folding,
          child: FadeTransition(
            opacity: active ? _items : kAlwaysCompleteAnimation,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                const Divider(height: _dividerHeight, thickness: 1),
                ...items,
              ],
            ),
          ),
        ),
      ],
    );
  }

  Widget _buildLevel(
    BuildContext context,
    _MenuLevel level, {
    required GlobalKey cardKey,
    required int depth,
    required double pivot,
    required int? covered,
  }) {
    final receding = depth > 0;
    final step = receding ? null : level.step;
    final colorScheme = context.colorScheme;
    final glass = LiquidGlassScope.of(context)
        ? LiquidGlassStyle.menu(colorScheme)
        : null;
    final rim = glass == null ? null : LiquidGlassRim.menu(colorScheme);
    final fill = SurfaceLevel.floatingOf(colorScheme).colorOf(colorScheme);
    // A card behind a sub menu takes a tap as one outside that sub menu.
    return GestureDetector(
      excludeFromSemantics: true,
      onTap: receding ? _pop : null,
      child: ExcludeSemantics(
        excluding: receding,
        child: RepaintBoundary(
          child: AnimatedBuilder(
            animation: _motion,
            builder: (context, child) {
              final unfold = _unfold.value;
              final settled = unfold.clamp(0.0, 1.0);
              final width = step == null
                  ? 1.0
                  : (settled / _widthSpan).clamp(0.0, 1.0);
              final distance = receding ? depth - 1 + settled : 0.0;
              final scale = math.max(0.0, 1 - _levelScaleStep * distance);
              final shadow = receding
                  ? math.max(_minShadow, 1 - distance * _levelShadowStep)
                  : step == null
                  ? 1.0
                  : settled;
              final bare = _platter?.value ?? false;
              return Opacity(
                opacity: receding && bare ? 0 : 1,
                child: Transform(
                  transform: Matrix4.diagonal3Values(scale, scale, 1),
                  alignment: Alignment.topRight,
                  origin: Offset(0, pivot),
                  child: PopupMenuCard(
                    key: cardKey,
                    grow: step == null ? 1 : unfold,
                    origin: step == null
                        ? null
                        : (
                            top: step.itemTop - level.top,
                            height: step.itemHeight,
                          ),
                    shadows: menuShadows(colorScheme, shadow),
                    fill: fill,
                    dim: colorScheme.surface.withValues(
                      alpha: math.min(0.4, _levelFadeStep * distance),
                    ),
                    glass: step == null
                        ? glass
                        : glass?.scale(_glassSpan.transform(unfold)),
                    rim: step == null
                        ? rim
                        : rim?.scale(_glassSpan.transform(unfold)),
                    bare: bare,
                    child: ConstrainedBox(
                      constraints: BoxConstraints(
                        minWidth: lerpDouble(
                          level.fromWidth,
                          level.minWidth,
                          width,
                        )!,
                        maxWidth: lerpDouble(
                          level.fromWidth,
                          level.maxWidth,
                          width,
                        )!,
                        maxHeight: _maxHeightOf(context, level),
                      ),
                      child: child,
                    ),
                  ),
                ),
              );
            },
            child: IgnorePointer(
              ignoring: receding,
              child: Material(
                type: MaterialType.transparency,
                child: Padding(
                  padding: const EdgeInsets.all(_cardInset),
                  child: _buildsLazily(level)
                      ? _buildLazyContent(context, level)
                      : SingleChildScrollView(
                          physics: const ClampingScrollPhysics(),
                          child: IntrinsicWidth(
                            child: _buildContent(
                              context,
                              level,
                              active: !receding,
                              covered: covered,
                            ),
                          ),
                        ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final levels = _resolveLevels();
    final topIndex = levels.length - 1;
    return PopScope(
      canPop: topIndex == 0,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop) {
          _pop();
        }
      },
      // The platter clips the menu while it opens and does not swell with it,
      // so a swell then would cut the menu's edges until the platter left.
      child: ValueListenableBuilder<bool>(
        valueListenable: _platter ?? const AlwaysStoppedAnimation(false),
        builder: (_, platter, child) =>
            ElasticPress(enabled: !platter, pullPastEdges: true, child: child!),
        child: RawGestureDetector(
          key: _menuKey,
          gestures: {
            _RowPressRecognizer:
                GestureRecognizerFactoryWithHandlers<_RowPressRecognizer>(
                  () => _RowPressRecognizer(debugOwner: this),
                  (recognizer) => recognizer
                    ..onStart = _startPress
                    ..onUpdate = _slidePress
                    ..onEnd = _endPress
                    ..onCancel = _cancelPress,
                ),
          },
          child: Stack(
            alignment: Alignment.topRight,
            children: [
              for (var index = 0; index <= topIndex; index++)
                Padding(
                  key: ValueKey(index),
                  padding: EdgeInsets.only(top: levels[index].top),
                  child: _buildLevel(
                    context,
                    levels[index],
                    cardKey: _cardKeyAt(index),
                    depth: topIndex - index,
                    pivot: index < topIndex
                        ? _path[index].itemTop - levels[index].top
                        : 0,
                    covered: index < topIndex ? _path[index].index : null,
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }
}

class _MenuRow {
  const _MenuRow(this.index, this.onTap, {required this.togglesSubMenu});

  final int index;
  final VoidCallback? onTap;
  final bool togglesSubMenu;
}

/// Follows a press on a row across the rows and picks the one it is let go
/// on, as iOS menus do. It claims the pointer only then, so a menu that
/// scrolls takes a drag first, and a row's own tap never fires on a press.
class _RowPressRecognizer extends OneSequenceGestureRecognizer {
  _RowPressRecognizer({super.debugOwner});

  bool Function(Offset position)? onStart;
  ValueSetter<Offset>? onUpdate;
  ValueSetter<Offset>? onEnd;
  VoidCallback? onCancel;

  int? _pointer;
  Offset? _release;
  bool _accepted = false;

  @override
  bool isPointerAllowed(PointerDownEvent event) =>
      _pointer == null &&
      event.buttons == kPrimaryButton &&
      super.isPointerAllowed(event);

  @override
  void addAllowedPointer(PointerDownEvent event) {
    if (!(onStart?.call(event.position) ?? false)) {
      return;
    }
    _pointer = event.pointer;
    _release = null;
    _accepted = false;
    startTrackingPointer(event.pointer, event.transform);
  }

  @override
  void handleEvent(PointerEvent event) {
    if (event is PointerMoveEvent) {
      onUpdate?.call(event.position);
    } else if (event is PointerUpEvent) {
      _release = event.position;
      stopTrackingPointer(event.pointer);
      if (_accepted) {
        _finish();
      } else {
        resolve(GestureDisposition.accepted);
      }
    } else if (event is PointerCancelEvent) {
      resolve(GestureDisposition.rejected);
    }
  }

  @override
  void acceptGesture(int pointer) {
    _accepted = true;
    if (pointer == _pointer && _release != null) {
      _finish();
    }
  }

  @override
  void rejectGesture(int pointer) {
    stopTrackingPointer(pointer);
    if (pointer != _pointer) {
      return;
    }
    _pointer = null;
    _release = null;
    onCancel?.call();
  }

  void _finish() {
    final release = _release!;
    _pointer = null;
    _release = null;
    onEnd?.call(release);
  }

  @override
  void didStopTrackingLastPointer(int pointer) {}

  @override
  String get debugDescription => 'menu row press';
}

/// A menu card, which a sub menu grows out of the item that opens it: its
/// surface and clip move from that item at [grow] 0 to its own bounds at 1,
/// over content laid out at full height.
@visibleForTesting
class PopupMenuCard extends SingleChildRenderObjectWidget {
  const PopupMenuCard({
    super.key,
    required this.grow,
    required this.origin,
    required this.shadows,
    required this.fill,
    required this.dim,
    required this.glass,
    this.rim,
    required this.bare,
    super.child,
  });

  final double grow;

  /// The top and height of the item a sub menu grows out of, which spans the
  /// card's current width since the content is laid out to it.
  final ({double top, double height})? origin;

  final List<BoxShadow> shadows;
  final Color fill;

  /// Laid over the content, as a card recedes under the one above it.
  final Color dim;

  final LiquidGlassStyle? glass;
  final LiquidGlassRim? rim;

  /// Leaves the glass out while the popup's platter bends the backdrop.
  final bool bare;

  @override
  RenderObject createRenderObject(BuildContext context) {
    return _RenderPopupMenuCard(
      grow: grow,
      origin: origin,
      shadows: shadows,
      fill: fill,
      dim: dim,
      glass: glass,
      rim: rim,
      bare: bare,
    );
  }

  @override
  void updateRenderObject(BuildContext context, RenderObject renderObject) {
    (renderObject as _RenderPopupMenuCard)
      ..grow = grow
      ..origin = origin
      ..shadows = shadows
      ..fill = fill
      ..dim = dim
      ..glass = glass
      ..rim = rim
      ..bare = bare;
  }
}

class _RenderPopupMenuCard extends RenderProxyBox {
  _RenderPopupMenuCard({
    required double grow,
    required ({double top, double height})? origin,
    required List<BoxShadow> shadows,
    required Color fill,
    required Color dim,
    required LiquidGlassStyle? glass,
    required LiquidGlassRim? rim,
    required bool bare,
  }) : _grow = grow,
       _origin = origin,
       _shadows = shadows,
       _fill = fill,
       _dim = dim,
       _glass = glass,
       _rim = rim,
       _bare = bare;

  late final _pane = LiquidGlassPane(markNeedsPaint);
  final _clip = LayerHandle<ClipPathLayer>();

  double _grow;
  set grow(double value) {
    if (value == _grow) {
      return;
    }
    _grow = value;
    markNeedsPaint();
  }

  ({double top, double height})? _origin;
  set origin(({double top, double height})? value) {
    if (value == _origin) {
      return;
    }
    _origin = value;
    markNeedsPaint();
  }

  List<BoxShadow> _shadows;
  set shadows(List<BoxShadow> value) {
    if (listEquals(value, _shadows)) {
      return;
    }
    _shadows = value;
    markNeedsPaint();
  }

  Color _fill;
  set fill(Color value) {
    if (value == _fill) {
      return;
    }
    _fill = value;
    markNeedsPaint();
  }

  Color _dim;
  set dim(Color value) {
    if (value == _dim) {
      return;
    }
    _dim = value;
    markNeedsPaint();
  }

  LiquidGlassStyle? _glass;
  set glass(LiquidGlassStyle? value) {
    if (value == _glass) {
      return;
    }
    if ((value == null) != (_glass == null)) {
      markNeedsCompositingBitsUpdate();
    }
    _glass = value;
    markNeedsPaint();
  }

  LiquidGlassRim? _rim;
  set rim(LiquidGlassRim? value) {
    if (value == _rim) {
      return;
    }
    _rim = value;
    markNeedsPaint();
  }

  bool _bare;
  set bare(bool value) {
    if (value == _bare) {
      return;
    }
    _bare = value;
    markNeedsPaint();
  }

  @override
  bool get alwaysNeedsCompositing => _glass != null;

  Rect get _rect {
    final bounds = Offset.zero & size;
    final origin = _origin;
    if (origin == null) {
      return bounds;
    }
    final item = Rect.fromLTRB(
      _cardInset,
      origin.top,
      size.width - _cardInset,
      origin.top + origin.height,
    );
    return Rect.lerp(item, bounds, _grow)!;
  }

  double get _radius => _origin == null
      ? _cardRadius
      : math.max(0.0, lerpDouble(_itemRadius, _cardRadius, _grow)!);

  @override
  bool hitTest(BoxHitTestResult result, {required Offset position}) {
    if (!_rect.contains(position)) {
      return false;
    }
    return super.hitTest(result, position: position);
  }

  @override
  bool hitTestSelf(Offset position) => true;

  @override
  void dispose() {
    _pane.dispose();
    _clip.layer = null;
    super.dispose();
  }

  @override
  void paint(PaintingContext context, Offset offset) {
    final child = this.child;
    final rect = _rect;
    if (child == null || rect.isEmpty) {
      _pane.clear();
      _clip.layer = null;
      return;
    }
    final radius = _radius;
    final shape = AppShape.all(radius).getOuterPath(rect);
    final glass = _glass;
    if (glass == null) {
      final canvas = context.canvas;
      final surface = shape.shift(offset);
      final corners = AppRadius.all(radius);
      for (final shadow in _shadows) {
        canvas.drawRSuperellipse(
          corners.toRSuperellipse(rect.shift(offset + shadow.offset)),
          shadow.toPaint(),
        );
      }
      canvas.drawPath(surface, Paint()..color = _fill);
    } else if (_bare) {
      _pane.clear();
    } else {
      _pane.paint(
        context,
        rect.shift(offset),
        shape: LiquidGlassCorners.circular(radius),
        style: glass,
        shadows: _shadows,
        hold: (Offset.zero & size).shift(offset),
        rim: _rim,
      );
      _rim?.paintLine(context.canvas, rect.shift(offset), radius);
    }
    _clip.layer = context.pushClipPath(
      needsCompositing,
      offset,
      Offset.zero & size,
      shape,
      (context, offset) {
        context.paintChild(child, offset);
        if (_dim.a > 0) {
          context.canvas.drawPath(shape.shift(offset), Paint()..color = _dim);
        }
      },
      oldLayer: _clip.layer,
    );
  }
}
