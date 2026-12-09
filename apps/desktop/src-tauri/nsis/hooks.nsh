; Zing NSIS Installer & Uninstaller Hooks
; - Terminates browser-held Native Messaging host binaries (`zing-nmh.exe`, `idm-native-host.exe`)
;   and Zing-owned processes running under `$INSTDIR` or `$LOCALAPPDATA\Zing` without killing
;   unrelated user `ffmpeg.exe` / `ffprobe.exe` / `qjs.exe` instances.
; - Removes HKCU Native Messaging Host registry keys, Run\Zing, and `%LOCALAPPDATA%\Zing\native-messaging`
;   on clean uninstall (preserving user data during in-place upgrades).

!macro ZING_STOP_SCOPED_PROCESSES
  nsExec::ExecToLog `"$SYSDIR\taskkill.exe" /F /IM zing-nmh.exe /IM idm-native-host.exe`
  System::Call `Kernel32::SetEnvironmentVariable(t "ZING_INSTDIR", t "$INSTDIR")`
  nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -Command "$$roots = @($$env:ZING_INSTDIR, (Join-Path $$env:LOCALAPPDATA 'Zing')) | Where-Object { $$_ } | ForEach-Object { $$_.TrimEnd('\') + '\' }; $$targets = @('zing-desktop.exe','zing.exe','idmctl.exe','zing-nmh.exe','ffmpeg.exe','ffprobe.exe','qjs.exe','yt-dlp.exe'); Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { $$_.ExecutablePath -and ($$targets -contains $$_.Name.ToLowerInvariant()) -and ($$p = $$_.ExecutablePath) -and ($$roots | Where-Object { $$_.Length -gt 1 -and $$p.StartsWith($$_, [System.StringComparison]::OrdinalIgnoreCase) }) } | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force -ErrorAction SilentlyContinue }"`
  System::Call `Kernel32::SetEnvironmentVariable(t "ZING_INSTDIR", i 0)`
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro ZING_STOP_SCOPED_PROCESSES
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro ZING_STOP_SCOPED_PROCESSES
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    ; Remove HKCU Run autostart entry and Native Messaging Host registrations
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Zing"
    DeleteRegKey HKCU "Software\Google\Chrome\NativeMessagingHosts\com.zing.nmh"
    DeleteRegKey HKCU "Software\Microsoft\Edge\NativeMessagingHosts\com.zing.nmh"
    DeleteRegKey HKCU "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.zing.nmh"
    DeleteRegKey HKCU "Software\Mozilla\NativeMessagingHosts\com.zing.nmh"
    RMDir /r "$LOCALAPPDATA\Zing\native-messaging"

    ; Clean up opt-in HKCU .torrent and magnet: associations if they point to Zing
    DeleteRegKey HKCU "Software\Classes\Zing.Torrent"
    DeleteRegValue HKCU "Software\Classes\.torrent\OpenWithProgids" "Zing.Torrent"
    ReadRegStr $R0 HKCU "Software\Classes\.torrent" ""
    ${If} $R0 == "Zing.Torrent"
      ReadRegStr $R1 HKCU "Software\Classes\.torrent" "ZingBackup"
      ${If} $R1 != ""
        WriteRegStr HKCU "Software\Classes\.torrent" "" "$R1"
      ${Else}
        DeleteRegValue HKCU "Software\Classes\.torrent" ""
      ${EndIf}
      DeleteRegValue HKCU "Software\Classes\.torrent" "ZingBackup"
    ${EndIf}

    ReadRegStr $R0 HKCU "Software\Classes\magnet\shell\open\command" ""
    StrLen $R1 $R0
    StrCpy $R4 "0"
    ${If} $R1 >= 16
      IntOp $R5 $R1 - 16
      ${For} $R2 0 $R5
        StrCpy $R3 $R0 16 $R2
        ${If} $R3 == "zing-desktop.exe"
          StrCpy $R4 "1"
          ${ExitFor}
        ${EndIf}
      ${Next}
    ${EndIf}
    ${If} $R4 == "1"
      ReadRegStr $R6 HKCU "Software\Classes\magnet" "ZingBackupCmd"
      ${If} $R6 != ""
        WriteRegStr HKCU "Software\Classes\magnet\shell\open\command" "" "$R6"
        DeleteRegValue HKCU "Software\Classes\magnet" "ZingBackupCmd"
      ${Else}
        DeleteRegKey HKCU "Software\Classes\magnet"
      ${EndIf}
    ${EndIf}

    ; If the user opted in to deleting app data, also remove Zing's SQLite DB, torrent session, logs, and managed tools
    ${If} $DeleteAppDataCheckboxState = 1
      Delete "$LOCALAPPDATA\Zing\state.db"
      Delete "$LOCALAPPDATA\Zing\state.db-wal"
      Delete "$LOCALAPPDATA\Zing\state.db-shm"
      RMDir /r "$LOCALAPPDATA\Zing\torrent"
      RMDir /r "$LOCALAPPDATA\Zing\logs"
      RMDir /r "$LOCALAPPDATA\Zing\tmp"
      Delete "$LOCALAPPDATA\Zing\bin\yt-dlp.exe"
      Delete "$LOCALAPPDATA\Zing\bin\qjs.exe"
      Delete "$LOCALAPPDATA\Zing\bin\deno.exe"
      Delete "$LOCALAPPDATA\Zing\bin\manifest.json"
      RMDir /r "$LOCALAPPDATA\Zing\bin\ffmpeg"
      RMDir /r "$LOCALAPPDATA\Zing\EBWebView"
      RMDir /r "$APPDATA\com.zing.downloader"
    ${EndIf}
  ${EndIf}
!macroend
