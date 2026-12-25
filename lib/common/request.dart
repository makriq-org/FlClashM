import 'dart:async';

import '../clash/lib.dart';

import 'dart:convert';
import 'dart:io';
import 'dart:math' show min;
import 'dart:typed_data';

import 'package:dio/dio.dart';
import 'package:dio/io.dart';
import 'package:flclashx/common/common.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/state.dart';
import 'package:flutter/foundation.dart' show compute, visibleForTesting;

class Request {
  late final Dio dio;
  late final Dio _clashDio;
  String? userAgent;

  ProviderReader? _read;

  void attach(ProviderReader read) {
    _read = read;
  }

  Request() {
    dio = Dio(BaseOptions(headers: {'User-Agent': browserUa}));
    _clashDio = Dio();
    _clashDio.httpClientAdapter = IOHttpClientAdapter(
      createHttpClient: () {
        final client = HttpClient();
        client.findProxy = (Uri uri) {
          client.userAgent = globalState.ua;
          final read = _read;
          if (read == null) {
            return 'DIRECT';
          }
          return FlClashHttpOverrides.findProxyForReader(read, uri);
        };
        return client;
      },
    );
  }

  Future<Response<T>> _download<T>(
    String url,
    ResponseType responseType, {
    Duration timeout = downloadTimeoutDuration,
    Map<String, String> headers = const {},
  }) {
    final target = downloadTarget(url);
    final cancelToken = CancelToken();
    var oversized = false;
    return _clashDio
        .getUri<T>(
          target.uri,
          options: Options(
            responseType: responseType,
            headers: {...headers, ...target.headers},
            validateStatus: tunnelDownloadOptions.validateStatus,
          ),
          cancelToken: cancelToken,
          onReceiveProgress: (received, total) {
            if (received > maxDownloadBytes || total > maxDownloadBytes) {
              oversized = true;
              cancelToken.cancel();
            }
          },
        )
        .catchError(
          (Object _) =>
              throw MessageException(currentAppLocalizations.fileTooLarge),
          test: (_) => oversized,
        )
        .timeout(
          timeout,
          onTimeout: () {
            cancelToken.cancel();
            throw DioException.receiveTimeout(
              timeout: timeout,
              requestOptions: RequestOptions(path: url),
            );
          },
        );
  }

  Future<Response<Uint8List>> getFileResponseForUrl(
    String url, {
    Duration timeout = downloadTimeoutDuration,
    Map<String, String> headers = const {},
  }) async {
    try {
      return await _download<Uint8List>(
        url,
        ResponseType.bytes,
        timeout: timeout,
        headers: headers,
      );
    } catch (e) {
      commonPrint.log(
        'getFileResponseForUrl error ${compactError(e)}',
        logLevel: LogLevel.warning,
      );
      rethrow;
    }
  }

  /// Один ответ без следования редиректам и без чтения сверх [maxBytes].
  /// Нужен подписанным документам: следующий адрес цепочки проверяет
  /// вызывающий, а не Dio.
  Future<Response<Uint8List>> getBoundedResponseForUrl(
    String url, {
    required int maxBytes,
    Duration timeout = downloadTimeoutDuration,
  }) async {
    if (maxBytes <= 0) {
      throw ArgumentError.value(maxBytes, 'maxBytes');
    }
    final target = downloadTarget(url);
    final cancelToken = CancelToken();
    var oversized = false;
    try {
      final response = await _clashDio
          .getUri<Uint8List>(
            target.uri,
            options: Options(
              responseType: ResponseType.bytes,
              headers: target.headers,
              followRedirects: false,
              validateStatus: (_) => true,
            ),
            cancelToken: cancelToken,
            onReceiveProgress: (received, total) {
              if (received > maxBytes || total > maxBytes) {
                oversized = true;
                cancelToken.cancel();
              }
            },
          )
          .timeout(
            timeout,
            onTimeout: () {
              cancelToken.cancel();
              throw DioException.receiveTimeout(
                timeout: timeout,
                requestOptions: RequestOptions(path: url),
              );
            },
          );
      final data = response.data;
      if (data != null && data.length > maxBytes) {
        throw MessageException(currentAppLocalizations.fileTooLarge);
      }
      return response;
    } catch (e) {
      if (oversized) {
        throw MessageException(currentAppLocalizations.fileTooLarge);
      }
      commonPrint.log(
        'getBoundedResponseForUrl error ${compactError(e)}',
        logLevel: LogLevel.warning,
      );
      rethrow;
    }
  }

  Future<Response<String>> getTextResponseForUrl(String url) async {
    try {
      return await _download<String>(url, ResponseType.plain);
    } catch (e) {
      commonPrint.log(
        'getTextResponseForUrl error ${compactError(e)}',
        logLevel: LogLevel.warning,
      );
      rethrow;
    }
  }

  Future<void> downloadFileForUrl(
    String url,
    String targetPath, {
    void Function(int received, int total)? onProgress,
    String? requestId,
    int? expectedLength,
    CancelToken? cancelToken,
  }) async {
    final limit = expectedLength != null && expectedLength > 0
        ? min(expectedLength, 256 << 20)
        : 256 << 20;
    final target = File(targetPath);
    if (!globalState.isStart) {
      final token = cancelToken ?? CancelToken();
      final response = await dio.get<ResponseBody>(
        url,
        options: tunnelDownloadOptions.copyWith(
          responseType: ResponseType.stream,
        ),
        cancelToken: token,
      );
      final length = int.tryParse(
        response.headers.value(HttpHeaders.contentLengthHeader) ?? '',
      );
      if (response.statusCode == HttpStatus.partialContent ||
          (length != null && length > limit)) {
        token.cancel();
        throw StateError('Invalid app update download length.');
      }
      final output = await target.open(mode: FileMode.writeOnly);
      try {
        var received = 0;
        await for (final chunk in response.data!.stream) {
          received += chunk.length;
          if (received > limit) {
            token.cancel();
            throw StateError('App update download exceeded its size limit.');
          }
          await output.writeFrom(chunk);
          onProgress?.call(received, length ?? expectedLength ?? -1);
        }
      } finally {
        await output.close();
      }
      return;
    }
    if (target.existsSync()) {
      target.deleteSync();
    }
    var lastReported = -1;
    final sanitizedRequestId = requestId == null
        ? ''
        : requestId.replaceAll(RegExp(r'[^A-Za-z0-9_-]'), '');
    final partPrefix = sanitizedRequestId.isEmpty
        ? null
        : '${target.uri.pathSegments.last}.part.$sanitizedRequestId.';
    void reportProgress() {
      if (onProgress == null) return;
      try {
        int? received;
        if (target.existsSync()) {
          received = target.lengthSync();
        } else if (partPrefix != null && target.parent.existsSync()) {
          for (final entity in target.parent.listSync(followLinks: false)) {
            if (entity is File &&
                entity.uri.pathSegments.last.startsWith(partPrefix)) {
              received = entity.lengthSync();
              break;
            }
          }
        }
        if (received == null || received == lastReported) return;
        lastReported = received;
        onProgress(received, expectedLength ?? -1);
      } on FileSystemException {
        // The downloader can replace or remove the temporary file between
        // existsSync() and lengthSync(); the next tick will observe its state.
      }
    }

    onProgress?.call(0, expectedLength ?? -1);
    final progressTimer = onProgress == null
        ? null
        : Timer.periodic(
            const Duration(milliseconds: 250),
            (_) => reportProgress(),
          );
    try {
      final response = await clashLib!.tunnelHTTPRequest({
        'url': url,
        'method': 'GET',
        'headers': {'User-Agent': globalState.ua},
        'timeout-millis': const Duration(minutes: 5).inMilliseconds,
        'max-response-len': limit,
        'target-path': targetPath,
        if (requestId != null) 'request-id': requestId,
      });
      final error = response['error']?.toString();
      if (error != null && error.isNotEmpty) {
        throw DioException(
          requestOptions: RequestOptions(path: url),
          type: DioExceptionType.connectionError,
          error: error,
        );
      }
      final statusCode = response['status-code'] as int?;
      if (statusCode == HttpStatus.partialContent) {
        // Nothing asks for a range, so a 206 is a cut-off copy.
        throw DioException(
          requestOptions: RequestOptions(path: url),
          type: DioExceptionType.badResponse,
          message: 'Tunnel download returned a partial response.',
        );
      }
      if (statusCode == null || statusCode < 200 || statusCode >= 300) {
        throw DioException(
          requestOptions: RequestOptions(path: url),
          type: DioExceptionType.badResponse,
          message: 'Tunnel download returned HTTP $statusCode.',
        );
      }
      final written = response['written-len'] as int? ?? 0;
      onProgress?.call(written, expectedLength ?? written);
    } catch (_) {
      if (target.existsSync()) {
        target.deleteSync();
      }
      rethrow;
    } finally {
      progressTimer?.cancel();
      reportProgress();
    }
  }

  /// Null when this build is current; throws when GitHub cannot be asked.
  Future<Map<String, dynamic>?> checkForUpdate() async {
    final release = await latestRelease();
    final remoteVersion = release['tag_name'] as String;
    final version = globalState.packageInfo.version;
    final hasUpdate =
        compareVersions(remoteVersion.replaceAll('v', ''), version) > 0;
    return hasUpdate ? release : null;
  }

  /// The release page redirect still answers once the hourly API quota is spent.
  @visibleForTesting
  Future<Map<String, dynamic>> latestRelease() async {
    try {
      final response = await dio.get<Map<String, dynamic>>(
        'https://api.github.com/repos/$repository/releases/latest',
        options: Options(responseType: ResponseType.json),
      );
      return response.data!;
    } on DioException catch (error) {
      commonPrint.log(
        'latest release API failed: ${compactError(error)}',
        logLevel: LogLevel.warning,
      );
    }
    final response = await dio.get<void>(
      'https://github.com/$repository/releases/latest',
      options: Options(
        followRedirects: false,
        validateStatus: (status) => status != null && status < 400,
      ),
    );
    final location = response.headers.value(HttpHeaders.locationHeader);
    final segments = Uri.tryParse(location ?? '')?.pathSegments ?? const [];
    final tagIndex = segments.indexOf('tag') + 1;
    if (tagIndex == 0 || tagIndex >= segments.length) {
      throw FormatException('No release tag in the redirect', location);
    }
    return {'tag_name': segments[tagIndex]};
  }
}

final request = Request();

/// How a host let a download down: [soft] when it may be back in a moment,
/// [hard] when the host itself is gone or no longer serves the resource.
enum HostFailure { soft, hard }

const _goneStatuses = {HttpStatus.notFound, HttpStatus.gone};

/// Errno of a name that does not resolve or a port nobody listens on, on
/// macOS and Linux (glibc), then Windows.
const _hardSocketErrors = {8, -2, -3, -5, 61, 111, 11001, 11004, 10061};

HostFailure hostFailureOf(Object error) {
  final cause = error is DioException ? error.error ?? error : error;
  final hard = switch (cause) {
    MessageException() => true,
    HandshakeException() || CertificateException() => true,
    SocketException(:final osError, :final message) =>
      _hardSocketErrors.contains(osError?.errorCode) ||
          message.contains('Failed host lookup') ||
          message.contains('Connection refused'),
    DioException(type: DioExceptionType.badCertificate) => true,
    DioException(type: DioExceptionType.badResponse, :final response) =>
      _goneStatuses.contains(response?.statusCode),
    _ => false,
  };
  return hard ? HostFailure.hard : HostFailure.soft;
}

/// Some subscription servers send a gzip or zlib body without saying so in
/// Content-Encoding, which is the only signal dart:io decompresses on.
///
/// Null when the inflated body passes [limit]: a small compressed body can
/// still expand far past what the app would hold.
@visibleForTesting
Uint8List? decompressUnlabeled(
  Uint8List bytes, {
  int limit = maxDownloadBytes,
}) {
  final codec = switch (bytes) {
    [0x1f, 0x8b, ...] => gzip,
    [0x78, final flags, ...] when (0x78 << 8 | flags) % 31 == 0 => zlib,
    _ => null,
  };
  if (codec == null) {
    return bytes;
  }
  final output = _CappedSink(limit);
  try {
    codec.decoder.startChunkedConversion(output)
      ..add(bytes)
      ..close();
  } on _OutputTooLarge {
    return null;
  } on FormatException {
    return bytes;
  }
  final inflated = output.bytes.takeBytes();
  // A truncated header decodes to nothing; the body itself is still the
  // subscription, so an empty result means the guess was wrong.
  return inflated.isEmpty && bytes.isNotEmpty ? bytes : inflated;
}

/// [decompressUnlabeled] off the UI isolate; throws when the result is too big.
Future<Uint8List> decompressDownload(Uint8List bytes) async {
  final codec = switch (bytes) {
    [0x1f, 0x8b, ...] => gzip,
    [0x78, final flags, ...] when (0x78 << 8 | flags) % 31 == 0 => zlib,
    _ => null,
  };
  if (codec == null) {
    return bytes;
  }
  final inflated = await compute(decompressUnlabeled, bytes);
  if (inflated == null) {
    throw MessageException(currentAppLocalizations.fileTooLarge);
  }
  return inflated;
}

final class _OutputTooLarge implements Exception {
  const _OutputTooLarge();
}

final class _CappedSink implements Sink<List<int>> {
  _CappedSink(this.limit);

  final int limit;
  final bytes = BytesBuilder(copy: false);

  @override
  void add(List<int> chunk) {
    if (bytes.length + chunk.length > limit) {
      throw const _OutputTooLarge();
    }
    bytes.add(chunk);
  }

  @override
  void close() {}
}

/// dart:io turns [Uri.userInfo] into Basic credentials still percent-encoded.
@visibleForTesting
({Uri uri, Map<String, Object> headers}) downloadTarget(String url) {
  final uri = url.webUri ?? Uri.parse(url);
  if (uri.userInfo.isEmpty) {
    return (uri: uri, headers: const {});
  }
  final credentials = uri.userInfo.split(':').map(_decodeUserInfo).join(':');
  return (
    uri: uri.replace(userInfo: ''),
    headers: {
      HttpHeaders.authorizationHeader:
          'Basic ${base64.encode(utf8.encode(credentials))}',
    },
  );
}

String _decodeUserInfo(String value) {
  try {
    return Uri.decodeComponent(value);
  } on ArgumentError {
    return value;
  }
}

String? getFileNameForDisposition(String? disposition) {
  if (disposition == null) return null;
  final parseValue = HeaderValue.parse(disposition);
  final parameters = parseValue.parameters;
  final fileNamePointKey = parameters.keys.firstWhere(
    (key) => key == 'filename*',
    orElse: () => '',
  );
  if (fileNamePointKey.isNotEmpty) {
    final res = parameters[fileNamePointKey]?.split("''") ?? [];
    if (res.length >= 2) {
      return Uri.decodeComponent(res[1]);
    }
  }
  final fileNameKey = parameters.keys.firstWhere(
    (key) => key == 'filename',
    orElse: () => '',
  );
  if (fileNameKey.isEmpty) return null;
  return parameters[fileNameKey];
}

/// Nothing asks for a range, so a 206 is a cut-off copy even on a direct
/// download, where dio would otherwise accept it as a success.
final Options tunnelDownloadOptions = Options(
  validateStatus: (status) =>
      status != null &&
      status >= 200 &&
      status < 300 &&
      status != HttpStatus.partialContent,
);

Response<T> validateTunnelHttpResponse<T>(Response<T> response) {
  final statusCode = response.statusCode;
  // Nothing asks for a range, so a 206 is a cut-off copy.
  if (statusCode != null &&
      statusCode >= 200 &&
      statusCode < 300 &&
      statusCode != HttpStatus.partialContent) {
    return response;
  }
  throw DioException.badResponse(
    statusCode: statusCode ?? 500,
    requestOptions: response.requestOptions,
    response: response,
  );
}
