// Intentionally empty.
//
// On Windows the Dart side talks to the Rust core directly via dart:ffi
// (`firefly21_start_desktop`, `firefly21_stop`), and the core uses the WinTun
// driver via `tun::platform::windows::provision`.  No Flutter method
// channel is required.

#include <flutter/binary_messenger.h>

void Firefly21RegisterMethodChannel(flutter::BinaryMessenger* /*messenger*/) {
    // no-op: see header comment
}
