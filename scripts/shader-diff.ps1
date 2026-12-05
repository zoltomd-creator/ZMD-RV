[CmdletBinding()]
param(
    [switch]$Warp,
    [switch]$List,
    [string]$Filter = 'diff_tests'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$logDir = Join-Path $root 'target\diagnostics'
$cargo = (Get-Command cargo -CommandType Application).Source

function Find-Dxc($variable, $roots, $relativePath) {
    $explicit = [Environment]::GetEnvironmentVariable($variable)
    if ($explicit) {
        return (Resolve-Path -LiteralPath $explicit).Path
    }

    foreach ($directory in $roots) {
        if (-not $directory -or -not (Test-Path -LiteralPath $directory -PathType Container)) {
            continue
        }
        $versions = Get-ChildItem -LiteralPath $directory -Directory | Sort-Object Name -Descending
        foreach ($version in $versions) {
            $candidate = Join-Path $version.FullName $relativePath
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                return $candidate
            }
        }
    }
    throw "No compiler found. Set $variable to the full path of dxc.exe."
}

$variables = 'VICTORY_CONSOLE_DXC', 'VICTORY_PC_DXC', 'VICTORY_WARP'
$previous = @{}
foreach ($name in $variables) {
    $previous[$name] = [Environment]::GetEnvironmentVariable($name)
}

if (-not $List) {
    $programFiles = [Environment]::GetFolderPath('ProgramFilesX86')
    $gdk = Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\GDK' -ErrorAction SilentlyContinue
    $gdkRoots = @($gdk.InstallPath, (Join-Path $programFiles 'Microsoft GDK'))
    $consoleDxc = Find-Dxc VICTORY_CONSOLE_DXC $gdkRoots 'GXDK\bin\Scarlett\dxc.exe'
    $pcDxc = Find-Dxc VICTORY_PC_DXC @((Join-Path $programFiles 'Windows Kits\10\bin')) 'x64\dxc.exe'
}

New-Item -ItemType Directory -Force $logDir | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
$logPath = Join-Path $logDir "shader-diff-$stamp.log"
$commit = & git -C $root rev-parse --short HEAD
@(
    "ReVIctory shader differential tests"
    "Started $(Get-Date -Format o)"
    "Commit $commit"
    "Filter $Filter"
    "Console compiler $consoleDxc"
    "PC compiler $pcDxc"
    "WARP $([bool]$Warp)"
) | Tee-Object -FilePath $logPath

$arguments = @('test', '--locked', '-p', 'victory-shader', '--lib', $Filter, '--')
if ($List) {
    $arguments += '--list'
} else {
    $arguments += @('--nocapture', '--test-threads=1')
}

Push-Location $root
try {
    if (-not $List) {
        $env:VICTORY_CONSOLE_DXC = $consoleDxc
        $env:VICTORY_PC_DXC = $pcDxc
        $env:VICTORY_WARP = if ($Warp) { '1' } else { '0' }
    }
    # Windows PowerShell wraps native stderr as ErrorRecord objects.
    $ErrorActionPreference = 'Continue'
    & $cargo @arguments 2>&1 | ForEach-Object { $_.ToString() } | Tee-Object -FilePath $logPath -Append
    $code = $LASTEXITCODE
} finally {
    foreach ($name in $variables) {
        [Environment]::SetEnvironmentVariable($name, $previous[$name])
    }
    Pop-Location
}
"Exited $(Get-Date -Format o) code=$code" | Tee-Object -FilePath $logPath -Append
Write-Host "Log: $logPath"
exit $code
