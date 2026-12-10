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
    sha256: '1ec49a80a7404117846a32f7a65136486d3e864c34fc3f45bf18edb7bc875bb3',
  ),
  'arm64-v8a': SoarReleaseAsset(
    abi: 'arm64-v8a',
    cliArch: 'arm64',
    goArch: 'arm64',
    sha256: '5aa19665232d454fd1b18f41428d3caf85bef708c422c80b65478ca4887ccc6e',
  ),
  'x86_64': SoarReleaseAsset(
    abi: 'x86_64',
    cliArch: 'amd64',
    goArch: 'amd64',
    sha256: 'c49666214bf4df74efbb2e82a77d6219efd84d7d1cfb755a28c8691476a401dc',
  ),
};
