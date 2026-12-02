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
    ${EndIf}
  ${EndIf}
!macroend
