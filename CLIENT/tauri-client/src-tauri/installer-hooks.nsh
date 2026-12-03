; softcam.dll is a DirectShow filter, so every application that opens the virtual
; camera maps it into its own address space. Windows then refuses to let the
; installer overwrite the file and NSIS reports the generic
; "Error opening file for writing: ...\AWC\softcam.dll".
;
; NVIDIA Broadcast is the usual offender: it enumerates capture devices when it
; starts and holds ours open for the whole session, so the failure repeats on
; every install even though AWC itself is not running.
;
; Ask before extracting, name the programs, and let the user close them. Note
; that skipping the copy is harmless when the DLL has not changed between
; versions - the file already on disk is then the same one.

; Process names of everything that mapped *our* softcam.dll. softcam is
; registered with a verbatim "\\?\" prefix, so match loosely on the install
; directory name rather than on a path prefix; that also keeps an unrelated
; vendor's DLL of the same name from being blamed.
!define SOFTCAM_HOLDERS "$$n = @(); Get-Process -ErrorAction SilentlyContinue | ForEach-Object { try { if ($$_.Modules | Where-Object { $$_.ModuleName -eq 'softcam.dll' -and $$_.FileName -like '*AWC*' }) { $$n += $$_.ProcessName } } catch {} }; $$n = $$n | Sort-Object -Unique; if ($$n) { [Console]::Out.Write(($$n -join ', ')) }"

!macro NSIS_HOOK_PREINSTALL
  softcam_holders_check:
  nsExec::ExecToStack `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "${SOFTCAM_HOLDERS}"`
  Pop $0
  Pop $1
  StrCmp $1 "" softcam_holders_done
    MessageBox MB_YESNOCANCEL|MB_ICONEXCLAMATION \
      "These programs are currently using the AWC virtual camera:$\r$\n$\r$\n    $1$\r$\n$\r$\nWindows will not let the installer replace softcam.dll while they hold it.$\r$\n$\r$\nYes  -  I closed them, check again$\r$\nNo   -  install anyway (the driver file will be skipped)$r$\n$\r$\nCancel  -  stop the installation" \
      IDYES softcam_holders_check IDNO softcam_holders_done
    Abort
  softcam_holders_done:
!macroend
