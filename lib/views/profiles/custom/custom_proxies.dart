import 'dart:async';

import 'package:flclashx/common/common.dart';
import 'package:flclashx/core/controller.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/features/form/form.dart';
import 'package:flclashx/l10n/l10n.dart';
import 'package:flclashx/models/models.dart' hide FileInfo;
import 'package:flclashx/pages/editor.dart';
import 'package:flclashx/product/backend/builtin_node_schema.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flclashx/ui/icons/icons.dart';
import 'package:flclashx/widgets/widgets.dart';
import 'package:material_ui/material_ui.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import 'quick_edit.dart';

part 'custom_proxy_editor.dart';

extension on ProxyField {
  String label(AppLocalizations l) => switch (this) {
    ProxyField.username => l.username,
    ProxyField.password => l.password,
    ProxyField.uuid => 'UUID',
    ProxyField.psk || ProxyField.preSharedKey => l.preSharedKey,
    ProxyField.authStr => l.password,
    ProxyField.key => l.secretKey,
    ProxyField.privateKey => l.privateKey,
    ProxyField.publicKey => l.publicKey,
    ProxyField.privateKeyPassphrase => l.privateKeyPassphrase,
    ProxyField.cipher => l.cipher,
    ProxyField.alterId => 'Alter ID',
    ProxyField.protocol => l.protocol,
    ProxyField.obfs => l.obfs,
    ProxyField.transport => l.transport,
    ProxyField.network => l.network,
    ProxyField.up => l.uploadBandwidth,
    ProxyField.down => l.downloadBandwidth,
    ProxyField.flow => 'Flow',
    ProxyField.wsPath => 'WebSocket Path',
    ProxyField.wsHost => 'WebSocket Host',
    ProxyField.wsHeaders => l.transportHeaders('WebSocket'),
    ProxyField.wsMaxEarlyData => 'Max Early Data',
    ProxyField.wsEarlyDataHeaderName => 'Early Data Header',
    ProxyField.wsHttpUpgrade => 'HTTPUpgrade',
    ProxyField.wsHttpUpgradeFastOpen => 'HTTPUpgrade Fast Open',
    ProxyField.httpMethod => 'HTTP Method',
    ProxyField.httpPath => 'HTTP Path',
    ProxyField.httpHost => 'HTTP Host',
    ProxyField.httpHeaders => l.transportHeaders('HTTP'),
    ProxyField.h2Host => 'HTTP/2 Host',
    ProxyField.h2Path => 'HTTP/2 Path',
    ProxyField.grpcServiceName => 'gRPC Service Name',
    ProxyField.xhttpPath => 'XHTTP Path',
    ProxyField.xhttpHost => 'XHTTP Host',
    ProxyField.mkcpSeed => 'mKCP Seed',
    ProxyField.mkcpHeader => 'mKCP Header',
    ProxyField.mekyaUrl => 'Mekya URL',
    ProxyField.headers => l.requestHeaders,
    ProxyField.tls => 'TLS',
    ProxyField.sni || ProxyField.servername => 'SNI',
    ProxyField.alpn => 'ALPN',
    ProxyField.skipCertVerify => l.skipCertVerify,
    ProxyField.clientFingerprint => l.clientFingerprint,
    ProxyField.realityPublicKey => 'Reality Public Key',
    ProxyField.realityShortId => 'Reality Short ID',
    ProxyField.plugin => l.plugin,
    ProxyField.pluginMode => l.pluginMode,
    ProxyField.pluginHost => l.pluginHost,
    ProxyField.pluginPath => l.pluginPath,
    ProxyField.pluginUsername => l.pluginUsername,
    ProxyField.pluginPassword => l.pluginPassword,
    ProxyField.pluginVersion => l.protocolVersion,
    ProxyField.pluginVersionHint => 'TLS Version',
    ProxyField.pluginRestlsScript => 'Restls Script',
    ProxyField.pluginKey => l.secretKey,
    ProxyField.pluginCrypt => l.pluginCipher,
    ProxyField.pluginTls => 'TLS',
    ProxyField.pluginMux => 'Mux',
    ProxyField.pluginSkipCertVerify => l.skipCertVerify,
    ProxyField.udpOverTcp => 'UDP over TCP',
    ProxyField.protocolParam => l.protocolParam,
    ProxyField.obfsParam => l.obfsParam,
    ProxyField.obfsPassword || ProxyField.obfsSecret => l.obfsPassword,
    ProxyField.obfsMode => l.obfsMode,
    ProxyField.obfsHost => l.obfsHost,
    ProxyField.version => l.protocolVersion,
    ProxyField.ports => l.portHopping,
    ProxyField.hopInterval => l.hopInterval,
    ProxyField.congestionController => l.congestionControl,
    ProxyField.udpRelayMode => l.udpRelayMode,
    ProxyField.reduceRtt => '0-RTT',
    ProxyField.ip => 'IPv4',
    ProxyField.ipv6 => 'IPv6',
    ProxyField.allowedIps => l.allowedIps,
    ProxyField.dns => 'DNS',
    ProxyField.remoteDnsResolve => l.remoteDnsResolve,
    ProxyField.mtu => 'MTU',
    ProxyField.tfo => 'TCP Fast Open',
    ProxyField.mptcp => 'MPTCP',
    ProxyField.interfaceName => l.interfaceName,
    ProxyField.routingMark => l.routingMark,
    ProxyField.ipVersion => l.ipVersion,
  };

  bool get isCredential => switch (this) {
    ProxyField.username ||
    ProxyField.password ||
    ProxyField.uuid ||
    ProxyField.psk ||
    ProxyField.key ||
    ProxyField.privateKey ||
    ProxyField.publicKey ||
    ProxyField.privateKeyPassphrase ||
    ProxyField.preSharedKey ||
    ProxyField.authStr => true,
    _ => false,
  };

  _OptionSection get section => switch (this) {
    _ when isCredential => _OptionSection.authentication,
    ProxyField.network ||
    ProxyField.flow ||
    ProxyField.wsPath ||
    ProxyField.wsHost ||
    ProxyField.wsHeaders ||
    ProxyField.wsMaxEarlyData ||
    ProxyField.wsEarlyDataHeaderName ||
    ProxyField.wsHttpUpgrade ||
    ProxyField.wsHttpUpgradeFastOpen ||
    ProxyField.httpMethod ||
    ProxyField.httpPath ||
    ProxyField.httpHost ||
    ProxyField.httpHeaders ||
    ProxyField.h2Host ||
    ProxyField.h2Path ||
    ProxyField.grpcServiceName ||
    ProxyField.xhttpPath ||
    ProxyField.xhttpHost ||
    ProxyField.mkcpSeed ||
    ProxyField.mkcpHeader ||
    ProxyField.mekyaUrl => _OptionSection.transport,
    ProxyField.tls ||
    ProxyField.sni ||
    ProxyField.servername ||
    ProxyField.alpn ||
    ProxyField.skipCertVerify ||
    ProxyField.clientFingerprint ||
    ProxyField.realityPublicKey ||
    ProxyField.realityShortId => _OptionSection.tls,
    ProxyField.tfo ||
    ProxyField.mptcp ||
    ProxyField.interfaceName ||
    ProxyField.routingMark ||
    ProxyField.ipVersion => _OptionSection.connection,
    _ => _OptionSection.other,
  };

  int get maxLength => switch (this) {
    ProxyField.username => TextInputLimits.userName,
    ProxyField.interfaceName || ProxyField.alpn => TextInputLimits.name,
    ProxyField.ip ||
    ProxyField.ipv6 ||
    ProxyField.allowedIps => TextInputLimits.cidr,
    ProxyField.dns => TextInputLimits.dnsServer,
    ProxyField.wsPath ||
    ProxyField.httpPath ||
    ProxyField.h2Path ||
    ProxyField.xhttpPath ||
    ProxyField.mekyaUrl ||
    ProxyField.pluginPath => TextInputLimits.url,
    _ when kind == ProxyFieldKind.number => TextInputLimits.number,
    _ => TextInputLimits.domain,
  };

  String? get hintText => switch (this) {
    ProxyField.up || ProxyField.down => '100 Mbps',
    ProxyField.ports => '443,8000-9000',
    ProxyField.httpMethod => 'GET',
    _ => null,
  };
}

enum _OptionSection {
  authentication,
  transport,
  tls,
  other,
  connection;

  String label(AppLocalizations l) => switch (this) {
    authentication => l.authentication,
    transport => l.transport,
    tls => 'TLS',
    other => l.other,
    connection => l.connection,
  };
}

class CustomProxiesView extends ConsumerStatefulWidget {
  const CustomProxiesView({super.key});

  @override
  ConsumerState createState() => _CustomProxiesViewState();
}

class _CustomProxiesViewState extends ConsumerState<CustomProxiesView> {
  late final ClashProvidersAction _providersAction;
  final _seenNames = <String>{};
  List<CustomProxy>? _opened;
  List<CustomProxy>? _latest;
  final _searchTexts = Expando<String>();
  var _query = SearchQuery('');
  var _selected = <int>{};

  @override
  void initState() {
    super.initState();
    _providersAction = ref.read(clashProvidersActionProvider.notifier);
    ref.listenManual(customProxiesProvider, (_, next) {
      final proxies = next.value;
      if (proxies == null) {
        return;
      }
      _seenNames.addAll([for (final proxy in proxies) proxy.name]);
      _opened ??= proxies;
      _latest = proxies;
    }, fireImmediately: true);
  }

  @override
  void dispose() {
    if (!customProxiesEquality.equals(_applied(_opened), _applied(_latest))) {
      unawaited(_providersAction.applyIfProxiesNamed(_seenNames));
    }
    super.dispose();
  }

  static List<CustomProxy> _applied(List<CustomProxy>? proxies) => [
    for (final proxy in proxies ?? const <CustomProxy>[])
      proxy.copyWith(emptyOptions: const {}),
  ];

  void _handleReorder(int oldIndex, int newIndex) {
    ref.read(customProxiesProvider.notifier).order(oldIndex, newIndex);
  }

  void _handleSearch(String query) {
    setState(() {
      _query = SearchQuery(query);
    });
  }

  void _handleToggleSelected(int id) {
    setState(() {
      _selected = {..._selected}..addOrRemove(id);
    });
  }

  void _handleSelectAll(Set<int> ids) {
    setState(() {
      _selected = _selected.containsAll(ids) ? {} : ids;
    });
  }

  Future<void> _handleDelete(Set<int> ids, {required Set<int> kept}) async {
    final appLocalizations = context.appLocalizations;
    final message = await _deleteMessage(
      ref,
      ids,
      appLocalizations.deleteMultipTip(appLocalizations.proxies),
    );
    if (!mounted) {
      return;
    }
    final res = await dialogs.showMessage(
      message: TextSpan(text: message),
      destructive: true,
      confirmText: appLocalizations.delete,
    );
    if (res != true || !mounted) {
      return;
    }
    ref.read(customProxiesProvider.notifier).delAll(ids);
    setState(() {
      _selected = kept;
    });
  }

  Future<void> _handleQuickEdit() async {
    final previous = ref.read(customProxiesProvider).value;
    if (previous == null) {
      return;
    }
    final appLocalizations = context.appLocalizations;
    final core = ref.read(coreHandlerProvider);
    final List<String> links;
    try {
      links = await core.encodeShareLinks([
        for (final proxy in previous) proxy.definition,
      ]);
    } catch (error) {
      await dialogs.showAlert(message: TextSpan(text: compactError(error)));
      return;
    }
    if (!mounted) {
      return;
    }
    final notifier = ref.read(customProxiesProvider.notifier);
    return showCustomQuickEdit(
      context,
      title: appLocalizations.proxies,
      content: ShareLinkEdit.textOf(links),
      schema: EditorSchema.shareLinks,
      invalidMessage: appLocalizations.shareLinksInvalid,
      apply: (content) async {
        final edit = ShareLinkEdit.read(
          content,
          previous: previous,
          links: links,
        );
        final decoded = await _decodeShareLinks(core, edit.pending);
        final dropped = edit.droppedLinks;
        final linked = dropped.isEmpty
            ? const <List<Map<String, dynamic>>>[]
            : await core.decodeShareLinks(dropped.values.toList());
        final proxies = edit.apply(
          decoded,
          groupNames: await ref.read(customGroupNamesProvider.future),
          linked: {
            for (final (index, id) in dropped.keys.indexed)
              if (linked[index] case [final definition]) id: definition,
          },
        );
        if (!await _confirmReplaced(previous, proxies)) {
          throw const QuickEditCancelled();
        }
        notifier.setAll(proxies);
      },
    );
  }

  /// A line whose name changed is a new proxy: what custom profiles name the
  /// old one by is left missing, so the edit says which go and which come.
  Future<bool> _confirmReplaced(
    List<CustomProxy> previous,
    List<CustomProxy> next,
  ) async {
    final kept = {for (final proxy in next) proxy.id};
    final removed = [
      for (final proxy in previous)
        if (!kept.contains(proxy.id)) proxy.name,
    ];
    if (removed.isEmpty) {
      return true;
    }
    final existed = {for (final proxy in previous) proxy.id};
    final added = [
      for (final proxy in next)
        if (!existed.contains(proxy.id)) proxy.name,
    ];
    final appLocalizations = currentAppLocalizations;
    final res = await dialogs.showMessage(
      title: appLocalizations.tip,
      message: TextSpan(
        text: added.isEmpty
            ? appLocalizations.proxiesRemovedTip(removed.join(', '))
            : appLocalizations.proxiesReplacedTip(
                removed.join(', '),
                added.join(', '),
              ),
      ),
      destructive: true,
    );
    return res == true;
  }

  void _handleAddOrUpdate({CustomProxy? proxy}) {
    showNestedFormSheet<CustomProxy>(
      context: context,
      profileId: null,
      overrides: [
        customProxyProvider.overrideWithBuild(
          (_, _) =>
              proxy ??
              const CustomProxy(id: -1, definition: {'name': '', 'type': 'ss'}),
        ),
      ],
      currentOf: (ref) => ref.read(customProxyProvider),
      formBuilder: (_) => const _EditCustomProxyView(),
    );
  }

  Widget _buildNode(
    CustomProxy proxy, {
    required Set<int> selected,
    required ItemPosition position,
    int? dragIndex,
  }) {
    final item = ItemPositionProvider(
      position: position,
      child: _NodeItem(
        proxy: proxy,
        isEditing: selected.isNotEmpty,
        isSelected: selected.contains(proxy.id),
        onSelected: () => _handleToggleSelected(proxy.id),
        onPressed: () => _handleAddOrUpdate(proxy: proxy),
      ),
    );
    if (dragIndex == null) {
      return KeyedSubtree(key: ValueKey(proxy.id), child: item);
    }
    return ReorderableDelayedDragStartListener(
      key: ValueKey(proxy.id),
      index: dragIndex,
      child: item,
    );
  }

  @override
  Widget build(BuildContext context) {
    final appLocalizations = context.appLocalizations;
    final proxies = ref.watch(customProxiesProvider).value;
    final all = proxies ?? const <CustomProxy>[];
    final visible = all
        .whereMatches(
          _query,
          (proxy) => proxy.searchFields,
          texts: _searchTexts,
        )
        .toList();
    // Indices among the matches cannot be mapped back onto the full list.
    final reorderable = _query.isEmpty;
    final selected = _selected.intersection({
      for (final proxy in all) proxy.id,
    });
    final visibleIds = {for (final proxy in visible) proxy.id};
    final visibleSelected = selected.intersection(visibleIds);
    return CommonPopScope(
      onPop: selected.isEmpty
          ? null
          : (_) {
              setState(() {
                _selected = {};
              });
              return false;
            },
      child: CommonScaffold(
        title: appLocalizations.proxies,
        searchState: AppBarSearchState(onSearch: _handleSearch),
        actions: [
          if (selected.isEmpty)
            ListEditorAddAction(
              onAdd: _handleAddOrUpdate,
              onQuickEdit: _handleQuickEdit,
            ),
        ],
        selectionActions: selected.isEmpty
            ? const []
            : [
                IconButtonData(
                  glyph: AppGlyphs.delete,
                  onPressed: visibleSelected.isEmpty
                      ? null
                      : () => _handleDelete(
                          visibleSelected,
                          kept: selected.difference(visibleSelected),
                        ),
                  tooltip: appLocalizations.delete,
                ),
                IconButtonData(
                  glyph: AppGlyphs.selectAll,
                  onPressed: () => _handleSelectAll(visibleIds),
                  tooltip: appLocalizations.selectAll,
                ),
              ],
        body: NullStatusSwitcher(
          isLoading: proxies == null,
          isEmpty: visible.isEmpty,
          isSearching: _query.isNotEmpty,
          nullStatus: NullStatus(
            label: appLocalizations.nullTip(appLocalizations.proxies),
            illustration: NullStatusIllustration.proxies,
            action: TonalButton(
              size: TonalButtonSize.bar,
              glyph: AppGlyphs.addCircle,
              label: appLocalizations.add,
              onPressed: _handleAddOrUpdate,
            ),
          ),
          child: Builder(
            builder: (context) => CustomScrollView(
              slivers: [
                SliverToBoxAdapter(
                  child: SizedBox(height: context.contentTopPadding),
                ),
                SliverPadding(
                  padding: EdgeInsets.fromLTRB(
                    16,
                    0,
                    16,
                    16 + context.bottomInset,
                  ),
                  sliver: reorderable
                      ? SliverReorderableList(
                          itemCount: visible.length,
                          itemBuilder: (_, index) => _buildNode(
                            visible[index],
                            selected: selected,
                            position: ItemPosition.get(index, visible.length),
                            dragIndex: index,
                          ),
                          proxyDecorator: (child, index, animation) =>
                              commonProxyDecorator(
                                _buildNode(
                                  visible[index],
                                  selected: selected,
                                  position: ItemPosition.get(
                                    index,
                                    visible.length,
                                  ),
                                  dragIndex: index,
                                ),
                                index,
                                animation,
                              ),
                          onReorderItem: _handleReorder,
                        )
                      : SliverList.builder(
                          itemCount: visible.length,
                          itemBuilder: (_, index) => _buildNode(
                            visible[index],
                            selected: selected,
                            position: ItemPosition.get(index, visible.length),
                          ),
                        ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

class _NodeItem extends ConsumerWidget {
  final CustomProxy proxy;
  final bool isEditing;
  final bool isSelected;
  final VoidCallback onSelected;
  final VoidCallback onPressed;

  const _NodeItem({
    required this.proxy,
    required this.isEditing,
    required this.isSelected,
    required this.onSelected,
    required this.onPressed,
  });

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final issues = ref
        .watch(
          customProxyListIssuesProvider.select(
            (state) => SelectValue(state[proxy.id] ?? const <CustomIssue>[]),
          ),
        )
        .value;
    return DecorationListItem(
      invalid: issues.isNotEmpty,
      isSelected: isSelected,
      contentPadding: const EdgeInsets.only(left: 16, right: 8),
      onPressed: isEditing ? onSelected : onPressed,
      title: EmojiText(
        proxy.name.isEmpty ? '-' : proxy.name,
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
      ),
      subtitle: Text(
        builtinNodeDisplayName(proxy.type),
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
      ),
      trailing: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          if (issues.isNotEmpty) CustomIssueButton(issues: issues),
          CommonCheckBox(
            value: isSelected,
            isCircle: true,
            onChanged: (_) => onSelected(),
          ),
        ],
      ),
    );
  }
}

Future<Map<int, List<Map<String, dynamic>>>> _decodeShareLinks(
  CoreController core,
  List<ShareLinkLine> lines,
) async {
  final appLocalizations = currentAppLocalizations;
  final results = await core.decodeShareLinks([
    for (final line in lines) line.link,
  ]);
  final decoded = <int, List<Map<String, dynamic>>>{};
  for (final (index, line) in lines.indexed) {
    if (results[index].isEmpty) {
      throw MessageException(
        appLocalizations.lineIssueTip(
          line.line,
          appLocalizations.shareLinksInvalid,
        ),
      );
    }
    decoded[line.line] = results[index];
  }
  final entries = [
    for (final MapEntry(key: line, value: proxies) in decoded.entries)
      for (final proxy in proxies) (line: line, proxy: proxy),
  ];
  final errors = await core.validateProxies([
    for (final entry in entries) entry.proxy,
  ]);
  for (final (index, error) in errors.indexed) {
    if (error.isNotEmpty) {
      throw MessageException(
        appLocalizations.lineIssueTip(entries[index].line, error),
      );
    }
  }
  return decoded;
}

/// Pops with what [read] made of the link, or with nothing when the link was
/// left as it came, which would only drop what the link cannot carry.
class _ShareLinkDialog extends StatefulWidget {
  final String initialLink;
  final Future<Map<String, dynamic>> Function(String link) read;

  const _ShareLinkDialog({required this.initialLink, required this.read});

  @override
  State<_ShareLinkDialog> createState() => _ShareLinkDialogState();
}

class _ShareLinkDialogState extends State<_ShareLinkDialog> {
  late final TextEditingController _controller;
  String? _error;
  bool _reading = false;

  @override
  void initState() {
    super.initState();
    _controller = TextEditingController(text: widget.initialLink);
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  Future<void> _submit() async {
    final link = _controller.text.trim();
    if (link == widget.initialLink) {
      Navigator.of(context).pop();
      return;
    }
    if (_reading) {
      return;
    }
    setState(() {
      _reading = true;
      _error = null;
    });
    try {
      final definition = await widget.read(link);
      if (mounted) {
        Navigator.of(context).pop(definition);
      }
    } catch (error) {
      if (mounted) {
        setState(() {
          _error = compactError(error);
        });
      }
    } finally {
      if (mounted) {
        setState(() {
          _reading = false;
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final appLocalizations = context.appLocalizations;
    return CommonDialog(
      title: appLocalizations.quickEdit,
      hasFields: true,
      actions: [
        TextButton(
          onPressed: _reading ? null : _submit,
          child: Text(appLocalizations.confirm),
        ),
      ],
      child: TextField(
        controller: _controller,
        autofocus: true,
        minLines: 3,
        maxLines: null,
        keyboardType: TextInputType.url,
        decoration: InputDecoration(
          hintText: 'vless://…',
          errorText: _error,
          errorMaxLines: 3,
        ),
      ),
    );
  }
}

Future<String> _deleteMessage(
  WidgetRef ref,
  Set<int> ids,
  String fallback,
) async {
  final names = {
    for (final proxy
        in ref.read(customProxiesProvider).value ?? const <CustomProxy>[])
      if (ids.contains(proxy.id)) proxy.name,
  };
  final users = await ref
      .read(profilesActionProvider.notifier)
      .proxyUsers(names);
  if (users.isEmpty) {
    return fallback;
  }
  return currentAppLocalizations.providerInUse(
    names.join(', '),
    users.map((profile) => profile.realLabel).join(', '),
  );
}

Future<bool> _handleSaveCustomProxy(
  BuildContext context,
  WidgetRef ref, {
  required ValueChanged<String> onCoreRejected,
}) async {
  final proxy = ref.read(customProxyProvider);
  // A source still loading reads as empty below and would pass any name.
  Set<String> groupNames = const {};
  try {
    (_, groupNames) = await (
      ref.read(customProxiesProvider.future),
      ref.read(customGroupNamesProvider.future),
    ).wait;
  } catch (_) {}
  if (!context.mounted) {
    return false;
  }
  final issues = customProxyIssues(
    proxy,
    proxies: ref.read(customProxiesProvider).value ?? const [],
    groupNames: groupNames,
  );
  if (issues.isEmpty) {
    try {
      final errors = await ref.read(coreHandlerProvider).validateProxies([
        proxy.definition,
      ]);
      if (errors.first.isNotEmpty) {
        issues.add(CustomIssue.coreRejected(errors.first));
      }
    } catch (error) {
      issues.add(CustomIssue.coreRejected(compactError(error)));
    }
  }
  if (!context.mounted) {
    return false;
  }
  // The form stays editable while the core checks the proxy.
  if (!identical(ref.read(customProxyProvider), proxy)) {
    return _handleSaveCustomProxy(context, ref, onCoreRejected: onCoreRejected);
  }
  if (issues.isNotEmpty) {
    if (issues case [CoreRejectedIssue(:final message)]) {
      onCoreRejected(message);
    }
    await showSaveBlocked(context, issues.getMessage(context));
    return false;
  }
  final saved = proxy.id == -1 ? proxy.copyWith(id: snowflake.id) : proxy;
  ref.read(customProxiesProvider.notifier).put(saved);
  // The closing form would otherwise take its stored copy for another proxy
  // with its name.
  ref.read(customProxyProvider.notifier).value = saved;
  return true;
}

