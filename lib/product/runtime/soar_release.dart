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
    sha256: 'b6344d621afa7e0e03a5036f9a1443f74d6af7e7ff894a8ccd0b8a5f7ab8ce8c',
  ),
  'arm64-v8a': SoarReleaseAsset(
    abi: 'arm64-v8a',
    cliArch: 'arm64',
    goArch: 'arm64',
    sha256: 'fe79997503d2023702c28ad6df6cf5fd25a8468d3a6edbd131a5b3009d26b18b',
  ),
  'x86_64': SoarReleaseAsset(
    abi: 'x86_64',
    cliArch: 'amd64',
    goArch: 'amd64',
    sha256: '1063ce1c8d5d956d6ca62366ed5e38525bae80d717aff0011469e721d2083d97',
  ),
};
