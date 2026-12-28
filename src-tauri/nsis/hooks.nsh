; Stop running WorkBuddy2API processes before install/uninstall so files under
; $INSTDIR are not locked by the GUI, the Rust sidecar kernel, or the retired
; Python backend (which would make NSIS fail with "Error opening file for writing").
; On uninstall, also remove the HKCU Run autostart entry created by the app.

!macro wb2a_stop_running_processes
  ; Rust sidecar kernel and GUI process trees. Exit code 128 ("not found") is expected when not running.
  nsExec::ExecToLog `"$SYSDIR\taskkill.exe" /F /T /IM workbuddy2api-core.exe`
  Pop $0
  nsExec::ExecToLog `"$SYSDIR\taskkill.exe" /F /T /IM workbuddy2api.exe`
  Pop $0
  ; Retired Python backend only: match python*.exe/pythonw*.exe whose command line points to this project's converter.py.
  ; Plaintext PowerShell command (no -EncodedCommand / -ExecutionPolicy Bypass) to reduce AV false positives.
  nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -Command "Get-CimInstance Win32_Process | Where-Object { ($_.Name -like 'python*.exe' -or $_.Name -like 'pythonw*.exe') -and ($_.CommandLine -like '*workbuddy2api*converter.py*' -or $_.CommandLine -like '*codebuddy2openai*converter.py*') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }"`
  Pop $0
  ; Give Windows a moment to release file handles before NSIS overwrites files.
  Sleep 500
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro wb2a_stop_running_processes
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro wb2a_stop_running_processes
  ; Remove HKCU Run autostart entry if present (non-zero when absent is expected).
  nsExec::ExecToLog `"$SYSDIR\reg.exe" delete "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v "WorkBuddy2API" /f`
  Pop $0
!macroend
