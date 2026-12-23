#include "remoto_input_host.h"

#include <commctrl.h>
#include <flutter/standard_method_codec.h>
#include <flutter_windows.h>

#include <algorithm>
#include <cmath>
#include <mutex>
#include <unordered_map>
#include <vector>

namespace {

constexpr const char kChannelName[] = "org.remoto.control/input_host";
constexpr double kMinSensitivity = 0.2;
constexpr double kMaxSensitivity = 3.0;
constexpr int kMaxShowCursorIterations = 8;

using GetDpiForWindowFn = UINT(WINAPI*)(HWND);

UINT QueryWindowDpi(HWND hwnd) {
  static GetDpiForWindowFn get_dpi_for_window = []() -> GetDpiForWindowFn {
    HMODULE user32 = GetModuleHandleA("user32.dll");
    if (!user32) {
      return nullptr;
    }
    return reinterpret_cast<GetDpiForWindowFn>(
        GetProcAddress(user32, "GetDpiForWindow"));
  }();

  if (get_dpi_for_window && hwnd) {
    UINT dpi = get_dpi_for_window(hwnd);
    if (dpi > 0) {
      return dpi;
    }
  }
  HMONITOR monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
  if (monitor) {
    UINT dpi = FlutterDesktopGetDpiForMonitor(monitor);
    if (dpi > 0) {
      return dpi;
    }
  }
  return 96;
}

std::mutex& HostRegistryMutex() {
  static std::mutex m;
  return m;
}

std::unordered_map<HWND, std::shared_ptr<RemotoInputHost>>& HostRegistry() {
  static std::unordered_map<HWND, std::shared_ptr<RemotoInputHost>> registry;
  return registry;
}

bool GetBoolArg(const flutter::EncodableMap& args,
                const char* key,
                bool default_val) {
  auto it = args.find(flutter::EncodableValue(key));
  if (it == args.end()) {
    return default_val;
  }
  if (const auto* v = std::get_if<bool>(&it->second)) {
    return *v;
  }
  return default_val;
}

std::string GetStringArg(const flutter::EncodableMap& args,
                         const char* key,
                         const std::string& default_val) {
  auto it = args.find(flutter::EncodableValue(key));
  if (it == args.end()) {
    return default_val;
  }
  if (const auto* v = std::get_if<std::string>(&it->second)) {
    return *v;
  }
  return default_val;
}

double GetDoubleArg(const flutter::EncodableMap& args,
                    const char* key,
                    double default_val) {
  auto it = args.find(flutter::EncodableValue(key));
  if (it == args.end()) {
    return default_val;
  }
  if (const auto* d = std::get_if<double>(&it->second)) {
    return std::isfinite(*d) ? *d : default_val;
  }
  if (const auto* i32 = std::get_if<int32_t>(&it->second)) {
    return static_cast<double>(*i32);
  }
  if (const auto* i64 = std::get_if<int64_t>(&it->second)) {
    return static_cast<double>(*i64);
  }
  return default_val;
}

double ClampSensitivity(double s) {
  if (!std::isfinite(s)) {
    return 1.0;
  }
  return std::clamp(s, kMinSensitivity, kMaxSensitivity);
}

}  // namespace

std::shared_ptr<RemotoInputHost> RemotoInputHost::Attach(
    flutter::FlutterViewController* controller) {
  if (!controller || !controller->engine() || !controller->view()) {
    return nullptr;
  }
  HWND view_hwnd = controller->view()->GetNativeWindow();
  if (!view_hwnd) {
    return nullptr;
  }
  HWND top_hwnd = GetAncestor(view_hwnd, GA_ROOT);
  if (!top_hwnd) {
    top_hwnd = view_hwnd;
  }

  std::shared_ptr<RemotoInputHost> prev_host;
  {
    std::lock_guard<std::mutex> lock(HostRegistryMutex());
    auto it = HostRegistry().find(top_hwnd);
    if (it != HostRegistry().end()) {
      prev_host = it->second;
      HostRegistry().erase(it);
    }
  }
  if (prev_host) {
    prev_host->OnNcDestroy();
  }

  auto host = std::make_shared<RemotoInputHost>(controller, top_hwnd, view_hwnd);
  if (!host->Initialize()) {
    return nullptr;
  }

  {
    std::lock_guard<std::mutex> lock(HostRegistryMutex());
    HostRegistry()[top_hwnd] = host;
  }
  return host;
}

RemotoInputHost::RemotoInputHost(flutter::FlutterViewController* controller,
                                 HWND top_hwnd,
                                 HWND view_hwnd)
    : controller_(controller), top_hwnd_(top_hwnd), view_hwnd_(view_hwnd) {}

RemotoInputHost::~RemotoInputHost() {
  ReleaseLockAndCursor(false);
  DetachSubclasses();
}

bool RemotoInputHost::Initialize() {
  ResolveRustExports();

  channel_ = std::make_unique<flutter::MethodChannel<flutter::EncodableValue>>(
      controller_->engine()->messenger(), kChannelName,
      &flutter::StandardMethodCodec::GetInstance());

  std::weak_ptr<RemotoInputHost> weak_self = weak_from_this();
  channel_->SetMethodCallHandler(
      [weak_self](
          const flutter::MethodCall<flutter::EncodableValue>& call,
          std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>>
              result) {
        auto self = weak_self.lock();
        if (!self || self->IsDestroyed()) {
          result->Error("host_destroyed",
                        "RemotoInputHost has been destroyed");
          return;
        }
        self->HandleMethodCall(call, std::move(result));
      });

  top_slot_ = std::make_unique<SubclassSlot>();
  top_slot_->host = weak_from_this();
  if (SetWindowSubclass(top_hwnd_, TopWndProc, kTopSubclassId,
                        reinterpret_cast<DWORD_PTR>(top_slot_.get()))) {
    top_subclassed_ = true;
  } else {
    top_slot_.reset();
    return false;
  }

  if (view_hwnd_ && view_hwnd_ != top_hwnd_) {
    view_slot_ = std::make_unique<SubclassSlot>();
    view_slot_->host = weak_from_this();
    if (SetWindowSubclass(view_hwnd_, ViewWndProc, kViewSubclassId,
                          reinterpret_cast<DWORD_PTR>(view_slot_.get()))) {
      view_subclassed_ = true;
    } else {
      view_slot_.reset();
    }
  }

  return true;
}

void RemotoInputHost::ResolveRustExports() {
  HMODULE h_rust = GetModuleHandleA("librustdesk.dll");
  if (!h_rust) {
    h_rust = LoadLibraryA("librustdesk.dll");
  }
  if (!h_rust) {
    return;
  }
  set_raw_relative_session_fn_ = reinterpret_cast<SetRawRelativeSessionFn>(
      GetProcAddress(h_rust, "remoto_set_raw_relative_session"));
  push_raw_relative_delta_fn_ = reinterpret_cast<PushRawRelativeDeltaFn>(
      GetProcAddress(h_rust, "remoto_push_raw_relative_delta"));
  emergency_release_cursor_lock_fn_ =
      reinterpret_cast<EmergencyReleaseCursorLockFn>(
          GetProcAddress(h_rust, "remoto_emergency_release_cursor_lock"));
}

void RemotoInputHost::DetachSubclasses() {
  if (top_subclassed_ && top_hwnd_) {
    top_subclassed_ = false;
    RemoveWindowSubclass(top_hwnd_, TopWndProc, kTopSubclassId);
  }
  if (view_subclassed_ && view_hwnd_) {
    view_subclassed_ = false;
    RemoveWindowSubclass(view_hwnd_, ViewWndProc, kViewSubclassId);
  }
}

void RemotoInputHost::OnNcDestroy() {
  if (destroyed_.exchange(true, std::memory_order_acq_rel)) {
    return;
  }
  ReleaseLockAndCursor(true);
  DetachSubclasses();
  channel_.reset();

  if (top_hwnd_) {
    std::lock_guard<std::mutex> lock(HostRegistryMutex());
    auto it = HostRegistry().find(top_hwnd_);
    if (it != HostRegistry().end() && it->second.get() == this) {
      HostRegistry().erase(it);
    }
  }
}

bool RemotoInputHost::IsTopWindowForeground() const {
  if (!top_hwnd_ || !IsWindow(top_hwnd_)) {
    return false;
  }
  HWND fg = GetForegroundWindow();
  return fg == top_hwnd_ || (view_hwnd_ && fg == view_hwnd_);
}

RemotoInputHost::MetricsResult RemotoInputHost::ComputeMetricsAndClipRect()
    const {
  MetricsResult out;
  if (!top_hwnd_ || !IsWindow(top_hwnd_)) {
    return out;
  }

  RECT rc_client{};
  if (!GetClientRect(top_hwnd_, &rc_client)) {
    return out;
  }
  POINT tl{rc_client.left, rc_client.top};
  POINT br{rc_client.right, rc_client.bottom};
  ClientToScreen(top_hwnd_, &tl);
  ClientToScreen(top_hwnd_, &br);

  out.client_screen = RECT{tl.x, tl.y, br.x, br.y};

  UINT dpi = QueryWindowDpi(top_hwnd_);
  out.dpi_scale = dpi > 0 ? static_cast<double>(dpi) / 96.0 : 1.0;
  out.is_foreground = IsTopWindowForeground();
  out.is_minimized = IsIconic(top_hwnd_) != FALSE;

  out.clip_rect = out.client_screen;
  if (has_video_rect_ && video_right_ > video_left_ &&
      video_bottom_ > video_top_) {
    LONG v_left =
        tl.x + static_cast<LONG>(std::lround(video_left_ * out.dpi_scale));
    LONG v_top =
        tl.y + static_cast<LONG>(std::lround(video_top_ * out.dpi_scale));
    LONG v_right =
        tl.x + static_cast<LONG>(std::lround(video_right_ * out.dpi_scale));
    LONG v_bottom =
        tl.y + static_cast<LONG>(std::lround(video_bottom_ * out.dpi_scale));

    RECT intersected{
        std::max(tl.x, v_left),
        std::max(tl.y, v_top),
        std::min(br.x, v_right),
        std::min(br.y, v_bottom),
    };
    if ((intersected.right - intersected.left) >= 2 &&
        (intersected.bottom - intersected.top) >= 2) {
      out.clip_rect = intersected;
    }
  }

  return out;
}

void RemotoInputHost::SetCursorHidden(bool hide) {
  if (hide) {
    if (!cursor_hidden_by_host_) {
      for (int i = 0; i < kMaxShowCursorIterations; ++i) {
        int count = ShowCursor(FALSE);
        ++hide_decrement_count_;
        if (count < 0) {
          break;
        }
      }
      cursor_hidden_by_host_ = true;
    }
    SetCursor(nullptr);
    return;
  }

  if (cursor_hidden_by_host_) {
    while (hide_decrement_count_ > 0) {
      ShowCursor(TRUE);
      --hide_decrement_count_;
    }
    // Balance safety check in case an external call hid the cursor.
    CURSORINFO ci{};
    ci.cbSize = sizeof(CURSORINFO);
    if (GetCursorInfo(&ci) && (ci.flags & CURSOR_SHOWING) == 0) {
      for (int i = 0; i < kMaxShowCursorIterations; ++i) {
        if (ShowCursor(TRUE) >= 0) {
          break;
        }
      }
    }
    cursor_hidden_by_host_ = false;
    if (IsTopWindowForeground() && top_hwnd_ && IsWindow(top_hwnd_)) {
      POINT pt{};
      RECT rc{};
      if (GetCursorPos(&pt) && ScreenToClient(top_hwnd_, &pt) &&
          GetClientRect(top_hwnd_, &rc) && PtInRect(&rc, pt)) {
        SetCursor(LoadCursor(nullptr, IDC_ARROW));
      }
    }
  }
}

void RemotoInputHost::SetRawInputRegistered(bool enable) {
  if (enable == raw_input_registered_) {
    return;
  }
  RAWINPUTDEVICE rid{};
  rid.usUsagePage = 0x01;  // HID_USAGE_PAGE_GENERIC
  rid.usUsage = 0x02;      // HID_USAGE_GENERIC_MOUSE
  if (enable) {
    if (!top_hwnd_ || !IsWindow(top_hwnd_)) {
      return;
    }
    rid.dwFlags = 0;  // Foreground-only; never RIDEV_INPUTSINK.
    rid.hwndTarget = top_hwnd_;
    if (RegisterRawInputDevices(&rid, 1, sizeof(RAWINPUTDEVICE))) {
      raw_input_registered_ = true;
    }
  } else {
    rid.dwFlags = RIDEV_REMOVE;
    rid.hwndTarget = nullptr;
    RegisterRawInputDevices(&rid, 1, sizeof(RAWINPUTDEVICE));
    raw_input_registered_ = false;
  }
}

void RemotoInputHost::ApplyCurrentLockState(bool recenter_on_engage) {
  if (IsDestroyed()) {
    return;
  }
  MetricsResult metrics = ComputeMetricsAndClipRect();
  bool rect_valid = (metrics.clip_rect.right - metrics.clip_rect.left) >= 2 &&
                    (metrics.clip_rect.bottom - metrics.clip_rect.top) >= 2;
  bool can_engage = lock_active_ && metrics.is_foreground &&
                    !metrics.is_minimized && IsWindowVisible(top_hwnd_) &&
                    rect_valid;

  int32_t sensitivity_milli =
      static_cast<int32_t>(std::lround(sensitivity_ * 1000.0));

  if (can_engage) {
    ClipCursor(&metrics.clip_rect);
    if (recenter_on_engage) {
      int cx = (metrics.clip_rect.left + metrics.clip_rect.right) / 2;
      int cy = (metrics.clip_rect.top + metrics.clip_rect.bottom) / 2;
      SetCursorPos(cx, cy);
    }
    SetCursorHidden(hide_local_cursor_);
    bool want_raw = raw_input_active_ && relative_active_;
    SetRawInputRegistered(want_raw);
    if (set_raw_relative_session_fn_) {
      set_raw_relative_session_fn_(
          session_id_.empty() ? nullptr : session_id_.c_str(), want_raw,
          sensitivity_milli);
    }
  } else {
    ClipCursor(nullptr);
    SetCursorHidden(false);
    SetRawInputRegistered(false);
    if (set_raw_relative_session_fn_) {
      set_raw_relative_session_fn_(
          session_id_.empty() ? nullptr : session_id_.c_str(), false,
          sensitivity_milli);
    }
  }
}

void RemotoInputHost::ReleaseLockAndCursor(bool call_rust_emergency_release) {
  lock_active_ = false;
  relative_active_ = false;
  raw_input_active_ = false;
  hide_local_cursor_ = false;

  ClipCursor(nullptr);
  SetCursorHidden(false);
  SetRawInputRegistered(false);

  if (set_raw_relative_session_fn_) {
    int32_t sensitivity_milli =
        static_cast<int32_t>(std::lround(sensitivity_ * 1000.0));
    set_raw_relative_session_fn_(
        session_id_.empty() ? nullptr : session_id_.c_str(), false,
        sensitivity_milli);
  }
  if (call_rust_emergency_release && emergency_release_cursor_lock_fn_) {
    emergency_release_cursor_lock_fn_();
  }
}

void RemotoInputHost::EmitWindowFocusChanged(bool focused) {
  if (IsDestroyed() || !channel_) {
    return;
  }
  flutter::EncodableMap payload;
  payload[flutter::EncodableValue("focused")] = flutter::EncodableValue(focused);
  channel_->InvokeMethod(
      "onWindowFocusChanged",
      std::make_unique<flutter::EncodableValue>(std::move(payload)));
}

void RemotoInputHost::EmitWindowBoundsOrDpiChanged() {
  if (IsDestroyed() || !channel_) {
    return;
  }
  MetricsResult m = ComputeMetricsAndClipRect();
  int32_t width =
      static_cast<int32_t>(std::max<LONG>(0, m.client_screen.right - m.client_screen.left));
  int32_t height =
      static_cast<int32_t>(std::max<LONG>(0, m.client_screen.bottom - m.client_screen.top));
  flutter::EncodableMap payload;
  payload[flutter::EncodableValue("dpiScale")] =
      flutter::EncodableValue(m.dpi_scale);
  payload[flutter::EncodableValue("clientWidth")] =
      flutter::EncodableValue(width);
  payload[flutter::EncodableValue("clientHeight")] =
      flutter::EncodableValue(height);
  channel_->InvokeMethod(
      "onWindowBoundsOrDpiChanged",
      std::make_unique<flutter::EncodableValue>(std::move(payload)));
}

void RemotoInputHost::HandleMethodCall(
    const flutter::MethodCall<flutter::EncodableValue>& call,
    std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>> result) {
  const auto& method = call.method_name();
  const auto* args = call.arguments()
                         ? std::get_if<flutter::EncodableMap>(call.arguments())
                         : nullptr;

  if (method == "configureLockAndRelative") {
    if (!args) {
      result->Error("invalid_args", "Expected map arguments");
      return;
    }
    session_id_ = GetStringArg(*args, "sessionId", session_id_);
    lock_active_ = GetBoolArg(*args, "lockActive", false);
    relative_active_ = GetBoolArg(*args, "relativeActive", false);
    raw_input_active_ = GetBoolArg(*args, "rawInputActive", false);
    hide_local_cursor_ = GetBoolArg(*args, "hideLocalCursor", false);
    sensitivity_ = ClampSensitivity(GetDoubleArg(*args, "sensitivity", 1.0));
    video_left_ = GetDoubleArg(*args, "videoLeft", 0.0);
    video_top_ = GetDoubleArg(*args, "videoTop", 0.0);
    video_right_ = GetDoubleArg(*args, "videoRight", 0.0);
    video_bottom_ = GetDoubleArg(*args, "videoBottom", 0.0);
    has_video_rect_ = (video_right_ > video_left_ && video_bottom_ > video_top_);
    bool recenter_on_engage = GetBoolArg(*args, "recenterOnEngage", false);

    ApplyCurrentLockState(recenter_on_engage);
    MetricsResult m = ComputeMetricsAndClipRect();

    flutter::EncodableMap resp;
    resp[flutter::EncodableValue("ok")] = flutter::EncodableValue(true);
    resp[flutter::EncodableValue("clientLeft")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.left));
    resp[flutter::EncodableValue("clientTop")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.top));
    resp[flutter::EncodableValue("clientRight")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.right));
    resp[flutter::EncodableValue("clientBottom")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.bottom));
    resp[flutter::EncodableValue("clipLeft")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.left));
    resp[flutter::EncodableValue("clipTop")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.top));
    resp[flutter::EncodableValue("clipRight")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.right));
    resp[flutter::EncodableValue("clipBottom")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.bottom));
    resp[flutter::EncodableValue("dpiScale")] =
        flutter::EncodableValue(m.dpi_scale);
    result->Success(flutter::EncodableValue(std::move(resp)));
    return;
  }

  if (method == "releaseLockImmediately") {
    ReleaseLockAndCursor(true);
    flutter::EncodableMap resp;
    resp[flutter::EncodableValue("ok")] = flutter::EncodableValue(true);
    result->Success(flutter::EncodableValue(std::move(resp)));
    return;
  }

  if (method == "getClientMetrics") {
    MetricsResult m = ComputeMetricsAndClipRect();
    flutter::EncodableMap resp;
    resp[flutter::EncodableValue("clientLeft")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.left));
    resp[flutter::EncodableValue("clientTop")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.top));
    resp[flutter::EncodableValue("clientRight")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.right));
    resp[flutter::EncodableValue("clientBottom")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.bottom));
    resp[flutter::EncodableValue("dpiScale")] =
        flutter::EncodableValue(m.dpi_scale);
    resp[flutter::EncodableValue("isForeground")] =
        flutter::EncodableValue(m.is_foreground);
    resp[flutter::EncodableValue("isMinimized")] =
        flutter::EncodableValue(m.is_minimized);
    result->Success(flutter::EncodableValue(std::move(resp)));
    return;
  }

  if (method == "updateVideoRect") {
    if (!args) {
      result->Error("invalid_args", "Expected map arguments");
      return;
    }
    session_id_ = GetStringArg(*args, "sessionId", session_id_);
    video_left_ = GetDoubleArg(*args, "videoLeft", video_left_);
    video_top_ = GetDoubleArg(*args, "videoTop", video_top_);
    video_right_ = GetDoubleArg(*args, "videoRight", video_right_);
    video_bottom_ = GetDoubleArg(*args, "videoBottom", video_bottom_);
    has_video_rect_ = (video_right_ > video_left_ && video_bottom_ > video_top_);

    ApplyCurrentLockState(false);
    MetricsResult m = ComputeMetricsAndClipRect();

    flutter::EncodableMap resp;
    resp[flutter::EncodableValue("ok")] = flutter::EncodableValue(true);
    resp[flutter::EncodableValue("clientLeft")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.left));
    resp[flutter::EncodableValue("clientTop")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.top));
    resp[flutter::EncodableValue("clientRight")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.right));
    resp[flutter::EncodableValue("clientBottom")] =
        flutter::EncodableValue(static_cast<int32_t>(m.client_screen.bottom));
    resp[flutter::EncodableValue("clipLeft")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.left));
    resp[flutter::EncodableValue("clipTop")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.top));
    resp[flutter::EncodableValue("clipRight")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.right));
    resp[flutter::EncodableValue("clipBottom")] =
        flutter::EncodableValue(static_cast<int32_t>(m.clip_rect.bottom));
    resp[flutter::EncodableValue("dpiScale")] =
        flutter::EncodableValue(m.dpi_scale);
    result->Success(flutter::EncodableValue(std::move(resp)));
    return;
  }

  result->NotImplemented();
}

void RemotoInputHost::HandleRawInputMessage(LPARAM lparam) {
  if (!raw_input_active_ || !lock_active_ || !relative_active_ ||
      IsDestroyed() || !IsTopWindowForeground() || IsIconic(top_hwnd_)) {
    return;
  }
  if (!push_raw_relative_delta_fn_ || session_id_.empty()) {
    return;
  }

  HRAWINPUT h_raw = reinterpret_cast<HRAWINPUT>(lparam);
  UINT size = 0;
  if (GetRawInputData(h_raw, RID_INPUT, nullptr, &size,
                      sizeof(RAWINPUTHEADER)) != 0 ||
      size == 0) {
    return;
  }

  auto process_raw = [this](const RAWINPUT* raw) {
    if (!raw || raw->header.dwType != RIM_TYPEMOUSE) {
      return;
    }
    if ((raw->data.mouse.usFlags & MOUSE_MOVE_ABSOLUTE) != 0) {
      return;
    }
    LONG dx = raw->data.mouse.lLastX;
    LONG dy = raw->data.mouse.lLastY;
    if (dx != 0 || dy != 0) {
      push_raw_relative_delta_fn_(session_id_.c_str(),
                                  static_cast<int32_t>(dx),
                                  static_cast<int32_t>(dy));
    }
  };

  if (size <= 256) {
    alignas(RAWINPUT) BYTE stack_buf[256];
    UINT copied = GetRawInputData(h_raw, RID_INPUT, stack_buf, &size,
                                  sizeof(RAWINPUTHEADER));
    if (copied == size) {
      process_raw(reinterpret_cast<const RAWINPUT*>(stack_buf));
    }
  } else {
    std::vector<BYTE> heap_buf(size);
    UINT copied = GetRawInputData(h_raw, RID_INPUT, heap_buf.data(), &size,
                                  sizeof(RAWINPUTHEADER));
    if (copied == size) {
      process_raw(reinterpret_cast<const RAWINPUT*>(heap_buf.data()));
    }
  }
}

LRESULT CALLBACK RemotoInputHost::TopWndProc(HWND hwnd,
                                             UINT message,
                                             WPARAM wparam,
                                             LPARAM lparam,
                                             UINT_PTR subclass_id,
                                             DWORD_PTR ref_data) {
  auto* slot = reinterpret_cast<SubclassSlot*>(ref_data);
  std::shared_ptr<RemotoInputHost> self = slot ? slot->host.lock() : nullptr;

  if (message == WM_NCDESTROY) {
    LRESULT res = DefSubclassProc(hwnd, message, wparam, lparam);
    if (self) {
      self->OnNcDestroy();
    }
    return res;
  }

  if (!self || self->IsDestroyed()) {
    return DefSubclassProc(hwnd, message, wparam, lparam);
  }

  if (message == WM_DPICHANGED || message == WM_SIZE || message == WM_MOVE ||
      message == WM_DISPLAYCHANGE) {
    LRESULT res = DefSubclassProc(hwnd, message, wparam, lparam);
    if (!self->IsDestroyed()) {
      if (message == WM_SIZE && wparam == SIZE_MINIMIZED) {
        self->ReleaseLockAndCursor(true);
        self->EmitWindowFocusChanged(false);
      } else {
        self->ApplyCurrentLockState(false);
        self->EmitWindowBoundsOrDpiChanged();
      }
    }
    return res;
  }

  bool handled = false;
  LRESULT custom_res =
      self->HandleTopMessage(hwnd, message, wparam, lparam, &handled);
  if (handled) {
    return custom_res;
  }
  return DefSubclassProc(hwnd, message, wparam, lparam);
}

LRESULT CALLBACK RemotoInputHost::ViewWndProc(HWND hwnd,
                                              UINT message,
                                              WPARAM wparam,
                                              LPARAM lparam,
                                              UINT_PTR subclass_id,
                                              DWORD_PTR ref_data) {
  auto* slot = reinterpret_cast<SubclassSlot*>(ref_data);
  std::shared_ptr<RemotoInputHost> self = slot ? slot->host.lock() : nullptr;

  if (message == WM_NCDESTROY) {
    LRESULT res = DefSubclassProc(hwnd, message, wparam, lparam);
    if (self) {
      self->OnNcDestroy();
    }
    return res;
  }

  if (!self || self->IsDestroyed()) {
    return DefSubclassProc(hwnd, message, wparam, lparam);
  }

  bool handled = false;
  LRESULT custom_res =
      self->HandleViewMessage(hwnd, message, wparam, lparam, &handled);
  if (handled) {
    return custom_res;
  }
  return DefSubclassProc(hwnd, message, wparam, lparam);
}

LRESULT RemotoInputHost::HandleTopMessage(HWND hwnd,
                                          UINT message,
                                          WPARAM wparam,
                                          LPARAM lparam,
                                          bool* handled) {
  switch (message) {
    case WM_INPUT:
      HandleRawInputMessage(lparam);
      break;

    case WM_SETCURSOR:
      if (static_cast<UINT>(LOWORD(lparam)) == HTCLIENT &&
          hide_local_cursor_ && lock_active_ && IsTopWindowForeground() &&
          !IsIconic(hwnd) && IsWindowVisible(hwnd)) {
        SetCursor(nullptr);
        *handled = true;
        return TRUE;
      }
      break;

    case WM_ACTIVATE: {
      WORD active_state = LOWORD(wparam);
      if (active_state == WA_INACTIVE) {
        ReleaseLockAndCursor(true);
        EmitWindowFocusChanged(false);
      } else {
        EmitWindowFocusChanged(true);
      }
      break;
    }

    case WM_KILLFOCUS: {
      HWND new_focus = reinterpret_cast<HWND>(wparam);
      bool internal_focus =
          new_focus != nullptr &&
          (new_focus == top_hwnd_ || new_focus == view_hwnd_ ||
           IsChild(top_hwnd_, new_focus));
      if (!internal_focus) {
        ReleaseLockAndCursor(true);
        EmitWindowFocusChanged(false);
      }
      break;
    }

    case WM_DESTROY:
      ReleaseLockAndCursor(true);
      break;

    default:
      break;
  }
  return 0;
}

LRESULT RemotoInputHost::HandleViewMessage(HWND hwnd,
                                           UINT message,
                                           WPARAM wparam,
                                           LPARAM lparam,
                                           bool* handled) {
  switch (message) {
    case WM_SETCURSOR:
      if (static_cast<UINT>(LOWORD(lparam)) == HTCLIENT &&
          hide_local_cursor_ && lock_active_ && IsTopWindowForeground() &&
          !IsIconic(top_hwnd_) && IsWindowVisible(top_hwnd_)) {
        SetCursor(nullptr);
        *handled = true;
        return TRUE;
      }
      break;

    case WM_KILLFOCUS: {
      HWND new_focus = reinterpret_cast<HWND>(wparam);
      bool internal_focus =
          new_focus != nullptr &&
          (new_focus == top_hwnd_ || new_focus == view_hwnd_ ||
           IsChild(top_hwnd_, new_focus));
      if (!internal_focus) {
        ReleaseLockAndCursor(true);
        EmitWindowFocusChanged(false);
      }
      break;
    }

    case WM_DESTROY:
      ReleaseLockAndCursor(true);
      break;

    default:
      break;
  }
  return 0;
}
