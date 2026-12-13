part of 'custom_proxies.dart';

class _EditCustomProxyView extends ConsumerStatefulWidget {
  const _EditCustomProxyView();

  @override
  ConsumerState<_EditCustomProxyView> createState() =>
      _EditCustomProxyViewState();
}

class _EditCustomProxyViewState extends ConsumerState<_EditCustomProxyView> {
  static const _validateDelay = Duration(milliseconds: 400);

  late final bool _isNew;
  Timer? _validateTimer;
  int _validateRequest = 0;
  String? _coreError;
  bool _saving = false;
  bool _submitted = false;
  var _revealed = <String>{};
  late Set<ProxyField> _shown;
  late Set<String> _shownBuiltin;

  /// Added options not given a value since, the only ones a save keeps empty.
  late Set<ProxyField> _untouched;

  /// Bumped when the whole mapping is replaced, so the fields drop the text
  /// they were initialized with.
  int _revision = 0;

  @override
  void initState() {
    super.initState();
    final proxy = ref.read(customProxyProvider);
    _isNew = proxy.id == -1;
    _shown = _shownIn(proxy);
    _shownBuiltin = _shownBuiltinIn(proxy);
    _untouched = {
      for (final field in proxy.emptyOptions)
        if (!_hasOptionValue(proxy, field)) field,
    };
    NestedFormSheet.bindSave(context, _handleSave);
    ref.listenManual(customProxyProvider, (_, proxy) {
      _untouched.removeWhere((field) => _hasOptionValue(proxy, field));
    });
    ref.listenManual(
      customProxyProvider.select((state) => state.definition),
      (_, _) => _scheduleValidate(),
      fireImmediately: true,
    );
  }

  @override
  void dispose() {
    _validateTimer?.cancel();
    super.dispose();
  }

  void _scheduleValidate() {
    _validateTimer?.cancel();
    _validateTimer = Timer(_validateDelay, _validate);
  }

  Future<void> _handleQuickEdit() async {
    final appLocalizations = context.appLocalizations;
    final core = ref.read(coreHandlerProvider);
    var link = '';
    try {
      link = (await core.encodeShareLinks([
        ref.read(customProxyProvider).definition,
      ])).single;
    } catch (_) {}
    if (!mounted) {
      return;
    }
    final definition = await dialogs.showCommonDialog<Map<String, dynamic>>(
      child: _ShareLinkDialog(
        initialLink: link,
        read: (text) async {
          final results = await core.decodeShareLinks([
            text,
            if (link.isNotEmpty) link,
          ]);
          final definitions = results.first;
          if (definitions.isEmpty) {
            throw MessageException(appLocalizations.shareLinksInvalid);
          }
          if (definitions.length > 1) {
            throw MessageException(appLocalizations.singleShareLinkOnly);
          }
          return withUnlinkedFields(
            definitions.single,
            previous: ref.read(customProxyProvider).definition,
            linked: results.skip(1).firstOrNull?.singleOrNull,
          );
        },
      ),
    );
    if (definition == null || !mounted) {
      return;
    }
    _fillFromLink(definition);
  }

  void _fillFromLink(Map<String, dynamic> definition) {
    final current = ref.read(customProxyProvider);
    final named = (definition['name'] ?? '') == '' && current.name.isNotEmpty
        ? {...definition, 'name': current.name}
        : importedCustomProxies(
            [definition],
            groupNames: ref.read(customGroupNamesProvider).value ?? const {},
            existing: [
              for (final proxy in ref.read(customProxiesProvider).value ?? [])
                if (proxy.id != current.id) proxy,
            ],
          ).single.definition;
    final next = _withShown(current.copyWith(definition: named), {
      for (final field in _shown)
        if (!_hasOptionValue(current, field)) field,
    });
    ref.read(customProxyProvider.notifier).value = next;
    setState(() {
      _shown = _shownIn(next);
      _revision++;
    });
  }

  static bool _hasOptionValue(CustomProxy proxy, ProxyField field) =>
      field.kind == ProxyFieldKind.map
      ? proxy.stringMapOf(field).isNotEmpty
      : proxy.valueOf(field) != null;

  static Set<ProxyField> _shownIn(CustomProxy proxy) => {
    for (final field in proxy.options)
      if (_hasOptionValue(proxy, field) || proxy.emptyOptions.contains(field))
        field,
  };

  static bool _hasBuiltinValue(CustomProxy proxy, BuiltinNodeField field) {
    final value = builtinNodeValueAt(proxy.definition, field.path);
    if (value == null) return false;
    if (value is String) return value.isNotEmpty;
    if (value is List) return value.isNotEmpty;
    if (value is Map) return value.isNotEmpty;
    return true;
  }

  static Set<String> _shownBuiltinIn(CustomProxy proxy) => {
    for (final field in _builtinOptionalFields(proxy.type))
      if (_hasBuiltinValue(proxy, field)) field.key,
  };

  static List<BuiltinNodeField> _builtinOptionalFields(String type) => [
    for (final field in builtinNodeFieldsOf(type))
      if (!field.required &&
          field.key != 'server' &&
          field.key != 'port' &&
          field.key != 'udp')
        field,
  ];

  static List<BuiltinNodeField> _builtinRequiredFields(String type) => [
    for (final field in builtinNodeFieldsOf(type))
      if (field.required && field.key != 'server' && field.key != 'port') field,
  ];

  CustomProxy _withShown(CustomProxy proxy, Set<ProxyField> shown) =>
      proxy.copyWith(
        emptyOptions: {
          for (final field in shown)
            if (!_hasOptionValue(proxy, field) && _untouched.contains(field))
              field,
        },
      );

  /// Keeps a row for every option [proxy] offers that has a value, was shown,
  /// or was [unlocked] by the change that led to [proxy].
  void _syncShown(
    CustomProxy proxy, {
    Iterable<ProxyField> unlocked = const [],
  }) {
    final shown = {
      for (final field in proxy.options)
        if (_shown.contains(field) ||
            unlocked.contains(field) ||
            _hasOptionValue(proxy, field))
          field,
    };
    _untouched.addAll(
      unlocked.where((field) => !_hasOptionValue(proxy, field)),
    );
    ref.read(customProxyProvider.notifier).value = _withShown(proxy, shown);
    setState(() {
      _shown = shown;
    });
  }

  Future<void> _validate() async {
    final request = ++_validateRequest;
    final definition = ref.read(customProxyProvider).definition;
    String? error;
    try {
      final errors = await ref.read(coreHandlerProvider).validateProxies([
        definition,
      ]);
      error = errors.first.isEmpty ? null : errors.first;
    } catch (_) {
      error = null;
    }
    if (!mounted || request != _validateRequest || error == _coreError) {
      return;
    }
    setState(() {
      _coreError = error;
    });
  }

  void _update(String key, Object? value) {
    ref
        .read(customProxyProvider.notifier)
        .update((state) => state.withValue(key, value));
  }

  void _updateField(ProxyField field, Object? value) {
    ref
        .read(customProxyProvider.notifier)
        .update((state) => state.withField(field, value));
  }

  String? _requiredHint(CustomProxy proxy, String key) =>
      proxy.requiredKeys.contains(key)
      ? context.appLocalizations.required
      : null;

  void _updateOption(ProxyField field, Object? value) {
    final proxy = ref.read(customProxyProvider);
    final next = proxy.withField(field, value);
    final offered = proxy.options;
    _syncShown(
      next,
      unlocked: [
        for (final option in next.options)
          if (!offered.contains(option)) option,
      ],
    );
  }

  Widget _buildTextItem({
    required String title,
    required String key,
    required String? value,
    required int maxLength,
    String? hintText,
    bool digitsOnly = false,
    bool policyName = false,
    bool invalid = false,
    bool obscureText = false,
    Widget? leading,
    Widget? suffix,
    ValueChanged<Object?>? onChanged,
  }) {
    final update = onChanged ?? (Object? value) => _update(key, value);
    final field = FormRowTextField(
      key: ValueKey('$key-$_revision'),
      initialValue: value,
      obscureText: obscureText,
      keyboardType: digitsOnly ? TextInputType.number : TextInputType.text,
      inputFormatters: digitsOnly
          ? TextInputLimits.digitsOnly(maxLength)
          : policyName
          ? TextInputLimits.policyName(maxLength)
          : TextInputLimits.limit(maxLength),
      onChanged: (value) {
        update(digitsOnly ? int.tryParse(value) : value);
      },
      hintText: hintText ?? context.appLocalizations.optional,
    );
    return FormRow(
      title: title,
      invalid: invalid,
      leading: leading,
      trailing: suffix == null
          ? field
          : Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                Flexible(child: field),
                suffix,
              ],
            ),
    );
  }

  Widget _buildSecretItem({
    required String title,
    required String key,
    required String? value,
    String? hintText,
    Widget? leading,
    ValueChanged<Object?>? onChanged,
  }) {
    final appLocalizations = context.appLocalizations;
    final revealed = _revealed.contains(key);
    return _buildTextItem(
      title: title,
      key: key,
      value: value,
      maxLength: TextInputLimits.password,
      hintText: hintText,
      obscureText: !revealed,
      leading: leading,
      onChanged: onChanged,
      suffix: CommonMinIconButtonTheme(
        child: IconButton(
          tooltip: revealed
              ? appLocalizations.hidePassword
              : appLocalizations.showPassword,
          onPressed: () {
            setState(() {
              _revealed = {..._revealed}..addOrRemove(key);
            });
          },
          icon: GlyphIcon(revealed ? AppGlyphs.eyeOff : AppGlyphs.eye),
        ),
      ),
    );
  }

  Widget _buildSwitchItem({
    required String title,
    required bool value,
    required ValueChanged<bool> onChanged,
    Widget? leading,
  }) {
    return FormRow(
      title: title,
      leading: leading,
      onPressed: () => onChanged(!value),
      trailing: CommonSwitch(value: value, onChanged: onChanged),
    );
  }

  Widget _buildField(CustomProxy proxy, ProxyField field, {Widget? leading}) {
    final appLocalizations = context.appLocalizations;
    final title = field.label(appLocalizations);
    final key = field.path.join('.');
    final value = proxy.valueOf(field);
    final hintText = _requiredHint(proxy, key);
    void update(Object? value) => _updateField(field, value);
    return switch (field.kind) {
      ProxyFieldKind.text || ProxyFieldKind.number => _buildTextItem(
        title: title,
        key: key,
        value: value?.toString(),
        maxLength: field.maxLength,
        hintText: field.hintText ?? hintText,
        digitsOnly: field.kind == ProxyFieldKind.number,
        leading: leading,
        onChanged: update,
      ),
      ProxyFieldKind.secret => _buildSecretItem(
        title: title,
        key: key,
        value: value?.toString(),
        hintText: hintText,
        leading: leading,
        onChanged: update,
      ),
      ProxyFieldKind.toggle => _buildSwitchItem(
        title: title,
        value: value == true,
        leading: leading,
        onChanged: (value) => _updateOption(field, value),
      ),
      ProxyFieldKind.choice => _buildPickerItem(
        title: title,
        value: value?.toString() ?? hintText ?? appLocalizations.optional,
        leading: leading,
        onPressed: () => _handleSelectChoice(field),
      ),
      ProxyFieldKind.list => _buildListItem(
        proxy,
        title: title,
        path: field.path,
        itemMaxLength: field.maxLength,
        leading: leading,
      ),
      ProxyFieldKind.map => _buildMapItem(
        proxy,
        field,
        title: title,
        leading: leading,
      ),
    };
  }

  Future<void> _handleSelectType() async {
    final l10n = context.appLocalizations;
    final res = await Navigator.of(context).push<String>(
      PagedSheetRoute(
        builder: (context) => SelectionSheet<String>(
          title: l10n.proxyType,
          sections: [
            SelectionSection(label: l10n.builtinNodes, items: builtinNodeTypes),
            SelectionSection(
              label: l10n.standardProxies,
              items: customProxyTypes,
            ),
          ],
          labelBuilder: builtinNodeDisplayName,
          selectedOf: (ref) =>
              ref.watch(customProxyProvider.select((state) => state.type)),
          onSelected: (item) => Navigator.of(context).pop(item),
        ),
      ),
    );
    if (res == null) {
      return;
    }
    final next = ref.read(customProxyProvider).withType(res);
    _shownBuiltin = _shownBuiltinIn(next);
    _syncShown(next);
    setState(() => _revision++);
  }

  Future<void> _handleSelectChoice(ProxyField field) async {
    final res = await _selectChoice(
      title: field.label(context.appLocalizations),
      items: ref.read(customProxyProvider).choicesOf(field),
      selectedOf: (state) => state.valueOf(field)?.toString(),
    );
    if (res == null) {
      return;
    }
    _updateOption(field, res);
  }

  Future<String?> _selectChoice({
    required String title,
    required List<String> items,
    required String? Function(CustomProxy state) selectedOf,
  }) {
    return Navigator.of(context).push(
      PagedSheetRoute(
        builder: (context) => SelectionSheet<String>(
          title: title,
          sections: [SelectionSection(items: items)],
          labelBuilder: (item) => item,
          selectedOf: (ref) =>
              ref.watch(customProxyProvider.select(selectedOf)),
          onSelected: (item) => Navigator.of(context).pop(item),
        ),
      ),
    );
  }

  Widget _buildPickerItem({
    required String title,
    required String value,
    required VoidCallback onPressed,
    Widget? leading,
  }) {
    return FormRow(
      title: title,
      leading: leading,
      onPressed: onPressed,
      trailing: Row(
        spacing: 4,
        mainAxisSize: MainAxisSize.min,
        children: [
          Flexible(
            child: Text(
              value,
              style: context.listTitleStyle.copyWith(
                color: context.colorScheme.onSurfaceVariant,
              ),
            ),
          ),
          const GlyphIcon(AppGlyphs.chevronForward),
        ],
      ),
    );
  }

  Widget _buildTypeItem(String type) {
    return _buildPickerItem(
      title: context.appLocalizations.proxyType,
      value: builtinNodeDisplayName(type),
      onPressed: _handleSelectType,
    );
  }

  Widget _buildListItem(
    CustomProxy proxy, {
    required String title,
    required List<String> path,
    required int itemMaxLength,
    Widget? leading,
  }) {
    final appLocalizations = context.appLocalizations;
    final items = proxy.stringsOf(path);
    return _buildPickerItem(
      title: title,
      value: items.isEmpty
          ? appLocalizations.none
          : appLocalizations.itemsCount(items.length),
      leading: leading,
      onPressed: () => Navigator.of(context).push(
        PagedSheetRoute<void>(
          builder: (_) => _ProxyValuesView(
            title: title,
            path: path,
            itemMaxLength: itemMaxLength,
          ),
        ),
      ),
    );
  }

  Widget _buildMapItem(
    CustomProxy proxy,
    ProxyField field, {
    required String title,
    Widget? leading,
  }) {
    final appLocalizations = context.appLocalizations;
    final entries = proxy.stringMapOf(field);
    return _buildPickerItem(
      title: title,
      value: entries.isEmpty
          ? appLocalizations.none
          : appLocalizations.itemsCount(entries.length),
      leading: leading,
      onPressed: () => Navigator.of(context).push(
        PagedSheetRoute<void>(
          builder: (_) => _ProxyEntriesView(title: title, field: field),
        ),
      ),
    );
  }

  void _handleAddOption(List<ProxyField> fields) {
    final appLocalizations = context.appLocalizations;
    final sections = {
      for (final section in _OptionSection.values)
        section: [
          for (final field in fields)
            if (field.section == section) field,
        ],
    };
    Navigator.of(context).push(
      PagedSheetRoute(
        builder: (_) => SelectionSheet<ProxyField>(
          title: appLocalizations.addSettingEntry,
          sections: [
            for (final MapEntry(:key, :value) in sections.entries)
              if (value.isNotEmpty)
                SelectionSection(
                  label: key.label(appLocalizations),
                  items: value,
                ),
          ],
          labelBuilder: (field) => field.label(appLocalizations),
          selectedOf: (_) => null,
          removeOnSelect: true,
          onSelected: _handleAddedOption,
        ),
      ),
    );
  }

  void _handleAddedOption(ProxyField field) {
    if (!mounted) {
      return;
    }
    final proxy = ref.read(customProxyProvider);
    final initial = switch (field.kind) {
      ProxyFieldKind.toggle => true,
      ProxyFieldKind.choice => proxy.choicesOf(field).firstOrNull,
      _ => null,
    };
    final value = proxy.valueOf(field) ?? initial;
    _shown = {..._shown, field};
    if (!_hasOptionValue(proxy, field) && initial == null) {
      _untouched.add(field);
    }
    _updateOption(field, value);
  }

  void _handleRemoveOption(ProxyField field) {
    _shown = {..._shown}..remove(field);
    final proxy = ref.read(customProxyProvider);
    final value = field.kind == ProxyFieldKind.map
        ? proxy.withEntries(field, {}).valueOf(field)
        : null;
    _updateOption(field, value);
  }

  Widget _buildBuiltinField(
    CustomProxy proxy,
    BuiltinNodeField field, {
    Widget? leading,
  }) {
    final l10n = context.appLocalizations;
    final value = builtinNodeValueAt(proxy.definition, field.path);
    final hintText =
        field.hint ?? (field.required ? l10n.required : l10n.optional);
    void update(Object? next) {
      ref
          .read(customProxyProvider.notifier)
          .update((state) => state.withValueAt(field.path, next));
    }

    return switch (field.kind) {
      BuiltinNodeFieldKind.text ||
      BuiltinNodeFieldKind.number ||
      BuiltinNodeFieldKind.textOrList ||
      BuiltinNodeFieldKind.duration => _buildTextItem(
        title: field.label,
        key: 'builtin.${field.key}',
        value: value is List ? value.join(', ') : value?.toString(),
        maxLength: field.kind == BuiltinNodeFieldKind.number
            ? 8
            : TextInputLimits.uri,
        hintText: hintText,
        digitsOnly: field.kind == BuiltinNodeFieldKind.number,
        leading: leading,
        onChanged: (next) =>
            update(next is String ? field.valueOfText(next) : next),
      ),
      BuiltinNodeFieldKind.secret => _buildSecretItem(
        title: field.label,
        key: 'builtin.${field.key}',
        value: value?.toString(),
        hintText: hintText,
        leading: leading,
        onChanged: update,
      ),
      BuiltinNodeFieldKind.toggle => _buildSwitchItem(
        title: field.label,
        value: value == null ? field.defaultValue == true : value == true,
        leading: leading,
        onChanged: update,
      ),
      BuiltinNodeFieldKind.choice => _buildPickerItem(
        title: field.label,
        value:
            value?.toString() ?? (field.defaultValue?.toString() ?? hintText),
        leading: leading,
        onPressed: () async {
          final picked = await _selectChoice(
            title: field.label,
            items: field.allowedValues,
            selectedOf: (state) =>
                builtinNodeValueAt(state.definition, field.path)?.toString(),
          );
          if (picked != null) update(picked);
        },
      ),
      BuiltinNodeFieldKind.list => _buildListItem(
        proxy,
        title: field.label,
        path: field.path,
        itemMaxLength: TextInputLimits.uri,
        leading: leading,
      ),
      BuiltinNodeFieldKind.map => _buildMapItem(
        proxy,
        ProxyField.headers,
        title: field.label,
        leading: leading,
      ),
    };
  }

  void _handleAddBuiltinOption(List<BuiltinNodeField> remaining) {
    final l10n = context.appLocalizations;
    Navigator.of(context).push(
      PagedSheetRoute<void>(
        builder: (_) => SelectionSheet<BuiltinNodeField>(
          title: l10n.addSettingEntry,
          sections: [SelectionSection(items: remaining)],
          labelBuilder: (field) => field.label,
          selectedOf: (_) => null,
          removeOnSelect: true,
          onSelected: (field) {
            if (!mounted) return;
            setState(() => _shownBuiltin = {..._shownBuiltin, field.key});
            final proxy = ref.read(customProxyProvider);
            final current = builtinNodeValueAt(proxy.definition, field.path);
            if (current == null) {
              final initial = switch (field.kind) {
                BuiltinNodeFieldKind.toggle => field.defaultValue ?? true,
                BuiltinNodeFieldKind.choice =>
                  field.defaultValue ?? field.allowedValues.firstOrNull,
                _ => null,
              };
              if (initial != null) {
                ref
                    .read(customProxyProvider.notifier)
                    .update((state) => state.withValueAt(field.path, initial));
              }
            }
          },
        ),
      ),
    );
  }

  void _handleRemoveBuiltinOption(BuiltinNodeField field) {
    setState(() => _shownBuiltin = {..._shownBuiltin}..remove(field.key));
    ref
        .read(customProxyProvider.notifier)
        .update((state) => state.withValueAt(field.path, null));
  }

  Widget _buildBuiltinOptions(CustomProxy proxy) {
    final l10n = context.appLocalizations;
    final options = _builtinOptionalFields(proxy.type);
    final remaining = [
      for (final field in options)
        if (!_shownBuiltin.contains(field.key)) field,
    ];
    void handleAdd() => _handleAddBuiltinOption(remaining);
    return generateAnimatedSection(
      title: l10n.options,
      items: [
        for (final field in options)
          if (_shownBuiltin.contains(field.key))
            KeyedSubtree(
              key: ValueKey('builtin.${field.key}'),
              child: _buildBuiltinField(
                proxy,
                field,
                leading: EntryButton.remove(
                  onPressed: () => _handleRemoveBuiltinOption(field),
                ),
              ),
            ),
        if (remaining.isNotEmpty)
          FormRow(
            key: const ValueKey(#addBuiltin),
            leading: EntryButton.add(onPressed: handleAdd),
            title: l10n.addSettingEntry,
            titleStyle: TextStyle(color: context.colorScheme.primary),
            onPressed: handleAdd,
          ),
      ],
    );
  }

  Widget _buildOptions(CustomProxy proxy) {
    final appLocalizations = context.appLocalizations;
    final options = proxy.options;
    final remaining = [
      for (final field in options)
        if (!_shown.contains(field)) field,
    ];
    void handleAdd() => _handleAddOption(remaining);
    return generateAnimatedSection(
      title: appLocalizations.options,
      items: [
        for (final field in options)
          if (_shown.contains(field))
            KeyedSubtree(
              key: ValueKey(field),
              child: _buildField(
                proxy,
                field,
                leading: EntryButton.remove(
                  onPressed: () => _handleRemoveOption(field),
                ),
              ),
            ),
        if (remaining.isNotEmpty)
          FormRow(
            key: const ValueKey(#add),
            leading: EntryButton.add(onPressed: handleAdd),
            title: appLocalizations.addSettingEntry,
            titleStyle: TextStyle(color: context.colorScheme.primary),
            onPressed: handleAdd,
          ),
      ],
    );
  }

  Widget _buildEasyTierSection(CustomProxy proxy) {
    final appLocalizations = context.appLocalizations;
    final definition = proxy.definition;
    return generateSection(
      title: appLocalizations.network,
      items: [
        _buildTextItem(
          title: appLocalizations.networkName,
          key: 'network-name',
          value: definition['network-name']?.toString(),
          maxLength: TextInputLimits.name,
          hintText: appLocalizations.networkName,
        ),
        _buildSecretItem(
          title: appLocalizations.networkSecret,
          key: 'network-secret',
          value: definition['network-secret']?.toString(),
        ),
        _buildListItem(
          proxy,
          title: appLocalizations.peers,
          path: const ['peers'],
          itemMaxLength: TextInputLimits.uri,
        ),
        _buildTextItem(
          title: appLocalizations.virtualIpv4,
          key: 'ipv4',
          value: definition['ipv4']?.toString(),
          maxLength: TextInputLimits.cidr,
          hintText: 'DHCP',
        ),
        _buildTextItem(
          title: appLocalizations.hostname,
          key: 'hostname',
          value: definition['hostname']?.toString(),
          maxLength: TextInputLimits.domain,
        ),
        _buildListItem(
          proxy,
          title: appLocalizations.exitNodes,
          path: const ['exit-nodes'],
          itemMaxLength: TextInputLimits.cidr,
        ),
      ],
    );
  }

  Future<void> _handleDelete() async {
    final appLocalizations = context.appLocalizations;
    final id = ref.read(customProxyProvider).id;
    final message = await _deleteMessage(ref, {
      id,
    }, appLocalizations.deleteTip(appLocalizations.proxies));
    if (!mounted) {
      return;
    }
    final res = await dialogs.showMessage(
      message: TextSpan(text: message),
      destructive: true,
      confirmText: appLocalizations.delete,
    );
    if (res == true && mounted) {
      ref.read(customProxiesProvider.notifier).delAll([id]);
      context.safeNestedPop();
    }
  }

  Future<void> _handleSave() async {
    if (_saving) return;
    _saving = true;
    ref
        .read(customProxyProvider.notifier)
        .update((state) => _withShown(state, _shown));
    try {
      String? coreError;
      final saved = await _handleSaveCustomProxy(
        context,
        ref,
        onCoreRejected: (message) => coreError = message,
      );
      if (!mounted) return;
      if (saved) {
        context.safeNestedPop();
        return;
      }
      setState(() {
        _submitted = true;
        _coreError = coreError ?? _coreError;
      });
    } finally {
      _saving = false;
    }
  }

  @override
  Widget build(BuildContext context) {
    final appLocalizations = context.appLocalizations;
    final proxy = ref.watch(customProxyProvider);
    final showIncomplete = !_isNew || _submitted;
    final issues = [
      ...customProxyIssues(
        proxy,
        proxies: ref.watch(customProxiesProvider).value ?? const [],
        groupNames: ref.watch(customGroupNamesProvider).value ?? const {},
      ),
      if (_coreError != null) CustomIssue.coreRejected(_coreError!),
    ].where((issue) => showIncomplete || !issue.isIncomplete).toList();
    final nameInvalid = issues.any(
      (issue) =>
          issue is EmptyNameIssue ||
          issue is ReservedNameIssue ||
          issue is DuplicateNameIssue,
    );
    final easyTier = proxy.type == 'easytier';
    final builtin = isBuiltinNodeType(proxy.type);
    final showServerPort =
        !easyTier && (!builtin || builtinNodeHasServerPort(proxy.type));
    final showUdp = !builtin || builtinNodeSupportsUdp(proxy.type);
    final fields = proxy.fields;
    final builtinRequired = builtin
        ? _builtinRequiredFields(proxy.type)
        : const <BuiltinNodeField>[];
    return CommonScaffold(
      iconActions: [
        if (!builtin)
          customQuickEditAction(context, onPressed: _handleQuickEdit),
      ],
      confirmationAction: customSaveAction(context, onPressed: _handleSave),
      body: CustomScrollView(
        slivers: [
          SliverCustomIssuesBanner(issues: issues),
          SliverPadding(
            padding: const EdgeInsets.symmetric(horizontal: 16)
                .copyWith(bottom: 20 + context.bottomInset),
            sliver: SliverList.list(
              children: [
                generateSection(
                  title: appLocalizations.basicInfo,
                  items: [
                    _buildTextItem(
                      title: appLocalizations.name,
                      key: 'name',
                      value: proxy.name,
                      maxLength: TextInputLimits.proxyName,
                      hintText: appLocalizations.name,
                      policyName: true,
                      invalid: nameInvalid,
                    ),
                    _buildTypeItem(proxy.type),
                    if (showServerPort) ...[
                      _buildTextItem(
                        title: appLocalizations.server,
                        key: 'server',
                        value: proxy.server,
                        maxLength: TextInputLimits.domain,
                        hintText: _requiredHint(proxy, 'server'),
                      ),
                      _buildTextItem(
                        title: appLocalizations.port,
                        key: 'port',
                        value: proxy.port?.toString(),
                        maxLength: TextInputLimits.port,
                        hintText: _requiredHint(proxy, 'port'),
                        digitsOnly: true,
                      ),
                    ],
                    if (builtin) ...[
                      for (final field in builtinRequired)
                        if (!field.isSecret) _buildBuiltinField(proxy, field),
                    ] else ...[
                      for (final field in fields)
                        if (!field.isCredential) _buildField(proxy, field),
                    ],
                    if (showUdp)
                      _buildSwitchItem(
                        title: 'UDP',
                        value: proxy.definition['udp'] == true,
                        onChanged: (value) => _update('udp', value),
                      ),
                  ],
                ),
                if (easyTier) _buildEasyTierSection(proxy),
                generateSection(
                  title: appLocalizations.authentication,
                  items: [
                    if (builtin) ...[
                      for (final field in builtinRequired)
                        if (field.isSecret) _buildBuiltinField(proxy, field),
                    ] else ...[
                      for (final field in fields)
                        if (field.isCredential) _buildField(proxy, field),
                    ],
                  ],
                ),
                if (builtin)
                  _buildBuiltinOptions(proxy)
                else
                  _buildOptions(proxy),
                generateSection(
                  title: appLocalizations.action,
                  items: [
                    if (!_isNew)
                      FormRow(
                        title: appLocalizations.delete,
                        titleStyle: TextStyle(color: context.colorScheme.error),
                        onPressed: _handleDelete,
                      ),
                  ],
                ),
              ],
            ),
          ),
        ],
      ),
      title: _isNew
          ? appLocalizations.addCustomProxy
          : appLocalizations.editProxy,
    );
  }
}

/// Writes each change straight into the form, since a sheet page's back
/// button pops it without a result.
class _ProxyValuesView extends ConsumerWidget {
  final String title;
  final List<String> path;
  final int itemMaxLength;

  const _ProxyValuesView({
    required this.title,
    required this.path,
    required this.itemMaxLength,
  });

  List<String> _valuesOf(WidgetRef ref) =>
      ref.read(customProxyProvider).stringsOf(path);

  void _save(WidgetRef ref, List<String> values) {
    ref
        .read(customProxyProvider.notifier)
        .update(
          (state) => state.withValueAt(path, values.isEmpty ? null : values),
        );
  }

  Future<void> _handleAddOrUpdate(
    BuildContext context,
    WidgetRef ref, [
    String? value,
  ]) async {
    final res = await showListEntryDialog(
      context,
      title: title,
      entries: _valuesOf(ref),
      entry: value,
      itemMaxLength: itemMaxLength,
    );
    if (res == null || res.isEmpty || !context.mounted) {
      return;
    }
    final values = _valuesOf(ref);
    _save(
      ref,
      value == null
          ? [...values, ...res]
          : [for (final item in values) item == value ? res.single : item],
    );
  }

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return ListEditorPage<String, String>(
      title: title,
      idOf: (value) => value,
      itemsOf: (ref) => ref.watch(
        customProxyProvider.select((state) => state.stringsOf(path)),
      ),
      itemBuilder:
          (
            context,
            ref,
            value,
            index,
            isEditing,
            isSelected,
            onToggleSelected,
          ) => SelectedDecorationListItem(
            title: Text(value),
            isEditing: isEditing,
            isSelected: isSelected,
            onSelected: onToggleSelected,
            onPressed: () => _handleAddOrUpdate(context, ref, value),
          ),
      onReorder: (oldIndex, newIndex) =>
          _save(ref, _valuesOf(ref).copyAndReorder(oldIndex, newIndex)),
      onAdd: () => _handleAddOrUpdate(context, ref),
      onDelete: (values) => _save(ref, [
        for (final value in _valuesOf(ref))
          if (!values.contains(value)) value,
      ]),
      emptyLabel: context.appLocalizations.nullTip(title),
    );
  }
}

/// The map counterpart of [_ProxyValuesView], writing straight into the form
/// for the same reason.
class _ProxyEntriesView extends ConsumerWidget {
  final String title;
  final ProxyField field;

  const _ProxyEntriesView({required this.title, required this.field});

  Map<String, String> _entriesOf(WidgetRef ref) =>
      ref.read(customProxyProvider).stringMapOf(field);

  void _save(
    WidgetRef ref,
    Iterable<MapEntry<String, String>> entries, {
    Map<String, String> originalKeys = const {},
  }) {
    ref
        .read(customProxyProvider.notifier)
        .update(
          (state) => state.withEntries(
            field,
            Map.fromEntries(entries),
            originalKeys: originalKeys,
          ),
        );
  }

  Future<void> _handleAddOrUpdate(
    BuildContext context,
    WidgetRef ref, [
    MapEntry<String, String>? entry,
  ]) async {
    final res = await showMapEntryForm(
      context,
      listTitle: title,
      entry: entry,
      existingKeys: {
        ..._entriesOf(ref).keys,
        ...ref.read(customProxyProvider).ownedKeysOf(field),
      },
      keyMaxLength: TextInputLimits.name,
      valueMaxLength: field.maxLength,
      ignoreKeyCase: true,
    );
    if (res == null || res.isEmpty || !context.mounted) {
      return;
    }
    final entries = _entriesOf(ref).entries;
    _save(
      ref,
      entry == null
          ? [...entries, ...res]
          : [
              for (final item in entries)
                item.key == entry.key ? res.single : item,
            ],
      originalKeys: entry == null ? const {} : {res.single.key: entry.key},
    );
  }

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return ListEditorPage<MapEntry<String, String>, String>(
      title: title,
      idOf: (entry) => entry.key,
      itemsOf: (ref) => ref
          .watch(
            customProxyProvider.select((state) => state.stringMapOf(field)),
          )
          .entries
          .toList(),
      itemBuilder:
          (
            context,
            ref,
            entry,
            index,
            isEditing,
            isSelected,
            onToggleSelected,
          ) => SelectedDecorationListItem(
            title: Text(entry.key),
            subtitle: Text(entry.value),
            isEditing: isEditing,
            isSelected: isSelected,
            onSelected: onToggleSelected,
            onPressed: () => _handleAddOrUpdate(context, ref, entry),
          ),
      onReorder: (oldIndex, newIndex) => _save(
        ref,
        _entriesOf(ref).entries.toList().copyAndReorder(oldIndex, newIndex),
      ),
      onAdd: () => _handleAddOrUpdate(context, ref),
      onDelete: (keys) => _save(ref, [
        for (final entry in _entriesOf(ref).entries)
          if (!keys.contains(entry.key)) entry,
      ]),
      emptyLabel: context.appLocalizations.nullTip(title),
    );
  }
}
