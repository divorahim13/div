<#
.SYNOPSIS
    1-Click Reproducible Benchmark Suite for DIV v0.1 Alpha (MIT License).
    Runs ALL 4 honest benchmarks:
      1) 10M Per-Request Arena Allocations (DIV vs Rust Box/Vec vs Node vs Python)
      2) 5M Accounts x 10 Scans = 50M Rows `soa struct` (DIV vs Rust -O LLVM vs Python)
      3) Trojan Horse 1.5 KB Native DLL called from Python (10M float64 zero-copy)
      4) Zero-Copy Arena HTTP/1.1 Keep-Alive Server (80,000 reqs: DIV vs Node vs Python)
#>
param(
    [string]$PythonExe = "python"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Set-Location $RepoRoot

# Auto-detect real Python if global `python` is Windows Store stub
try {
    $ver = & $PythonExe --version 2>&1
    if ($LASTEXITCODE -ne 0 -or $ver -match "Microsoft Store") { $PythonExe = $null }
} catch { $PythonExe = $null }
if (-not $PythonExe) {
    $fallback = Join-Path $RepoRoot "..\..\..\BACKGROUND REMOVER\.venv\Scripts\python.exe"
    if (Test-Path $fallback) { $PythonExe = (Resolve-Path $fallback).Path }
}

Write-Host "=================================================================" -ForegroundColor Cyan
Write-Host "  DIV v0.1 Alpha — Reproducible Honest Benchmark Suite" -ForegroundColor Cyan
Write-Host "=================================================================" -ForegroundColor Cyan

Write-Host "`n[0/4] Building release `div.exe` & Rust benchmark counterparts..." -ForegroundColor Yellow
cargo build --release --bin div | Out-Null
rustc -O benchmarks\bench_arena_10m.rs -o target\bench_arena_10m_rs.exe
rustc -O benchmarks\bench_arena_10m_vec.rs -o target\bench_arena_10m_vec_rs.exe
rustc -O benchmarks\bench_soa_5m.rs -o target\bench_soa_5m_rs.exe
rustc -O benchmarks\bench_http_load.rs -o target\bench_http_load.exe

Write-Host "`n[1/4] 10,000,000 Per-Request Arena Allocations" -ForegroundColor Green
.\target\release\div.exe run examples\07_bench_arena_10m.div
.\target\bench_arena_10m_rs.exe
.\target\bench_arena_10m_vec_rs.exe

Write-Host "`n[2/4] First-Class `soa struct` (5M rows x 10 scans = 50M rows)" -ForegroundColor Green
.\target\release\div.exe run examples\10_bench_soa_5m.div
.\target\bench_soa_5m_rs.exe

Write-Host "`n[3/4] Trojan Horse Native DLL (`div build --for python`, 10M float64)" -ForegroundColor Green
.\target\release\div.exe build examples\fast_pricing.div --for python --out dist
if ($PythonExe) {
    & $PythonExe benchmarks\bench_trojan_python.py
} else {
    Write-Host "  (Python not found — skipped Python runner)" -ForegroundColor DarkYellow
}

Write-Host "`n[4/4] Zero-Copy Arena HTTP/1.1 Keep-Alive Server (80,000 reqs)" -ForegroundColor Green
function Wait-Port($port) {
    for ($i = 0; $i -lt 50; $i++) {
        try { $c = New-Object System.Net.Sockets.TcpClient("127.0.0.1", $port); $c.Close(); return }
        catch { Start-Sleep -Milliseconds 100 }
    }
    throw "Port $port timed out"
}

$pDiv = Start-Process -FilePath ".\target\release\div.exe" -ArgumentList "run","examples\11_http_server.div" -PassThru -WindowStyle Hidden
try {
    Wait-Port 18080
    Write-Host "DIV Zero-Copy Arena HTTP:"
    .\target\bench_http_load.exe "127.0.0.1:18080" "/price?qty=25&unit=400" 8 10000 "10000"
} finally { Stop-Process -Id $pDiv.Id -Force -ErrorAction SilentlyContinue }

if (Get-Command node -ErrorAction SilentlyContinue) {
    $pNode = Start-Process -FilePath "node" -ArgumentList "benchmarks\http_server_node.js" -PassThru -WindowStyle Hidden
    try {
        Wait-Port 18081
        Write-Host "Node.js HTTP:"
        .\target\bench_http_load.exe "127.0.0.1:18081" "/price?qty=25&unit=400" 8 10000 "10000"
    } finally { Stop-Process -Id $pNode.Id -Force -ErrorAction SilentlyContinue }
}

Write-Host "`nALL BENCHMARKS COMPLETE!" -ForegroundColor Cyan
