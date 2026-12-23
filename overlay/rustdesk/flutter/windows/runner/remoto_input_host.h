#ifndef RUNNER_REMOTO_INPUT_HOST_H_
#define RUNNER_REMOTO_INPUT_HOST_H_

#include <flutter/flutter_view_controller.h>
#include <flutter/method_channel.h>
#include <windows.h>

#include <atomic>
#include <cstdint>
#include <memory>
#include <string>

class RemotoInputHost : public std::enable_shared_from_this<RemotoInputHost> {
 public:
  static std::shared_ptr<RemotoInputHost> Attach(
      flutter::FlutterViewController* controller);

  RemotoInputHost(flutter::FlutterViewController* controller,
                  HWND top_hwnd,
                  HWND view_hwnd);
  ~RemotoInputHost();

  RemotoInputHost(const RemotoInputHost&) = delete;
  RemotoInputHost& operator=(const RemotoInputHost&) = delete;

  bool IsDestroyed() const { return destroyed_.load(std::memory_order_acquire); }

 private:
  struct SubclassSlot {
    std::weak_ptr<RemotoInputHost> host;
  };

  using SetRawRelativeSessionFn = void (*)(const char* session_id_utf8,
                                           bool active,
                                           int32_t sensitivity_milli);
  using PushRawRelativeDeltaFn = void (*)(const char* session_id_utf8,
                                          int32_t raw_dx,
                                          int32_t raw_dy);
  using EmergencyReleaseCursorLockFn = void (*)();

  static constexpr UINT_PTR kTopSubclassId = 0x524D5401;
  static constexpr UINT_PTR kViewSubclassId = 0x524D5402;

  bool Initialize();
  void ResolveRustExports();
  void DetachSubclasses();
  void OnNcDestroy();

  void HandleMethodCall(
      const flutter::MethodCall<flutter::EncodableValue>& call,
      std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>> result);

  struct MetricsResult {
    RECT client_screen{0, 0, 0, 0};
    RECT clip_rect{0, 0, 0, 0};
    double dpi_scale = 1.0;
    bool is_foreground = false;
    bool is_minimized = false;
  };

  MetricsResult ComputeMetricsAndClipRect() const;
  bool IsTopWindowForeground() const;
  void ApplyCurrentLockState(bool recenter_on_engage);
  void ReleaseLockAndCursor(bool call_rust_emergency_release);
  void SetCursorHidden(bool hide);
  void SetRawInputRegistered(bool enable);
  void EmitWindowFocusChanged(bool focused);
  void EmitWindowBoundsOrDpiChanged();

  static LRESULT CALLBACK TopWndProc(HWND hwnd,
                                     UINT message,
                                     WPARAM wparam,
                                     LPARAM lparam,
                                     UINT_PTR subclass_id,
                                     DWORD_PTR ref_data);
  static LRESULT CALLBACK ViewWndProc(HWND hwnd,
                                      UINT message,
                                      WPARAM wparam,
                                      LPARAM lparam,
                                      UINT_PTR subclass_id,
                                      DWORD_PTR ref_data);
  LRESULT HandleTopMessage(HWND hwnd,
                           UINT message,
                           WPARAM wparam,
                           LPARAM lparam,
                           bool* handled);
  LRESULT HandleViewMessage(HWND hwnd,
                            UINT message,
                            WPARAM wparam,
                            LPARAM lparam,
                            bool* handled);
  void HandleRawInputMessage(LPARAM lparam);

  flutter::FlutterViewController* controller_ = nullptr;
  HWND top_hwnd_ = nullptr;
  HWND view_hwnd_ = nullptr;
  std::unique_ptr<flutter::MethodChannel<flutter::EncodableValue>> channel_;

  std::unique_ptr<SubclassSlot> top_slot_;
  std::unique_ptr<SubclassSlot> view_slot_;
  bool top_subclassed_ = false;
  bool view_subclassed_ = false;
  std::atomic<bool> destroyed_{false};

  // Current host configuration
  std::string session_id_;
  bool lock_active_ = false;
  bool relative_active_ = false;
  bool raw_input_active_ = false;
  bool hide_local_cursor_ = false;
  double sensitivity_ = 1.0;
  bool has_video_rect_ = false;
  double video_left_ = 0.0;
  double video_top_ = 0.0;
  double video_right_ = 0.0;
  double video_bottom_ = 0.0;

  // OS state owned by this host instance
  bool cursor_hidden_by_host_ = false;
  int hide_decrement_count_ = 0;
  bool raw_input_registered_ = false;

  // Dynamically resolved Rust C-ABI entrypoints (nullable)
  SetRawRelativeSessionFn set_raw_relative_session_fn_ = nullptr;
  PushRawRelativeDeltaFn push_raw_relative_delta_fn_ = nullptr;
  EmergencyReleaseCursorLockFn emergency_release_cursor_lock_fn_ = nullptr;
};

#endif  // RUNNER_REMOTO_INPUT_HOST_H_
