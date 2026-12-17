[CmdletBinding()]
param(
    [string]$Version = $env:META_AST_VERSION,
    [string]$InstallDir = $(if ($env:META_AST_INSTALL_DIR) { $env:META_AST_INSTALL_DIR } else { Join-Path $HOME '.meta-ast\bin' }),
    [switch]$Deploy,
    [switch]$NoModifyPath
)

$ErrorActionPreference = 'Stop'

# Ensure TLS 1.2 is enabled on Windows PowerShell 5.1.
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # Ignore on platforms where ServicePointManager protocol configuration is fixed.
}

$Repo = 'metacall/meta-ast'
$ApiBase = "https://api.github.com/repos/$Repo"
$Headers = @{
    'User-Agent' = 'meta-ast-installer'
    'Accept'     = 'application/vnd.github+json'
}

function Get-TargetTriple {
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($arch -eq 'x86' -and $env:PROCESSOR_ARCHITEW6432) {
        $arch = $env:PROCESSOR_ARCHITEW6432
    }
    if (-not $arch) {
        try {
            $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
        } catch {
            $arch = ''
        }
    }

    switch ($arch.ToUpperInvariant()) {
        'AMD64'   { return 'x86_64-pc-windows-msvc' }
        'X64'     { return 'x86_64-pc-windows-msvc' }
        'X86_64'  { return 'x86_64-pc-windows-msvc' }
        'ARM64'   { return 'aarch64-pc-windows-msvc' }
        'AARCH64' { return 'aarch64-pc-windows-msvc' }
        default   { throw "Unsupported Windows architecture '$arch'. Supported architectures: x86_64 (AMD64), ARM64." }
    }
}

function Get-ReleaseInfo {
    param([string]$RequestedVersion)

    if ([string]::IsNullOrWhiteSpace($RequestedVersion)) {
        $url = "$ApiBase/releases/latest"
    } else {
        $tag = if ($RequestedVersion.StartsWith('v')) { $RequestedVersion } else { "v$RequestedVersion" }
        $url = "$ApiBase/releases/tags/$tag"
    }

    try {
        return Invoke-RestMethod -Uri $url -Headers $Headers -UseBasicParsing
    } catch {
        $label = if ([string]::IsNullOrWhiteSpace($RequestedVersion)) { 'latest release' } else { "release '$RequestedVersion'" }
        throw "Failed to fetch $label metadata from GitHub Releases ($url): $($_.Exception.Message)"
    }
}

function Get-ExpectedSha256 {
    param(
        [object]$Release,
        [object]$Asset
    )

    $sumsAsset = $Release.assets | Where-Object { $_.name -match '^SHA256SUMS(\.txt)?$' } | Select-Object -First 1
    if ($sumsAsset) {
        $sumsContent = Invoke-RestMethod -Uri $sumsAsset.browser_download_url -Headers $Headers -UseBasicParsing
        foreach ($line in ($sumsContent -split "`r?`n")) {
            if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
                $hash = $Matches[1].ToLowerInvariant()
                $fileName = [IO.Path]::GetFileName($Matches[2])
                if ($fileName -eq $Asset.name) {
                    return $hash
                }
            }
        }
    }

    if ($Asset.digest -and $Asset.digest -match '^sha256:([0-9a-fA-F]{64})$') {
        return $Matches[1].ToLowerInvariant()
    }

    throw "No SHA-256 checksum found in SHA256SUMS or release asset metadata for '$($Asset.name)' ($($Release.tag_name))."
}

function Assert-FileSha256 {
    param(
        [string]$FilePath,
        [string]$ExpectedHash
    )

    $actualHash = (Get-FileHash -Path $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $ExpectedHash.ToLowerInvariant()) {
        throw "SHA-256 checksum verification failed for '$FilePath'. Expected '$ExpectedHash', got '$actualHash'."
    }
}

function Normalize-PathEntry {
    param([string]$Entry)

    return $Entry.Trim().TrimEnd('\', '/').ToLowerInvariant()
}

function Add-UserPathEntry {
    param([string]$Directory)

    $expanded = [Environment]::ExpandEnvironmentVariables($Directory)
    $resolved = [IO.Path]::GetFullPath($expanded)
    $targetNorm = Normalize-PathEntry -Entry $resolved

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $entries = $userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }

    $alreadyInUserPath = $false
    foreach ($entry in $entries) {
        if ((Normalize-PathEntry -Entry $entry) -eq $targetNorm) {
            $alreadyInUserPath = $true
            break
        }
    }

    if (-not $alreadyInUserPath) {
        $updatedUserPath = if ($entries.Count -gt 0) { ($entries + $resolved) -join ';' } else { $resolved }
        [Environment]::SetEnvironmentVariable('Path', $updatedUserPath, 'User')
        Write-Host "Added '$resolved' to User PATH. Open a new terminal for PATH changes to take effect."
    }

    $sessionEntries = @()
    if (-not [string]::IsNullOrWhiteSpace($env:Path)) {
        $sessionEntries = $env:Path -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $alreadyInSession = $false
    foreach ($entry in $sessionEntries) {
        if ((Normalize-PathEntry -Entry $entry) -eq $targetNorm) {
            $alreadyInSession = $true
            break
        }
    }
    if (-not $alreadyInSession) {
        $env:Path = if ($sessionEntries.Count -gt 0) { ($sessionEntries + $resolved) -join ';' } else { $resolved }
    }
}

function Install-MetaAst {
    $resolvedInstallDir = [Environment]::ExpandEnvironmentVariables($InstallDir)
    $target = Get-TargetTriple
    $release = Get-ReleaseInfo -RequestedVersion $Version
    $tag = $release.tag_name
    $variantSuffix = if ($Deploy) { '-deploy' } else { '' }

    $candidateNames = @(
        "meta-ast-$target$variantSuffix.exe",
        "meta-ast-$target$variantSuffix.zip"
    )

    $asset = $null
    foreach ($candidateName in $candidateNames) {
        $asset = $release.assets | Where-Object { $_.name -eq $candidateName } | Select-Object -First 1
        if ($asset) {
            break
        }
    }

    if (-not $asset) {
        $available = ($release.assets | ForEach-Object { $_.name }) -join ', '
        throw "Could not find Windows asset ($($candidateNames -join ' or ')) in release $tag. Available assets: $available"
    }

    $expectedHash = Get-ExpectedSha256 -Release $release -Asset $asset
    $tempDir = Join-Path ([IO.Path]::GetTempPath()) ("meta-ast-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

    try {
        $downloadPath = Join-Path $tempDir $asset.name
        Write-Host "Downloading $($asset.name) ($tag)..."
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $downloadPath -Headers $Headers -UseBasicParsing

        Write-Host "Verifying SHA-256 checksum..."
        Assert-FileSha256 -FilePath $downloadPath -ExpectedHash $expectedHash

        if (-not (Test-Path -LiteralPath $resolvedInstallDir)) {
            New-Item -ItemType Directory -Path $resolvedInstallDir -Force | Out-Null
        }

        $destExe = Join-Path $resolvedInstallDir 'meta-ast.exe'
        if ($asset.name.EndsWith('.zip')) {
            $extractDir = Join-Path $tempDir 'extracted'
            Expand-Archive -Path $downloadPath -DestinationPath $extractDir -Force
            $extractedExe = Get-ChildItem -Path $extractDir -Filter 'meta-ast*.exe' -Recurse -File | Select-Object -First 1
            if (-not $extractedExe) {
                throw "Downloaded archive '$($asset.name)' did not contain a meta-ast executable."
            }
            Copy-Item -LiteralPath $extractedExe.FullName -Destination $destExe -Force
        } else {
            Copy-Item -LiteralPath $downloadPath -Destination $destExe -Force
        }

        if (-not $NoModifyPath) {
            Add-UserPathEntry -Directory $resolvedInstallDir
        }

        Write-Host "Successfully installed meta-ast $tag to '$destExe'."
        try {
            & $destExe --version
        } catch {
            Write-Warning "Installed binary could not run --version check ($($_.Exception.Message))."
        }
    } finally {
        if (Test-Path -LiteralPath $tempDir) {
            Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

Install-MetaAst
