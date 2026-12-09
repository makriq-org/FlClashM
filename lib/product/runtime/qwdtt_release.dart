const qwdttPinnedCommit = '9018815fbf06621002787cffcbef3362296158e5';
const qwdttPinnedReleaseTag = 'git-$qwdttPinnedCommit';
const qwdttPinnedGoVersion = 'go1.27.3';
const qwdttPinnedNdkVersion = '28.0.13004108';
const qwdttSourceRepository = 'https://github.com/makriq-org/qwdtt.git';
const qwdttBundledAssetRoot = 'assets/runtimes/qwdtt/android';
const qwdttAndroidNativeLibraryFileName = 'libflclashm_qwdtt.so';

class QwdttReleaseAsset {
  const QwdttReleaseAsset({
    required this.abi,
    required this.cliArch,
    required this.goArch,
    required this.sha256,
    this.goArm,
  });

  final String abi;
  final String cliArch;
  final String goArch;
  final String? goArm;
  final String sha256;

  String get bundledAssetPath => '$qwdttBundledAssetRoot/$abi/qwdtt.bin';
}

const qwdttReleaseAssets = <String, QwdttReleaseAsset>{
  'armeabi-v7a': QwdttReleaseAsset(
    abi: 'armeabi-v7a',
    cliArch: 'arm',
    goArch: 'arm',
    goArm: '7',
    sha256: 'c8234367cd5a9613b43fb356f6a3d589f403e23361392c82856ed08271da3b51',
  ),
  'arm64-v8a': QwdttReleaseAsset(
    abi: 'arm64-v8a',
    cliArch: 'arm64',
    goArch: 'arm64',
    sha256: '857a05775b84efb0312893fa2a84a9a2bc9272490f82ff4c4dff21860208bf0f',
  ),
  'x86_64': QwdttReleaseAsset(
    abi: 'x86_64',
    cliArch: 'amd64',
    goArch: 'amd64',
    sha256: '8fef8e3fd931f1ad5626bfaa998021c5ea897ba22d188aaec6bbea8f850600aa',
  ),
};
