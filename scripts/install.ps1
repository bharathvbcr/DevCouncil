# First-time bootstrap for DevCouncil on Windows.
#
# `devcouncil install` is the installer. This script only gets it running on
# a machine with no host yet: it builds cmd/dcinstall — the same install code
# the host runs — into a temporary directory and runs it with install (or
# uninstall with -Uninstall), translating these parameters to its flags. Every preset and
# health check belongs to that command; -Help prints them.
#
#   .\scripts\install.ps1                          # host + every analysis binary
#   .\scripts\install.ps1 -Components devmap       # one component, no host
#   .\scripts\install.ps1 -Uninstall -Components dcgrep -Yes
#
# Without Go, devmap alone installs with (pinned to a release tag; the
# default branch is whatever was merged last)
#   cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag vX.Y.Z --locked devmap-cli
param(
    [string]$Prefix = "",
    [string[]]$Components = @(),
    [switch]$Uninstall,
    [switch]$All,
    [switch]$Help,
    [switch]$HostOnly,
    [switch]$Yes,
    [switch]$List,
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot

if (-not (Get-Command go -ErrorAction SilentlyContinue)) {
    $ResolvedTag = ""
    $ResolvedCommit = ""
    $ManifestError = ""
    $TagPattern = '^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$'
    $ShaPattern = '^[0-9a-f]{40}$'

    $ManifestPath = if ($env:DEVCOUNCIL_RELEASE_MANIFEST) { $env:DEVCOUNCIL_RELEASE_MANIFEST } else { Join-Path $RepoRoot "release-compat.json" }
    if ($env:DEVCOUNCIL_RELEASE_MANIFEST) {
        if (-not (Test-Path -LiteralPath $ManifestPath)) {
            $ManifestError = "DEVCOUNCIL_RELEASE_MANIFEST not found: $ManifestPath"
        } else {
            try {
                $Manifest = Get-Content -LiteralPath $ManifestPath -Raw | ConvertFrom-Json
                if (($Manifest.tag -match $TagPattern) -and ($Manifest.commit -match $ShaPattern)) {
                    $ResolvedTag = $Manifest.tag
                    $ResolvedCommit = $Manifest.commit
                } else {
                    $ManifestError = "DEVCOUNCIL_RELEASE_MANIFEST is missing a valid tag or 40-char commit: $ManifestPath"
                }
            } catch {
                $ManifestError = "DEVCOUNCIL_RELEASE_MANIFEST could not be parsed: $ManifestPath"
            }
        }
    } elseif (Test-Path -LiteralPath $ManifestPath) {
        try {
            $Manifest = Get-Content -LiteralPath $ManifestPath -Raw | ConvertFrom-Json
            if (($Manifest.tag -match $TagPattern) -and ($Manifest.commit -match $ShaPattern)) {
                $ResolvedTag = $Manifest.tag
                $ResolvedCommit = $Manifest.commit
            }
        } catch {
        }
    }

    if (-not $ManifestError -and -not $ResolvedTag) {
        $CandidateTag = ""
        $VersionFile = Join-Path $RepoRoot "backend\go_orchestrator\devcouncil\version\version.go"
        $Match = Select-String -LiteralPath $VersionFile -Pattern '^const Version = "([^"]+)"$' -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($Match) { $CandidateTag = "v" + $Match.Matches[0].Groups[1].Value }

        $TagExists = $false
        if ($CandidateTag -match $TagPattern) {
            if (Get-Command git -ErrorAction SilentlyContinue) {
                $null = git -C $RepoRoot rev-parse --verify --quiet "refs/tags/$CandidateTag" 2>$null
                if ($LASTEXITCODE -eq 0) { $TagExists = $true }
            }
            if (-not $TagExists) {
                $TagRef = Join-Path $RepoRoot ".git\refs\tags\$CandidateTag"
                if (Test-Path -LiteralPath $TagRef) { $TagExists = $true }
            }
        }

        if ($TagExists) {
            $ResolvedTag = $CandidateTag
        } elseif ($env:DEVCOUNCIL_COMMIT_PIN -and ($env:DEVCOUNCIL_COMMIT_PIN -match $ShaPattern)) {
            $ResolvedCommit = $env:DEVCOUNCIL_COMMIT_PIN
        } elseif (Get-Command git -ErrorAction SilentlyContinue) {
            $HeadSha = (git -C $RepoRoot rev-parse --verify HEAD 2>$null)
            if ($HeadSha -and ($HeadSha.Trim() -match $ShaPattern)) {
                $ResolvedCommit = $HeadSha.Trim()
            }
        }
    }

    [Console]::Error.WriteLine("go is required: this script builds the DevCouncil host, and the host is the installer.")
    if ($ManifestError) {
        [Console]::Error.WriteLine("ERROR: $ManifestError")
    } elseif ($ResolvedTag) {
        [Console]::Error.WriteLine("Without Go, install prebuilt devmap for $ResolvedTag (no toolchain): powershell -ExecutionPolicy Bypass -c `"irm https://github.com/bharathvbcr/DevCouncil/releases/download/$ResolvedTag/devmap-cli-installer.ps1 | iex`"")
        [Console]::Error.WriteLine("Or build devmap alone with Cargo: cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag $ResolvedTag --locked devmap-cli")
    } elseif ($ResolvedCommit) {
        [Console]::Error.WriteLine("No published release tag matches this checkout; build devmap pinned to commit ${ResolvedCommit}:")
        [Console]::Error.WriteLine("  cargo install --git https://github.com/bharathvbcr/DevCouncil.git --rev $ResolvedCommit --locked devmap-cli")
    } else {
        [Console]::Error.WriteLine("No published release manifest or local commit SHA could be determined.")
        [Console]::Error.WriteLine("Provide DEVCOUNCIL_RELEASE_MANIFEST=path\to\release-compat.json or DEVCOUNCIL_COMMIT_PIN=<40-char-sha>.")
    }
    exit 1
}

$argv = @(if ($Uninstall) { "uninstall" } else { "install" })
if ($Help) { $argv += "--help" }
if ($List) { $argv += "--list" }
if ($HostOnly) { $argv += "host" }
$argv += $Components
# --all and --yes are uninstall's; install refuses flags it does not know.
if ($Uninstall -and $All) { $argv += "--all" }
if ($Uninstall -and $Yes) { $argv += "--yes" }
# DRY_RUN=1 is how the scripts this replaced were asked to touch nothing.
if ($DryRun -or ($env:DRY_RUN -and $env:DRY_RUN -ne "0")) { $argv += "--dry-run" }
if ($Prefix) { $argv += @("--prefix", $Prefix) }

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("devcouncil-bootstrap-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
$code = 1
try {
    $hostExe = Join-Path $tmp "dcinstall.exe"
    go -C (Join-Path $RepoRoot "backend\go_orchestrator") build -o $hostExe ./cmd/dcinstall
    if ($LASTEXITCODE -ne 0) {
        $code = $LASTEXITCODE
    } else {
        $env:DEVCOUNCIL_ROOT = $RepoRoot
        & $hostExe @argv
        $code = $LASTEXITCODE
    }
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
exit $code
