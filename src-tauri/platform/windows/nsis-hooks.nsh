!macro NSIS_HOOK_PREINSTALL
  IfFileExists "$INSTDIR\neardesk-service.exe" 0 +3
    nsExec::ExecToLog '"$INSTDIR\neardesk-service.exe" stop'
    Goto _nd_preinstall_done
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop NearDeskInput'
  Sleep 1000
  _nd_preinstall_done:
!macroend

!macro NSIS_HOOK_POSTINSTALL
  nsExec::ExecToLog '"$INSTDIR\neardesk-service.exe" install --start'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  IfFileExists "$INSTDIR\neardesk-service.exe" 0 +3
    nsExec::ExecToLog '"$INSTDIR\neardesk-service.exe" uninstall'
    Sleep 300
!macroend
