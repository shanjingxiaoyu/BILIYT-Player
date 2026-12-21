# BiliYTPlayer Rust Windows portable packaging script.
# ASCII-only on purpose: PowerShell 5.1 reads UTF-8 without BOM as ANSI,
# so non-ASCII comments/strings would break parsing or print mojibake.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File rust\scripts\package-windows.ps1
#   powershell -ExecutionPolicy Bypass -File rust\scripts\package-windows.ps1 -MpvPortableDir C:\path\to\mpv-portable
#   powershell -ExecutionPolicy Bypass -File rust\scripts\package-windows.ps1 -SkipBuild -OutDir dist
#   powershell -ExecutionPolicy Bypass -File rust\scripts\package-windows.ps1 -Offline -Jobs 4

[CmdletBinding()]
param(
    [string]$MpvPortableDir = "",
    [string]$OutDir = "",
    [switch]$SkipBuild,
    [switch]$Offline,
    [int]$Jobs = 4
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($Jobs -lt 1) {
    throw "Jobs must be >= 1 (got: $Jobs)"
}

$ScriptDir = $PSScriptRoot
if ([string]::IsNullOrEmpty($ScriptDir)) {
    $ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
}
$RustDir = Split-Path -Parent $ScriptDir
$RepoRoot = Split-Path -Parent $RustDir

if ([string]::IsNullOrEmpty($MpvPortableDir)) {
    $MpvPortableDir = Join-Path $RepoRoot "mpv-portable"
}
if ([string]::IsNullOrEmpty($OutDir)) {
    $OutDir = Join-Path $RepoRoot "dist"
}
$MpvPortableDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($MpvPortableDir)
$OutDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)

function Get-WorkspaceVersion {
    param([string]$CargoTomlPath)

    if (-not (Test-Path -LiteralPath $CargoTomlPath -PathType Leaf)) {
        throw "Cargo.toml not found: $CargoTomlPath"
    }

    $lines = Get-Content -LiteralPath $CargoTomlPath -Encoding UTF8
    $inSection = $false
    foreach ($rawLine in $lines) {
        $line = $rawLine.Trim()
        if ($line -match '^\[([^\]]+)\]$') {
            $inSection = ($Matches[1].Trim() -eq "workspace.package")
            continue
        }
        if ($inSection -and $line -match '^version\s*=\s*"([^"]+)"') {
            $ver = $Matches[1].Trim()
            if ([string]::IsNullOrEmpty($ver)) {
                throw "Empty workspace.package.version in $CargoTomlPath"
            }
            return $ver
        }
    }

    throw "Could not find [workspace.package] version in $CargoTomlPath"
}

function Test-IsForbiddenName {
    param([string]$Name)

    $lower = $Name.ToLowerInvariant()
    if ($lower -eq ".env" -or $lower.EndsWith(".env") -or $lower.StartsWith(".env.")) {
        return $true
    }
    if ($lower.EndsWith(".log")) {
        return $true
    }
    return $false
}

function Test-IsForbiddenDirName {
    param([string]$Name)

    $lower = $Name.ToLowerInvariant()
    if ($lower -eq "cache" -or $lower -eq "watch_later" -or $lower -eq "logs") {
        return $true
    }
    return $false
}

function Copy-FilteredTree {
    param(
        [string]$SourceDir,
        [string]$DestDir,
        [string[]]$ExcludeTopLevelNames = @()
    )

    New-Item -ItemType Directory -Path $DestDir -Force | Out-Null
    $excludeLower = @()
    foreach ($item in $ExcludeTopLevelNames) {
        $excludeLower += $item.ToLowerInvariant()
    }

    $entries = Get-ChildItem -LiteralPath $SourceDir -Force
    foreach ($entry in $entries) {
        $nameLower = $entry.Name.ToLowerInvariant()
        if ($excludeLower -contains $nameLower) {
            continue
        }
        if ($entry.PSIsContainer) {
            if (Test-IsForbiddenDirName -Name $entry.Name) {
                continue
            }
            $childDest = Join-Path $DestDir $entry.Name
            Copy-FilteredTree -SourceDir $entry.FullName -DestDir $childDest
        } else {
            if (Test-IsForbiddenName -Name $entry.Name) {
                continue
            }
            $childDest = Join-Path $DestDir $entry.Name
            Copy-Item -LiteralPath $entry.FullName -Destination $childDest -Force
        }
    }
}

function Assert-PackageValid {
    param([string]$StageDir)

    if (-not (Test-Path -LiteralPath $StageDir -PathType Container)) {
        throw "SELF-CHECK FAILED: Stage directory missing: $StageDir"
    }

    $requiredFiles = @(
        "BiliYTPlayer.exe",
        "biliyt-cli.exe",
        "bili-ipc.lua",
        "config\mpv-common.conf",
        "config\mpv-windows.conf",
        "config\mpv-linux.conf",
        "config\input.conf",
        "config\scripts\bili-ipc.lua",
        "config\scripts\click-handler.lua",
        "mpv-portable\mpv.exe",
        "mpv-portable\yt-dlp.exe",
        "biliyt_launcher.user.js",
        "README.md",
        "MIGRATION.md"
    )

    foreach ($rel in $requiredFiles) {
        $full = Join-Path $StageDir $rel
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            throw "SELF-CHECK FAILED: Missing required file: $rel"
        }
        $info = Get-Item -LiteralPath $full -Force
        if ($info.Length -le 0) {
            throw "SELF-CHECK FAILED: Required file is empty (0 bytes): $rel"
        }
    }

    $portableCfgDir = Join-Path $StageDir "mpv-portable\portable_config"
    if (-not (Test-Path -LiteralPath $portableCfgDir -PathType Container)) {
        throw "SELF-CHECK FAILED: Missing directory: mpv-portable\portable_config"
    }

    # Ensure stale legacy mpv.conf cannot mislead WindowsDepChecker.
    $staleMpvConf = Join-Path $portableCfgDir "mpv.conf"
    if (Test-Path -LiteralPath $staleMpvConf) {
        throw "SELF-CHECK FAILED: Forbidden stale file present: mpv-portable\portable_config\mpv.conf"
    }

    # Verify sibling bili-ipc.lua matches config\scripts\bili-ipc.lua.
    $siblingHash = (Get-FileHash -LiteralPath (Join-Path $StageDir "bili-ipc.lua") -Algorithm SHA256).Hash
    $configLuaHash = (Get-FileHash -LiteralPath (Join-Path $StageDir "config\scripts\bili-ipc.lua") -Algorithm SHA256).Hash
    if ($siblingHash -ne $configLuaHash) {
        throw "SELF-CHECK FAILED: bili-ipc.lua does not match config\scripts\bili-ipc.lua"
    }

    # Scan entire staged tree for forbidden files and directories.
    $allItems = Get-ChildItem -LiteralPath $StageDir -Recurse -Force
    foreach ($item in $allItems) {
        if ($item.PSIsContainer) {
            if (Test-IsForbiddenDirName -Name $item.Name) {
                throw "SELF-CHECK FAILED: Forbidden directory in stage: $($item.FullName)"
            }
        } else {
            if (Test-IsForbiddenName -Name $item.Name) {
                throw "SELF-CHECK FAILED: Forbidden file in stage: $($item.FullName)"
            }
        }
    }

    Write-Host "[OK] Stage directory self-check passed: $StageDir"
}

function Assert-ZipValid {
    param(
        [string]$ZipPath,
        [string]$PkgName
    )

    if (-not (Test-Path -LiteralPath $ZipPath -PathType Leaf)) {
        throw "ZIP SELF-CHECK FAILED: Archive not found: $ZipPath"
    }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $entryMap = @{}
        $entryNames = New-Object System.Collections.Generic.List[string]
        foreach ($entry in $zip.Entries) {
            # PowerShell 5.1 Compress-Archive writes backslashes into zip entries.
            $norm = $entry.FullName.Replace("\", "/")
            $entryNames.Add($norm)
            $entryMap[$norm] = $entry.Length

            $trimmed = $norm.TrimEnd("/")
            if ([string]::IsNullOrEmpty($trimmed)) {
                continue
            }
            $segments = $trimmed.Split("/")
            for ($i = 0; $i -lt $segments.Length; $i++) {
                $seg = $segments[$i]
                if ($i -lt ($segments.Length - 1) -or $norm.EndsWith("/")) {
                    if (Test-IsForbiddenDirName -Name $seg) {
                        throw "ZIP SELF-CHECK FAILED: Forbidden directory in archive: $norm"
                    }
                } else {
                    if (Test-IsForbiddenName -Name $seg) {
                        throw "ZIP SELF-CHECK FAILED: Forbidden file in archive: $norm"
                    }
                }
            }

            if ($norm.ToLowerInvariant().EndsWith("/mpv-portable/portable_config/mpv.conf")) {
                throw "ZIP SELF-CHECK FAILED: Forbidden stale file in archive: $norm"
            }
        }

        $requiredEntries = @(
            "$PkgName/BiliYTPlayer.exe",
            "$PkgName/biliyt-cli.exe",
            "$PkgName/bili-ipc.lua",
            "$PkgName/config/mpv-common.conf",
            "$PkgName/config/mpv-windows.conf",
            "$PkgName/config/mpv-linux.conf",
            "$PkgName/config/input.conf",
            "$PkgName/config/scripts/bili-ipc.lua",
            "$PkgName/config/scripts/click-handler.lua",
            "$PkgName/mpv-portable/mpv.exe",
            "$PkgName/mpv-portable/yt-dlp.exe",
            "$PkgName/biliyt_launcher.user.js",
            "$PkgName/README.md",
            "$PkgName/MIGRATION.md"
        )

        foreach ($req in $requiredEntries) {
            if (-not $entryMap.ContainsKey($req)) {
                throw "ZIP SELF-CHECK FAILED: Missing entry in archive: $req"
            }
            if ($entryMap[$req] -le 0) {
                throw "ZIP SELF-CHECK FAILED: Entry is empty (0 bytes) in archive: $req"
            }
        }

        # Verify portable_config directory exists in archive (either dir entry or child entry).
        $portablePrefix = "$PkgName/mpv-portable/portable_config/"
        $hasPortableCfg = $false
        foreach ($n in $entryNames) {
            if ($n.StartsWith($portablePrefix)) {
                $hasPortableCfg = $true
                break
            }
        }
        if (-not $hasPortableCfg) {
            throw "ZIP SELF-CHECK FAILED: Missing mpv-portable/portable_config/ in archive"
        }
    } finally {
        $zip.Dispose()
    }

    Write-Host "[OK] Zip archive self-check passed: $ZipPath"
}

# ---- Main ----

$Version = Get-WorkspaceVersion -CargoTomlPath (Join-Path $RustDir "Cargo.toml")
$PkgName = "BiliYTPlayer-v$Version-win64"
$StageDir = Join-Path $OutDir $PkgName
$ZipPath = Join-Path $OutDir "$PkgName.zip"

Write-Host "[*] Packaging $PkgName"
Write-Host "[*] Repo root      : $RepoRoot"
Write-Host "[*] Rust dir       : $RustDir"
Write-Host "[*] mpv-portable   : $MpvPortableDir"
Write-Host "[*] Output dir     : $OutDir"

if (-not (Test-Path -LiteralPath $MpvPortableDir -PathType Container)) {
    throw "mpv-portable directory not found: $MpvPortableDir`nPass -MpvPortableDir <path> pointing to an existing mpv-portable folder containing mpv.exe and yt-dlp.exe."
}
if (-not (Test-Path -LiteralPath (Join-Path $MpvPortableDir "mpv.exe") -PathType Leaf)) {
    throw "Missing mpv.exe inside mpv-portable directory: $MpvPortableDir"
}
if (-not (Test-Path -LiteralPath (Join-Path $MpvPortableDir "yt-dlp.exe") -PathType Leaf)) {
    throw "Missing yt-dlp.exe inside mpv-portable directory: $MpvPortableDir"
}

if (-not $SkipBuild) {
    Write-Host "[*] Building release binaries (jobs=$Jobs)..."
    $cargoArgs = @("build", "--release", "--locked", "-p", "biliyt-app", "-p", "biliyt-cli", "-j", "$Jobs")
    if ($Offline) {
        $cargoArgs += "--offline"
    }
    Push-Location -LiteralPath $RustDir
    try {
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "[*] Skipping cargo build (-SkipBuild)"
}

$AppExeSrc = Join-Path $RustDir "target\release\biliyt-app.exe"
$CliExeSrc = Join-Path $RustDir "target\release\biliyt-cli.exe"
if (-not (Test-Path -LiteralPath $AppExeSrc -PathType Leaf)) {
    throw "Built binary not found: $AppExeSrc"
}
if (-not (Test-Path -LiteralPath $CliExeSrc -PathType Leaf)) {
    throw "Built binary not found: $CliExeSrc"
}

$ConfigSrc = Join-Path $RustDir "config"
$LuaSrc = Join-Path $ConfigSrc "scripts\bili-ipc.lua"
$UserJsSrc = Join-Path $RepoRoot "extras\biliyt-link\biliyt_launcher.user.js"
$ReadmeSrc = Join-Path $RustDir "README.md"
$MigrationSrc = Join-Path $RustDir "MIGRATION.md"

foreach ($src in @($LuaSrc, $UserJsSrc, $ReadmeSrc, $MigrationSrc)) {
    if (-not (Test-Path -LiteralPath $src -PathType Leaf)) {
        throw "Required source file missing: $src"
    }
}

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
}
if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force
}
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

Write-Host "[*] Assembling stage directory..."
Copy-Item -LiteralPath $AppExeSrc -Destination (Join-Path $StageDir "BiliYTPlayer.exe") -Force
Copy-Item -LiteralPath $CliExeSrc -Destination (Join-Path $StageDir "biliyt-cli.exe") -Force
Copy-Item -LiteralPath $LuaSrc -Destination (Join-Path $StageDir "bili-ipc.lua") -Force
Copy-Item -LiteralPath $UserJsSrc -Destination (Join-Path $StageDir "biliyt_launcher.user.js") -Force
Copy-Item -LiteralPath $ReadmeSrc -Destination (Join-Path $StageDir "README.md") -Force
Copy-Item -LiteralPath $MigrationSrc -Destination (Join-Path $StageDir "MIGRATION.md") -Force

Copy-FilteredTree -SourceDir $ConfigSrc -DestDir (Join-Path $StageDir "config")

# Exclude old portable_config contents (cache, watch_later, logs, .env, stale mpv.conf)
# so WindowsDepChecker resolves exe_dir\config\mpv-common.conf + mpv-windows.conf.
# Keep an empty portable_config\scripts dir so mpv stays in portable mode if launched directly.
$PortableDest = Join-Path $StageDir "mpv-portable"
Copy-FilteredTree -SourceDir $MpvPortableDir -DestDir $PortableDest -ExcludeTopLevelNames @("portable_config")
New-Item -ItemType Directory -Path (Join-Path $PortableDest "portable_config\scripts") -Force | Out-Null

$PortableFontsSrc = Join-Path $MpvPortableDir "portable_config\fonts.conf"
if (Test-Path -LiteralPath $PortableFontsSrc -PathType Leaf) {
    Copy-Item -LiteralPath $PortableFontsSrc -Destination (Join-Path $PortableDest "portable_config\fonts.conf") -Force
}

Assert-PackageValid -StageDir $StageDir

Write-Host "[*] Creating zip archive: $ZipPath"
Compress-Archive -LiteralPath $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal -Force

Assert-ZipValid -ZipPath $ZipPath -PkgName $PkgName

$ZipInfo = Get-Item -LiteralPath $ZipPath
$SizeMiB = [Math]::Round($ZipInfo.Length / 1MB, 2)
$Hash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()

Write-Host ""
Write-Host "=== Windows Package Ready ==="
Write-Host "Archive : $ZipPath"
Write-Host "Size    : $($ZipInfo.Length) bytes ($SizeMiB MiB)"
Write-Host "SHA256  : $Hash"
