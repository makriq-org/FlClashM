import 'dart:async';

import 'package:flclashx/common/common.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/plugins/app.dart';
import 'package:flclashx/product/backend/backend.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flclashx/ui/icons/icons.dart';
import 'package:flclashx/widgets/widgets.dart';
import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:wifi_ssid/wifi_ssid.dart';

class OnDemandView extends ConsumerStatefulWidget {
  const OnDemandView({super.key, this.isAndroid});

  final bool? isAndroid;

  @override
  ConsumerState createState() => _OnDemandViewState();
}

class _OnDemandViewState extends ConsumerState<OnDemandView>
    with UniqueKeyStateMixin {
  static const _authorizeButtonPadding = 12.0;
  static const _minAuthorizeButtonWidth = 80.0;

  bool get _isAndroid => widget.isAndroid ?? system.isAndroid;

  void _handlePermanentlyDeniedLocationPermission() {
    if (_isAndroid) {
      app?.openAppSettings();
    }
  }

  Future<void> _handleRequestLocationPermission() async {
    final appLocalizations = context.appLocalizations;
    final permission = ref.read(locationPermissionsProvider);
    if (permission == WifiSsidPermission.granted) {
      return;
    }
    if (permission == WifiSsidPermission.permanentlyDenied) {
      _handlePermanentlyDeniedLocationPermission();
      return;
    }
    final WifiSsidPermission? res;
    try {
      res = await ref.read(locationPermissionsProvider.notifier).request();
    } on PlatformException catch (e) {
      commonPrint.log('requestPermission error $e', logLevel: LogLevel.warning);
      return;
    }
    if (res == null || !mounted) {
      return;
    }
    switch (res) {
      case WifiSsidPermission.granted:
        return;
      case WifiSsidPermission.permanentlyDenied:
        _handlePermanentlyDeniedLocationPermission();
        return;
      case WifiSsidPermission.denied:
        break;
    }
    final needGo = await dialogs.showMessage(
      title: appLocalizations.locationPermissionRequired,
      message: TextSpan(text: appLocalizations.locationPermissionDeniedMessage),
      confirmText: appLocalizations.go,
    );
    if (needGo != true) {
      return;
    }
    unawaited(app?.openAppSettings());
  }

  void _handleRequestIgnoreBatteryOptimization() {
    if (ref.read(batteryOptimizationIgnoredProvider).value == true) {
      return;
    }
    unawaited(ref.read(batteryOptimizationIgnoredProvider.notifier).request());
  }

  Future<void> _handleAddOrUpdate([String? ssid]) async {
    final ssids = ref.read(excludeSSIDsProvider);
    final appLocalizations = context.appLocalizations;
    final newSSID = await dialogs.showCommonDialog<String>(
      child: InputDialog(
        title: ssid == null
            ? appLocalizations.addSsid
            : appLocalizations.editSsid,
        value: ssid ?? '',
        maxLength: 32,
        validator: (value) {
          if (value == null || value.isEmpty) {
            return appLocalizations.emptyTip('SSID').trim();
          }
          if (ssids.contains(value) && ssid != value) {
            return appLocalizations.existsTip('SSID').trim();
          }
          return null;
        },
      ),
    );
    if (newSSID == null || ssid == newSSID) {
      return;
    }
    ref.read(excludeSSIDsProvider.notifier).update((state) {
      final newSSIDS = state.toSet();
      if (ssid != null) {
        newSSIDS.remove(ssid);
      }
      return [...newSSIDS, newSSID];
    });
  }

  void _handleReorder(int oldIndex, newIndex) {
    ref.read(excludeSSIDsProvider.notifier).update((value) {
      return value.copyAndReorder(oldIndex, newIndex);
    });
  }

  Widget _buildItem({
    required String ssid,
    required int index,
    required int length,
    required bool isSelected,
    required bool isEditing,
  }) {
    final position = ItemPosition.get(index, length);
    return ReorderableDelayedDragStartListener(
      key: ValueKey(ssid),
      index: index,
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 16),
        child: ItemPositionProvider(
          position: position,
          child: SelectedDecorationListItem(
            isEditing: isEditing,
            title: TooltipText(
              text: Text(ssid, maxLines: 2, overflow: TextOverflow.ellipsis),
            ),
            isSelected: isSelected,
            onSelected: () {
              ref.read(itemsProvider(key).notifier).update((state) {
                final newState = Set<String>.from(state)..addOrRemove(ssid);
                return newState;
              });
            },
            onPressed: () {
              _handleAddOrUpdate(ssid);
            },
          ),
        ),
      ),
    );
  }

  void _handleSelectAll() {
    final excludeSSIDs = ref.read(excludeSSIDsProvider).toSet();
    ref.read(itemsProvider(key).notifier).update((selected) {
      return selected.containsAll(excludeSSIDs) ? {} : excludeSSIDs;
    });
  }

  void _handleDelete() {
    final selectedItems = ref.read(itemsProvider(key));
    ref.read(excludeSSIDsProvider.notifier).update((excludeSSIDs) {
      return excludeSSIDs
          .where((item) => !selectedItems.contains(item))
          .toList();
    });
    ref.read(itemsProvider(key).notifier).value = {};
  }

  Widget _buildAuthorizeButton({
    required bool authorized,
    required VoidCallback onPressed,
  }) {
    final appLocalizations = context.appLocalizations;
    return CommonMinFilledButtonTheme(
      child: ElasticButton(
        child: FilledButton(
          style: FilledButton.styleFrom(
            backgroundColor: authorized
                ? null
                : context.colorScheme.errorContainer,
            foregroundColor: authorized
                ? null
                : context.colorScheme.onErrorContainer,
            padding: const EdgeInsets.symmetric(
              horizontal: _authorizeButtonPadding,
            ),
            minimumSize: const Size(_minAuthorizeButtonWidth, 40),
          ),
          onPressed: onPressed,
          child: Stack(
            alignment: Alignment.center,
            children: [
              ExcludeSemantics(
                child: Opacity(
                  opacity: 0,
                  child: Text(
                    authorized
                        ? appLocalizations.tapToAuthorize
                        : appLocalizations.authorized,
                  ),
                ),
              ),
              Text(
                authorized
                    ? appLocalizations.authorized
                    : appLocalizations.tapToAuthorize,
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildPrerequisiteItem({
    required String title,
    required Widget action,
  }) {
    return DecorationListItem(title: TooltipLabel(title), trailing: action);
  }

  Widget _buildBatteryOptimizationItem() {
    final appLocalizations = context.appLocalizations;
    final ignored = ref.watch(batteryOptimizationIgnoredProvider);
    final isLoading = ignored.isLoading;
    return _buildPrerequisiteItem(
      title: appLocalizations.ignoreBatteryOptimization,
      action: Stack(
        alignment: Alignment.centerRight,
        children: [
          Visibility(
            visible: !isLoading,
            maintainSize: true,
            maintainAnimation: true,
            maintainState: true,
            child: _buildAuthorizeButton(
              authorized: ignored.value ?? false,
              onPressed: _handleRequestIgnoreBatteryOptimization,
            ),
          ),
          if (isLoading) const CommonCircleLoading(size: 24),
        ],
      ),
    );
  }

  Widget _buildLocationPermissionItem() {
    final appLocalizations = context.appLocalizations;
    final granted = ref.watch(
      locationPermissionsProvider.select(
        (state) => state == WifiSsidPermission.granted,
      ),
    );
    return _buildPrerequisiteItem(
      title: appLocalizations.locationPermission,
      action: _buildAuthorizeButton(
        authorized: granted,
        onPressed: _handleRequestLocationPermission,
      ),
    );
  }

  Widget _buildPrerequisites() {
    final appLocalizations = context.appLocalizations;
    return generateSection(
      title: appLocalizations.prerequisites,
      items: [
        if (_isAndroid) _buildBatteryOptimizationItem(),
        if (_isAndroid) _buildLocationPermissionItem(),
      ],
      footer: [
        if (_isAndroid) appLocalizations.batteryOptimizationDesc,
        if (_isAndroid) appLocalizations.locationPermissionDesc,
      ].join('\n'),
    );
  }

  Future<void> _saveRules(List<NetworkScenarioRule> rules) async {
    try {
      await backendClient.patchSettings({
        'networkRules': [for (final rule in rules) rule.toJson()],
      });
    } catch (error) {
      if (mounted) {
        dialogs.showNotifier(error.toString(), level: MessageLevel.error);
      }
    }
  }

  Future<void> _handleAddScenario() async {
    final profiles = ref.read(profilesProvider);
    final groups = ref.read(groupsProvider);
    final rule = await dialogs.showCommonDialog<NetworkScenarioRule>(
      child: _AddNetworkScenarioDialog(
        profiles: [
          for (final p in profiles)
            (p.id, (p.label ?? '').isNotEmpty ? p.label! : p.id),
        ],
        groups: [
          for (final g in groups)
            (g.name, [for (final proxy in g.all) proxy.name]),
        ],
        currentProfileId: ref.read(currentProfileIdProvider) ?? '',
      ),
    );
    if (rule == null || !mounted) return;
    final current = ref.read(networkRulesProvider);
    await _saveRules([...current, rule]);
  }

  String _describeScenarioCondition(
    BuildContext context,
    NetworkScenarioRule rule,
  ) {
    final l10n = context.appLocalizations;
    if (rule.ssid.isNotEmpty) {
      return 'Wi-Fi: ${rule.ssid}';
    }
    return switch (rule.transport) {
      'cellular' => l10n.networkCellular,
      'wifi' => l10n.networkAnyWifi,
      _ => rule.transport,
    };
  }

  String _describeScenarioAction(
    BuildContext context,
    NetworkScenarioRule rule,
  ) {
    final l10n = context.appLocalizations;
    return switch (rule.action) {
      'suspend' => l10n.networkActionSuspend,
      'profile' =>
        '${l10n.networkActionSwitchProfile}: ${_profileLabel(rule.profileId)}',
      'proxy' =>
        '${l10n.networkActionSelectProxy}: ${rule.group} → ${rule.proxy} '
            '(${_profileLabel(rule.profileId)})',
      _ => rule.action,
    };
  }

  String _profileLabel(String id) {
    final label = ref
        .read(profilesProvider)
        .where((p) => p.id == id)
        .firstOrNull
        ?.label;
    return label == null || label.isEmpty ? id : label;
  }

  Widget _buildNetworkScenariosSection(List<NetworkScenarioRule> rules) {
    final l10n = context.appLocalizations;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        ListHeader(
          title: l10n.networkScenarios,
          actions: [
            IconButtonData(
              glyph: AppGlyphs.addCircle,
              tooltip: l10n.addNetworkScenario,
              onPressed: _handleAddScenario,
            ),
          ],
        ),
        const SizedBox(height: 8),
        if (rules.isEmpty)
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 16),
            child: Text(
              l10n.networkScenariosEmpty,
              style: AppTextStyle.subheadline
                  .of(context)
                  .copyWith(color: context.colorScheme.onSurfaceVariant),
            ),
          )
        else
          generateSection(
            items: [
              for (final rule in rules)
                ListItem(
                  title: Text(_describeScenarioCondition(context, rule)),
                  subtitle: Text(_describeScenarioAction(context, rule)),
                  trailing: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      CommonSwitch(
                        value: rule.enabled,
                        onChanged: (enabled) {
                          unawaited(
                            _saveRules([
                              for (final item in rules)
                                if (item.id == rule.id)
                                  item.copyWith(enabled: enabled)
                                else
                                  item,
                            ]),
                          );
                        },
                      ),
                      IconButton(
                        tooltip: l10n.delete,
                        onPressed: () {
                          unawaited(
                            _saveRules([
                              for (final item in rules)
                                if (item.id != rule.id) item,
                            ]),
                          );
                        },
                        icon: const GlyphIcon(AppGlyphs.delete, size: 18),
                      ),
                    ],
                  ),
                ),
            ],
            footer: l10n.networkScenariosDesc,
          ),
      ],
    );
  }

  Widget _buildExcludeSsidsHeader() {
    final appLocalizations = context.appLocalizations;
    final hasSelection = ref.watch(itemsProvider(key)).isNotEmpty;
    return ListHeader(
      title: appLocalizations.excludeSsids,
      actions: [
        if (hasSelection) ...[
          IconButtonData(
            glyph: AppGlyphs.delete,
            tooltip: appLocalizations.delete,
            onPressed: _handleDelete,
          ),
          IconButtonData(
            glyph: AppGlyphs.selectAll,
            tooltip: appLocalizations.selectAll,
            onPressed: _handleSelectAll,
          ),
        ] else
          IconButtonData(
            glyph: AppGlyphs.addCircle,
            tooltip: appLocalizations.add,
            onPressed: _handleAddOrUpdate,
          ),
      ],
    );
  }

  Widget _buildExcludeSsidsList(
    List<String> excludeSSIDs,
    Set<dynamic> selectedItems,
  ) {
    if (excludeSSIDs.isEmpty) {
      return SliverPadding(
        padding: const EdgeInsets.symmetric(horizontal: 16).copyWith(top: 12),
        sliver: SliverToBoxAdapter(
          child: Container(
            padding: const EdgeInsets.symmetric(horizontal: 0, vertical: 48),
            child: NullStatus(
              label: context.appLocalizations.ssidsEmpty,
              illustration: NullStatusIllustration.wifi,
            ),
          ),
        ),
      );
    }
    Widget itemAt(int index) => _buildItem(
      isEditing: selectedItems.isNotEmpty,
      ssid: excludeSSIDs[index],
      index: index,
      isSelected: selectedItems.contains(excludeSSIDs[index]),
      length: excludeSSIDs.length,
    );
    return SliverPadding(
      padding: const EdgeInsets.only(top: 12),
      sliver: SliverReorderableList(
        itemBuilder: (_, index) => itemAt(index),
        proxyDecorator: (child, index, animation) =>
            commonProxyDecorator(itemAt(index), index, animation),
        itemCount: excludeSSIDs.length,
        onReorderItem: _handleReorder,
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final excludeSSIDs = ref.watch(excludeSSIDsProvider);
    final selectedItems = ref.watch(itemsProvider(key));
    final networkRules = ref.watch(networkRulesProvider);
    return CommonScaffold(
      body: CustomScrollView(
        slivers: [
          SliverPadding(
            padding: const EdgeInsets.symmetric(
              horizontal: 16,
            ).copyWith(top: context.appBarInset),
            sliver: SliverToBoxAdapter(child: _buildPrerequisites()),
          ),
          SliverPadding(
            padding: const EdgeInsets.symmetric(horizontal: 16),
            sliver: SliverToBoxAdapter(
              child: _buildNetworkScenariosSection(networkRules),
            ),
          ),
          SliverPadding(
            padding: const EdgeInsets.symmetric(horizontal: 16),
            sliver: SliverToBoxAdapter(child: _buildExcludeSsidsHeader()),
          ),
          _buildExcludeSsidsList(excludeSSIDs, selectedItems),
          SliverPadding(
            padding: const EdgeInsets.symmetric(
              horizontal: 16,
            ).copyWith(bottom: 16),
            sliver: SliverToBoxAdapter(
              child: ListFooter(
                text: context.appLocalizations.excludeSsidsDesc,
              ),
            ),
          ),
        ],
      ),
      title: context.appLocalizations.onDemand,
    );
  }
}

class _AddNetworkScenarioDialog extends StatefulWidget {
  const _AddNetworkScenarioDialog({
    required this.profiles,
    required this.groups,
    required this.currentProfileId,
  });

  final List<(String id, String label)> profiles;
  final List<(String name, List<String> proxies)> groups;

  /// Profile of [groups]: a proxy rule applies only while it is current.
  final String currentProfileId;

  @override
  State<_AddNetworkScenarioDialog> createState() =>
      _AddNetworkScenarioDialogState();
}

class _AddNetworkScenarioDialogState extends State<_AddNetworkScenarioDialog> {
  String _condition = 'cellular';
  String _action = 'suspend';
  final _ssidController = TextEditingController();
  String? _profileId;
  String? _group;
  String? _proxy;

  @override
  void initState() {
    super.initState();
    _profileId = widget.profiles.firstOrNull?.$1;
    final firstGroup = widget.groups.firstOrNull;
    _group = firstGroup?.$1;
    _proxy = firstGroup?.$2.firstOrNull;
  }

  @override
  void dispose() {
    _ssidController.dispose();
    super.dispose();
  }

  bool get _canSubmit {
    if (_condition == 'ssid' && _ssidController.text.trim().isEmpty) {
      return false;
    }
    if (_action == 'profile' && (_profileId == null || _profileId!.isEmpty)) {
      return false;
    }
    if (_action == 'proxy' &&
        (_group == null ||
            _group!.isEmpty ||
            _proxy == null ||
            _proxy!.isEmpty)) {
      return false;
    }
    return true;
  }

  void _submit() {
    if (!_canSubmit) return;
    final transport = _condition == 'cellular' ? 'cellular' : 'wifi';
    final ssid = _condition == 'ssid' ? _ssidController.text.trim() : '';
    Navigator.of(context).pop(
      NetworkScenarioRule(
        id: 'rule-${DateTime.now().microsecondsSinceEpoch}',
        enabled: true,
        transport: transport,
        ssid: ssid,
        action: _action,
        profileId: switch (_action) {
          'profile' => _profileId ?? '',
          'proxy' => widget.currentProfileId,
          _ => '',
        },
        group: _action == 'proxy' ? (_group ?? '') : '',
        proxy: _action == 'proxy' ? (_proxy ?? '') : '',
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.appLocalizations;
    final selectedGroup = widget.groups
        .where((g) => g.$1 == _group)
        .firstOrNull;
    final groupProxies = selectedGroup?.$2 ?? const <String>[];
    return CommonDialog(
      title: l10n.addNetworkScenario,
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: Text(l10n.cancel),
        ),
        TextButton(
          onPressed: _canSubmit ? _submit : null,
          child: Text(l10n.confirm),
        ),
      ],
      child: SingleChildScrollView(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.stretch,
          spacing: 12,
          children: [
            DropdownButtonFormField<String>(
              initialValue: _condition,
              decoration: InputDecoration(labelText: l10n.networkCondition),
              items: [
                DropdownMenuItem(
                  value: 'cellular',
                  child: Text(l10n.networkCellular),
                ),
                DropdownMenuItem(
                  value: 'wifi',
                  child: Text(l10n.networkAnyWifi),
                ),
                DropdownMenuItem(
                  value: 'ssid',
                  child: Text(l10n.networkSpecificWifi),
                ),
              ],
              onChanged: (value) {
                if (value != null) setState(() => _condition = value);
              },
            ),
            if (_condition == 'ssid')
              TextField(
                controller: _ssidController,
                decoration: const InputDecoration(labelText: 'SSID'),
                onChanged: (_) => setState(() {}),
              ),
            DropdownButtonFormField<String>(
              initialValue: _action,
              decoration: InputDecoration(labelText: l10n.networkAction),
              items: [
                DropdownMenuItem(
                  value: 'suspend',
                  child: Text(l10n.networkActionSuspend),
                ),
                if (widget.profiles.isNotEmpty)
                  DropdownMenuItem(
                    value: 'profile',
                    child: Text(l10n.networkActionSwitchProfile),
                  ),
                if (widget.groups.isNotEmpty)
                  DropdownMenuItem(
                    value: 'proxy',
                    child: Text(l10n.networkActionSelectProxy),
                  ),
              ],
              onChanged: (value) {
                if (value != null) setState(() => _action = value);
              },
            ),
            if (_action == 'profile' && widget.profiles.isNotEmpty)
              DropdownButtonFormField<String>(
                initialValue: _profileId,
                decoration: InputDecoration(labelText: l10n.profile),
                items: [
                  for (final (id, label) in widget.profiles)
                    DropdownMenuItem(value: id, child: Text(label)),
                ],
                onChanged: (value) => setState(() => _profileId = value),
              ),
            if (_action == 'proxy' && widget.groups.isNotEmpty) ...[
              DropdownButtonFormField<String>(
                initialValue: _group,
                decoration: InputDecoration(labelText: l10n.proxyGroup),
                items: [
                  for (final (name, _) in widget.groups)
                    DropdownMenuItem(value: name, child: Text(name)),
                ],
                onChanged: (value) {
                  setState(() {
                    _group = value;
                    final next = widget.groups
                        .where((g) => g.$1 == value)
                        .firstOrNull;
                    _proxy = next?.$2.firstOrNull;
                  });
                },
              ),
              if (groupProxies.isNotEmpty)
                DropdownButtonFormField<String>(
                  initialValue: groupProxies.contains(_proxy)
                      ? _proxy
                      : groupProxies.first,
                  decoration: InputDecoration(labelText: l10n.proxies),
                  items: [
                    for (final name in groupProxies)
                      DropdownMenuItem(value: name, child: Text(name)),
                  ],
                  onChanged: (value) => setState(() => _proxy = value),
                ),
            ],
          ],
        ),
      ),
    );
  }
}
