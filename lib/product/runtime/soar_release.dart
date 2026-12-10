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
    sha256: '80c19351a85c9b8d719a9528fd6399246d4676ecd18946fc50528b3410b1397d',
  ),
  'arm64-v8a': SoarReleaseAsset(
    abi: 'arm64-v8a',
    cliArch: 'arm64',
    goArch: 'arm64',
    sha256: '1c3548fd4ee075639ed766b77c2d3ebab46389401e5abad9cce549acbee81cea',
  ),
  'x86_64': SoarReleaseAsset(
    abi: 'x86_64',
    cliArch: 'amd64',
    goArch: 'amd64',
    sha256: 'f0efcd91856deeb512d2a3180e58952bdb0bab795dbcba3eadd4f0833cb0a6b7',
  ),
};
