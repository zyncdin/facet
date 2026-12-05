#Requires -Version 5.1
$ErrorActionPreference = 'Stop'

# Default release repository (override via FACET_REPO for forks or mirrors).
$Repo = if ($env:FACET_REPO) { $env:FACET_REPO } else { 'zyncdin/facet' }
$Version = if ($env:FACET_VERSION) { $env:FACET_VERSION } else { 'latest' }
$InstallDir = if ($env:FACET_INSTALL_DIR) {
    $env:FACET_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA 'Programs\facet\bin'
}

if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') {
    Write-Host 'Note: Windows ARM64 detected; installing x86_64-pc-windows-msvc binary (runs via Windows emulation).'
}

$Target = 'x86_64-pc-windows-msvc'
$Archive = "facet-$Target.zip"
if ($env:FACET_BASE_URL) {
    # A mirror, or a folder served on the local network: wherever the release files lie.
    $BaseUrl = $env:FACET_BASE_URL.TrimEnd('/')
} elseif ($Version -eq 'latest' -or [string]::IsNullOrWhiteSpace($Version)) {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
}

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # PowerShell 7+ configures modern TLS defaults automatically.
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("facet-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $SumsPath = Join-Path $TmpDir 'SHA256SUMS.txt'

    Write-Host "Downloading $Archive from $BaseUrl..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing

    $ExpectedHash = $null
    foreach ($line in Get-Content -Path $SumsPath) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $Archive) {
                $ExpectedHash = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $ExpectedHash) {
        throw "Could not find checksum entry for $Archive in SHA256SUMS.txt"
    }

    $ActualHash = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        throw "Checksum mismatch for $Archive! Expected $ExpectedHash, got $ActualHash"
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $ExistingFacet = Join-Path $InstallDir 'facet.exe'
    $Unpacked = Join-Path $TmpDir 'unpacked'
    Expand-Archive -Path $ArchivePath -DestinationPath $Unpacked -Force

    # What an earlier upgrade set aside is removed, where nothing runs from it any more.
    Get-ChildItem -Path $InstallDir -Filter 'facet.old-*.exe' -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -Path $_.FullName -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -Path $ExistingFacet) {
        try {
            & $ExistingFacet daemon stop --all 2>$null | Out-Null
        } catch {
            # Ignore errors from older binaries without `--all` or when no daemons are running.
        }
        Start-Sleep -Milliseconds 500
        # A program that is running cannot be overwritten, but it can be renamed. Agent
        # sessions keep theirs running, so the old one is set aside and the new one takes
        # its name: whatever runs goes on running, and whatever starts next is the new one.
        $SetAside = Join-Path $InstallDir ("facet.old-" + (Get-Date -Format 'yyyyMMddHHmmss') + ".exe")
        Move-Item -Path $ExistingFacet -Destination $SetAside -Force
        Remove-Item -Path $SetAside -Force -ErrorAction SilentlyContinue
    }
    Move-Item -Path (Join-Path $Unpacked 'facet.exe') -Destination $ExistingFacet -Force

    $NormalizedInstall = $InstallDir.TrimEnd('\')
    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $UserEntries = @()
    if ($UserPath) {
        $UserEntries = $UserPath.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $AlreadyInUserPath = $UserEntries | Where-Object { $_.TrimEnd('\') -ieq $NormalizedInstall }
    if ($env:FACET_NO_MODIFY_PATH) {
        if (-not $AlreadyInUserPath) {
            Write-Host "Not added to your PATH (FACET_NO_MODIFY_PATH is set): $InstallDir"
        }
    } elseif (-not $AlreadyInUserPath) {
        $NewUserPath = if ([string]::IsNullOrWhiteSpace($UserPath)) {
            $InstallDir
        } else {
            "$UserPath;$InstallDir"
        }
        [Environment]::SetEnvironmentVariable('Path', $NewUserPath, 'User')
        Write-Host "Added $InstallDir to your User PATH."
    }

    $SessionEntries = @()
    if ($env:Path) {
        $SessionEntries = $env:Path.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $AlreadyInSession = $SessionEntries | Where-Object { $_.TrimEnd('\') -ieq $NormalizedInstall }
    if (-not $AlreadyInSession) {
        $env:Path = "$InstallDir;$env:Path"
    }

    $FacetExe = Join-Path $InstallDir 'facet.exe'
    $VerOut = & $FacetExe --version
    Write-Host "Installed: $VerOut"
    if (Get-ChildItem -Path $InstallDir -Filter 'facet.old-*.exe' -ErrorAction SilentlyContinue) {
        Write-Host 'Sessions that were running keep the previous version until they are restarted.'
    }
    Write-Host ''
    Write-Host 'See it work, with nothing to set up:  facet demo'
    Write-Host 'Use it in a repository of yours:      cd your-repo; facet install'
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
