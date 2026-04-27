import 'dart:convert';
import 'dart:ffi';
import 'dart:io';

import 'package:ffi/ffi.dart';
import 'package:flutter/services.dart';
import 'package:path_provider/path_provider.dart';

typedef _Firefly21InitNative = Int32 Function(Pointer<Utf8> appDir, Int32 verbose);
typedef _Firefly21InitDart = int Function(Pointer<Utf8> appDir, int verbose);

typedef _Firefly21StringNative = Pointer<Utf8> Function();
typedef _Firefly21StringDart = Pointer<Utf8> Function();

typedef _Firefly21LogsNative = Pointer<Utf8> Function(Int32 limit);
typedef _Firefly21LogsDart = Pointer<Utf8> Function(int limit);

typedef _Firefly21ParseNative = Pointer<Utf8> Function(
  Pointer<Utf8> id,
  Pointer<Utf8> label,
  Pointer<Utf8> json,
);
typedef _Firefly21ParseDart = Pointer<Utf8> Function(
  Pointer<Utf8> id,
  Pointer<Utf8> label,
  Pointer<Utf8> json,
);

// Desktop-only: Dart hands a profile to Rust, Rust provisions its own TUN
// (utun on macOS, /dev/net/tun on Linux, wintun on Windows) and starts the
// pipeline.  No fd / addressing crosses the Dart boundary.
typedef _Firefly21StartDesktopNative = Pointer<Utf8> Function(Pointer<Utf8> profileJson);
typedef _Firefly21StartDesktopDart = Pointer<Utf8> Function(Pointer<Utf8> profileJson);

typedef _Firefly21FreeNative = Void Function(Pointer<Utf8> s);
typedef _Firefly21FreeDart = void Function(Pointer<Utf8> s);

/// Dart side of the `firefly21-core` FFI.
///
/// **Architectural rule.** The TUN file descriptor never crosses the Dart
/// boundary — Dart only ever knows about a *profile*.  Concretely:
///
///   * On Android the Kotlin `Firefly21VpnService` calls Rust via JNI directly
///     (`Java_com_firefly21_app_Firefly21Native_nativeStartWithFd`) once it has
///     opened the fd from `VpnService.Builder.establish()`.  Dart only
///     dispatches `startVpn` / `stopVpn` MethodChannel calls.
///   * On iOS the `PacketTunnelProvider` extension calls the C-ABI
///     `firefly21_start_with_fd` directly via `Firefly21Bridge` after
///     `setTunnelNetworkSettings` returns.  Dart asks the system to start
///     the extension via `NETunnelProviderManager`.
///   * On desktop (Linux / macOS / Windows) Dart calls
///     `firefly21_start_desktop` via FFI; Rust opens its own TUN.
///
/// This keeps every bit of packet- and credential-handling logic in Rust
/// where the iOS NetworkExtension RAM budget (~50 MB) is realistic.
class Firefly21Native {
  Firefly21Native._();
  static final Firefly21Native instance = Firefly21Native._();

  static const _channel = MethodChannel('firefly21/native');

  DynamicLibrary? _lib;
  late final _Firefly21InitDart _init;
  late final _Firefly21ParseDart _parse;
  late final _Firefly21StringDart _stop;
  late final _Firefly21StringDart _status;
  late final _Firefly21LogsDart _logs;
  late final void Function() _logsClear;
  late final _Firefly21FreeDart _free;
  // Desktop-only entrypoint; null on Android/iOS where Dart never starts
  // the pipeline directly.
  _Firefly21StartDesktopDart? _startDesktop;

  bool _initialised = false;

  DynamicLibrary _open() {
    if (Platform.isAndroid) return DynamicLibrary.open('libfirefly21.so');
    if (Platform.isIOS || Platform.isMacOS) return DynamicLibrary.process();
    if (Platform.isLinux) return DynamicLibrary.open('libfirefly21.so');
    if (Platform.isWindows) return DynamicLibrary.open('firefly21.dll');
    throw UnsupportedError('platform: ${Platform.operatingSystem}');
  }

  Future<void> init({bool verbose = false}) async {
    if (_initialised) return;
    _lib = _open();
    _init = _lib!.lookupFunction<_Firefly21InitNative, _Firefly21InitDart>('firefly21_init');
    _parse = _lib!.lookupFunction<_Firefly21ParseNative, _Firefly21ParseDart>('firefly21_profile_parse');
    _stop = _lib!.lookupFunction<_Firefly21StringNative, _Firefly21StringDart>('firefly21_stop');
    _status = _lib!.lookupFunction<_Firefly21StringNative, _Firefly21StringDart>('firefly21_status');
    _logs = _lib!.lookupFunction<_Firefly21LogsNative, _Firefly21LogsDart>('firefly21_logs');
    _logsClear = _lib!.lookupFunction<Void Function(), void Function()>('firefly21_logs_clear');
    _free = _lib!.lookupFunction<_Firefly21FreeNative, _Firefly21FreeDart>('firefly21_string_free');
    if (Platform.isLinux || Platform.isMacOS || Platform.isWindows) {
      _startDesktop = _lib!.lookupFunction<_Firefly21StartDesktopNative,
          _Firefly21StartDesktopDart>('firefly21_start_desktop');
    }

    final appDir = await _appDir();
    final pApp = appDir.toNativeUtf8();
    try {
      final rc = _init(pApp, verbose ? 1 : 0);
      if (rc != 0) {
        throw StateError('firefly21_init failed: $rc');
      }
    } finally {
      calloc.free(pApp);
    }
    _initialised = true;
  }

  Future<String> _appDir() async {
    if (Platform.isAndroid || Platform.isIOS) {
      final docs = await getApplicationSupportDirectory();
      return docs.path;
    }
    final base = await getApplicationSupportDirectory();
    return '${base.path}/firefly21';
  }

  Map<String, dynamic> parseProfile({
    required String id,
    required String label,
    required String rawJson,
  }) {
    final a = id.toNativeUtf8();
    final b = label.toNativeUtf8();
    final c = rawJson.toNativeUtf8();
    try {
      final result = _parse(a, b, c);
      final s = result.toDartString();
      _free(result);
      return json.decode(s) as Map<String, dynamic>;
    } finally {
      calloc.free(a);
      calloc.free(b);
      calloc.free(c);
    }
  }

  /// Starts the VPN pipeline for `profile`.
  ///
  /// On Android / iOS Dart asks the platform code to do the heavy lifting:
  /// the platform (Kotlin VpnService / Swift PacketTunnelProvider) opens
  /// the TUN, hands the fd straight into Rust via JNI / direct FFI, and
  /// reports success back through the MethodChannel.  Dart never sees the
  /// fd.
  ///
  /// On desktop Dart calls `firefly21_start_desktop` directly; Rust provisions
  /// the host TUN itself (utun / /dev/net/tun / wintun).
  Future<Map<String, dynamic>> start({
    required Map<String, dynamic> profile,
  }) async {
    final encoded = json.encode(profile);
    if (Platform.isAndroid || Platform.isIOS) {
      final res = await _channel.invokeMethod<Map<dynamic, dynamic>>(
        'startVpn',
        {'profile': encoded},
      );
      return (res ?? {'ok': true, 'detail': 'started'}).cast<String, dynamic>();
    }
    final start = _startDesktop;
    if (start == null) {
      throw StateError('firefly21_start_desktop not available on this platform');
    }
    final pj = encoded.toNativeUtf8();
    try {
      final ptr = start(pj);
      final s = ptr.toDartString();
      _free(ptr);
      return json.decode(s) as Map<String, dynamic>;
    } finally {
      calloc.free(pj);
    }
  }

  Future<Map<String, dynamic>> stop() async {
    if (Platform.isAndroid || Platform.isIOS) {
      // The platform code is responsible for stopping its tunnel service
      // and calling `firefly21_stop` (Kotlin via JNI, Swift via FFI) before
      // returning.  Falling through to the FFI here would race the
      // service teardown.
      final res = await _channel.invokeMethod<Map<dynamic, dynamic>>('stopVpn');
      return (res ?? {'ok': true, 'detail': 'stopped'}).cast<String, dynamic>();
    }
    final ptr = _stop();
    final s = ptr.toDartString();
    _free(ptr);
    return json.decode(s) as Map<String, dynamic>;
  }

  Map<String, dynamic> status() {
    final ptr = _status();
    final s = ptr.toDartString();
    _free(ptr);
    return json.decode(s) as Map<String, dynamic>;
  }

  List<Map<String, dynamic>> logs({int limit = 500}) {
    final ptr = _logs(limit);
    final s = ptr.toDartString();
    _free(ptr);
    final obj = json.decode(s) as Map<String, dynamic>;
    return ((obj['entries'] as List?) ?? [])
        .cast<Map<dynamic, dynamic>>()
        .map((e) => e.cast<String, dynamic>())
        .toList();
  }

  void clearLogs() => _logsClear();
}
