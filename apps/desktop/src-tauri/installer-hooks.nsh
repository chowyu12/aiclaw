; electron-builder's UUID v5 for the published com.github.chowyu12.aiclaw app.
!define AICLAW_ELECTRON_KEY "Software\94aa0d67-c892-5967-97f0-1ad87cda785f"
!define AICLAW_ELECTRON_UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\94aa0d67-c892-5967-97f0-1ad87cda785f"
Var AiclawLegacyDir

!macro NSIS_HOOK_PREINSTALL
  Push $R0
  Push $R1
  ReadRegStr $R0 HKCU "${AICLAW_ELECTRON_KEY}" "InstallLocation"
  ReadRegStr $R1 HKCU "${AICLAW_ELECTRON_UNINSTALL_KEY}" "DisplayIcon"
  ${If} $R0 != ""
  ${AndIf} $R1 == "$R0\AIClaw.exe,0"
    GetFullPathName $R0 "$R0"
    ${GetRoot} "$R0" $R1
    ${If} $R1 != ""
    ${AndIf} $R0 != "$R1\"
    ${AndIf} ${FileExists} "$R0\AIClaw.exe"
    ${AndIf} ${FileExists} "$R0\resources\claw-agent.exe"
    ${AndIf} ${FileExists} "$R0\resources\app\package.json"
    ${AndIf} ${FileExists} "$R0\Uninstall AIClaw.exe"
      ReadRegStr $R1 HKCU "${MANUPRODUCTKEY}" ""
      ${If} $R1 == ""
      ${OrIf} $R1 == $R0
        ${If} $CmdLineInstallDir == ""
        ${OrIf} $INSTDIR == $R0
          StrCpy $AiclawLegacyDir $R0
          StrCpy $INSTDIR $R0
          SetOutPath "$INSTDIR"
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
  Pop $R1
  Pop $R0

  ${If} $AiclawLegacyDir != ""
    !insertmacro CheckIfAppIsRunning "$AiclawLegacyDir\AIClaw.exe" "${PRODUCTNAME}"
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ${If} $AiclawLegacyDir != ""
    ; Tauri has copied the application and registered its own uninstaller.
    ; An existing Electron shortcut may survive an interactive install.
    Push $R0
    !insertmacro IsShortcutTarget "$DESKTOP\${PRODUCTNAME}.lnk" "$AiclawLegacyDir\AIClaw.exe"
    Pop $R0
    ${If} $R0 = 1
      !insertmacro SetShortcutTarget "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    ${EndIf}
    !insertmacro IsShortcutTarget "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$AiclawLegacyDir\AIClaw.exe"
    Pop $R0
    ${If} $R0 = 1
      !insertmacro SetShortcutTarget "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    ${EndIf}
    Pop $R0

    ; Leave legacy data directories and unrelated files alone.
    Delete "$AiclawLegacyDir\AIClaw.exe"
    ${IfNot} ${FileExists} "$AiclawLegacyDir\AIClaw.exe"
      Delete "$AiclawLegacyDir\resources\claw-agent.exe"
      Delete "$AiclawLegacyDir\Uninstall AIClaw.exe"
      DeleteRegKey HKCU "${AICLAW_ELECTRON_UNINSTALL_KEY}"
      DeleteRegKey HKCU "${AICLAW_ELECTRON_KEY}"
    ${EndIf}
  ${EndIf}
!macroend
