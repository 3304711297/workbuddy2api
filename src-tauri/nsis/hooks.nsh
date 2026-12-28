; Stop running WorkBuddy2API processes before install/uninstall so files under
; $INSTDIR are not locked by the GUI, the Rust sidecar kernel, or the retired
; Python backend (which would make NSIS fail with "Error opening file for writing").

!macro wb2a_stop_running_processes
  ; Rust sidecar kernel and GUI process trees. Exit code 128 ("not found") is expected when not running.
  nsExec::ExecToLog "taskkill /F /T /IM workbuddy2api-core.exe"
  Pop $0
  nsExec::ExecToLog "taskkill /F /T /IM workbuddy2api.exe"
  Pop $0
  ; Legacy Python backend only: match python*.exe whose command line contains converter.py.
  ; Never kill unrelated python.exe processes. Script is UTF-16LE base64 (-EncodedCommand):
  ; Get-CimInstance Win32_Process | Where-Object { $_.Name -like 'python*.exe' -and $_.CommandLine -like '*converter.py*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  nsExec::ExecToLog "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe -NoProfile -ExecutionPolicy Bypass -EncodedCommand RwBlAHQALQBDAGkAbQBJAG4AcwB0AGEAbgBjAGUAIABXAGkAbgAzADIAXwBQAHIAbwBjAGUAcwBzACAAfAAgAFcAaABlAHIAZQAtAE8AYgBqAGUAYwB0ACAAewAgACQAXwAuAE4AYQBtAGUAIAAtAGwAaQBrAGUAIAAnAHAAeQB0AGgAbwBuACoALgBlAHgAZQAnACAALQBhAG4AZAAgACQAXwAuAEMAbwBtAG0AYQBuAGQATABpAG4AZQAgAC0AbABpAGsAZQAgACcAKgBjAG8AbgB2AGUAcgB0AGUAcgAuAHAAeQAqACcAIAB9ACAAfAAgAEYAbwByAEUAYQBjAGgALQBPAGIAagBlAGMAdAAgAHsAIABTAHQAbwBwAC0AUAByAG8AYwBlAHMAcwAgAC0ASQBkACAAJABfAC4AUAByAG8AYwBlAHMAcwBJAGQAIAAtAEYAbwByAGMAZQAgAC0ARQByAHIAbwByAEEAYwB0AGkAbwBuACAAUwBpAGwAZQBuAHQAbAB5AEMAbwBuAHQAaQBuAHUAZQAgAH0A"
  Pop $0
  ; Give Windows a moment to release file handles before NSIS overwrites files.
  Sleep 500
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro wb2a_stop_running_processes
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro wb2a_stop_running_processes
!macroend
