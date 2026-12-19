; The unattended service runs its own copy of the program with full system
; rights: it must not outlive the app. Updates keep it.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --remote-service-uninstall'
  ${EndIf}
!macroend
