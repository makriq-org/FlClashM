const soarPinnedCommit = '8e947a7733796954418fbc0027d6f81ea8ec71fb';
const soarPinnedReleaseTag = 'git-$soarPinnedCommit';
const soarPinnedGoVersion = 'go1.27.3';
const soarPinnedNdkVersion = '28.0.13004108';
const soarSourceRepository = 'https://github.com/getlantern/soar.git';
const soarBundledAssetRoot = 'assets/runtimes/soar/android';
const soarAndroidNativeLibraryFileName = 'libflclashm_soar.so';

class SoarReleaseAsset {
  const SoarReleaseAsset({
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

  String get bundledAssetPath => '$soarBundledAssetRoot/$abi/soar.bin';
}

const soarReleaseAssets = <String, SoarReleaseAsset>{
  'armeabi-v7a': SoarReleaseAsset(
    abi: 'armeabi-v7a',
    cliArch: 'arm',
    goArch: 'arm',
    goArm: '7',
    sha256: 'eeddf484858038afa4eab5c00f75251bde7442a8fced8c5e3b42f390f7c91ff0',
  ),
  'arm64-v8a': SoarReleaseAsset(
    abi: 'arm64-v8a',
    cliArch: 'arm64',
    goArch: 'arm64',
    sha256: '8c1f065b8af5d43db50cffe9fd9309a97436121f60f43c3a0a32df72200680fb',
  ),
  'x86_64': SoarReleaseAsset(
    abi: 'x86_64',
    cliArch: 'amd64',
    goArch: 'amd64',
    sha256: '8ea2ab694ec8f5babf58260010ed46e3f288f39b6e213a085313a9d31a2426e1',
  ),
};
