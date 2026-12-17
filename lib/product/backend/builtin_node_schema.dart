/// Schema-driven metadata for FlClashM's built-in external transport nodes.
///
/// Verified 1:1 against `core/backend/compile/node_schema.json` by
/// `test/product/builtin_node_schema_test.dart`.
library;

enum BuiltinNodeFieldKind {
  text,
  secret,
  number,
  toggle,
  choice,
  list,
  map,

  /// One value, or several separated by commas that are saved as a list.
  textOrList,

  /// A duration with a unit such as `2s`, or whole seconds as a number.
  duration,
}

final class BuiltinNodeField {
  const BuiltinNodeField({
    required this.path,
    required this.label,
    required this.kind,
    this.required = false,
    this.allowedValues = const [],
    this.defaultValue,
    this.hint,
    this.min,
    this.max,
  });

  final List<String> path;
  final String label;
  final BuiltinNodeFieldKind kind;
  final bool required;
  final List<String> allowedValues;
  final Object? defaultValue;
  final String? hint;
  final int? min;
  final int? max;

  String get key => path.join('.');
  bool get isSecret => kind == BuiltinNodeFieldKind.secret;

  /// The value saved for [text] typed into this field's text row.
  Object valueOfText(String text) => switch (kind) {
    BuiltinNodeFieldKind.textOrList => _textOrList(text),
    BuiltinNodeFieldKind.duration => int.tryParse(text) ?? text,
    _ => text,
  };
}

Object _textOrList(String text) {
  final items = [
    for (final item in text.split(','))
      if (item.trim().isNotEmpty) item.trim(),
  ];
  return items.length > 1 ? items : items.firstOrNull ?? '';
}

const List<String> builtinNodeTypes = [
  'byedpi',
  'olcrtc',
  'soar',
  'stormdns',
  'qwdtt',
  'naiveproxy',
];

bool isBuiltinNodeType(String type) => builtinNodeTypes.contains(type);

String builtinNodeDisplayName(String type) => switch (type) {
  'byedpi' => 'ByeDPI',
  'olcrtc' => 'OlcRTC',
  'soar' => 'Soar',
  'stormdns' => 'StormDNS',
  'qwdtt' => 'qWDTT',
  'naiveproxy' => 'NaiveProxy',
  _ => type,
};

bool builtinNodeHasServerPort(String type) =>
    type == 'naiveproxy' || type == 'qwdtt';

bool builtinNodeSupportsUdp(String type) => type == 'byedpi' || type == 'qwdtt';

const Map<String, List<BuiltinNodeField>> builtinNodeSchema = {
  'naiveproxy': [
    BuiltinNodeField(
      path: ['server'],
      label: 'Server',
      kind: BuiltinNodeFieldKind.text,
      required: true,
    ),
    BuiltinNodeField(
      path: ['port'],
      label: 'Port',
      kind: BuiltinNodeFieldKind.number,
      required: true,
      min: 1,
      max: 65535,
    ),
    BuiltinNodeField(
      path: ['username'],
      label: 'Username',
      kind: BuiltinNodeFieldKind.text,
      required: true,
    ),
    BuiltinNodeField(
      path: ['password'],
      label: 'Password',
      kind: BuiltinNodeFieldKind.secret,
      required: true,
    ),
    BuiltinNodeField(
      path: ['transport'],
      label: 'Transport',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['https', 'quic'],
      defaultValue: 'https',
    ),
    BuiltinNodeField(
      path: ['insecure-concurrency'],
      label: 'Insecure concurrency',
      kind: BuiltinNodeFieldKind.number,
      defaultValue: 1,
      min: 1,
      max: 4,
    ),
    BuiltinNodeField(
      path: ['post-quantum'],
      label: 'Post-quantum TLS',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: true,
    ),
    BuiltinNodeField(
      path: ['headers'],
      label: 'Headers',
      kind: BuiltinNodeFieldKind.map,
    ),
    BuiltinNodeField(
      path: ['host-resolver-rules'],
      label: 'Host resolver rules',
      kind: BuiltinNodeFieldKind.text,
    ),
  ],
  'byedpi': [
    BuiltinNodeField(
      path: ['udp'],
      label: 'UDP',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: true,
    ),
    BuiltinNodeField(
      path: ['strategy'],
      label: 'Strategy',
      kind: BuiltinNodeFieldKind.text,
      hint: '-s1 -o1+s',
    ),
    BuiltinNodeField(
      path: ['strategies'],
      label: 'Strategies',
      kind: BuiltinNodeFieldKind.list,
      defaultValue: ['builtin:byebyeedpi'],
    ),
    BuiltinNodeField(
      path: ['test-urls'],
      label: 'Test URLs',
      kind: BuiltinNodeFieldKind.list,
      defaultValue: ['builtin:youtube', 'builtin:googlevideo'],
    ),
    BuiltinNodeField(
      path: ['sni'],
      label: 'SNI',
      kind: BuiltinNodeFieldKind.text,
      defaultValue: 'google.com',
      hint: 'google.com',
    ),
    BuiltinNodeField(
      path: ['test-dns'],
      label: 'Test DNS',
      kind: BuiltinNodeFieldKind.textOrList,
      defaultValue: 'auto',
      hint: 'auto',
    ),
  ],
  'olcrtc': [
    BuiltinNodeField(
      path: ['provider'],
      label: 'Provider',
      kind: BuiltinNodeFieldKind.choice,
      required: true,
      allowedValues: [
        'jitsi',
        'telemost',
        'wbstream',
        'salutejazz',
        'vkcalls',
        'mtslink',
        'max',
        'dion',
        'ktalk',
      ],
    ),
    BuiltinNodeField(
      path: ['room'],
      label: 'Room',
      kind: BuiltinNodeFieldKind.text,
      required: true,
    ),
    BuiltinNodeField(
      path: ['encryption-key'],
      label: 'Encryption key',
      kind: BuiltinNodeFieldKind.secret,
      required: true,
    ),
    BuiltinNodeField(
      path: ['provider-token'],
      label: 'Provider token',
      kind: BuiltinNodeFieldKind.secret,
    ),
    BuiltinNodeField(
      path: ['room-channel'],
      label: 'Room channel',
      kind: BuiltinNodeFieldKind.text,
    ),
    BuiltinNodeField(
      path: ['transport'],
      label: 'Transport',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: [
        'datachannel',
        'videochannel',
        'seichannel',
        'vp8channel',
      ],
    ),
    BuiltinNodeField(
      path: ['dns-server'],
      label: 'DNS server',
      kind: BuiltinNodeFieldKind.text,
      defaultValue: 'system',
      hint: 'system',
    ),
    BuiltinNodeField(
      path: ['always-on'],
      label: 'Always on',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: false,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'codec'],
      label: 'Video codec',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['qrcode', 'tile'],
      defaultValue: 'qrcode',
    ),
    BuiltinNodeField(
      path: ['transport-options', 'width'],
      label: 'Video width',
      kind: BuiltinNodeFieldKind.number,
      min: 16,
      max: 8192,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'height'],
      label: 'Video height',
      kind: BuiltinNodeFieldKind.number,
      min: 16,
      max: 8192,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'fps'],
      label: 'Video FPS',
      kind: BuiltinNodeFieldKind.number,
      defaultValue: 30,
      min: 1,
      max: 240,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'batch-size'],
      label: 'Batch size',
      kind: BuiltinNodeFieldKind.number,
      defaultValue: 64,
      min: 1,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'fragment-size'],
      label: 'Fragment size',
      kind: BuiltinNodeFieldKind.number,
      min: 1,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'ack-timeout'],
      label: 'ACK timeout',
      kind: BuiltinNodeFieldKind.duration,
      defaultValue: '2s',
      hint: '2s',
    ),
    BuiltinNodeField(
      path: ['transport-options', 'qr-recovery'],
      label: 'QR recovery',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['low', 'medium', 'high', 'highest'],
      defaultValue: 'low',
    ),
    BuiltinNodeField(
      path: ['transport-options', 'tile-module'],
      label: 'Tile module',
      kind: BuiltinNodeFieldKind.number,
      min: 0,
      max: 270,
    ),
    BuiltinNodeField(
      path: ['transport-options', 'tile-rs'],
      label: 'Tile Reed-Solomon',
      kind: BuiltinNodeFieldKind.number,
      min: 0,
      max: 200,
    ),
  ],
  'stormdns': [
    BuiltinNodeField(
      path: ['domains'],
      label: 'Domains',
      kind: BuiltinNodeFieldKind.list,
      required: true,
    ),
    BuiltinNodeField(
      path: ['encryption'],
      label: 'Encryption',
      kind: BuiltinNodeFieldKind.choice,
      required: true,
      allowedValues: [
        'none',
        'xor',
        'chacha20',
        'aes-128-gcm',
        'aes-192-gcm',
        'aes-256-gcm',
      ],
    ),
    BuiltinNodeField(
      path: ['encryption-key'],
      label: 'Encryption key',
      kind: BuiltinNodeFieldKind.secret,
      required: true,
    ),
    BuiltinNodeField(
      path: ['resolvers'],
      label: 'Resolvers',
      kind: BuiltinNodeFieldKind.list,
      defaultValue: ['system'],
    ),
    BuiltinNodeField(
      path: ['preset'],
      label: 'Preset',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['messenger', 'balanced', 'bulk'],
      defaultValue: 'messenger',
    ),
    BuiltinNodeField(
      path: ['startup-mode'],
      label: 'Startup mode',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['scan', 'cached', 'verified'],
      defaultValue: 'cached',
    ),
    BuiltinNodeField(
      path: ['always-on'],
      label: 'Always on',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: false,
    ),
  ],
  'qwdtt': [
    BuiltinNodeField(
      path: ['server'],
      label: 'Server',
      kind: BuiltinNodeFieldKind.text,
      required: true,
    ),
    BuiltinNodeField(
      path: ['port'],
      label: 'Port',
      kind: BuiltinNodeFieldKind.number,
      required: true,
      min: 1,
      max: 65535,
    ),
    BuiltinNodeField(
      path: ['password'],
      label: 'Password',
      kind: BuiltinNodeFieldKind.secret,
      required: true,
    ),
    BuiltinNodeField(
      path: ['udp'],
      label: 'UDP',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: true,
    ),
    BuiltinNodeField(
      path: ['workers'],
      label: 'Workers',
      kind: BuiltinNodeFieldKind.number,
      defaultValue: 9,
      min: 9,
      max: 54,
    ),
    BuiltinNodeField(
      path: ['tunnel'],
      label: 'Tunnel',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['wireguard', 'wireguard-direct', 'raw-ip'],
      defaultValue: 'wireguard',
    ),
    BuiltinNodeField(
      path: ['obfs'],
      label: 'Obfuscation',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['audio', 'video', 'unified'],
      defaultValue: 'audio',
    ),
    BuiltinNodeField(
      path: ['turn-transport'],
      label: 'TURN transport',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['udp', 'tcp'],
      defaultValue: 'udp',
    ),
    BuiltinNodeField(
      path: ['turn-servers'],
      label: 'TURN servers',
      kind: BuiltinNodeFieldKind.list,
    ),
    BuiltinNodeField(
      path: ['turn-port'],
      label: 'TURN port',
      kind: BuiltinNodeFieldKind.number,
      min: 1,
      max: 65535,
    ),
    BuiltinNodeField(
      path: ['dns-server'],
      label: 'DNS server',
      kind: BuiltinNodeFieldKind.text,
      defaultValue: 'system',
      hint: 'system',
    ),
    BuiltinNodeField(
      path: ['always-on'],
      label: 'Always on',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: false,
    ),
  ],
  'soar': [
    BuiltinNodeField(
      path: ['zone'],
      label: 'Zone',
      kind: BuiltinNodeFieldKind.text,
      required: true,
      hint: 't.example.com',
    ),
    BuiltinNodeField(
      path: ['pubkey'],
      label: 'Public key',
      kind: BuiltinNodeFieldKind.secret,
      required: true,
    ),
    BuiltinNodeField(
      path: ['resolvers'],
      label: 'Resolvers',
      kind: BuiltinNodeFieldKind.list,
      defaultValue: ['system'],
    ),
    BuiltinNodeField(
      path: ['tcp'],
      label: 'TCP/53 mode',
      kind: BuiltinNodeFieldKind.choice,
      allowedValues: ['auto', 'on', 'only', 'off'],
      defaultValue: 'auto',
    ),
    BuiltinNodeField(
      path: ['always-on'],
      label: 'Always on',
      kind: BuiltinNodeFieldKind.toggle,
      defaultValue: false,
    ),
  ],
};

List<BuiltinNodeField> builtinNodeFieldsOf(String type) =>
    builtinNodeSchema[type] ?? const [];

Set<String> builtinNodeRequiredKeys(String type) => {
  for (final field in builtinNodeFieldsOf(type))
    if (field.required) field.key,
};

Map<String, Object> builtinNodeInitialDefaults(String type) => switch (type) {
  'olcrtc' => const {'provider': 'vkcalls'},
  'stormdns' => const {'encryption': 'chacha20'},
  'byedpi' => const {'udp': true},
  'qwdtt' => const {'udp': true},
  _ => const {},
};

Object? builtinNodeValueAt(Map<String, dynamic> definition, List<String> path) {
  Object? current = definition;
  for (final segment in path) {
    if (current is! Map) return null;
    current = current[segment];
  }
  return current;
}
