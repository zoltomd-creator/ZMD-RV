<#
.SYNOPSIS
    Automated multi-location benchmark runner, coordinate bookmarker, and log summary parser.

.DESCRIPTION
    Wraps scripts\play.ps1 without modifying its settings (keeping launcher/script sync green).

    Modes:
      1. Bookmark mode (-Bookmark):
         Launches the game with VICTORY_BENCH_COORDS=1 (-SkipIntro, -Log).
         Walk/drive to heavy areas and press F9 to save [[spot]] entries to
         %LOCALAPPDATA%\ReVIctory\bench_bookmarks.toml.

      2. Automated benchmark mode (default):
         Launches the game uncapped (VICTORY_FRAME_INTERVAL_MS=0) with
         VICTORY_BENCH=<Config> (defaults to %LOCALAPPDATA%\ReVIctory\bench_bookmarks.toml
         if present, otherwise builtin:cruise). Auto-presses through menus, waits
         for the post-load world intro, frees the player from vehicles/leaning,
         locks time/weather, and for each saved spot measures BOTH idle AND a
         67 mph noclip streaming cruise in one run — then exits cleanly and prints
         a per-spot performance summary table from the log.

      3. Log-only analysis (-ParseLog <path>):
         Parses an existing play-*.log containing BENCH_SPOT_START / BENCH_SPOT_END
         markers and prints the per-spot summary table without launching the game.

.EXAMPLE
    # Bookmark heavy scenes interactively (aim down the street you want to fly and press F9):
    scripts\bench.ps1 -Exe C:\path\to\your\title.exe -Bookmark

.EXAMPLE
    # Run the full automated idle + noclip cruise benchmark across all saved spots:
    scripts\bench.ps1 -Exe C:\path\to\your\title.exe

.EXAMPLE
    # Run a custom TOML benchmark script with diag build and surgical recomp level 2:
    scripts\bench.ps1 -Exe C:\path\to\your\title.exe -Config C:\path\to\spots.toml -Build diag -Recomp 2

.EXAMPLE
    # List detected GPUs:
    scripts\bench.ps1 -ListGpus

.EXAMPLE
    # Run benchmark on a specific GPU (name substring or DXGI index) with per-shader GPU timing:
    scripts\bench.ps1 -Exe C:\path\to\your\title.exe -Gpu nvidia -GpuTiming

.EXAMPLE
    # Parse the latest log without running the game:
    scripts\bench.ps1 -ParseLog
#>
param(
    [string]$Exe,
    [string]$Config,
    [switch]$Bookmark,
    [switch]$ParseLog,
    [string]$LogPath,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [string]$Recomp = '2',
    [Alias('Adapter')][string]$Gpu,
    [switch]$ListGpus,
    [switch]$GpuTiming,
    [switch]$Nvidia,
    [switch]$NoNvidia,
    [switch]$RayTracing,
    [switch]$Safe,
    [hashtable]$More = @{}
)

$ErrorActionPreference = 'Stop'
$logsDir = Join-Path $env:LOCALAPPDATA 'ReVIctory\logs'
$defaultBookmarks = Join-Path $env:LOCALAPPDATA 'ReVIctory\bench_bookmarks.toml'

function Parse-BenchLog {
    param([string]$Path)
    if (-not (Test-Path $Path)) {
        Write-Host "Log file not found: $Path" -ForegroundColor Red
        return
    }
    $lines = Get-Content -Path $Path
    $spots = [System.Collections.Generic.List[object]]::new()
    $cur = $null

    foreach ($line in $lines) {
        if ($line -match 'BENCH_SPOT_START.*spot=(\S+)' -or $line -match 'spot=(\S+).*BENCH_SPOT_START') {
            $cur = [PSCustomObject]@{
                Spot        = $Matches[1].Trim('"')
                AvgFpsEnd   = $null
                DurationS   = $null
                Frames      = $null
                Fps         = [System.Collections.Generic.List[double]]::new()
                FrameMs     = [System.Collections.Generic.List[double]]::new()
                PrepMs      = [System.Collections.Generic.List[double]]::new()
                ThinStallMs = [System.Collections.Generic.List[double]]::new()
                WatchMs     = [System.Collections.Generic.List[double]]::new()
                RefreshMs   = [System.Collections.Generic.List[double]]::new()
                Draws       = [System.Collections.Generic.List[double]]::new()
            }
            continue
        }
        if ($null -eq $cur) { continue }

        if ($line -match 'BENCH_SPOT_END') {
            if ($line -match 'elapsed_s=([0-9.]+)') { $cur.DurationS = [double]$Matches[1] }
            if ($line -match 'frames=([0-9]+)') { $cur.Frames = [int]$Matches[1] }
            if ($line -match 'avg_fps=([0-9.]+)') { $cur.AvgFpsEnd = [double]$Matches[1] }
            $spots.Add($cur)
            $cur = $null
            continue
        }

        if ($line -match '([0-9.]+)\s+fps\s+\|\s+([0-9.]+)ms\s+\(prep\s+([0-9.]+)ms.*draws=([0-9]+)') {
            $cur.Fps.Add([double]$Matches[1])
            $cur.FrameMs.Add([double]$Matches[2])
            $cur.PrepMs.Add([double]$Matches[3])
            $cur.Draws.Add([double]$Matches[4])
        }
        if ($line -match '([0-9.]+)\s+ms at lists not yet translated \(VICTORY_THIN\)') {
            $cur.ThinStallMs.Add([double]$Matches[1])
        }
        if ($line -match 'preparing per frame, the submitting thread:\s+([0-9.]+)\s+ms asking the write watch') {
            $cur.WatchMs.Add([double]$Matches[1])
        }
        if ($line -match 'refreshes\s+([0-9.]+)\s+in\s+[0-9]+\s+flushes') {
            $cur.RefreshMs.Add([double]$Matches[1])
        }
    }

    if ($spots.Count -eq 0) {
        Write-Host "No BENCH_SPOT_START / BENCH_SPOT_END markers found in $Path" -ForegroundColor Yellow
        return
    }

    $avg = {
        param($list)
        if ($list.Count -eq 0) { return '-' }
        return ('{0:N1}' -f (($list | Measure-Object -Average).Average))
    }

    Write-Host ""
    Write-Host "Benchmark summary: $Path" -ForegroundColor Cyan
    $rows = foreach ($s in $spots) {
        [PSCustomObject]@{
            Spot        = $s.Spot
            Sec         = if ($null -ne $s.DurationS) { '{0:N1}' -f $s.DurationS } else { '-' }
            AvgFPS      = if ($null -ne $s.AvgFpsEnd) { '{0:N1}' -f $s.AvgFpsEnd } else { & $avg $s.Fps }
            FrameMs     = & $avg $s.FrameMs
            PrepMs      = & $avg $s.PrepMs
            ThinStallMs = & $avg $s.ThinStallMs
            WatchMs     = & $avg $s.WatchMs
            RefreshMs   = & $avg $s.RefreshMs
            Draws       = if ($s.Draws.Count -gt 0) { '{0:N0}' -f (($s.Draws | Measure-Object -Average).Average) } else { '-' }
        }
    }
    $rows | Format-Table -AutoSize
}

if ($ListGpus) {
    $gpus = @(Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue)
    if ($gpus.Count -eq 0) {
        Write-Host "No GPUs reported by Win32_VideoController." -ForegroundColor Yellow
    } else {
        Write-Host "Detected GPUs (pass a name substring like 'nvidia', '4070', 'amd', '9070', or a DXGI index to -Gpu):" -ForegroundColor Cyan
        $i = 0
        $rows = foreach ($g in $gpus) {
            $vendor = if ($g.PNPDeviceID -match 'VEN_10DE') { 'NVIDIA' }
                      elseif ($g.PNPDeviceID -match 'VEN_1002') { 'AMD' }
                      elseif ($g.PNPDeviceID -match 'VEN_8086') { 'Intel' }
                      else { 'Other' }
            [PSCustomObject]@{
                Index  = $i++
                Vendor = $vendor
                Name   = $g.Name
                Driver = $g.DriverVersion
            }
        }
        $rows | Format-Table -AutoSize
    }
    exit 0
}

if ($ParseLog -or $LogPath) {
    if (-not $LogPath) {
        $latest = Get-ChildItem -Path $logsDir -Filter 'play-*.log' -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if (-not $latest) {
            Write-Host "No play-*.log files found under $logsDir" -ForegroundColor Red
            exit 1
        }
        $LogPath = $latest.FullName
    }
    Parse-BenchLog -Path $LogPath
    exit 0
}

if (-not $Exe) {
    Write-Host "-Exe <path to game_scarlett_master.exe> is required (or pass -ParseLog)." -ForegroundColor Red
    exit 1
}

$playScript = Join-Path $PSScriptRoot 'play.ps1'
$envOverrides = @{}
foreach ($k in $More.Keys) { $envOverrides[$k] = $More[$k] }
if ($Recomp -and -not $envOverrides.ContainsKey('VICTORY_RECOMP')) {
    $envOverrides['VICTORY_RECOMP'] = $Recomp
}

$beforeLogs = @(Get-ChildItem -Path $logsDir -Filter 'play-*.log' -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName })

if ($Bookmark) {
    $envOverrides['VICTORY_BENCH_COORDS'] = '1'
    Write-Host "Bookmark mode: walk/drive to benchmark spots and press F9." -ForegroundColor Green
    Write-Host "Bookmarks append to: $defaultBookmarks" -ForegroundColor Green
} else {
    if (-not $Config) {
        if (Test-Path $defaultBookmarks) {
            $Config = $defaultBookmarks
            Write-Host "Using saved bookmarks (idle + noclip cruise per spot): $Config" -ForegroundColor Green
        } else {
            $Config = 'builtin:cruise'
            Write-Host "No saved bookmarks at $defaultBookmarks; running builtin:cruise (use -Bookmark + F9 to save heavy spots)." -ForegroundColor Yellow
        }
    }
    $envOverrides['VICTORY_BENCH'] = $Config
    if (-not $envOverrides.ContainsKey('VICTORY_FRAME_INTERVAL_MS')) {
        $envOverrides['VICTORY_FRAME_INTERVAL_MS'] = '0'
    }
    if ($Build -eq 'diag' -and -not $envOverrides.ContainsKey('VICTORY_STATS_LOG')) {
        $envOverrides['VICTORY_STATS_LOG'] = '1'
    }
}

if ($GpuTiming) {
    if ($Build -ne 'diag') {
        Write-Host "Note: -GpuTiming requires the 'diag' build; switching -Build to diag." -ForegroundColor Yellow
        $Build = 'diag'
    }
    $envOverrides['VICTORY_GPU_TIMING'] = '1'
    $envOverrides['VICTORY_D3D12_DRED'] = '1'
    Write-Host "GPU timing enabled (VICTORY_GPU_TIMING=1, VICTORY_D3D12_DRED=1): per-shader & per-list card times will be logged." -ForegroundColor Cyan
}

$playArgs = @{
    Exe       = $Exe
    Build     = $Build
    SkipIntro = $true
    Log       = $true
    More      = $envOverrides
}
if ($RayTracing) { $playArgs['RayTracing'] = $true }
if ($Safe) { $playArgs['Safe'] = $true }
if ($Nvidia) { $playArgs['Nvidia'] = $true }
if ($NoNvidia) { $playArgs['NoNvidia'] = $true }

$prevAdapter = $env:VICTORY_D3D12_ADAPTER
$hadPrevAdapter = Test-Path Env:VICTORY_D3D12_ADAPTER
if ($Gpu) {
    $want = $Gpu.Trim()
    # Model numbers like '4070' or '9070' are all-digits, which older builds parse as a DXGI index.
    # Resolve any non-index filter (or numeric value >= 16) to the matched adapter's full name.
    $isSmallIndex = ($want -match '^\d+$') -and ([uint64]$want -lt 16)
    if (-not $isSmallIndex) {
        $gpus = @(Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue)
        $hit = $gpus | Where-Object { $_.Name -like "*$want*" } | Select-Object -First 1
        if ($hit) {
            $want = $hit.Name
        }
    }
    $env:VICTORY_D3D12_ADAPTER = $want
    Write-Host "Selected GPU: VICTORY_D3D12_ADAPTER=$($env:VICTORY_D3D12_ADAPTER)" -ForegroundColor Cyan
}

try {
    & $playScript @playArgs
} finally {
    if ($Gpu) {
        if ($hadPrevAdapter) {
            $env:VICTORY_D3D12_ADAPTER = $prevAdapter
        } else {
            Remove-Item Env:VICTORY_D3D12_ADAPTER -ErrorAction SilentlyContinue
        }
    }
}

if (-not $Bookmark) {
    $after = Get-ChildItem -Path $logsDir -Filter 'play-*.log' -ErrorAction SilentlyContinue |
        Where-Object { $beforeLogs -notcontains $_.FullName } |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if ($after) {
        Parse-BenchLog -Path $after.FullName
    }
}
