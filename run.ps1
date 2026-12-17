$ErrorActionPreference = 'Stop'
$appDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$exe = Join-Path $appDir 'target\release\AniVideo1Shrink.exe'

if (-not (Test-Path -LiteralPath $exe)) {
    Write-Host "Release executable not found. Building with cargo build --release..."
    foreach ($p in @('C:\msys64\ucrt64\bin', "$env:USERPROFILE\.cargo\bin")) {
        if ((Test-Path -LiteralPath $p) -and ($env:PATH -notlike "*$p*")) {
            $env:PATH = "$p;$env:PATH"
        }
    }
    Push-Location $appDir
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed." }
    } finally {
        Pop-Location
    }
}

$dllTarget = Join-Path (Split-Path -Parent $exe) 'WebView2Loader.dll'
if (-not (Test-Path -LiteralPath $dllTarget)) {
    $dllSource = Get-ChildItem (Join-Path $appDir 'target\release\build') -Recurse -Filter 'WebView2Loader.dll' -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match 'x64' } | Select-Object -First 1
    if ($dllSource) {
        Copy-Item -LiteralPath $dllSource.FullName -Destination $dllTarget -Force
    }
}

Start-Process -FilePath $exe -WorkingDirectory (Split-Path -Parent $exe)
