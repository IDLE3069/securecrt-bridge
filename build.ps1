param(
  [ValidateSet('test','check','release')][string]$Mode='test',
  [switch]$Offline,
  [string]$ToolchainRoot=$env:SCB_TOOLCHAIN_ROOT,
  [string]$BinutilsDirectory=$env:SCB_BINUTILS_DIR
)
$ErrorActionPreference='Stop'
$originalFlags=$env:CARGO_ENCODED_RUSTFLAGS
$savedEnv=@{}
foreach($key in @('PATH','RUSTC','CARGO_HOME','CARGO_ENCODED_RUSTFLAGS',
                   'CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER','SCB_WINDRES',
                   'SCB_ENGINE_DLL','SCB_SESSION_EXE')) {
  $savedEnv[$key]=[Environment]::GetEnvironmentVariable($key,'Process')
}
Push-Location -LiteralPath $PSScriptRoot
try {
  # Always start with an empty payload. An earlier build may have used a
  # different checkout or target directory.
  $env:SCB_ENGINE_DLL=$null
  $env:SCB_SESSION_EXE=$null
  if(Test-Path (Join-Path $PSScriptRoot '.build/cargo-home')) {
    $env:CARGO_HOME=Join-Path $PSScriptRoot '.build/cargo-home'
  }
  $cargo='cargo'
  if($ToolchainRoot) {
    $cargo=Join-Path $ToolchainRoot 'bin/cargo.exe'
    $env:RUSTC=Join-Path $ToolchainRoot 'bin/rustc.exe'
    $env:PATH=(Join-Path $ToolchainRoot 'bin')+';'+$env:PATH
    $gnu=Join-Path $ToolchainRoot 'lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained'
    if(Test-Path (Join-Path $gnu 'x86_64-w64-mingw32-gcc.exe')) {
      $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=Join-Path $gnu 'x86_64-w64-mingw32-gcc.exe'
    }
  }
  if($BinutilsDirectory) {
    $env:PATH=$BinutilsDirectory+';'+$env:PATH
    $env:SCB_WINDRES=Join-Path $BinutilsDirectory 'windres.exe'
    $dlltool=Join-Path $BinutilsDirectory 'dlltool.exe'
  }
  if($Mode -eq 'release' -or $BinutilsDirectory) {
    # Cargo ignores the target-specific config when encoded flags are present.
    $flags=@('-C','target-feature=+crt-static')
    if($originalFlags) { $flags+=$originalFlags.Split([char]31) }
    elseif($env:RUSTFLAGS) { $flags+=($env:RUSTFLAGS.Trim() -split '\s+') }
    if($BinutilsDirectory) { $flags+=@('-C',"dlltool=$dlltool") }
    if($Mode -eq 'release') {
      # Panic locations in dependencies and inlined std code survive stripping.
      $compiler=if($env:RUSTC){$env:RUSTC}else{'rustc'}
      $sysroot=& $compiler --print sysroot
      if($LASTEXITCODE -ne 0 -or !$sysroot){throw 'Cannot determine Rust sysroot'}
      $cargoHome=if($env:CARGO_HOME){$env:CARGO_HOME}else{Join-Path $HOME '.cargo'}
      $targetDir=if($env:CARGO_TARGET_DIR){$env:CARGO_TARGET_DIR}else{'target'}
      $cargoHome=$ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($cargoHome)
      $targetDir=$ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($targetDir)
      $flags+=@("--remap-path-prefix=$HOME=user",
                "--remap-path-prefix=$PSScriptRoot=workspace",
                "--remap-path-prefix=$cargoHome=cargo",
                "--remap-path-prefix=$sysroot=rust",
                "--remap-path-prefix=$targetDir=target")
    }
    $env:CARGO_ENCODED_RUSTFLAGS=$flags -join [char]31
  }
  $common=@('--locked')
  if($Offline){$common+='--offline'}
  if($Mode -eq 'release') {
    & $cargo build @common --release -p scb-engine
    if($LASTEXITCODE -ne 0){throw 'Engine build failed'}
    $env:SCB_ENGINE_DLL=Join-Path $targetDir 'release/scb_engine.dll'
    & $cargo build @common --release -p securecrt-bridge --bin securecrt-session
    if($LASTEXITCODE -ne 0){throw 'Session console build failed'}
    $env:SCB_SESSION_EXE=Join-Path $targetDir 'release/securecrt-session.exe'
    & $cargo build @common --release -p securecrt-bridge --bin securecrt-bridge --bin securecrt-diagnose
  } elseif($Mode -eq 'check') { & $cargo check @common --workspace }
  else { & $cargo test @common --workspace --lib --bins }
  if($LASTEXITCODE -ne 0){throw 'Cargo failed'}
} finally {
  foreach($key in $savedEnv.Keys) {
    [Environment]::SetEnvironmentVariable($key,$savedEnv[$key],'Process')
  }
  Pop-Location
}
