param(
  [string]$NsisPath=$env:SCB_NSIS_PATH,
  [string]$Payload,
  [string]$OutputDirectory=(Join-Path $PSScriptRoot 'dist')
)
$ErrorActionPreference='Stop'
if(!$Payload) {
  # build.ps1 runs Cargo from the project root, including for relative targets.
  $targetDir=if($env:CARGO_TARGET_DIR){$env:CARGO_TARGET_DIR}else{'target'}
  if(![IO.Path]::IsPathRooted($targetDir)) { $targetDir=Join-Path $PSScriptRoot $targetDir }
  $Payload=Join-Path $targetDir 'release/securecrt-bridge.exe'
}
if(!$NsisPath) { $NsisPath=(Get-Command makensis.exe -ErrorAction SilentlyContinue).Source }
if(!$NsisPath) {
  $scbInstalledNsis=Join-Path ${env:ProgramFiles(x86)} 'NSIS/makensis.exe'
  if(Test-Path -LiteralPath $scbInstalledNsis){ $NsisPath=$scbInstalledNsis }
}
if(!$NsisPath -or !(Test-Path -LiteralPath $NsisPath)) { throw 'Provide -NsisPath pointing to an existing NSIS 3 makensis.exe.' }
if(!(Test-Path -LiteralPath $Payload)) { throw 'Build the release payload first with build.ps1 release.' }
$version=((Get-Content -LiteralPath (Join-Path $PSScriptRoot 'Cargo.toml') -Raw) | Select-String 'version = "([^"]+)"').Matches[0].Groups[1].Value
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$Payload=(Resolve-Path -LiteralPath $Payload).ProviderPath
$OutputDirectory=(Resolve-Path -LiteralPath $OutputDirectory).ProviderPath
& $NsisPath /V3 /INPUTCHARSET UTF8 "/DVERSION=$version" "/DPAYLOAD=$Payload" "/DOUTPUT=$OutputDirectory" (Join-Path $PSScriptRoot 'installer/setup.nsi')
if($LASTEXITCODE -ne 0){throw 'NSIS packaging failed'}
$scbSetup=Join-Path $OutputDirectory "SecureCRTBridge-$version-Setup.exe"
$digest=(Get-FileHash -LiteralPath $scbSetup -Algorithm SHA256).Hash.ToLowerInvariant()
$fileName=Split-Path -Leaf $scbSetup
[IO.File]::WriteAllText((Join-Path (Resolve-Path -LiteralPath $OutputDirectory).Path "SHA256-$version.txt"), "$digest  $fileName`n", [Text.UTF8Encoding]::new($false))
Get-Item -LiteralPath $scbSetup | Select-Object FullName,Length
