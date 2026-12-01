; Zing NSIS Installer & Uninstaller Hooks
; - Terminates browser-held Native Messaging host binaries (`zing-nmh.exe`, `idm-native-host.exe`)
;   before install/upgrade/uninstall so file replacement never fails with sharing violations.
; - Removes HKCU Native Messaging Host registry keys and `%LOCALAPPDATA%\Zing\native-messaging`
;   on clean uninstall (preserving user data during in-place upgrades).

!macro NSIS_HOOK_PREINSTALL
  nsExec::ExecToLog 'taskkill /F /IM zing-nmh.exe /IM idm-native-host.exe /IM ffmpeg.exe /IM ffprobe.exe /IM qjs.exe'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::ExecToLog 'taskkill /F /IM zing-nmh.exe /IM idm-native-host.exe /IM ffmpeg.exe /IM ffprobe.exe /IM qjs.exe'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    ; Remove HKCU Native Messaging Host registrations for Chrome, Edge, Brave, and Firefox
    DeleteRegKey HKCU "Software\Google\Chrome\NativeMessagingHosts\com.zing.nmh"
    DeleteRegKey HKCU "Software\Microsoft\Edge\NativeMessagingHosts\com.zing.nmh"
    DeleteRegKey HKCU "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.zing.nmh"
    DeleteRegKey HKCU "Software\Mozilla\NativeMessagingHosts\com.zing.nmh"
    RMDir /r "$LOCALAPPDATA\Zing\native-messaging"

    ; If the user opted in to deleting app data, also remove Zing's SQLite DB, logs, and managed tools
    ${If} $DeleteAppDataCheckboxState = 1
      Delete "$LOCALAPPDATA\Zing\state.db"
      Delete "$LOCALAPPDATA\Zing\state.db-wal"
      Delete "$LOCALAPPDATA\Zing\state.db-shm"
      RMDir /r "$LOCALAPPDATA\Zing\logs"
      RMDir /r "$LOCALAPPDATA\Zing\tmp"
      Delete "$LOCALAPPDATA\Zing\bin\yt-dlp.exe"
      Delete "$LOCALAPPDATA\Zing\bin\qjs.exe"
      Delete "$LOCALAPPDATA\Zing\bin\deno.exe"
      Delete "$LOCALAPPDATA\Zing\bin\manifest.json"
      RMDir /r "$LOCALAPPDATA\Zing\bin\ffmpeg"
    ${EndIf}
  ${EndIf}
!macroend
