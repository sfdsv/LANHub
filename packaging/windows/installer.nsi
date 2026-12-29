!define DESCRIPTION "LANHub Setup"
!include common.nsh
!include MUI2.nsh

OutFile "${OUTPUT}"
InstallDir "$LOCALAPPDATA\LANHub"
BrandingText "LANHub ${VERSION}  ·  Windows x64"
!define UNKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANHub"
!define UNFILE "Uninstall-LANHub.exe"
!define MUI_ICON "${STAGE}/lanhub.ico"
!define MUI_UNICON "${STAGE}/lanhub.ico"
!define MUI_ABORTWARNING
!define MUI_WELCOMEPAGE_TITLE "安装 LANHub ${VERSION}"
!define MUI_WELCOMEPAGE_TEXT "仅为当前用户安装到$\r$\n$INSTDIR$\r$\n$\r$\n升级前请完成传输、卸载挂载目录，并从托盘退出 LANHub。已有设备身份、配对和传输记录会保留。$\r$\n$\r$\n安装过程不会启用 SSH 服务。"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\lanhub-tray.exe"
!define MUI_FINISHPAGE_RUN_PARAMETERS "settings"
!define MUI_FINISHPAGE_RUN_TEXT "打开 LANHub"
!insertmacro MUI_PAGE_FINISH
!define MUI_WELCOMEPAGE_TITLE "卸载 LANHub"
!define MUI_WELCOMEPAGE_TEXT "请先完成传输、卸载挂载目录，并从托盘退出 LANHub。$\r$\n$\r$\n卸载仅移除程序和由它管理的快捷方式。本机身份、设备配置、传输记录和收到的文件将保留。"
!insertmacro MUI_UNPAGE_WELCOME
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH
!insertmacro MUI_LANGUAGE "SimpChinese"

; No alternate install directory or registry location can be selected via /D.
!macro PerUser
  SetShellVarContext current
  SetRegView 64
  StrCpy $INSTDIR "$LOCALAPPDATA\LANHub"
  InitPluginsDir
!macroend
Function .onInit
  !insertmacro PerUser
FunctionEnd
Function un.onInit
  !insertmacro PerUser
  ReadRegStr $0 HKCU "${UNKEY}" "InstallLocation"
  ${If} $0 != "$INSTDIR"
    MessageBox MB_ICONSTOP "无法确定安装目录归属。没有移除任何文件。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
FunctionEnd

; PowerShell runs without a terminal. The installer embeds its own immutable
; list; never enumerate application files using paths in a user-owned manifest.
!macro Maintain operation
  SetOutPath "$PLUGINSDIR"
  File "${WORK}/files.sha256"
  File "maintenance.ps1"
  nsExec::Exec /TIMEOUT=240000 '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File "$PLUGINSDIR\maintenance.ps1" -Action ${operation} -Root "$INSTDIR" -Digest ${DIGEST} -Executable "$EXEPATH"'
  Pop $0
  ${If} $0 != "0"
    ${If} $0 == "10"
      MessageBox MB_ICONSTOP "LANHub 正在使用中。请完成传输并从托盘退出，然后重试。" /SD IDOK
    ${ElseIf} $0 == "11"
      MessageBox MB_ICONSTOP "目标目录或身份文件异常。请检查目录权限与现有配置，不要覆盖密钥。" /SD IDOK
    ${ElseIf} $0 == "12"
      MessageBox MB_ICONSTOP "无法验证安装文件。请使用完整的 LANHub 安装包。" /SD IDOK
    ${ElseIf} $0 == "13"
      MessageBox MB_ICONSTOP "无法初始化设备或注册入口。请检查应用目录、已有快捷方式和设备配置。" /SD IDOK
    ${Else}
      MessageBox MB_ICONSTOP "无法完成操作。请检查目录权限和系统 PowerShell 设置。返回值 $0" /SD IDOK
    ${EndIf}
    SetErrorLevel 1
    Abort
  ${EndIf}
!macroend

Section "LANHub"
  DetailPrint "正在准备 LANHub 程序文件…"
  !include "${WORK}/payload.nsh"
  DetailPrint "正在检查现有安装并注册当前用户的应用入口…"
  !insertmacro Maintain Install
  SetOutPath "$INSTDIR"
  ClearErrors
  WriteUninstaller "$INSTDIR\${UNFILE}"
  IfErrors failed
  WriteRegStr HKCU "${UNKEY}" "DisplayName" "LANHub"
  WriteRegStr HKCU "${UNKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNKEY}" "DisplayIcon" "$INSTDIR\lanhub.ico"
  WriteRegStr HKCU "${UNKEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNKEY}" "UninstallString" '"$INSTDIR\${UNFILE}"'
  WriteRegDWORD HKCU "${UNKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNKEY}" "NoRepair" 1
  IfErrors failed
  Goto done
failed:
  MessageBox MB_ICONSTOP "无法注册卸载入口。请检查当前用户的目录和注册表权限。" /SD IDOK
  SetErrorLevel 1
  Abort
done:
SectionEnd

Section "Uninstall"
  DetailPrint "正在核对程序文件和快捷方式…"
  !insertmacro Maintain Remove
  Delete "$INSTDIR\${UNFILE}"
  DeleteRegKey HKCU "${UNKEY}"
  ; Intentionally leave the private installation directory and all user data.
SectionEnd
