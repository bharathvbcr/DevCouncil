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
# default branch is whatever was merged last). Run without Go, this script
# prints the command for this checkout: its tag, or its commit if untagged.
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
    # What git resolves a ref of this checkout to, or "". Only asked when the
    # checkout has a .git of its own, so an enclosing repository never answers.
    # Windows PowerShell 5.1 turns git's redirected stderr into an error
    # record, which "Stop" would make fatal before anything is printed.
    function Resolve-CheckoutRef([string]$Ref) {
        $ErrorActionPreference = "SilentlyContinue"
        if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot ".git"))) { return "" }
        if (-not (Get-Command git -ErrorAction SilentlyContinue)) { return "" }
        $Sha = [string](git -C $RepoRoot rev-parse --verify --quiet $Ref 2>$null | Select-Object -First 1)
        if ($Sha -cmatch '^[0-9a-f]{40}$') { return $Sha }
        return ""
    }

    # The tag is this checkout's release: the constant the release gate holds
    # package.json, Cargo.toml and the vX.Y.Z tag to. That constant is raised
    # before the tag is pushed, so the tag is named only if this clone has it.
    $Tag = ""
    $Commit = ""
    $VersionFile = Join-Path $RepoRoot "backend\go_orchestrator\devcouncil\version\version.go"
    $Match = Select-String -LiteralPath $VersionFile -Pattern '^const Version = "([^"]+)"$' -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($Match) { $Tag = "v" + $Match.Matches[0].Groups[1].Value }
    if ($Tag -and -not (Resolve-CheckoutRef "refs/tags/$Tag")) { $Tag = "" }
    if (-not $Tag) { $Commit = Resolve-CheckoutRef "HEAD" }

    $RepoUrl = "https://github.com/bharathvbcr/DevCouncil"
    [Console]::Error.WriteLine("go is required: this script builds the DevCouncil host, and the host is the installer.")
    if ($Tag) {
        [Console]::Error.WriteLine("Without Go, install prebuilt devmap (no toolchain): powershell -ExecutionPolicy Bypass -c `"irm $RepoUrl/releases/download/$Tag/devmap-cli-installer.ps1 | iex`"")
        [Console]::Error.WriteLine("Or build devmap alone with Cargo: cargo install --git $RepoUrl.git --tag $Tag --locked devmap-cli")
    } elseif ($Commit) {
        [Console]::Error.WriteLine("This clone has no tag for its version, so there may be no release of it to download.")
        [Console]::Error.WriteLine("Without Go, build devmap alone from this commit with Cargo (the commit must be on GitHub): cargo install --git $RepoUrl.git --rev $Commit --locked devmap-cli")
    } else {
        [Console]::Error.WriteLine("This copy names no release tag or commit to pin to. Pick a tag from $RepoUrl/tags.")
        [Console]::Error.WriteLine("Without Go, build devmap alone with Cargo: cargo install --git $RepoUrl.git --tag vX.Y.Z --locked devmap-cli")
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
