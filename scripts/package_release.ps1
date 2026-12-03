param(
    [string]$Version = "1.1.0",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

if (-not $SkipBuild) {
    Write-Host "[1/4] Building release workspace (14 crates)..." -ForegroundColor Cyan
    cargo build --release --workspace
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release --workspace failed with exit code $LASTEXITCODE"
    }
}

$PkgName = "div-$Version-windows-x86_64"
$DistRoot = Join-Path $RepoRoot "dist"
$StageDir = Join-Path $DistRoot $PkgName
$ZipPath  = Join-Path $DistRoot "$PkgName.zip"
$SumsPath = Join-Path $DistRoot "SHA256SUMS.txt"

Write-Host "[2/4] Staging release bundle at $StageDir..." -ForegroundColor Cyan
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
if (Test-Path $ZipPath)  { Remove-Item -Force $ZipPath }

New-Item -ItemType Directory -Force -Path `
    (Join-Path $StageDir "bin"), `
    (Join-Path $StageDir "docs"), `
    (Join-Path $StageDir "examples"), `
    (Join-Path $StageDir "editors") | Out-Null

# Core binaries & runtime
Copy-Item (Join-Path $RepoRoot "target\release\div.exe")        (Join-Path $StageDir "bin\div.exe")
Copy-Item (Join-Path $RepoRoot "target\release\div_rt.dll")     (Join-Path $StageDir "bin\div_rt.dll")
Copy-Item (Join-Path $RepoRoot "target\release\div_rt.dll.lib") (Join-Path $StageDir "bin\div_rt.dll.lib")

# Root documentation & frozen ABI spec
Copy-Item (Join-Path $RepoRoot "README.md")            (Join-Path $StageDir "README.md")
Copy-Item (Join-Path $RepoRoot "CHANGELOG.md")         (Join-Path $StageDir "CHANGELOG.md")
Copy-Item (Join-Path $RepoRoot "LICENSE")              (Join-Path $StageDir "LICENSE")
Copy-Item (Join-Path $RepoRoot "docs\THE_DIV_BOOK.md") (Join-Path $StageDir "docs\THE_DIV_BOOK.md")
Copy-Item (Join-Path $RepoRoot "docs\DIV_ABI_V1.md")   (Join-Path $StageDir "docs\DIV_ABI_V1.md")

# Examples & VS Code extension
Copy-Item -Recurse -Force (Join-Path $RepoRoot "examples\*")          (Join-Path $StageDir "examples")
Copy-Item -Recurse -Force (Join-Path $RepoRoot "editors\vscode-div")  (Join-Path $StageDir "editors\vscode-div")

# Strip any transient build artifacts inside copied examples
Get-ChildItem -Path (Join-Path $StageDir "examples") -Recurse -Directory -Filter "dist" |
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

# Generate clean user-level Windows installer script
$Installer = @'
param(
    [string]$InstallDir = "$env:LOCALAPPDATA\Programs\DIV"
)
$ErrorActionPreference = "Stop"
$SourceDir = $PSScriptRoot

Write-Host "Installing DIV v1.1.0 to $InstallDir..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Recurse -Force (Join-Path $SourceDir "bin")      $InstallDir
Copy-Item -Recurse -Force (Join-Path $SourceDir "docs")     $InstallDir
Copy-Item -Recurse -Force (Join-Path $SourceDir "examples") $InstallDir
Copy-Item -Recurse -Force (Join-Path $SourceDir "editors")  $InstallDir
Copy-Item -Force (Join-Path $SourceDir "README.md"), (Join-Path $SourceDir "CHANGELOG.md"), (Join-Path $SourceDir "LICENSE") $InstallDir

$BinDir = Join-Path $InstallDir "bin"
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not ($UserPath -split ';' | Where-Object { $_ -eq $BinDir })) {
    $NewPath = if ([string]::IsNullOrWhiteSpace($UserPath)) { $BinDir } else { "$UserPath;$BinDir" }
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    Write-Host "Added $BinDir to User PATH. Restart your terminal to use `div` globally." -ForegroundColor Green
} else {
    Write-Host "$BinDir is already on your User PATH." -ForegroundColor Green
}

Write-Host "`nRunning self-check (`div doctor`)..." -ForegroundColor Cyan
& (Join-Path $BinDir "div.exe") doctor
'@
Set-Content -Path (Join-Path $StageDir "install.ps1") -Value $Installer -Encoding UTF8

Write-Host "[3/4] Compressing $ZipPath..." -ForegroundColor Cyan
Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal

Write-Host "[4/4] Computing SHA-256 checksums..." -ForegroundColor Cyan
$HashTargets = @(
    @{ Rel = "$PkgName.zip";             Full = $ZipPath },
    @{ Rel = "$PkgName/bin/div.exe";     Full = (Join-Path $StageDir "bin\div.exe") },
    @{ Rel = "$PkgName/bin/div_rt.dll";  Full = (Join-Path $StageDir "bin\div_rt.dll") }
)
$Lines = foreach ($item in $HashTargets) {
    $h = (Get-FileHash -Path $item.Full -Algorithm SHA256).Hash.ToLowerInvariant()
    "$h  $($item.Rel)"
}
Set-Content -Path $SumsPath -Value ($Lines -join "`n") -Encoding ASCII

$ZipSize = (Get-Item $ZipPath).Length
$ExeSize = (Get-Item (Join-Path $StageDir "bin\div.exe")).Length
$DllSize = (Get-Item (Join-Path $StageDir "bin\div_rt.dll")).Length

Write-Host "`nPACKAGED DIV v$Version SUCCESSFULLY!" -ForegroundColor Green
Write-Host "  Archive   : $ZipPath ($ZipSize bytes)"
Write-Host "  div.exe   : $ExeSize bytes"
Write-Host "  div_rt.dll: $DllSize bytes"
Write-Host "  Checksums : $SumsPath"
Get-Content $SumsPath
