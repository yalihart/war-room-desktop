# Authenticode-sign a release binary. The certificate stays with the distributor.
# This script does not embed a secret. Example:
#   ./tool/sign_windows.ps1 -Exe ..\target\release\warroom.exe -Pfx C:\keys\warroom.pfx
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Pfx,
    [string]$Timestamp = "http://timestamp.digicert.com"
)
$ErrorActionPreference = "Stop"
if (-not (Get-Command signtool -ErrorAction SilentlyContinue)) {
    Write-Error "signtool was not found. Install the Windows SDK signing tools."
}
# /fd SHA256, no extra network besides the timestamp counter. The app itself
# verifies with WTD_REVOKE_NONE and WTD_CACHE_ONLY_URL_RETRIEVAL so launch
# does not phone home.
& signtool sign /fd SHA256 /f $Pfx /tr $Timestamp /td SHA256 $Exe
& signtool verify /pa $Exe
