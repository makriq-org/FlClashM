import 'dart:async';

import 'package:flclashx/common/common.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/product/backend/backend.dart';
import 'package:flclashx/product/backend/external_nodes.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flclashx/ui/icons/icons.dart';
import 'package:flclashx/widgets/widgets.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:material_ui/material_ui.dart';

const _statSpacing = 8.0;

void showNodeDetailSheet(
  BuildContext context, {
  required Proxy proxy,
  String? testUrl,
}) {
  unawaited(
    showSheet<void>(
      context: context,
      builder: (_) => NodeDetailSheet(proxy: proxy, testUrl: testUrl),
    ),
  );
}

class NodeDetailSheet extends ConsumerStatefulWidget {
  const NodeDetailSheet({super.key, required this.proxy, this.testUrl});

  final Proxy proxy;
  final String? testUrl;

  @override
  ConsumerState<NodeDetailSheet> createState() => _NodeDetailSheetState();
}

class _NodeDetailSheetState extends ConsumerState<NodeDetailSheet> {
  Map<String, dynamic>? _inspected;
  bool _loading = true;
  bool _busyAction = false;
  String? _error;

  @override
  void initState() {
    super.initState();
    unawaited(_load());
  }

  Future<void> _load() async {
    setState(() {
      _loading = true;
      _error = null;
    });
    try {
      final result = await backendClient.inspectProxy(widget.proxy.name);
      if (!mounted) return;
      setState(() {
        _inspected = result;
        _loading = false;
      });
    } catch (error) {
      if (!mounted) return;
      setState(() {
        _error = error.toString();
        _loading = false;
      });
    }
  }

  Future<void> _handlePing() async {
    await ref
        .read(proxiesActionProvider.notifier)
        .proxyDelayTest(widget.proxy, widget.testUrl);
    if (mounted) {
      unawaited(_load());
    }
  }

  Future<void> _runNodeCommand(Future<BackendReceipt> Function() action) async {
    if (_busyAction) return;
    setState(() => _busyAction = true);
    try {
      await action();
      if (mounted) {
        await _load();
      }
    } catch (error) {
      if (mounted) {
        dialogs.showNotifier(error.toString(), level: MessageLevel.error);
      }
    } finally {
      if (mounted) {
        setState(() => _busyAction = false);
      }
    }
  }

  Future<void> _copyText(String text) async {
    await Clipboard.setData(ClipboardData(text: text));
    if (!mounted) return;
    dialogs.showNotifier(context.appLocalizations.copySuccess);
  }

  String _formatNodeState(BuildContext context, String state) {
    final l10n = context.appLocalizations;
    return switch (state) {
      'running' => l10n.externalNodeRunning,
      'sleeping' => l10n.externalNodeSleeping,
      'starting' => l10n.externalNodeStarting,
      'degraded' => l10n.externalNodeDegraded,
      'stopped' => l10n.externalNodeStopped,
      _ => state.isEmpty ? '-' : state,
    };
  }

  List<String> _capabilitiesOf(Map<String, dynamic> data) {
    const flags = [
      ('udp', 'UDP'),
      ('uot', 'UoT'),
      ('xudp', 'XUDP'),
      ('tfo', 'TFO'),
      ('mptcp', 'MPTCP'),
      ('smux', 'SMUX'),
    ];
    return [
      for (final (key, label) in flags)
        if (data[key] == true) label,
    ];
  }

  String _historySummary(Map<String, dynamic> data) {
    final raw = data['history'];
    if (raw is! List || raw.isEmpty) return '';
    final values = <String>[];
    for (final entry in raw.reversed.take(5)) {
      if (entry is Map) {
        final d = (entry['delay'] as num?)?.toInt();
        if (d != null && d > 0) {
          values.add('${d}ms');
        }
      }
    }
    return values.join(' · ');
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.appLocalizations;
    final profileId = ref.watch(currentProfileIdProvider);
    final nodeStatus = ref.watch(
      externalNodesProvider.select(
        (nodes) => nodes.scope?.profile == profileId
            ? nodes.status(widget.proxy.name)
            : null,
      ),
    );
    // Node commands require a running VPN.
    final vpnRunning = ref.watch(
      externalNodesProvider.select(
        (nodes) =>
            nodes.scope?.profile == profileId && nodes.scope?.running == true,
      ),
    );
    final delay = ref.watch(
      delayProvider(proxyName: widget.proxy.name, testUrl: widget.testUrl),
    );
    final phase = ref.watch(
      delayTestPhaseProvider(
        proxyName: widget.proxy.name,
        testUrl: widget.testUrl,
      ),
    );
    final data = _inspected ?? const <String, dynamic>{};
    final rawNode = data['node'];
    final node = rawNode is Map ? Map<String, dynamic>.from(rawNode) : null;
    final isBuiltin = node != null || nodeStatus != null;
    final protocol =
        (data['displayType'] as String?) ??
        (nodeStatus != null && nodeStatus.type.isNotEmpty
            ? nodeStatus.displayType
            : widget.proxy.type);
    final rawType = data['type'] as String? ?? widget.proxy.type;
    final activeConnections = (data['activeConnections'] as num?)?.toInt();
    final membersCount = (data['membersCount'] as num?)?.toInt();
    final dialerProxy = data['dialer-proxy'] as String? ?? '';
    final providerName =
        data['provider-name'] as String? ?? widget.proxy.providerName ?? '';
    final resolvedNow = data['now'] as String? ?? widget.proxy.now ?? '';
    final capabilities = _capabilitiesOf(data);
    final historyText = _historySummary(data);
    final serverDescription =
        data['serverDescription'] as String? ?? widget.proxy.serverDescription;
    // Prefer live externalNodesProvider state over the one-shot _inspected
    // snapshot so state/selection transitions update while the sheet is open.
    final nodeState = nodeStatus != null && nodeStatus.state.isNotEmpty
        ? nodeStatus.state
        : node?['state'] as String? ?? '';
    final selectionPending = nodeStatus != null
        ? nodeStatus.selectionPending
        : node?['selectionPending'] == true;
    final strategy = node?['strategy'] as String? ?? '';
    final strategyVerified = nodeStatus != null
        ? nodeStatus.strategyVerified
        : node?['strategyVerified'] == true;
    final strategyPartial = node?['strategyPartial'] == true;
    final networkScope = node?['networkScope'] as String? ?? '';
    // A one-shot inspection can predate a strategy change or its completion.
    final canReselect = nodeStatus?.canReselect == true;
    final alwaysOn = node?['alwaysOn'] == true;
    final metadata = node?['metadata'] is Map
        ? Map<String, dynamic>.from(node!['metadata'] as Map)
        : const <String, dynamic>{};

    final statusSummary = selectionPending
        ? l10n.externalNodeSelecting
        : isBuiltin && nodeState.isNotEmpty && nodeState != 'running'
        ? _formatNodeState(context, nodeState)
        : delay != null
        ? (delay > 0 ? '$delay ms' : delayFailureText(delay, l10n))
        : isBuiltin && nodeState == 'running'
        ? l10n.externalNodeRunning
        : '-';

    final fourthTile = isBuiltin
        ? (l10n.nodeLifecycle, alwaysOn ? l10n.nodeAlwaysOn : l10n.nodeOnDemand)
        : membersCount != null
        ? (l10n.proxies, membersCount.toString())
        : (
            l10n.nodeCapabilities,
            capabilities.isEmpty ? '-' : capabilities.take(2).join(' · '),
          );

    return CommonScaffold(
      title: widget.proxy.name,
      iconActions: [
        IconButtonData(
          glyph: AppGlyphs.bolt,
          tooltip: l10n.delayTest,
          isLoading: phase == DelayTestPhase.running,
          onPressed: _handlePing,
        ),
        if (isBuiltin && vpnRunning)
          IconButtonData(
            glyph: AppGlyphs.sync,
            tooltip: l10n.nodeRestartAction,
            isLoading: _busyAction,
            onPressed: () => _runNodeCommand(
              () => backendClient.restartNode(widget.proxy.name),
            ),
          ),
        if (canReselect && vpnRunning)
          IconButtonData(
            glyph: AppGlyphs.refresh,
            tooltip: l10n.nodeReselectAction,
            isLoading: _busyAction,
            onPressed: () => _runNodeCommand(
              () => backendClient.reselectNode(widget.proxy.name),
            ),
          ),
      ],
      body: CustomScrollView(
        slivers: [
          SliverPadding(
            padding: const EdgeInsets.symmetric(horizontal: 16)
                .copyWith(top: context.contentTopPadding, bottom: 20),
            sliver: SliverList.list(
              children: [
                _NodeStatsGrid(
                  tiles: [
                    (l10n.protocol, protocol),
                    (l10n.status, statusSummary),
                    (
                      l10n.nodeActiveConnections,
                      activeConnections?.toString() ?? (_loading ? '…' : '-'),
                    ),
                    fourthTile,
                  ],
                ),
                if (_error != null)
                  Padding(
                    padding: const EdgeInsets.only(top: 12),
                    child: Text(
                      _error!,
                      style: AppTextStyle.footnote
                          .of(context)
                          .copyWith(color: context.colorScheme.error),
                    ),
                  ),
                generateSection(
                  title: l10n.nodeNetworkAndRoute,
                  items: [
                    _NodeInfoRow(
                      label: l10n.protocol,
                      value: Text(
                        isBuiltin && rawType != protocol
                            ? '$protocol ($rawType)'
                            : protocol,
                      ),
                    ),
                    if (resolvedNow.isNotEmpty)
                      _NodeInfoRow(
                        label: l10n.nodeResolvedTarget,
                        value: Text(resolvedNow),
                      ),
                    if (dialerProxy.isNotEmpty)
                      _NodeInfoRow(
                        label: l10n.nodeDialerProxy,
                        value: Text(dialerProxy),
                      ),
                    if (historyText.isNotEmpty)
                      _NodeInfoRow(
                        label: l10n.nodeDelayHistory,
                        value: Text(historyText),
                      ),
                    if (providerName.isNotEmpty)
                      _NodeInfoRow(
                        label: l10n.providers,
                        value: Text(providerName),
                      ),
                    if (capabilities.isNotEmpty)
                      _NodeInfoRow(
                        label: l10n.nodeCapabilities,
                        value: Text(capabilities.join(', ')),
                      ),
                    if (serverDescription != null &&
                        serverDescription.isNotEmpty)
                      _NodeInfoRow(
                        label: l10n.desc,
                        value: Text(serverDescription),
                      ),
                  ],
                ),
                if (isBuiltin)
                  generateSection(
                    title: l10n.nodeBuiltinSection,
                    items: [
                      _NodeInfoRow(
                        label: l10n.nodeProcessState,
                        value: Text(_formatNodeState(context, nodeState)),
                      ),
                      _NodeInfoRow(
                        label: l10n.nodeLifecycle,
                        value: Text(
                          alwaysOn ? l10n.nodeAlwaysOn : l10n.nodeOnDemand,
                        ),
                      ),
                      if (metadata['display-provider'] is String)
                        _NodeInfoRow(
                          label: l10n.providers,
                          value: Text(metadata['display-provider'] as String),
                        ),
                      if (metadata['display-transport'] is String)
                        _NodeInfoRow(
                          label: l10n.transport,
                          value: Text(metadata['display-transport'] as String),
                        ),
                      if (metadata['display-mode'] is String)
                        _NodeInfoRow(
                          label: l10n.mode,
                          value: Text(metadata['display-mode'] as String),
                        ),
                      if (metadata['display-tcp'] is String)
                        _NodeInfoRow(
                          label: 'TCP',
                          value: Text(metadata['display-tcp'] as String),
                        ),
                      if (metadata['depends-on-system-dns'] == 'true')
                        _NodeInfoRow(
                          label: l10n.nodeSystemDns,
                          value: Text(l10n.enabled),
                        ),
                      if (strategy.isNotEmpty)
                        ListItem(
                          title: Text(l10n.nodeStrategy),
                          subtitle: Text(
                            strategy,
                            maxLines: 3,
                            overflow: TextOverflow.ellipsis,
                            style: AppTextStyle.footnote
                                .of(context)
                                .copyWith(fontFamily: 'monospace'),
                          ),
                          trailing: IconButton(
                            tooltip: l10n.nodeCopyStrategy,
                            onPressed: () => _copyText(strategy),
                            icon: const GlyphIcon(AppGlyphs.export, size: 18),
                          ),
                        ),
                      if (strategy.isNotEmpty || selectionPending)
                        _NodeInfoRow(
                          label: l10n.nodeStrategyStatus,
                          value: Text(
                            selectionPending
                                ? l10n.externalNodeSelecting
                                : strategyVerified
                                ? l10n.nodeStrategyVerified
                                : strategyPartial
                                ? l10n.nodeStrategyPartial
                                : '-',
                          ),
                        ),
                      if (networkScope.isNotEmpty)
                        _NodeInfoRow(
                          label: l10n.nodeNetworkScope,
                          value: Text(networkScope),
                        ),
                    ],
                  ),
              ],
            ),
          ),
        ],
      ),
    );
  }
}

class _NodeStatsGrid extends StatelessWidget {
  const _NodeStatsGrid({required this.tiles});

  final List<(String, String)> tiles;

  @override
  Widget build(BuildContext context) {
    Widget rowOf(Iterable<(String, String)> pair) => Row(
      spacing: _statSpacing,
      children: [
        for (final (label, value) in pair)
          Expanded(
            child: _NodeStatTile(label: label, value: value),
          ),
      ],
    );

    return Padding(
      padding: const EdgeInsets.only(top: 8),
      child: Column(
        spacing: _statSpacing,
        children: [rowOf(tiles.take(2)), rowOf(tiles.skip(2))],
      ),
    );
  }
}

class _NodeStatTile extends StatelessWidget {
  const _NodeStatTile({required this.label, required this.value});

  final String label;
  final String value;

  @override
  Widget build(BuildContext context) {
    final colorScheme = context.colorScheme;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 14),
      decoration: ShapeDecoration(
        color: context.raisedSurfaceLevel.colorOf(colorScheme),
        shape: AppShape.all(AppCorner.lg),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        spacing: 2,
        children: [
          Text(
            value,
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: AppTextStyle.title2
                .of(context, emphasized: true)
                .copyWith(color: colorScheme.onSurface),
          ),
          Text(
            label,
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: AppTextStyle.footnote
                .of(context)
                .copyWith(color: colorScheme.onSurfaceVariant),
          ),
        ],
      ),
    );
  }
}

class _NodeInfoRow extends StatelessWidget {
  const _NodeInfoRow({required this.label, required this.value});

  final String label;
  final Widget value;

  @override
  Widget build(BuildContext context) => ListItem(
    title: Text(label),
    trailing: ConstrainedBox(
      constraints: BoxConstraints(
        maxWidth: MediaQuery.sizeOf(context).width * 0.5,
      ),
      child: DefaultTextStyle.merge(
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
        textAlign: TextAlign.end,
        style: AppTextStyle.subheadline
            .of(context)
            .copyWith(color: context.colorScheme.onSurfaceVariant),
        child: value,
      ),
    ),
  );
}
