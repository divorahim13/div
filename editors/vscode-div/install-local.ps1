# 1-Click Local Installer for the Official DIV VS Code Extension (Zero npm required!)
$ErrorActionPreference = "Stop"

$srcDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$extRoot = Join-Path $env:USERPROFILE ".vscode\extensions\div-lang.div-lang-0.3.3"

Write-Host "Installing DIV VS Code Extension to: $extRoot" -ForegroundColor Cyan
if (Test-Path $extRoot) {
    Remove-Item -Recurse -Force $extRoot
}
New-Item -ItemType Directory -Path $extRoot -Force | Out-Null

Copy-Item (Join-Path $srcDir "package.json") $extRoot
Copy-Item (Join-Path $srcDir "language-configuration.json") $extRoot
Copy-Item (Join-Path $srcDir "extension.js") $extRoot
Copy-Item (Join-Path $srcDir "README.md") $extRoot
Copy-Item -Recurse (Join-Path $srcDir "syntaxes") (Join-Path $extRoot "syntaxes")

Write-Host ""
Write-Host "DONE! Reload VS Code (Ctrl+Shift+P -> 'Developer: Reload Window') and open any .div file!" -ForegroundColor Green
Write-Host "Tip: Set `div.compilerPath` in VS Code Settings if `div.exe` is not on your PATH." -ForegroundColor Yellow
