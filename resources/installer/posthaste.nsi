; Posthaste per-user Windows installer.
;
; Built by scripts/build-installer.ps1, which passes:
;   /DVERSION       package version, for display and the uninstall entry
;   /DFILE_VERSION  four-part numeric version for VIProductVersion
;   /DSOURCE_DIR    target/dist-staging from scripts/build-dist.ps1
;   /DOUTPUT        output installer path
;   /DICON          application icon
;
; The installer runs per user without elevation. It must stay in sync with
; docs/release.md and the release-build OpenSpec capability.

!ifndef VERSION
  !error "VERSION is not defined; pass /DVERSION=<package version>."
!endif
!ifndef FILE_VERSION
  !error "FILE_VERSION is not defined; pass /DFILE_VERSION=<x.x.x.x>."
!endif
!ifndef SOURCE_DIR
  !error "SOURCE_DIR is not defined; pass /DSOURCE_DIR=<staging directory>."
!endif
!ifndef OUTPUT
  !error "OUTPUT is not defined; pass /DOUTPUT=<installer path>."
!endif
!ifndef ICON
  !error "ICON is not defined; pass /DICON=<icon path>."
!endif

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user

!define APP_NAME "Posthaste"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Posthaste"

Name "${APP_NAME}"
Caption "${APP_NAME} ${VERSION} Setup"
OutFile "${OUTPUT}"
InstallDir "$LOCALAPPDATA\Programs\Posthaste"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"

VIProductVersion "${FILE_VERSION}"
VIAddVersionKey /LANG=1033 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=1033 "FileDescription" "${APP_NAME} installer"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "Copyright (c) 2026 Moler1995"

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING

!include "MUI2.nsh"
!include "LogicLib.nsh"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; Abort before touching an installation while the application is running.
; tasklist filters by image name and find turns the result into an exit code,
; so localized tasklist output does not matter. Silent mode exits non-zero
; instead of showing a message.
!macro AbortIfRunning
  nsExec::ExecToStack 'cmd /c tasklist /FI "IMAGENAME eq posthaste.exe" /NH | find /I "posthaste.exe"'
  Pop $0
  Pop $1
  ${If} $0 == 0
    ${If} ${Silent}
      SetErrorLevel 1
      Quit
    ${Else}
      MessageBox MB_ICONSTOP|MB_OK "Posthaste is running. Close it and run this again." /SD IDOK
      Quit
    ${EndIf}
  ${EndIf}
!macroend

Function .onInit
  !insertmacro AbortIfRunning
FunctionEnd

Function un.onInit
  !insertmacro AbortIfRunning
FunctionEnd

Section "Posthaste" SecInstall
  SectionIn RO
  SetShellVarContext current
  SetOutPath "$INSTDIR"

  File "${SOURCE_DIR}\posthaste.exe"
  File "${SOURCE_DIR}\README.md"
  File "${SOURCE_DIR}\LICENSE"
  File "${SOURCE_DIR}\OFL.txt"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS"
  CreateShortCut "$SMPROGRAMS\Posthaste.lnk" "$INSTDIR\posthaste.exe" "" "$INSTDIR\posthaste.exe" 0

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\posthaste.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  Delete "$INSTDIR\posthaste.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\OFL.txt"
  Delete "$SMPROGRAMS\Posthaste.lnk"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
