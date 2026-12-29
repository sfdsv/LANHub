; This silent launcher does not extract files or install shortcuts.
!define DESCRIPTION "LANHub Portable"
!include common.nsh
OutFile "${STAGE}/LANHub.exe"
SilentInstall silent
AutoCloseWindow true
LoadLanguageFile "${NSISDIR}/Contrib/Language files/SimpChinese.nlf"

Section
  SetOutPath "$EXEDIR"
  IfFileExists "$EXEDIR\portable.flag" 0 incomplete
  !include "${WORK}/portable-files.nsh"
  System::Call 'kernel32::SetEnvironmentVariableW(w "LANHUB_HOME", p 0)'
  ClearErrors
  Exec '"$EXEDIR\lanhub-tray.exe" settings'
  IfErrors incomplete
  SetErrorLevel 0
  Quit
incomplete:
  MessageBox MB_ICONSTOP "无法打开 LANHub。请先完整解压便携包，再双击 LANHub.exe。"
  SetErrorLevel 3
  Quit
SectionEnd
