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
    sha256: 'fa52f74e17a0cd7077ea5ff84fb01cc4646783d7c23d337ae34d86a870dd1d83',
  ),
  'arm64-v8a': SoarReleaseAsset(
    abi: 'arm64-v8a',
    cliArch: 'arm64',
    goArch: 'arm64',
    sha256: '7e6f5b6a741ee5d6d8bf98b2af28eb50eebfb6fbe3c5ff718c72cb13c78e7cac',
  ),
  'x86_64': SoarReleaseAsset(
    abi: 'x86_64',
    cliArch: 'amd64',
    goArch: 'amd64',
    sha256: '74dc5ed7d85ce29a88f5eefb14f21828c33f1089bd475759baab87ff96b589cb',
  ),
};
