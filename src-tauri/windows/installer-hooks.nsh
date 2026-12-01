; Tauri NSIS hooks: take over an existing Electron install.
;
; The Electron build (electron-builder, per-user, appId com.dayzbeanlauncher.app)
; and this one have different app ids, install folders and uninstall entries,
; so without this an update from the Electron updater (which runs the new
; installer with /S) leaves two launchers side by side: two Add/Remove entries,
; colliding shortcuts, and two autostart entries starting two launchers.
;
; PREINSTALL runs the Electron uninstaller silently before our files and
; shortcuts are written (its shortcuts share our names). User data is kept:
; electron-builder only deletes %APPDATA%\dayz-bean-launcher when
; deleteAppDataOnUninstall is set, which it is not — the app copies config.json
; from there on first start (migrate_legacy_electron_data in lib.rs).
;
; The autostart choice carries over: Electron's Run value (named after its
; AppUserModelId) is replaced by ours.

; electron-builder's uninstall key is the UUIDv5 of the appId in its namespace
; 50e065bc-3134-11e6-9bab-38c9862bdaf3.
!define DZBL_ELECTRON_GUID "cd4336a1-fafb-5e1f-9ca1-b186973b36a2"
!define DZBL_RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define DZBL_UNINSTALL_ROOT "Software\Microsoft\Windows\CurrentVersion\Uninstall"

Var DzblHadElectronAutostart
Var DzblReplacedElectron

; Tauri's template kills the running launcher, waits exactly `Sleep 500`, never
; re-checks that it died, and never tests whether the `File` copy that follows
; worked -- WriteUninstaller runs either way. install_update spawns this
; installer with /S and then calls app.exit(0), so the two really do race, and
; on a 21 MB exe that is still shutting down 500 ms is a guess, not a check.
;
; This macro was written to explain an endless staging reinstall loop, and that
; diagnosis was WRONG. The loop came from the publish step picking the stale
; installer the cargo cache had restored, so every update reinstalled the same
; old binary (fixed in 86fb996a, "publish the installer this build made").
; Running the installer by hand against a stopped launcher showed the `File`
; copy succeeding every time: the image lock was never the problem, and this
; wait has never been observed to fire.
;
; So it stays as belt and braces over the stock 500 ms, not as the fix for a
; bug we have seen. Opening the binary for append is at least the direct test
; of the thing that would matter -- a running image refuses write sharing --
; rather than guessing at a delay. Append neither truncates nor, behind the
; FileExists guard, creates: a first install must not leave an empty exe behind.
!macro DZBL_WAIT_UNTIL_BINARY_IS_WRITABLE
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    StrCpy $R1 0
    ${Do}
      ClearErrors
      FileOpen $R0 "$INSTDIR\${MAINBINARYNAME}.exe" a
      ${IfNot} ${Errors}
        FileClose $R0
        ${ExitDo}
      ${EndIf}
      ${If} $R1 >= 60
        ; 30 s. Leave it to Tauri's own kill rather than hanging a silent
        ; install forever; a wedged launcher is a different problem.
        DetailPrint "Launcher binary still locked after 30s; continuing."
        ${ExitDo}
      ${EndIf}
      ${If} $R1 == 0
        DetailPrint "Waiting for the running launcher to release its binary..."
      ${EndIf}
      Sleep 500
      IntOp $R1 $R1 + 1
    ${Loop}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  StrCpy $DzblHadElectronAutostart "0"
  StrCpy $DzblReplacedElectron "0"

  ; Electron's login item: app.setLoginItemSettings names it after the AUMID.
  ReadRegStr $0 HKCU "${DZBL_RUN_KEY}" "com.dayzlaunch.beans"
  ${If} $0 != ""
    StrCpy $DzblHadElectronAutostart "1"
    DeleteRegValue HKCU "${DZBL_RUN_KEY}" "com.dayzlaunch.beans"
  ${EndIf}
  ReadRegStr $0 HKCU "${DZBL_RUN_KEY}" "electron.app.Day(Z) Beans Launcher"
  ${If} $0 != ""
    StrCpy $DzblHadElectronAutostart "1"
    DeleteRegValue HKCU "${DZBL_RUN_KEY}" "electron.app.Day(Z) Beans Launcher"
  ${EndIf}

  ; The Electron uninstaller, silent. Both key spellings electron-builder used.
  StrCpy $2 "${DZBL_UNINSTALL_ROOT}\${DZBL_ELECTRON_GUID}"
  ReadRegStr $0 HKCU "$2" "QuietUninstallString"
  ${If} $0 == ""
    StrCpy $2 "${DZBL_UNINSTALL_ROOT}\{${DZBL_ELECTRON_GUID}}"
    ReadRegStr $0 HKCU "$2" "QuietUninstallString"
  ${EndIf}
  ReadRegStr $3 HKCU "$2" "InstallLocation"
  ${If} $3 == ""
    ; electron-builder keeps it under its own key, Software\<guid>.
    ReadRegStr $3 HKCU "Software\${DZBL_ELECTRON_GUID}" "InstallLocation"
  ${EndIf}
  ${If} $0 != ""
    DetailPrint "Removing the previous (Electron) Day(Z) Beans Launcher..."
    StrCpy $DzblReplacedElectron "1"
    ; An NSIS uninstaller re-launches itself from %TEMP% and returns at once;
    ; `_?=<dir>` makes it run in place so ExecWait really waits for it.
    ${If} $3 != ""
      ExecWait '$0 _?=$3' $1
      ; Run in place, it cannot delete itself or its folder.
      Delete "$3\Uninstall Day(Z) Beans Launcher.exe"
      RMDir "$3"
    ${Else}
      ExecWait '$0' $1
      Sleep 3000
    ${EndIf}
    DetailPrint "Electron uninstaller exited with $1"
  ${EndIf}

  ; Last thing before CheckIfAppIsRunning and the file copy, so the launcher
  ; gets every moment it can to exit. Uses $R0/$R1, not the $0-$3 above.
  !insertmacro DZBL_WAIT_UNTIL_BINARY_IS_WRITABLE
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ${If} $DzblHadElectronAutostart == "1"
    ; Same value set_auto_start writes (handlers.rs).
    WriteRegStr HKCU "${DZBL_RUN_KEY}" "DayZBeansLauncher" '"$INSTDIR\${MAINBINARYNAME}.exe" --minimized'
  ${EndIf}

  ; The Electron updater runs this installer with /S alone and has already
  ; quit, so nothing would start the launcher again: to the player it closes
  ; after the splash for good. Tauri's own relaunch (.onInstSuccess) only runs
  ; with /R, which install_update now passes; this covers the Electron builds
  ; already out there, and stays out of the way when /R is given.
  ${If} ${Silent}
  ${AndIf} $DzblReplacedElectron == "1"
    ClearErrors
    ${GetOptions} $CMDLINE "/R" $R0
    ${If} ${Errors}
      nsis_tauri_utils::RunAsUser "$INSTDIR\${MAINBINARYNAME}.exe" ""
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; Never leave a login item pointing at a removed exe.
  DeleteRegValue HKCU "${DZBL_RUN_KEY}" "DayZBeansLauncher"
!macroend
