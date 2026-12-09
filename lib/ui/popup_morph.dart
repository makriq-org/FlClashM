part of 'popup.dart';

class _PopupMorph extends SingleChildRenderObjectWidget {
  const _PopupMorph({
    required this.anchor,
    required this.animation,
    required this.platter,
    required this.surface,
    required this.sourceColor,
    required this.sourceImage,
    required this.surfaceColor,
    required this.shadows,
    required this.glass,
    super.child,
  });

  final Rect anchor;
  final Animation<double> animation;
  final ValueListenable<bool> platter;
  final _PopupSurface surface;
  final Color sourceColor;
  final ValueListenable<ui.Image?>? sourceImage;
  final Color surfaceColor;
  final List<BoxShadow> shadows;

  /// The platter's glass as it leaves the anchor and as it lands on the card,
  /// or null for a [surfaceColor] fill.
  final _PlatterGlass? glass;

  @override
  _RenderPopupMorph createRenderObject(BuildContext context) {
    return _RenderPopupMorph(
      anchor: anchor,
      animation: animation,
      platter: platter,
      surface: surface,
      sourceColor: sourceColor,
      sourceImage: sourceImage,
      surfaceColor: surfaceColor,
      shadows: shadows,
      glass: glass,
    );
  }

  @override
  void updateRenderObject(
    BuildContext context,
    _RenderPopupMorph renderObject,
  ) {
    renderObject
      ..anchor = anchor
      ..animation = animation
      ..platter = platter
      ..surface = surface
      ..sourceColor = sourceColor
      ..sourceImage = sourceImage
      ..surfaceColor = surfaceColor
      ..shadows = shadows
      ..glass = glass;
  }
}

typedef _MorphFrame = ({double time, bool platter});

typedef _Opening = ({
  Rect platter,
  double radius,
  Rect? droplet,
  double progress,
});

/// Grows the popup out of its anchor the way iOS 27 menus leave their button,
/// and returns it into its control, as one drop of glass with it, the content
/// blurring out first; with no control to return into, the popup shrinks
/// toward its anchor as it fades.
class _RenderPopupMorph extends RenderProxyBox {
  _RenderPopupMorph({
    required Rect anchor,
    required Animation<double> animation,
    required ValueListenable<bool> platter,
    required this.surface,
    required Color sourceColor,
    required ValueListenable<ui.Image?>? sourceImage,
    required Color surfaceColor,
    required List<BoxShadow> shadows,
    required _PlatterGlass? glass,
  }) : _anchor = anchor,
       _animation = animation,
       _platter = platter,
       _sourceColor = sourceColor,
       _sourceImage = sourceImage,
       _surfaceColor = surfaceColor,
       _shadows = shadows,
       _glass = glass;

  late final _pane = LiquidGlassPane(markNeedsPaint);

  _PopupSurface surface;

  Rect _anchor;

  set anchor(Rect value) {
    if (value == _anchor) {
      return;
    }
    _anchor = value;
    markNeedsPaint();
  }

  Animation<double> _animation;

  set animation(Animation<double> value) {
    if (value == _animation) {
      return;
    }
    if (attached) {
      _animation
        ..removeListener(markNeedsPaint)
        ..removeStatusListener(_handleStatusChanged);
      value
        ..addListener(markNeedsPaint)
        ..addStatusListener(_handleStatusChanged);
    }
    _animation = value;
    markNeedsPaint();
  }

  _MorphFrame? _closingFrame;
  double _closingFrom = 1;
  Rect? _closingSurface;

  void _handleStatusChanged(AnimationStatus status) {
    if (status != AnimationStatus.reverse) {
      return;
    }
    _closingFrom = _animation.value;
    _closingFrame = _frame();
    _closingSurface = hasSize ? surface.rectIn?.call(this) : null;
  }

  /// Where the opening stands, or null once it has settled.
  _MorphFrame? _frame() {
    if (_animation.value >= 1) {
      return null;
    }
    return (time: _animation.value * _openSeconds, platter: _platter.value);
  }

  ValueListenable<bool> _platter;

  set platter(ValueListenable<bool> value) {
    if (value == _platter) {
      return;
    }
    if (attached) {
      _platter.removeListener(markNeedsPaint);
      value.addListener(markNeedsPaint);
    }
    _platter = value;
    markNeedsPaint();
  }

  Color _sourceColor;

  set sourceColor(Color value) {
    if (value == _sourceColor) {
      return;
    }
    _sourceColor = value;
    markNeedsPaint();
  }

  ValueListenable<ui.Image?>? _sourceImage;

  set sourceImage(ValueListenable<ui.Image?>? value) {
    if (value == _sourceImage) {
      return;
    }
    if (attached) {
      _sourceImage?.removeListener(markNeedsPaint);
      value?.addListener(markNeedsPaint);
    }
    _sourceImage = value;
    markNeedsPaint();
  }

  Color _surfaceColor;

  set surfaceColor(Color value) {
    if (value == _surfaceColor) {
      return;
    }
    _surfaceColor = value;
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

  _PlatterGlass? _glass;

  set glass(_PlatterGlass? value) {
    if (value == _glass) {
      return;
    }
    _glass = value;
    markNeedsPaint();
  }

  @override
  void attach(PipelineOwner owner) {
    super.attach(owner);
    _animation
      ..addListener(markNeedsPaint)
      ..addStatusListener(_handleStatusChanged);
    _platter.addListener(markNeedsPaint);
    _sourceImage?.addListener(markNeedsPaint);
  }

  @override
  void detach() {
    _animation
      ..removeListener(markNeedsPaint)
      ..removeStatusListener(_handleStatusChanged);
    _platter.removeListener(markNeedsPaint);
    _sourceImage?.removeListener(markNeedsPaint);
    super.detach();
  }

  @override
  void dispose() {
    _pane.dispose();
    super.dispose();
  }

  @override
  bool get alwaysNeedsCompositing => child != null;

  /// The anchor in this box's coordinates; it comes in those of the layout
  /// box that places this one.
  Rect get _localAnchor =>
      _anchor.shift(-(parentData! as BoxParentData).offset);

  @override
  void paint(PaintingContext context, Offset offset) {
    if (child == null) {
      return;
    }
    if (_animation.status != AnimationStatus.reverse) {
      _paintFrame(context, offset, _frame());
      return;
    }
    final frame = _closingFrame;
    final from = _closingFrom;
    final dismissal = from <= 0
        ? 1.0
        : (1 - _animation.value / from).clamp(0.0, 1.0);
    if (_sourceImage != null) {
      _paintReturn(context, offset, frame, dismissal * _dismissSeconds);
      return;
    }
    final shrink = Curves.easeOut.transform(dismissal);
    final scale = lerpDouble(1, _dismissScale, shrink)!;
    final anchor = _localAnchor.center;
    final origin = Offset(
      anchor.dx.clamp(0.0, size.width),
      anchor.dy.clamp(0.0, size.height),
    );
    final transform = Matrix4.translationValues(origin.dx, origin.dy, 0)
      ..scaleByDouble(scale, scale, 1, 1)
      ..translateByDouble(-origin.dx, -origin.dy, 0, 1);
    context.pushTransform(
      needsCompositing,
      offset,
      transform,
      (context, offset) => LiquidGlassFade.push(
        context,
        offset,
        Color.getAlphaFromOpacity(1 - shrink),
        (context, offset) => _paintFrame(context, offset, frame),
      ),
    );
  }

  _Opening _openingOf(double time, Rect card) {
    final anchor = _localAnchor;
    final progress = _open.x(time);
    final scale = lerpDouble(
      _platterInControl * anchor.shortestSide / card.width,
      1,
      progress,
    )!;
    final height = lerpDouble(card.width, card.height, progress)!;
    final toCard = card.center.dy - anchor.center.dy;
    final distance = toCard.abs();
    final dip = _sourceImage == null
        ? 0.0
        : toCard.sign *
              (math.min(1.0, distance / 30) * 23 + 0.124 * distance) *
              riseAndFall(time, 0.098, 3.3);
    final platter = Rect.fromCenter(
      center:
          Offset.lerp(anchor.center, card.center, progress)! + Offset(0, dip),
      width: math.max(0.0, card.width * scale),
      height: math.max(0.0, height * scale),
    );
    final corners =
        _cardRadius +
        card.width *
            _cornersReachPerWidth *
            _corners.x(math.max(0.0, time - _cornersDelay));
    Rect? droplet;
    if (_sourceImage != null) {
      final extent = anchor.size * lerpDouble(1, _dropletShare, progress)!;
      final inner = card.deflate(
        anchor.longestSide * _dropletShare / 2 + _dropletBlend + _rimDepth,
      );
      final sunk = Offset.lerp(anchor.center, card.center, _dropletShare)!;
      final target = inner.isEmpty
          ? card.center
          : Offset(
              sunk.dx.clamp(inner.left, inner.right),
              sunk.dy.clamp(inner.top, inner.bottom),
            );
      droplet = Rect.fromCenter(
        center: Offset.lerp(anchor.center, target, progress)!,
        width: extent.width,
        height: extent.height,
      );
    }
    return (
      platter: platter,
      radius: math.max(0.0, math.min(height / 2, corners) * scale),
      droplet: droplet,
      progress: progress,
    );
  }

  void _paintFrame(PaintingContext context, Offset offset, _MorphFrame? frame) {
    final child = this.child!;
    if (frame == null || size.isEmpty) {
      _pane.clear();
      context.paintChild(child, offset);
      return;
    }
    final anchor = _localAnchor;
    final bounds = Offset.zero & size;
    final (:platter, :radius, :droplet, :progress) = _openingOf(
      frame.time,
      bounds,
    );
    final sourceImage = _sourceImage;
    final image = sourceImage?.value;
    // The source control stays visible until its snapshot exists, so the
    // platter would only cover it.
    if (sourceImage != null && image == null) {
      return;
    }
    final content = _contentTransform(platter, platter.width / size.width);
    // The card paints the same surface and shadow as the platter, so once a
    // sub menu leaves the root's bounds, the platter steps aside instead of
    // clipping the levels until the springs settle.
    if (!frame.platter) {
      _pane.clear();
      context.pushTransform(
        needsCompositing,
        offset,
        content,
        (context, offset) => context.paintChild(child, offset),
      );
      return;
    }
    final glass = _glass;
    final settled = progress.clamp(0.0, 1.0);
    final clip = AppShape.all(radius).getOuterPath(platter);
    final depth = droplet == null
        ? _rimDepth
        : gooPairDepth(platter, radius, droplet, _dropletBlend);
    final merged = depth >= 0;
    final outline = merged
        ? clip
        : gooPairOutline(
            platter,
            radius,
            droplet!,
            _dropletBlend,
            coarse: glass?.coarse ?? false,
          );
    final rim = merged
        ? glass?.rim.scale(settled * math.min(1.0, depth / _rimDepth))
        : null;
    final path = outline.shift(offset);
    if (glass != null) {
      final shape = outline.getBounds();
      // Frosted as the card and shadowed after, so one capture serves the morph.
      _pane.paint(
        context,
        (merged ? platter : shape).shift(offset),
        shape: merged
            ? LiquidGlassCorners.circular(radius)
            : LiquidGlassGoo(
                outline.shift(-shape.topLeft),
                [platter.shift(-shape.topLeft), droplet!.shift(-shape.topLeft)],
                const [_dropletBlend],
                firstRadius: math.max(radius, 1e-3),
              ),
        style: LiquidGlassStyle.lerp(
          glass.from,
          glass.to,
          settled,
        ).copyWith(blur: glass.to.blur),
        hold: bounds
            .expandToInclude(anchor)
            .inflate(size.longestSide * _overshootPerLongestSide)
            .shift(offset),
        rim: rim,
      );
    }
    _paintShadows(context.canvas, path, platter.shift(offset), radius, settled);
    final Color fill;
    if (glass == null) {
      fill = Color.lerp(_sourceColor, _surfaceColor, settled)!;
    } else {
      fill = _sourceColor.withValues(alpha: _sourceColor.a * (1 - settled));
    }
    context.canvas.drawPath(path, Paint()..color = fill);
    rim?.paintLine(context.canvas, platter.shift(offset), radius);
    if (image != null && droplet != null) {
      final under = math.min(1.0, settled / _glyphUnderAt);
      _paintSource(
        context.canvas,
        image,
        droplet.shift(offset),
        1 - under,
        blur: _openContentBlur * under,
      );
    }
    if (settled > 0) {
      context.pushClipPath(
        needsCompositing,
        offset,
        bounds,
        clip,
        (context, offset) => _paintContent(
          context,
          offset,
          settled,
          math.sqrt(
            math.pow(_openContentBlur * (1 - settled), 2) +
                math.pow(
                  _openBlurBump * riseAndFall(frame.time, 0.069, 2.1),
                  2,
                ),
          ),
          content,
        ),
      );
    }
  }

  /// The return into the control [time] seconds on, from [start] or the card.
  void _paintReturn(
    PaintingContext context,
    Offset offset,
    _MorphFrame? start,
    double time,
  ) {
    final image = _sourceImage!.value;
    if (image == null) {
      return;
    }
    final anchor = _localAnchor;
    final bounds = Offset.zero & size;
    final card = _closingSurface ?? bounds;
    if (card.isEmpty) {
      _pane.clear();
      return;
    }
    final opening = start == null ? null : _openingOf(start.time, card);
    final from = opening?.platter ?? card;
    final fromRadius = opening?.radius ?? _cardRadius;
    final fromDroplet =
        opening?.droplet ??
        Rect.fromCenter(
          center: Offset.lerp(anchor.center, from.center, _dropletShare)!,
          width: anchor.width * _dropletShare,
          height: anchor.height * _dropletShare,
        );
    // The springs still ring a little when the route ends; ease that out so
    // the control takes over exactly where the droplet lands.
    final ringing =
        1 - Curves.easeIn.transform(((time - 0.4) / 0.1).clamp(0.0, 1.0));
    final progress = 1 + (_droplet.x(time) - 1) * ringing;
    final toCard = from.center.dy - anchor.center.dy;
    final away = toCard.sign;
    final dip =
        math.min(0.21 * toCard.abs(), 22.0) * riseAndFall(time, 0.072, 2.4);
    final lift =
        math.min(0.25 * toCard.abs(), 19.0) * riseAndFall(time, 0.176, 4.9);
    final scale = lerpDouble(
      1,
      _platterInControl *
          anchor.shortestSide /
          math.max(from.width, from.height),
      progress,
    )!;
    final platter = Rect.fromCenter(
      center:
          Offset.lerp(from.center, anchor.center, progress)! +
          Offset(0, away * dip * ringing),
      width: math.max(0.0, from.width * scale),
      height: math.max(
        0.0,
        lerpDouble(from.height, from.width, progress)! * scale,
      ),
    );
    final platterRadius = math.max(
      0.0,
      lerpDouble(fromRadius, from.width / 2, progress)! * scale,
    );
    final droplet = Rect.fromCenter(
      center:
          Offset.lerp(fromDroplet.center, anchor.center, progress)! -
          Offset(0, away * lift * ringing),
      width: lerpDouble(fromDroplet.width, anchor.width, progress)!,
      height: lerpDouble(fromDroplet.height, anchor.height, progress)!,
    );
    final absorbed = _dropletAbsorbed.transform(
      (time / _dismissSeconds).clamp(0.0, 1.0),
    );
    final blend = _dropletBlend * math.min(1.0, time / 0.05) * (1 - absorbed);
    final glass = _glass;
    final outline = gooPairOutline(
      platter,
      platterRadius,
      droplet,
      blend,
      coarse: glass?.coarse ?? false,
    );
    final shape = outline.getBounds();
    final reveal =
        (opening?.progress.clamp(0.0, 1.0) ?? 1) *
        (1 -
            Curves.easeOut.transform(
              (time / _dropletContentOut).clamp(0.0, 1.0),
            ));
    final remaining = (1 - progress).clamp(0.0, 1.0);
    final path = outline.shift(offset);
    if (glass != null) {
      _pane.paint(
        context,
        shape.shift(offset),
        shape: LiquidGlassGoo(
          outline.shift(-shape.topLeft),
          [platter.shift(-shape.topLeft), droplet.shift(-shape.topLeft)],
          [blend],
          firstRadius: math.max(platterRadius, 1e-3),
        ),
        style: LiquidGlassStyle.lerp(
          glass.from,
          glass.to,
          remaining,
        ).copyWith(blur: lerpDouble(glass.to.blur, glass.from.blur, absorbed)),
        hold: bounds
            .expandToInclude(from)
            .expandToInclude(anchor.inflate(anchor.longestSide))
            .inflate(size.longestSide * _overshootPerLongestSide)
            .shift(offset),
        holdFrost: absorbed > 0 ? glass.from.blur : null,
      );
    }
    // Returning cards keep their own shadow as they fade into the platter's,
    // which fills under them from the start so the page does not show
    // through; on glass they stand bare and the platter holds throughout.
    _paintShadows(
      context.canvas,
      path,
      platter.shift(offset),
      platterRadius,
      remaining * (glass == null ? 1 - reveal : 1.0),
    );
    final Color fill;
    if (glass == null) {
      fill = Color.lerp(_surfaceColor, _sourceColor, progress)!;
    } else {
      fill = _sourceColor.withValues(alpha: _sourceColor.a * (1 - remaining));
    }
    context.canvas.drawPath(path, Paint()..color = fill);
    _paintSource(
      context.canvas,
      image,
      droplet.shift(offset),
      lerpDouble(
        0.2,
        1,
        _dropletGlyphCurve.transform((time / _dropletGlyphIn).clamp(0.0, 1.0)),
      )!,
    );
    if (reveal > 0 && !size.isEmpty) {
      _paintContent(
        context,
        offset,
        reveal,
        _maxContentBlur * (1 - reveal),
        _contentTransform(
          platter,
          math.min(platter.width / card.width, platter.height / card.height),
          content: card,
        ),
      );
    }
  }

  void _paintShadows(
    Canvas canvas,
    Path path,
    Rect rect,
    double radius,
    double strength,
  ) {
    final reach = _shadows.fold(
      0.0,
      (reach, shadow) =>
          math.max(reach, shadow.blurSigma * 3 + shadow.offset.distance),
    );
    // The blur shades under the platter too; keep that out of fading content.
    canvas
      ..save()
      ..clipPath(
        Path()
          ..fillType = PathFillType.evenOdd
          ..addRect(path.getBounds().inflate(reach))
          ..addPath(path, Offset.zero),
      );
    final corners = AppRadius.all(radius);
    for (final shadow in _shadows) {
      canvas.drawRSuperellipse(
        corners.toRSuperellipse(rect.shift(shadow.offset)),
        shadow.toPaint()
          ..color = shadow.color.withValues(alpha: shadow.color.a * strength),
      );
    }
    canvas.restore();
  }

  void _paintSource(
    Canvas canvas,
    ui.Image image,
    Rect rect,
    double opacity, {
    double blur = 0,
  }) {
    if (Color.getAlphaFromOpacity(opacity) == 0) {
      return;
    }
    canvas.drawImageRect(
      image,
      Offset.zero & Size(image.width.toDouble(), image.height.toDouble()),
      rect,
      Paint()
        ..color = Color.fromRGBO(0, 0, 0, opacity)
        ..filterQuality = FilterQuality.medium
        ..imageFilter = blur > 0
            ? ImageFilter.blur(sigmaX: blur, sigmaY: blur)
            : null,
    );
  }

  void _paintContent(
    PaintingContext context,
    Offset offset,
    double reveal,
    double blur,
    Matrix4 transform,
  ) {
    void paintChild(PaintingContext context, Offset offset) =>
        context.pushTransform(
          needsCompositing,
          offset,
          transform,
          (context, offset) => context.paintChild(child!, offset),
        );
    void paintBlurred(PaintingContext context, Offset offset) {
      if (blur < _unseenBlur) {
        paintChild(context, offset);
        return;
      }
      context.pushLayer(
        ImageFilterLayer(
          imageFilter: ImageFilter.blur(sigmaX: blur, sigmaY: blur),
        ),
        paintChild,
        offset,
      );
    }

    final alpha = Color.getAlphaFromOpacity(reveal);
    if (alpha == 255) {
      paintBlurred(context, offset);
      return;
    }
    context.pushOpacity(offset, alpha, paintBlurred);
  }

  Matrix4 _contentTransform(Rect rect, double scale, {Rect? content}) {
    final source = content ?? Offset.zero & size;
    return Matrix4.translationValues(rect.center.dx, rect.center.dy, 0)
      ..scaleByDouble(scale, scale, 1, 1)
      ..translateByDouble(-source.center.dx, -source.center.dy, 0, 1);
  }
}

class _PopupAnchorTracker extends StatefulWidget {
  const _PopupAnchorTracker({
    required this.anchorOf,
    required this.builder,
    required this.child,
  });

  final PopupAnchorResolver anchorOf;
  final Widget Function(Rect anchor, EdgeInsets safeInsets, Widget child)
  builder;
  final Widget child;

  @override
  State<_PopupAnchorTracker> createState() => _PopupAnchorTrackerState();
}

class _PopupAnchorTrackerState extends State<_PopupAnchorTracker> {
  Rect? _anchor;
  bool _syncScheduled = false;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    _scheduleSync();
  }

  void _scheduleSync() {
    if (_syncScheduled) {
      return;
    }
    _syncScheduled = true;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      _syncScheduled = false;
      if (!mounted) {
        return;
      }
      final anchor = widget.anchorOf();
      if (anchor == null || anchor == _anchor) {
        return;
      }
      setState(() {
        _anchor = anchor;
      });
    });
  }

  @override
  Widget build(BuildContext context) {
    final mediaQuery = MediaQuery.of(context);
    final anchor = _anchor ??= widget.anchorOf() ?? Rect.zero;
    // padding already gives up the part of the bottom inset the keyboard
    // covers, so the sum keeps clear of the taller of the two.
    return widget.builder(
      anchor,
      mediaQuery.padding + mediaQuery.viewInsets,
      widget.child,
    );
  }
}

class _PopupLayoutDelegate extends SingleChildLayoutDelegate {
  const _PopupLayoutDelegate({
    required this.anchor,
    required this.safeInsets,
    required this.placement,
    required this.pin,
    this.avoid,
  });

  final Rect anchor;
  final EdgeInsets safeInsets;
  final PopupPlacement placement;
  final Rect? avoid;
  final _PopupPin pin;

  EdgeInsets get _insets => safeInsets + const EdgeInsets.all(_screenMargin);

  @override
  Size getSize(BoxConstraints constraints) => constraints.biggest;

  @override
  BoxConstraints getConstraintsForChild(BoxConstraints constraints) {
    final insets = _insets;
    return BoxConstraints.loose(
      Size(
        math.max(0.0, constraints.maxWidth - insets.horizontal),
        math.max(0.0, constraints.maxHeight - insets.vertical),
      ),
    );
  }

  @override
  Offset getPositionForChild(Size size, Size childSize) {
    final insets = _insets;
    final maxX = size.width - insets.right - childSize.width;
    final maxY = size.height - insets.bottom - childSize.height;
    final pinned = pin.topRightFor(this, size);
    final (x, y) = pinned != null
        ? (pinned.dx - childSize.width, pinned.dy)
        : switch (placement) {
            PopupPlacement.overAnchorEnd => (
              anchor.right - childSize.width,
              anchor.top - _anchorOverlap,
            ),
            PopupPlacement.overAnchorStart => (
              anchor.left,
              anchor.top - _anchorOverlap,
            ),
            PopupPlacement.belowPoint => (
              anchor.left,
              _yBelowPoint(childSize.height, insets.top, maxY),
            ),
          };
    final minY = placement == PopupPlacement.belowPoint
        ? insets.top
        : math.max(safeInsets.top, math.min(insets.top, y));
    final position = Offset(
      x.clamp(insets.left, math.max(insets.left, maxX)),
      y.clamp(minY, math.max(minY, maxY)),
    );
    if (pinned == null) {
      pin.hold(this, size, position.translate(childSize.width, 0));
    }
    return position;
  }

  double _yBelowPoint(double height, double minY, double maxY) {
    final avoid = this.avoid;
    if (avoid != null) {
      final above = avoid.top - _avoidGap - height;
      if (above >= minY) {
        return above;
      }
      final below = avoid.bottom + _avoidGap;
      if (below <= maxY) {
        return below;
      }
    }
    if (anchor.bottom > maxY && anchor.top - height >= minY) {
      return anchor.top - height;
    }
    return anchor.bottom;
  }

  bool _placesLike(_PopupLayoutDelegate other) {
    return other.anchor == anchor &&
        other.safeInsets == safeInsets &&
        other.placement == placement &&
        other.avoid == avoid;
  }

  @override
  bool shouldRelayout(_PopupLayoutDelegate oldDelegate) {
    return !_placesLike(oldDelegate) || oldDelegate.pin != pin;
  }
}

/// Keeps the top right corner the menu levels stack from while a sub menu
/// unfolds, so the card neither slides nor flips around what it avoids.
class _PopupPin {
  _PopupLayoutDelegate? _placement;
  Size _size = Size.zero;
  Offset _topRight = Offset.zero;

  Offset? topRightFor(_PopupLayoutDelegate placement, Size size) {
    final held = _placement;
    if (held == null || size != _size || !held._placesLike(placement)) {
      return null;
    }
    return _topRight;
  }

  void hold(_PopupLayoutDelegate placement, Size size, Offset topRight) {
    _placement = placement;
    _size = size;
    _topRight = topRight;
  }
}

