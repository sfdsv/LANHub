; The installer, its uninstaller and the portable launcher all run as the
; interactive user. The Windows desktop release is native x86-64 throughout.
Target amd64-unicode
Unicode true
RequestExecutionLevel user
CRCCheck force
ManifestSupportedOS Win10
SetCompressor /SOLID lzma
Name "LANHub"
Icon "${STAGE}/lanhub.ico"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "LANHub"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${DESCRIPTION}"
VIAddVersionKey "LegalCopyright" "LANHub"
!include LogicLib.nsh
