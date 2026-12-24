// ignore_for_file: avoid_print

import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:archive/archive.dart';
import 'package:crypto/crypto.dart';
import 'package:flclashx/product/runtime/byedpi_release.dart';
import 'package:flclashx/product/runtime/naiveproxy_release.dart';
import 'package:flclashx/product/runtime/olcrtc_release.dart';
import 'package:flclashx/product/runtime/qwdtt_release.dart';
import 'package:flclashx/product/runtime/soar_release.dart';
import 'package:flclashx/product/runtime/stormdns_release.dart';

const _appName = 'FlClashM';
const _coreDir = 'core';
const _distDir = 'dist';
const _libclashDir = 'libclash/android';
const _coreVersionFile = 'lib/core_version.dart';
const _ndkVersion = olcRtcPinnedNdkVersion;
const _naiveProxyStampFile = 'assets/runtimes/naiveproxy/android/release.txt';
const _olcRtcStampFile = 'assets/runtimes/olcrtc/android/release.txt';
const _byedpiStampFile = 'assets/runtimes/byedpi/android/release.txt';
const _stormDnsStampFile = 'assets/runtimes/stormdns/android/release.txt';
const _qwdttStampFile = 'assets/runtimes/qwdtt/android/release.txt';
const _soarStampFile = 'assets/runtimes/soar/android/release.txt';
const _androidRuntimeJniRoot = 'android/app/src/main/jniLibs';
final _projectRoot = File.fromUri(Platform.script).parent.absolute.path;

final _androidArches = <String, AndroidArch>{
  'arm': const AndroidArch(
    cliName: 'arm',
    abi: 'armeabi-v7a',
    goArch: 'arm',
    goArm: '7',
    toolchain: 'armv7a-linux-androideabi21-clang',
  ),
  'arm64': const AndroidArch(
    cliName: 'arm64',
    abi: 'arm64-v8a',
    goArch: 'arm64',
    toolchain: 'aarch64-linux-android21-clang',
  ),
  'amd64': const AndroidArch(
    cliName: 'amd64',
    abi: 'x86_64',
    goArch: 'amd64',
    toolchain: 'x86_64-linux-android21-clang',
  ),
};

class AndroidArch {
  const AndroidArch({
    required this.cliName,
    required this.abi,
    required this.goArch,
    required this.toolchain,
    this.goArm,
  });

  final String cliName;
  final String abi;
  final String goArch;
  final String toolchain;
  final String? goArm;
}

Future<void> main(List<String> args) async {
  final command = _parseArgs(args);
  if (command.target != 'android') {
    stderr.writeln(
      'FlClashM is Android-only. Supported command: dart setup.dart android '
      '[--arch arm|arm64|amd64] [--env stable|pre] '
      '[--out app|core|runtime-assets|split-apk|universal-apk|appbundle]',
    );
    exitCode = 64;
    return;
  }

  await _syncCoreVersionDartFile();
  await _syncNaiveProxyAssets();
  await _syncByedpiAssets();
  await _syncOlcRtcAssets();
  await _syncStormDnsAssets();
  await _syncQwdttAssets();
  await _syncSoarAssets();
  await _syncAndroidRuntimeNativeLibraries();
  if (command.out == 'runtime-assets') {
    return;
  }
  final coreVersion = await _extractCoreVersion();
  if (command.out == 'app' || command.out == 'core') {
    final arches = command.arch == null
        ? _androidArches.values.toList()
        : [_requireArch(command.arch!)];
    await _buildAndroidCore(arches: arches, coreVersion: coreVersion);
  }

  if (command.out == 'core') {
    return;
  }

  if (command.out == 'app') {
    await _buildAndroidArtifacts(
      env: command.env,
      coreVersion: coreVersion,
    );
    return;
  }

  await _buildAndroidArtifact(
    out: command.out,
    env: command.env,
    coreVersion: coreVersion,
  );
}

CommandArgs _parseArgs(List<String> args) {
  if (args.isEmpty) {
    return const CommandArgs(target: '');
  }

  var arch = '';
  var env = 'pre';
  var out = 'app';

  for (var i = 1; i < args.length; i++) {
    final arg = args[i];
    switch (arg) {
      case '--arch':
        if (i + 1 >= args.length) {
          throw ArgumentError('Missing value for --arch');
        }
        arch = args[++i];
        break;
      case '--env':
        if (i + 1 >= args.length) {
          throw ArgumentError('Missing value for --env');
        }
        env = args[++i];
        break;
      case '--out':
        if (i + 1 >= args.length) {
          throw ArgumentError('Missing value for --out');
        }
        out = args[++i];
        break;
      default:
        throw ArgumentError('Unknown argument: $arg');
    }
  }

  if (out != 'app' &&
      out != 'core' &&
      out != 'runtime-assets' &&
      out != 'split-apk' &&
      out != 'universal-apk' &&
      out != 'appbundle') {
    throw ArgumentError('Invalid --out value: $out');
  }

  if (env != 'stable' && env != 'pre') {
    throw ArgumentError('Invalid --env value: $env');
  }
  return CommandArgs(
    target: args.first,
    arch: arch.isEmpty ? null : arch,
    env: env,
    out: out,
  );
}

AndroidArch _requireArch(String name) {
  final arch = _androidArches[name];
  if (arch == null) {
    throw ArgumentError(
      'Unsupported Android arch "$name". '
      'Use one of: ${_androidArches.keys.join(', ')}',
    );
  }
  return arch;
}

// Go's pidfd probe can be intercepted by Android's native signal handler in a
// c-shared process. Android 10/11 seccomp kills the process instead of returning
// an error. Use Go's PID fallback for Android builds until the toolchain fixes it.
Future<void> _withAndroidGoOverlay(
  Future<void> Function(String overlayPath, Map<String, String> extraEnv) build,
) async {
  var goEnv = await _readGoEnv(['GOROOT', 'GOMODCACHE']);
  final extraEnv = <String, String>{};
  final goModCache = goEnv['GOMODCACHE'] ?? '';
  if (goModCache.isNotEmpty && (goEnv['GOROOT'] ?? '').startsWith(goModCache)) {
    extraEnv['GOTOOLCHAIN'] = 'local';
    goEnv = await _readGoEnv(['GOROOT'], extraEnv: extraEnv);
  }
  final source = File(_join(
    goEnv['GOROOT'] ?? '', 'src', 'os', 'pidfd_linux.go',
  ));
  final contents = source.readAsStringSync();
  const marker = 'func checkPidfd() error {';
  if (marker.allMatches(contents).length != 1) {
    throw StateError('Go pidfd implementation changed; review Android workaround');
  }
  final directory = Directory.systemTemp.createTempSync('flclashm-go-overlay-');
  try {
    final patched = File(_join(directory.path, 'pidfd_linux.go'))
      ..writeAsStringSync(contents.replaceFirst(
        marker,
        '$marker\n\tif runtime.GOOS == "android" { return syscall.ENOSYS }',
      ));
    final overlay = File(_join(directory.path, 'overlay.json'))
      ..writeAsStringSync(jsonEncode({'Replace': {source.path: patched.path}}));
    await build(overlay.path, extraEnv);
  } finally {
    directory.deleteSync(recursive: true);
  }
}

Future<Map<String, String>> _readGoEnv(
  List<String> keys, {
  Map<String, String> extraEnv = const {},
}) async {
  final result = await Process.run(
    'go',
    ['env', ...keys],
    workingDirectory: _projectPath(_coreDir),
    environment: extraEnv.isEmpty ? null : {...Platform.environment, ...extraEnv},
  );
  if (result.exitCode != 0) {
    throw StateError('Cannot locate Go toolchain: ${result.stderr}');
  }
  final lines = (result.stdout as String).trim().split('\n');
  final map = <String, String>{};
  for (var i = 0; i < keys.length && i < lines.length; i++) {
    map[keys[i]] = lines[i].trim();
  }
  return map;
}

Future<void> _buildAndroidCore({
  required List<AndroidArch> arches,
  required String coreVersion,
}) async {
  await _exec(
    ['bash', _projectPath('tool', 'prepare_core.sh')],
    workingDirectory: _projectRoot,
    name: 'prepare core Go vendor dependencies',
  );
  final ndkRoot = _resolveNdkRoot();
  final ndkBin = _findNdkBinDir(ndkRoot);
  final targetRoot = Directory(_projectPath(_libclashDir));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  final includesRoot = Directory(_projectPath(_libclashDir, 'includes'));
  if (!includesRoot.existsSync()) {
    includesRoot.createSync(recursive: true);
  }

  for (final arch in arches) {
    final abiDir = Directory(_projectPath(_libclashDir, arch.abi));
    if (abiDir.existsSync()) {
      abiDir.deleteSync(recursive: true);
    }
    abiDir.createSync(recursive: true);

    final includeDir =
        Directory(_projectPath(_libclashDir, 'includes', arch.abi));
    if (includeDir.existsSync()) {
      includeDir.deleteSync(recursive: true);
    }
    includeDir.createSync(recursive: true);

    final env = <String, String>{
      ...Platform.environment,
      'GOOS': 'android',
      'GOARCH': arch.goArch,
      'CGO_ENABLED': '1',
      'CC': _join(ndkBin.path, arch.toolchain),
      'CFLAGS': '-O3 -Werror',
    };
    if (arch.goArm != null) {
      env['GOARM'] = arch.goArm!;
    }

    final concordOutFile = _join(abiDir.path, 'libconcord.so');
    await _exec(
      [
        'bash',
        _projectPath('tool', 'build_concord.sh'),
        '--arch',
        arch.cliName,
        '--ndk',
        ndkRoot,
        '--release',
        '--out',
        concordOutFile,
      ],
      workingDirectory: _projectRoot,
      name: 'build concord engine ${arch.abi}',
    );

    final outFile = _join(abiDir.path, 'libclash.so');
    final stormDnsSha256 = stormDnsReleaseAssets[arch.abi]!.sha256;
    final linkerFlags = [
      '-w -s',
      '-X main.coreVersion=$coreVersion',
      '-X core/backend/compile.stormDNSBinarySHA256=$stormDnsSha256',
    ].join(' ');
    await _withAndroidGoOverlay((overlay, extraEnv) => _exec(
      [
        'go',
        'build',
        '-overlay=$overlay',
        '-mod=vendor',
        '-ldflags=$linkerFlags',
        '-buildmode=c-shared',
        '-o',
        outFile,
      ],
      environment: {...env, ...extraEnv},
      workingDirectory: _projectPath(_coreDir),
      name: 'build android core ${arch.abi}',
    ));

    _collectHeaders(
      abiDir: abiDir,
      includeDir: includeDir,
    );
  }
}

Future<void> _buildAndroidArtifacts({
  required String env,
  required String coreVersion,
}) async {
  final dist = Directory(_projectPath(_distDir));
  _resetDistDirectory(dist);
  final flutterEnvironment = _buildFlutterEnvironment();

  await _buildSplitApks(
    dist: dist,
    flutterEnvironment: flutterEnvironment,
    env: env,
    coreVersion: coreVersion,
  );
  await _buildUniversalApk(
    dist: dist,
    flutterEnvironment: flutterEnvironment,
    env: env,
    coreVersion: coreVersion,
  );
  await _buildAppBundle(
    dist: dist,
    flutterEnvironment: flutterEnvironment,
    env: env,
    coreVersion: coreVersion,
  );
}

Future<void> _buildAndroidArtifact({
  required String out,
  required String env,
  required String coreVersion,
}) async {
  final dist = Directory(_projectPath(_distDir));
  _resetDistDirectory(dist);
  final flutterEnvironment = _buildFlutterEnvironment();

  switch (out) {
    case 'split-apk':
      await _buildSplitApks(
        dist: dist,
        flutterEnvironment: flutterEnvironment,
        env: env,
        coreVersion: coreVersion,
      );
      break;
    case 'universal-apk':
      await _buildUniversalApk(
        dist: dist,
        flutterEnvironment: flutterEnvironment,
        env: env,
        coreVersion: coreVersion,
      );
      break;
    case 'appbundle':
      await _buildAppBundle(
        dist: dist,
        flutterEnvironment: flutterEnvironment,
        env: env,
        coreVersion: coreVersion,
      );
      break;
    default:
      throw ArgumentError('Invalid Android artifact output: $out');
  }
}

void _resetDistDirectory(Directory dist) {
  if (dist.existsSync()) {
    dist.deleteSync(recursive: true);
  }
  dist.createSync(recursive: true);
}

Future<void> _buildSplitApks({
  required Directory dist,
  required Map<String, String> flutterEnvironment,
  required String env,
  required String coreVersion,
}) async {
  await _exec(
    [
      'flutter',
      'build',
      'apk',
      '--release',
      '--split-per-abi',
      '--dart-define=APP_ENV=$env',
      '--dart-define=CORE_VERSION=$coreVersion',
    ],
    environment: flutterEnvironment,
    workingDirectory: _projectRoot,
    name: 'flutter build apk (split)',
  );

  final splitDir = Directory(
    _projectPath('build', 'app', 'outputs', 'flutter-apk'),
  );
  final splitNames = <String, String>{
    'app-arm64-v8a-release.apk': '$_appName-android-arm64-v8a.apk',
    'app-armeabi-v7a-release.apk': '$_appName-android-armeabi-v7a.apk',
    'app-x86_64-release.apk': '$_appName-android-x86_64.apk',
  };
  for (final entity in splitDir.listSync()) {
    final name = _basename(entity.path);
    final targetName = splitNames[name];
    if (targetName != null && entity is File) {
      _relocateFile(entity, _join(dist.path, targetName));
    }
  }
  _deleteBuildAppDir();
}

Future<void> _buildUniversalApk({
  required Directory dist,
  required Map<String, String> flutterEnvironment,
  required String env,
  required String coreVersion,
}) async {
  await _exec(
    [
      'flutter',
      'build',
      'apk',
      '--release',
      '--dart-define=APP_ENV=$env',
      '--dart-define=CORE_VERSION=$coreVersion',
    ],
    environment: flutterEnvironment,
    workingDirectory: _projectRoot,
    name: 'flutter build apk (universal)',
  );
  final apkDir = Directory(
    _projectPath('build', 'app', 'outputs', 'flutter-apk'),
  );
  _relocateFile(
    File(_join(apkDir.path, 'app-release.apk')),
    _join(dist.path, '$_appName-android-universal.apk'),
  );
  _deleteBuildAppDir();
}

Future<void> _buildAppBundle({
  required Directory dist,
  required Map<String, String> flutterEnvironment,
  required String env,
  required String coreVersion,
}) async {
  await _exec(
    [
      'flutter',
      'build',
      'appbundle',
      '--release',
      '--dart-define=APP_ENV=$env',
      '--dart-define=CORE_VERSION=$coreVersion',
    ],
    environment: flutterEnvironment,
    workingDirectory: _projectRoot,
    name: 'flutter build appbundle',
  );
  _relocateFile(
    File(
      _projectPath(
        'build',
        'app',
        'outputs',
        'bundle',
        'release',
        'app-release.aab',
      ),
    ),
    _join(dist.path, '$_appName-android-release.aab'),
  );
  _deleteBuildAppDir();
}

void _relocateFile(File source, String targetPath) {
  final target = File(targetPath);
  target.parent.createSync(recursive: true);
  if (target.existsSync()) {
    target.deleteSync();
  }

  try {
    source.renameSync(target.path);
  } on FileSystemException {
    source
      ..copySync(target.path)
      ..deleteSync();
  }
}

void _deleteBuildAppDir() {
  final buildAppDir = Directory(_projectPath('build', 'app'));
  if (buildAppDir.existsSync()) {
    buildAppDir.deleteSync(recursive: true);
  }
}

String _resolveNdkRoot() {
  final explicit = Platform.environment['ANDROID_NDK'];
  if (explicit != null && explicit.isNotEmpty) {
    return explicit;
  }

  final ndkHome = Platform.environment['ANDROID_NDK_HOME'];
  if (ndkHome != null && ndkHome.isNotEmpty) {
    return ndkHome;
  }

  final sdkRoot = Platform.environment['ANDROID_SDK_ROOT'] ??
      Platform.environment['ANDROID_HOME'];
  if (sdkRoot == null || sdkRoot.isEmpty) {
    throw StateError(
      'ANDROID_NDK or ANDROID_SDK_ROOT/ANDROID_HOME must be configured.',
    );
  }

  final ndkDir = Directory(_join(sdkRoot, 'ndk', _ndkVersion));
  if (!ndkDir.existsSync()) {
    throw StateError('Android NDK $_ndkVersion not found in ${ndkDir.path}.');
  }

  return ndkDir.path;
}

Directory _resolveNdkBinDir() => _findNdkBinDir(_resolveNdkRoot());

Directory _findNdkBinDir(String ndkRoot) {
  final properties = File(_join(ndkRoot, 'source.properties'));
  if (!properties.existsSync()) {
    throw StateError('Android NDK metadata not found in $ndkRoot.');
  }
  final revision = RegExp(
    r'^Pkg\.Revision\s*=\s*(\S+)\s*$',
    multiLine: true,
  ).firstMatch(properties.readAsStringSync())?.group(1);
  if (revision != _ndkVersion) {
    throw StateError(
      'Android NDK $_ndkVersion is required; found ${revision ?? 'unknown'} '
      'in $ndkRoot.',
    );
  }

  final prebuiltRoot = Directory(
    _join(ndkRoot, 'toolchains', 'llvm', 'prebuilt'),
  );
  if (!prebuiltRoot.existsSync()) {
    throw StateError('NDK prebuilt directory not found in $ndkRoot.');
  }

  final hostDirs = prebuiltRoot.listSync().whereType<Directory>().toList();
  if (hostDirs.isEmpty) {
    throw StateError('Unable to resolve NDK host toolchain in $ndkRoot.');
  }

  return Directory(_join(hostDirs.first.path, 'bin'));
}

void _collectHeaders({
  required Directory abiDir,
  required Directory includeDir,
}) {
  final headerCandidates = [
    ...abiDir.listSync(),
    ...Directory(_projectPath(_coreDir)).listSync(),
  ];

  for (final entity in headerCandidates) {
    if (entity is! File || !entity.path.endsWith('.h')) {
      continue;
    }
    final target = File(_join(includeDir.path, _basename(entity.path)));
    target.parent.createSync(recursive: true);
    entity.copySync(target.path);
    if (entity.path.startsWith(abiDir.path)) {
      entity.deleteSync();
    }
  }
}

Future<String> _extractCoreVersion() async {
  final concordDir = _projectPath('third_party', 'concord');
  final cargoToml = File(_join(concordDir, 'Cargo.toml'));
  if (!cargoToml.existsSync()) {
    throw StateError(
      'third_party/concord/Cargo.toml not found (run git submodule update --init --recursive)',
    );
  }
  final gitResult = await Process.run(
    'git',
    ['-C', concordDir, 'describe', '--tags', '--exact-match'],
  );
  if (gitResult.exitCode == 0) {
    final tag = (gitResult.stdout as String).trim();
    if (tag.isNotEmpty) {
      return tag;
    }
  }
  final content = await cargoToml.readAsString();
  final match = RegExp(
    r'^\s*version\s*=\s*"(\d+\.\d+\.\d+[^"]*)"',
    multiLine: true,
  ).firstMatch(content);
  if (match == null) {
    throw StateError('Could not extract concord version from third_party/concord/Cargo.toml');
  }
  return 'v${match.group(1)!}';
}

Future<void> _syncCoreVersionDartFile() async {
  final version = await _extractCoreVersion();
  final out = File(_projectPath(_coreVersionFile));
  out.parent.createSync(recursive: true);
  await out.writeAsString(
    "// GENERATED by setup.dart from third_party/concord — do not edit by hand\n"
    "// ignore_for_file: constant_identifier_names\n\n"
    "/// Embedded Concord core version (see third_party/concord/Cargo.toml).\n"
    "const String kCoreVersionFromSource = '$version';\n",
  );
}

Future<void> _syncNaiveProxyAssets() async {
  final stamp = File(_projectPath(_naiveProxyStampFile));
  final expectedStamp = _buildNaiveProxyStamp();
  final assetFilesExist = naiveProxyReleaseAssets.values.every(
    (asset) => File(_projectPath(asset.bundledAssetPath)).existsSync(),
  );

  if (assetFilesExist &&
      stamp.existsSync() &&
      (await stamp.readAsString()).trim() == expectedStamp) {
    return;
  }

  final targetRoot = Directory(_projectPath(naiveProxyBundledAssetRoot));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  for (final asset in naiveProxyReleaseAssets.values) {
    final target = File(_projectPath(asset.bundledAssetPath));
    target.parent.createSync(recursive: true);
    final apkBytes = await _downloadBytes(Uri.parse(asset.downloadUrl));
    final apkSha256 = sha256.convert(apkBytes).toString();
    if (apkSha256 != asset.apkSha256) {
      throw StateError(
        'naiveproxy asset digest mismatch for ${asset.apkName}: '
        'expected ${asset.apkSha256}, got $apkSha256',
      );
    }

    final archive = ZipDecoder().decodeBytes(apkBytes, verify: true);
    final binary = archive.findFile('lib/${asset.abi}/libnaive.so');
    if (binary == null) {
      throw StateError(
        'lib/${asset.abi}/libnaive.so not found in ${asset.apkName}',
      );
    }

    await target.writeAsBytes(
      Uint8List.fromList(binary.content as List<int>),
      flush: true,
    );
  }

  stamp.parent.createSync(recursive: true);
  await stamp.writeAsString(expectedStamp, flush: true);
}

Future<void> _syncAndroidRuntimeNativeLibraries() async {
  for (final asset in naiveProxyReleaseAssets.values) {
    await _copyRuntimeNativeLibrary(
      sourcePath: asset.bundledAssetPath,
      abi: asset.abi,
      fileName: naiveProxyAndroidNativeLibraryFileName,
    );
  }
  for (final asset in olcRtcReleaseAssets.values) {
    await _copyRuntimeNativeLibrary(
      sourcePath: asset.bundledAssetPath,
      abi: asset.abi,
      fileName: olcRtcAndroidNativeLibraryFileName,
    );
  }
  for (final asset in byedpiReleaseAssets.values) {
    await _copyRuntimeNativeLibrary(
      sourcePath: asset.bundledAssetPath,
      abi: asset.abi,
      fileName: byedpiAndroidNativeLibraryFileName,
    );
  }
  for (final asset in stormDnsReleaseAssets.values) {
    await _copyRuntimeNativeLibrary(
      sourcePath: asset.bundledAssetPath,
      abi: asset.abi,
      fileName: stormDnsAndroidNativeLibraryFileName,
    );
  }
  for (final asset in qwdttReleaseAssets.values) {
    await _copyRuntimeNativeLibrary(
      sourcePath: asset.bundledAssetPath,
      abi: asset.abi,
      fileName: qwdttAndroidNativeLibraryFileName,
    );
  }
  for (final asset in soarReleaseAssets.values) {
    await _copyRuntimeNativeLibrary(
      sourcePath: asset.bundledAssetPath,
      abi: asset.abi,
      fileName: soarAndroidNativeLibraryFileName,
    );
  }
}

Future<void> _copyRuntimeNativeLibrary({
  required String sourcePath,
  required String abi,
  required String fileName,
}) async {
  final source = File(_projectPath(sourcePath));
  if (!source.existsSync()) {
    throw StateError('Runtime asset is missing: ${source.path}');
  }
  final target = File(_projectPath(_androidRuntimeJniRoot, abi, fileName));
  target.parent.createSync(recursive: true);
  await source.copy(target.path);
}

String _buildNaiveProxyStamp() {
  final lines = <String>[
    naiveProxyPinnedReleaseTag,
    ...naiveProxyReleaseAssets.values.map(
      (asset) => '${asset.abi}:${asset.apkName}:${asset.apkSha256}',
    ),
  ];
  return lines.join('\n');
}

Future<void> _syncByedpiAssets() async {
  final stamp = File(_projectPath(_byedpiStampFile));
  final expectedStamp = _buildByedpiStamp();
  final assetFilesExist = await _byedpiAssetsMatchDigests(stamp, expectedStamp);

  if (assetFilesExist) {
    return;
  }

  final sourceDir = await _prepareByedpiSource();
  for (final patch in [
    'byedpi-android-ifaddrs.patch',
    'byedpi-socks-auth.patch',
  ]) {
    final patchFile = _projectPath('tool', 'patches', patch);
    // The cached source may already carry this patch from a previous ABI build.
    final reverseCheck = await Process.run('git', [
      'apply',
      '--reverse',
      '--check',
      patchFile,
    ], workingDirectory: sourceDir.path);
    if (reverseCheck.exitCode == 0) continue;
    await _exec(
      ['git', 'apply', '--check', patchFile],
      workingDirectory: sourceDir.path,
      name: 'check $patch',
    );
    await _exec(
      ['git', 'apply', patchFile],
      workingDirectory: sourceDir.path,
      name: 'apply $patch',
    );
  }
  final targetRoot = Directory(_projectPath(byedpiBundledAssetRoot));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  final ndkBin = _resolveNdkBinDir();
  for (final asset in byedpiReleaseAssets.values) {
    final arch = _androidArches[asset.cliArch];
    if (arch == null) {
      throw StateError('Unknown byedpi Android arch ${asset.cliArch}');
    }
    final target = File(_projectPath(asset.bundledAssetPath));
    target.parent.createSync(recursive: true);
    if (target.existsSync()) {
      await target.delete();
    }
    await _exec(
      ['make', 'clean'],
      workingDirectory: sourceDir.path,
      name: 'clean byedpi Android ${asset.abi}',
    );
    await _exec(
      ['make', 'CC=${_join(ndkBin.path, arch.toolchain)}', 'LDFLAGS=-ldl'],
      workingDirectory: sourceDir.path,
      name: 'build byedpi Android ${asset.abi}',
    );
    await File(_join(sourceDir.path, byedpiExecutableFileName))
        .copy(target.path);
    final digest = sha256.convert(await target.readAsBytes()).toString();
    if (digest != asset.sha256) {
      throw StateError(
        'ByeDPI ${asset.abi} digest mismatch: '
        'expected ${asset.sha256}, got $digest',
      );
    }
  }

  stamp.parent.createSync(recursive: true);
  await stamp.writeAsString(expectedStamp, flush: true);
}

Future<bool> _byedpiAssetsMatchDigests(
  File stamp,
  String expectedStamp,
) async {
  if (!stamp.existsSync()) return false;
  final rows = (await stamp.readAsLines()).toSet();
  if (!rows.containsAll(expectedStamp.split('\n'))) return false;
  for (final asset in byedpiReleaseAssets.values) {
    final file = File(_projectPath(asset.bundledAssetPath));
    if (!file.existsSync() ||
        sha256.convert(await file.readAsBytes()).toString() !=
            asset.sha256) {
      return false;
    }
  }
  return true;
}

Future<Directory> _prepareByedpiSource() async {
  final override = Platform.environment['BYEDPI_SOURCE_DIR'];
  if (override != null && override.trim().isNotEmpty) {
    final sourceDir = Directory(override.trim());
    if (!sourceDir.existsSync()) {
      throw StateError('BYEDPI_SOURCE_DIR does not exist: ${sourceDir.path}');
    }
    await _exec(
      ['git', 'checkout', '--detach', byedpiPinnedCommit],
      workingDirectory: sourceDir.path,
      name: 'checkout byedpi pinned commit',
    );
    return sourceDir;
  }

  final cacheDir = Directory(_projectPath('.dart_tool', 'byedpi-source'));
  if (!Directory(_join(cacheDir.path, '.git')).existsSync()) {
    if (cacheDir.existsSync()) {
      await cacheDir.delete(recursive: true);
    }
    await cacheDir.parent.create(recursive: true);
    await _exec(
      ['git', 'clone', byedpiSourceRepository, cacheDir.path],
      name: 'clone byedpi source',
    );
  }
  await _exec(
    ['git', 'fetch', '--depth', '1', 'origin', byedpiPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'fetch byedpi pinned commit',
  );
  await _exec(
    ['git', 'checkout', '--detach', byedpiPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'checkout byedpi pinned commit',
  );
  return cacheDir;
}

String _buildByedpiStamp() {
  final lines = <String>[
    byedpiPinnedReleaseTag,
    byedpiSourceRepository,
    for (final patch in [
      'byedpi-android-ifaddrs.patch',
      'byedpi-socks-auth.patch',
    ])
      sha256.convert(File(_projectPath('tool', 'patches', patch))
          .readAsBytesSync()).toString(),
    'ndk:28.0.13004108',
    'LDFLAGS=-ldl',
    ...byedpiReleaseAssets.values.map(
      (asset) => '${asset.abi}:${asset.cliArch}:${asset.sha256}',
    ),
  ];
  return lines.join('\n');
}

/// Rebuilds stale OlcRTC assets with the pinned toolchain and verifies each ABI.
Future<void> _syncOlcRtcAssets() async {
  final stamp = File(_projectPath(_olcRtcStampFile));
  final expectedStamp = _buildOlcRtcStamp();
  final assetFilesMatch = await _olcRtcAssetsMatchDigests();

  if (assetFilesMatch &&
      stamp.existsSync() &&
      (await stamp.readAsString()).trim() == expectedStamp) {
    return;
  }

  final goExecutable = Platform.environment['FLCLASHM_OLCRTC_GO'] ?? 'go';
  await _requireGoVersion(
    olcRtcPinnedGoVersion,
    executable: goExecutable,
    requireUnpatched: true,
  );
  final sourceDir = await _prepareOlcRtcSource();
  final targetRoot = Directory(_projectPath(olcRtcBundledAssetRoot));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  final ndkBin = _resolveNdkBinDir();
  for (final asset in olcRtcReleaseAssets.values) {
    final arch = _androidArches[asset.cliArch];
    if (arch == null) {
      throw StateError('Unknown olcrtc Android arch ${asset.cliArch}');
    }

    final target = File(_projectPath(asset.bundledAssetPath));
    target.parent.createSync(recursive: true);
    if (target.existsSync()) {
      await target.delete();
    }

    final env = <String, String>{
      ...Platform.environment,
      'GOOS': 'android',
      'GOARCH': asset.goArch,
      'CGO_ENABLED': '1',
      'CC': _join(ndkBin.path, arch.toolchain),
    };
    if (asset.goArm != null) {
      env['GOARM'] = asset.goArm!;
    }

    await _exec(
      [
        goExecutable,
        'build',
        '-buildvcs=false',
        '-trimpath',
        '-modfile=${_projectPath('tool', 'runtime_go_modules', 'olcrtc.mod')}',
        '-ldflags=-s -w -checklinkname=0 -buildid=',
        '-o',
        target.path,
        './cmd/olcrtc',
      ],
      environment: env,
      workingDirectory: sourceDir.path,
      name: 'build olcrtc Android ${asset.abi}',
    );

    final digest = sha256.convert(await target.readAsBytes()).toString();
    if (digest != asset.sha256) {
      throw StateError(
        'olcrtc ${asset.abi} digest mismatch: '
        'expected ${asset.sha256}, got $digest',
      );
    }
  }

  stamp.parent.createSync(recursive: true);
  await stamp.writeAsString(expectedStamp, flush: true);
}

Future<void> _syncStormDnsAssets() async {
  final stamp = File(_projectPath(_stormDnsStampFile));
  final expectedStamp = _buildStormDnsStamp();
  final assetFilesMatch = await _stormDnsAssetsMatchDigests();

  if (assetFilesMatch &&
      stamp.existsSync() &&
      (await stamp.readAsString()).trim() == expectedStamp) {
    return;
  }

  final sourceDir = await _prepareStormDnsSource();
  await _requireGoVersion(stormDnsPinnedGoVersion);
  final targetRoot = Directory(_projectPath(stormDnsBundledAssetRoot));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  final ndkBin = _resolveNdkBinDir();
  for (final asset in stormDnsReleaseAssets.values) {
    final arch = _androidArches[asset.cliArch];
    if (arch == null) {
      throw StateError('Unknown stormdns Android arch ${asset.cliArch}');
    }

    final target = File(_projectPath(asset.bundledAssetPath));
    target.parent.createSync(recursive: true);
    if (target.existsSync()) {
      await target.delete();
    }

    final env = <String, String>{
      ...Platform.environment,
      'GOOS': 'android',
      'GOARCH': asset.goArch,
      'CGO_ENABLED': '1',
      'CC': _join(ndkBin.path, arch.toolchain),
    };
    if (asset.goArm != null) {
      env['GOARM'] = asset.goArm!;
    }

    await _exec(
      [
        'go',
        'build',
        '-trimpath',
        '-modfile=${_projectPath('tool', 'runtime_go_modules', 'stormdns.mod')}',
        '-ldflags=-s -w',
        '-o',
        target.path,
        './cmd/client',
      ],
      environment: env,
      workingDirectory: sourceDir.path,
      name: 'build stormdns Android ${asset.abi}',
    );

    final digest = sha256.convert(await target.readAsBytes()).toString();
    if (digest != asset.sha256) {
      throw StateError(
        'stormdns ${asset.abi} digest mismatch: '
        'expected ${asset.sha256}, got $digest',
      );
    }
  }

  stamp.parent.createSync(recursive: true);
  await stamp.writeAsString('$expectedStamp\n', flush: true);
}

Future<bool> _stormDnsAssetsMatchDigests() async {
  for (final asset in stormDnsReleaseAssets.values) {
    final file = File(_projectPath(asset.bundledAssetPath));
    if (!file.existsSync()) {
      return false;
    }
    final digest = sha256.convert(await file.readAsBytes()).toString();
    if (digest != asset.sha256) {
      return false;
    }
  }
  return true;
}

Future<Directory> _prepareStormDnsSource() async {
  final override = Platform.environment['STORMDNS_SOURCE_DIR'];
  if (override != null && override.trim().isNotEmpty) {
    final sourceDir = Directory(override.trim());
    if (!sourceDir.existsSync()) {
      throw StateError('STORMDNS_SOURCE_DIR does not exist: ${sourceDir.path}');
    }
    await _exec(
      ['git', 'checkout', '--detach', stormDnsPinnedCommit],
      workingDirectory: sourceDir.path,
      name: 'checkout stormdns pinned commit',
    );
    return sourceDir;
  }

  final cacheDir = Directory(_projectPath('.dart_tool', 'stormdns-source'));
  if (!Directory(_join(cacheDir.path, '.git')).existsSync()) {
    if (cacheDir.existsSync()) {
      await cacheDir.delete(recursive: true);
    }
    await cacheDir.parent.create(recursive: true);
    await _exec(
      ['git', 'clone', stormDnsSourceRepository, cacheDir.path],
      name: 'clone stormdns source',
    );
  }

  await _exec(
    ['git', 'fetch', '--depth', '1', 'origin', stormDnsPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'fetch stormdns pinned commit',
  );
  await _exec(
    ['git', 'checkout', '--detach', stormDnsPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'checkout stormdns pinned commit',
  );
  return cacheDir;
}

Future<void> _syncQwdttAssets() async {
  final stamp = File(_projectPath(_qwdttStampFile));
  final expectedStamp = _buildQwdttStamp();
  final assetFilesMatch = await _qwdttAssetsMatchDigests();

  if (assetFilesMatch &&
      stamp.existsSync() &&
      (await stamp.readAsString()).trim() == expectedStamp) {
    return;
  }

  final goExecutable =
      Platform.environment['FLCLASHM_QWDTT_GO'] ??
      Platform.environment['FLCLASHM_OLCRTC_GO'] ??
      'go';
  final sourceDir = await _prepareQwdttSource();
  await _requireGoVersion(
    qwdttPinnedGoVersion,
    executable: goExecutable,
    requireUnpatched: true,
  );
  final targetRoot = Directory(_projectPath(qwdttBundledAssetRoot));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  final ndkBin = _resolveNdkBinDir();
  for (final asset in qwdttReleaseAssets.values) {
    final arch = _androidArches[asset.cliArch];
    if (arch == null) {
      throw StateError('Unknown qwdtt Android arch ${asset.cliArch}');
    }

    final target = File(_projectPath(asset.bundledAssetPath));
    target.parent.createSync(recursive: true);
    if (target.existsSync()) {
      await target.delete();
    }

    final env = <String, String>{
      ...Platform.environment,
      'GOOS': 'android',
      'GOARCH': asset.goArch,
      'CGO_ENABLED': '1',
      'CC': _join(ndkBin.path, arch.toolchain),
    };
    if (asset.goArm != null) {
      env['GOARM'] = asset.goArm!;
    }

    await _exec(
      [
        goExecutable,
        'build',
        '-buildvcs=false',
        '-trimpath',
        '-ldflags=-s -w -buildid= -checklinkname=0',
        '-o',
        target.path,
        '.',
      ],
      environment: env,
      workingDirectory: _join(sourceDir.path, 'go_client'),
      name: 'build qwdtt Android ${asset.abi}',
    );

    final digest = sha256.convert(await target.readAsBytes()).toString();
    if (digest != asset.sha256) {
      throw StateError(
        'qwdtt ${asset.abi} digest mismatch: '
        'expected ${asset.sha256}, got $digest',
      );
    }
  }

  stamp.parent.createSync(recursive: true);
  await stamp.writeAsString('$expectedStamp\n', flush: true);
}

Future<bool> _qwdttAssetsMatchDigests() async {
  for (final asset in qwdttReleaseAssets.values) {
    final file = File(_projectPath(asset.bundledAssetPath));
    if (!file.existsSync()) {
      return false;
    }
    final digest = sha256.convert(await file.readAsBytes()).toString();
    if (digest != asset.sha256) {
      return false;
    }
  }
  return true;
}

Future<Directory> _prepareQwdttSource() async {
  final override = Platform.environment['QWDTT_SOURCE_DIR'];
  if (override != null && override.trim().isNotEmpty) {
    final sourceDir = Directory(override.trim());
    if (!sourceDir.existsSync()) {
      throw StateError('QWDTT_SOURCE_DIR does not exist: ${sourceDir.path}');
    }
    await _exec(
      ['git', 'checkout', '--detach', qwdttPinnedCommit],
      workingDirectory: sourceDir.path,
      name: 'checkout qwdtt pinned commit',
    );
    return sourceDir;
  }

  final cacheDir = Directory(_projectPath('.dart_tool', 'qwdtt-source'));
  if (!Directory(_join(cacheDir.path, '.git')).existsSync()) {
    if (cacheDir.existsSync()) {
      await cacheDir.delete(recursive: true);
    }
    await cacheDir.parent.create(recursive: true);
    await _exec(
      ['git', 'clone', qwdttSourceRepository, cacheDir.path],
      name: 'clone qwdtt source',
    );
  }

  await _exec(
    ['git', 'fetch', '--depth', '1', 'origin', qwdttPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'fetch qwdtt pinned commit',
  );
  await _exec(
    ['git', 'checkout', '--detach', qwdttPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'checkout qwdtt pinned commit',
  );
  return cacheDir;
}

String _buildQwdttStamp() {
  final lines = <String>[
    qwdttPinnedReleaseTag,
    qwdttSourceRepository,
    qwdttPinnedGoVersion,
    'ndk-$qwdttPinnedNdkVersion',
    ...qwdttReleaseAssets.values.map(
      (asset) =>
          '${asset.abi}:${asset.goArch}:${asset.goArm ?? ''}:${asset.sha256}',
    ),
  ];
  return lines.join('\n');
}

Future<void> _syncSoarAssets() async {
  _verifySoarWrapperModulePin();
  final stamp = File(_projectPath(_soarStampFile));
  final expectedStamp = _buildSoarStamp();
  final assetFilesMatch = await _soarAssetsMatchDigests();

  if (assetFilesMatch &&
      stamp.existsSync() &&
      (await stamp.readAsString()).trim() == expectedStamp) {
    return;
  }

  final goExecutable =
      Platform.environment['FLCLASHM_SOAR_GO'] ??
      Platform.environment['FLCLASHM_OLCRTC_GO'] ??
      'go';
  await _requireGoVersion(
    soarPinnedGoVersion,
    executable: goExecutable,
    requireUnpatched: true,
  );
  final targetRoot = Directory(_projectPath(soarBundledAssetRoot));
  if (!targetRoot.existsSync()) {
    targetRoot.createSync(recursive: true);
  }

  final ndkBin = _resolveNdkBinDir();
  final wrapperDir = _projectPath('tool', 'soar_client');
  for (final asset in soarReleaseAssets.values) {
    final arch = _androidArches[asset.cliArch];
    if (arch == null) {
      throw StateError('Unknown soar Android arch ${asset.cliArch}');
    }

    final target = File(_projectPath(asset.bundledAssetPath));
    target.parent.createSync(recursive: true);
    if (target.existsSync()) {
      await target.delete();
    }

    final env = <String, String>{
      ...Platform.environment,
      'GOOS': 'android',
      'GOARCH': asset.goArch,
      'CGO_ENABLED': '1',
      'CC': _join(ndkBin.path, arch.toolchain),
    };
    if (asset.goArm != null) {
      env['GOARM'] = asset.goArm!;
    }

    await _exec(
      [
        goExecutable,
        'build',
        '-buildvcs=false',
        '-trimpath',
        '-ldflags=-s -w -buildid=',
        '-o',
        target.path,
        '.',
      ],
      environment: env,
      workingDirectory: wrapperDir,
      name: 'build soar Android ${asset.abi}',
    );

    final digest = sha256.convert(await target.readAsBytes()).toString();
    if (digest != asset.sha256) {
      throw StateError(
        'soar ${asset.abi} digest mismatch: '
        'expected ${asset.sha256}, got $digest',
      );
    }
  }

  stamp.parent.createSync(recursive: true);
  await stamp.writeAsString('$expectedStamp\n', flush: true);
}

void _verifySoarWrapperModulePin() {
  final goMod = File(_projectPath('tool', 'soar_client', 'go.mod'));
  final contents = goMod.readAsStringSync();
  final shortCommit = soarPinnedCommit.substring(0, 12);
  final match = RegExp(
    r'^\s*(?:require\s+)?github\.com/getlantern/soar\s+\S+-([0-9a-f]{12})\b',
    multiLine: true,
  ).firstMatch(contents);
  if (match == null || match.group(1) != shortCommit) {
    throw StateError(
      'tool/soar_client/go.mod soar pin (${match?.group(1) ?? 'missing'}) '
      'does not match soarPinnedCommit ($shortCommit) in '
      'lib/product/runtime/soar_release.dart',
    );
  }
}

Future<bool> _soarAssetsMatchDigests() async {
  for (final asset in soarReleaseAssets.values) {
    final file = File(_projectPath(asset.bundledAssetPath));
    if (!file.existsSync()) {
      return false;
    }
    final digest = sha256.convert(await file.readAsBytes()).toString();
    if (digest != asset.sha256) {
      return false;
    }
  }
  return true;
}

String _buildSoarStamp() {
  final lines = <String>[
    soarPinnedReleaseTag,
    soarSourceRepository,
    soarPinnedGoVersion,
    'toolchain:official',
    'buildid=none',
    'buildvcs=false',
    'ndk-$soarPinnedNdkVersion',
    'wrapper:${_soarWrapperDigest()}',
    ...soarReleaseAssets.values.map(
      (asset) =>
          '${asset.abi}:${asset.goArch}:${asset.goArm ?? ''}:${asset.sha256}',
    ),
  ];
  return lines.join('\n');
}

String _soarWrapperDigest() {
  final dir = Directory(_projectPath('tool', 'soar_client'));
  final files = dir
      .listSync()
      .whereType<File>()
      .where((file) {
        final name = _basename(file.path);
        return name == 'go.mod' ||
            name == 'go.sum' ||
            (name.endsWith('.go') && !name.endsWith('_test.go'));
      })
      .toList()
    ..sort((a, b) => _basename(a.path).compareTo(_basename(b.path)));
  final bytes = BytesBuilder();
  for (final file in files) {
    bytes
      ..add(utf8.encode(_basename(file.path)))
      ..addByte(0)
      ..add(file.readAsBytesSync())
      ..addByte(0);
  }
  return sha256.convert(bytes.takeBytes()).toString();
}

String _buildStormDnsStamp() {
  final lines = <String>[
    stormDnsPinnedReleaseTag,
    stormDnsSourceRepository,
    stormDnsPinnedGoVersion,
    'ndk-$stormDnsPinnedNdkVersion',
    'modules:${_runtimeGoModuleDigest('stormdns')}',
    ...stormDnsReleaseAssets.values.map(
      (asset) => '${asset.abi}:${asset.goArch}:${asset.goArm ?? ''}',
    ),
  ];
  return lines.join('\n');
}

Future<bool> _olcRtcAssetsMatchDigests() async {
  for (final asset in olcRtcReleaseAssets.values) {
    final file = File(_projectPath(asset.bundledAssetPath));
    if (!file.existsSync()) {
      return false;
    }
    final digest = sha256.convert(await file.readAsBytes()).toString();
    if (digest != asset.sha256) {
      return false;
    }
  }
  return true;
}

/// Checks out the pinned source, including a repository change in an old cache.
Future<Directory> _prepareOlcRtcSource() async {
  final override = Platform.environment['OLCRTC_SOURCE_DIR'];
  if (override != null && override.trim().isNotEmpty) {
    final sourceDir = Directory(override.trim());
    if (!sourceDir.existsSync()) {
      throw StateError('OLCRTC_SOURCE_DIR does not exist: ${sourceDir.path}');
    }
    await _exec(
      ['git', 'checkout', '--detach', olcRtcPinnedCommit],
      workingDirectory: sourceDir.path,
      name: 'checkout olcrtc pinned commit',
    );
    return sourceDir;
  }

  final cacheDir = Directory(_projectPath('.dart_tool', 'olcrtc-source'));
  if (!Directory(_join(cacheDir.path, '.git')).existsSync()) {
    if (cacheDir.existsSync()) {
      await cacheDir.delete(recursive: true);
    }
    await cacheDir.parent.create(recursive: true);
    await _exec(
      ['git', 'clone', olcRtcSourceRepository, cacheDir.path],
      name: 'clone olcrtc source',
    );
  }

  await _exec(
    ['git', 'remote', 'set-url', 'origin', olcRtcSourceRepository],
    workingDirectory: cacheDir.path,
    name: 'update olcrtc source repository',
  );
  await _exec(
    ['git', 'fetch', '--depth', '1', 'origin', olcRtcPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'fetch olcrtc pinned commit',
  );
  await _exec(
    ['git', 'checkout', '--detach', olcRtcPinnedCommit],
    workingDirectory: cacheDir.path,
    name: 'checkout olcrtc pinned commit',
  );
  return cacheDir;
}

/// Records the source, modules, toolchain and flags that invalidate cached assets.
String _buildOlcRtcStamp() {
  final lines = <String>[
    olcRtcPinnedReleaseTag,
    olcRtcSourceRepository,
    olcRtcPinnedGoVersion,
    'toolchain:official',
    'buildid=none',
    'buildvcs=false',
    'ndk-$olcRtcPinnedNdkVersion',
    'modules:${_runtimeGoModuleDigest('olcrtc')}',
    ...olcRtcReleaseAssets.values.map(
      (asset) => '${asset.abi}:${asset.goArch}:${asset.goArm ?? ''}',
    ),
  ];
  return lines.join('\n');
}

String _runtimeGoModuleDigest(String runtime) {
  final bytes = BytesBuilder();
  for (final extension in const ['mod', 'sum']) {
    bytes.add(File(_projectPath(
      'tool', 'runtime_go_modules', '$runtime.$extension',
    )).readAsBytesSync());
  }
  return sha256.convert(bytes.takeBytes()).toString();
}

/// Checks the selected Go version and optionally rejects nixpkgs source patches.
Future<void> _requireGoVersion(
  String expectedVersion, {
  String executable = 'go',
  bool requireUnpatched = false,
}) async {
  const arguments = ['env', 'GOVERSION', 'GOROOT'];
  final result = await Process.run(executable, arguments, runInShell: true);
  if (result.exitCode != 0) {
    throw ProcessException(
      executable,
      arguments,
      'unable to read Go version: ${result.stderr}',
      result.exitCode,
    );
  }
  final values = result.stdout.toString().trim().split('\n');
  final actualVersion = values.first.trim();
  if (actualVersion != expectedVersion) {
    throw StateError(
      'Runtime must be built with $expectedVersion; found $actualVersion.',
    );
  }
  if (requireUnpatched) {
    final goRoot = values.last.trim();
    // nixpkgs patches these files even when GOVERSION matches the official Go
    // release. Check source contents: an untouched official archive may itself
    // be stored in /nix/store by the development flake.
    for (final path in const [
      'net/port_unix.go',
      'net/lookup_unix.go',
      'mime/type_unix.go',
    ]) {
      final source = File(_join(goRoot, 'src', path));
      if (!source.existsSync() ||
          (await source.readAsString()).contains('/nix/store/')) {
        throw StateError(
          'OlcRTC requires the official, unpatched $expectedVersion toolchain. '
          'Set FLCLASHM_OLCRTC_GO to its go executable '
          '(nix develop sets it automatically).',
        );
      }
    }
  }
}

Future<Uint8List> _downloadBytes(Uri uri) async {
  final client = HttpClient()
    ..findProxy = HttpClient.findProxyFromEnvironment;
  try {
    final request = await client.getUrl(uri);
    final response = await request.close();
    if (response.statusCode != HttpStatus.ok) {
      throw HttpException(
        'Unexpected HTTP ${response.statusCode} for $uri',
        uri: uri,
      );
    }

    final bytes = BytesBuilder(copy: false);
    await response.forEach(bytes.add);
    return bytes.takeBytes();
  } finally {
    client.close(force: true);
  }
}

Map<String, String> _buildFlutterEnvironment() {
  final env = <String, String>{...Platform.environment};
  final aapt2Override = _resolveNixAapt2Override();
  if (aapt2Override == null) {
    return env;
  }

  const aapt2Property = 'android.aapt2FromMavenOverride=';
  final existingGradleOpts = env['GRADLE_OPTS']?.trim();
  if (existingGradleOpts != null &&
      existingGradleOpts.contains(aapt2Property)) {
    return env;
  }

  final overrideOption =
      '-Dorg.gradle.project.android.aapt2FromMavenOverride=$aapt2Override';
  env['GRADLE_OPTS'] =
      (existingGradleOpts == null || existingGradleOpts.isEmpty)
          ? overrideOption
          : '$existingGradleOpts $overrideOption';
  stdout.writeln('use NixOS aapt2 override: $aapt2Override');
  return env;
}

String? _resolveNixAapt2Override() {
  if (!Platform.isLinux || !File('/etc/NIXOS').existsSync()) {
    return null;
  }

  final sdkRoot = Platform.environment['ANDROID_SDK_ROOT'] ??
      Platform.environment['ANDROID_HOME'];
  if (sdkRoot == null || sdkRoot.isEmpty) {
    return null;
  }

  final buildToolsDir = Directory(_join(sdkRoot, 'build-tools'));
  if (!buildToolsDir.existsSync()) {
    return null;
  }

  final candidates = buildToolsDir
      .listSync()
      .whereType<Directory>()
      .map((dir) => File(_join(dir.path, 'aapt2')))
      .where((file) => file.existsSync())
      .toList()
    ..sort((a, b) => _compareVersionPath(a.parent.path, b.parent.path));
  return candidates.isEmpty ? null : candidates.last.path;
}

int _compareVersionPath(String left, String right) {
  final leftParts = _basename(left)
      .split('.')
      .map((part) => int.tryParse(part) ?? 0)
      .toList();
  final rightParts = _basename(right)
      .split('.')
      .map((part) => int.tryParse(part) ?? 0)
      .toList();
  final length = leftParts.length > rightParts.length
      ? leftParts.length
      : rightParts.length;
  for (var i = 0; i < length; i++) {
    final diff = (i < leftParts.length ? leftParts[i] : 0) -
        (i < rightParts.length ? rightParts[i] : 0);
    if (diff != 0) {
      return diff;
    }
  }
  return 0;
}

Future<void> _exec(
  List<String> command, {
  required String name,
  String? workingDirectory,
  Map<String, String>? environment,
}) async {
  print('run $name');
  final process = await Process.start(
    command.first,
    command.sublist(1),
    workingDirectory: workingDirectory,
    environment: environment,
    runInShell: true,
  );

  await Future.wait([
    stdout.addStream(process.stdout),
    stderr.addStream(process.stderr),
  ]);
  final exitCode = await process.exitCode;
  if (exitCode != 0) {
    throw ProcessException(
        command.first, command.sublist(1), '$name failed', exitCode);
  }
}

String _join(
  String first, [
  String? second,
  String? third,
  String? fourth,
  String? fifth,
  String? sixth,
]) {
  final parts = [first, second, third, fourth, fifth, sixth]
      .whereType<String>()
      .where((part) => part.isNotEmpty)
      .toList();
  return parts.join(Platform.pathSeparator);
}

String _projectPath(
  String first, [
  String? second,
  String? third,
  String? fourth,
  String? fifth,
  String? sixth,
]) =>
    _join(
      _join(_projectRoot, first, second, third, fourth, fifth),
      sixth,
    );

String _basename(String path) {
  final normalized = path.replaceAll(r'\', '/');
  final parts = normalized.split('/');
  return parts.isEmpty ? path : parts.last;
}

class CommandArgs {
  const CommandArgs({
    required this.target,
    this.arch,
    this.env = 'pre',
    this.out = 'app',
  });

  final String target;
  final String? arch;
  final String env;
  final String out;
}
