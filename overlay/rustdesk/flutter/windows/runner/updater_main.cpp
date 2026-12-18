#include <windows.h>

#include "service_control.h"

int APIENTRY wWinMain(_In_ HINSTANCE instance,
                      _In_opt_ HINSTANCE prev,
                      _In_ wchar_t* command_line,
                      _In_ int show_command) {
  (void)instance;
  (void)prev;
  (void)show_command;

  if (const auto result = service_control::HandleCommand(command_line);
      result.has_value()) {
    return static_cast<int>(*result);
  }
  return static_cast<int>(ERROR_BAD_ARGUMENTS);
}
